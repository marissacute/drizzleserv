use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::net::{Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Context as _;
use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
};
use tokio::sync::Semaphore;
use tower::ServiceExt as _;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;
use tower_http::services::ServeFile;

use crate::cache::{self, Key, Page};
use crate::config;
use crate::markdown;
use crate::resolve::{Target, resolve};
use crate::template::{Template, TemplateStore};

const NOT_FOUND_PAGE: &str = "\
<!doctype html>
<html lang=\"en\">
<head><meta charset=\"utf-8\"><title>404 Not Found</title></head>
<body><h1>404 Not Found</h1></body>
</html>
";

#[derive(Clone)]
struct AppState {
    root: PathBuf,
    index: Vec<String>,
    domains: Vec<String>,
    case_insensitive: bool,
    max_markdown_bytes: u64,
    render_permits: Arc<Semaphore>,
    template: Arc<TemplateStore>,
    page_cache: Option<cache::PageCache>,
}

#[cfg(test)]
async fn panic_handler() -> Response {
    panic!("test panic")
}

pub fn app(
    root: PathBuf,
    index: Vec<String>,
    domains: Vec<String>,
    case_insensitive: bool,
    markdown: config::Markdown,
    cache: config::Cache,
) -> anyhow::Result<Router> {
    let root = root
        .canonicalize()
        .with_context(|| format!("failed to canonicalize content.root {}", root.display()))?;
    let page_cache = cache
        .enabled
        .then(|| cache::new_cache(cache.max_mb.saturating_mul(1024 * 1024)));
    let router = Router::new().fallback(serve).with_state(AppState {
        root,
        index,
        domains,
        case_insensitive,
        max_markdown_bytes: markdown.max_file_mb.saturating_mul(1024 * 1024),
        render_permits: Arc::new(Semaphore::new(markdown.max_concurrent_renders)),
        template: Arc::new(TemplateStore::new(markdown.template)?),
        page_cache,
    });

    #[cfg(test)]
    let router = {
        use axum::routing::get;
        router.route("/panic", get(panic_handler))
    };

    Ok(with_layers(router))
}

fn with_layers(router: Router) -> Router {
    router
        .layer(CatchPanicLayer::new())
        .layer(middleware::from_fn(log_request))
        .layer(middleware::from_fn(add_nosniff))
        .layer(CompressionLayer::new())
}

pub fn redirect_app(domains: Vec<String>, tls_port: u16) -> Router {
    with_layers(
        Router::new()
            .fallback(redirect_to_https)
            .with_state(RedirectState {
                domains: Arc::new(domains),
                tls_port,
            }),
    )
}

#[derive(Clone)]
struct RedirectState {
    domains: Arc<Vec<String>>,
    tls_port: u16,
}

async fn redirect_to_https(State(state): State<RedirectState>, request: Request) -> Response {
    let method = request.method();
    if method != Method::GET && method != Method::HEAD {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "GET, HEAD")],
            "Method Not Allowed",
        )
            .into_response();
    }

    let domain = match matched_domain(&state.domains, request.headers(), request.uri()) {
        Ok(domain) => domain,
        Err((status, message)) => return (status, message).into_response(),
    };

    let authority = if domain.contains(':') {
        format!("[{domain}]")
    } else {
        domain
    };
    let mut location = format!("https://{authority}");
    if state.tls_port != 443 {
        location.push_str(&format!(":{}", state.tls_port));
    }
    let path = request.uri().path();
    location.push_str(if path.is_empty() { "/" } else { path });
    if let Some(query) = request.uri().query() {
        location.push('?');
        location.push_str(query);
    }

    match HeaderValue::from_str(&location) {
        Ok(location) => {
            let mut response = StatusCode::PERMANENT_REDIRECT.into_response();
            response.headers_mut().insert(header::LOCATION, location);
            response
        }
        Err(_) => (StatusCode::BAD_REQUEST, "Bad Request").into_response(),
    }
}

async fn log_request(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let ip = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|peer| peer.0.ip().to_string())
        .unwrap_or_else(|| "-".to_string());
    let started = Instant::now();
    let response = next.run(request).await;
    tracing::info!(
        ip = %ip,
        method = %method,
        path = %path,
        status = response.status().as_u16(),
        duration_ms = started.elapsed().as_millis() as u64,
    );
    response
}

async fn add_nosniff(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

async fn serve(State(state): State<AppState>, request: Request) -> Response {
    if let Some(response) = host_rejection(&state.domains, request.headers(), request.uri()) {
        return response;
    }

    let method = request.method();
    if method != Method::GET && method != Method::HEAD {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "GET, HEAD")],
            "Method Not Allowed",
        )
            .into_response();
    }

    match resolve(
        &state.root,
        request.uri().path(),
        &state.index,
        state.case_insensitive,
    ) {
        Target::File(path) if markdown::is_markdown(&path) => {
            serve_markdown(&state, path, request.method(), request.headers()).await
        }
        Target::File(path) => match ServeFile::new(path).oneshot(request).await {
            Ok(response) => response.into_response(),
            Err(never) => match never {},
        },
        Target::Redirect => match redirect_location(request.uri().path(), request.uri().query()) {
            Some(location) => {
                let mut response = StatusCode::PERMANENT_REDIRECT.into_response();
                response.headers_mut().insert(header::LOCATION, location);
                response
            }
            None => (StatusCode::BAD_REQUEST, "Bad Request").into_response(),
        },
        Target::NotFound => (StatusCode::NOT_FOUND, Html(NOT_FOUND_PAGE)).into_response(),
    }
}

async fn serve_markdown(
    state: &AppState,
    path: PathBuf,
    method: &Method,
    headers: &HeaderMap,
) -> Response {
    let metadata = match std::fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) => {
            return if error.kind() == std::io::ErrorKind::NotFound {
                (StatusCode::NOT_FOUND, Html(NOT_FOUND_PAGE)).into_response()
            } else {
                tracing::error!(%error, path = %path.display(), "failed to stat markdown file");
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
            };
        }
    };
    if metadata.len() > state.max_markdown_bytes {
        return (StatusCode::PAYLOAD_TOO_LARGE, "Payload Too Large").into_response();
    }

    let template = state.template.current();
    let plain_etag = make_etag("identity", &metadata, template.hash());
    let gzip_etag = make_etag("gzip", &metadata, template.hash());
    let use_gzip = accepts_gzip(headers);
    let etag = if use_gzip { &gzip_etag } else { &plain_etag };

    if if_none_match(headers, etag) {
        return markdown_response(StatusCode::NOT_MODIFIED, etag, false, Body::empty());
    }

    let key = Key {
        path: path.clone(),
        len: metadata.len(),
        modified: metadata.modified().ok(),
        template: template.hash(),
    };
    if method == Method::HEAD {
        // Report the length only when it is already in the cache; never render.
        let length = match &state.page_cache {
            Some(cache) => cache.get(&key).await.map(|page| {
                if use_gzip {
                    page.gzip.len()
                } else {
                    page.plain.len()
                }
            }),
            None => None,
        };
        let mut response = markdown_response(StatusCode::OK, etag, use_gzip, Body::empty());
        if let Some(length) = length {
            response.headers_mut().insert(
                header::CONTENT_LENGTH,
                HeaderValue::from_str(&length.to_string())
                    .unwrap_or_else(|_| HeaderValue::from_static("0")),
            );
        }
        return response;
    }

    let rendered: Result<Page, Arc<markdown::Error>> = match &state.page_cache {
        Some(cache) => {
            cache
                .try_get_with(
                    key,
                    render_page(
                        path,
                        state.max_markdown_bytes,
                        template,
                        state.render_permits.clone(),
                    ),
                )
                .await
        }
        None => render_page(
            path,
            state.max_markdown_bytes,
            template,
            state.render_permits.clone(),
        )
        .await
        .map_err(Arc::new),
    };

    match rendered {
        Ok(page) => {
            let body = if use_gzip { page.gzip } else { page.plain };
            markdown_response(StatusCode::OK, etag, use_gzip, Body::from(body))
        }
        Err(error) => markdown_error(&error),
    }
}

async fn render_page(
    path: PathBuf,
    max_bytes: u64,
    template: Arc<Template>,
    permits: Arc<Semaphore>,
) -> Result<Page, markdown::Error> {
    let permit = permits
        .acquire_owned()
        .await
        .map_err(|_| markdown::Error::TaskFailed)?;
    tokio::task::spawn_blocking(move || {
        // Keep the permit until this render (including the file read) ends.
        let _permit = permit;
        let html = markdown::render(&path, max_bytes, &template)?;
        Page::new(html).map_err(markdown::Error::Io)
    })
    .await
    .map_err(|join_error| {
        tracing::error!(%join_error, "markdown render task failed");
        markdown::Error::TaskFailed
    })?
}

fn markdown_error(error: &markdown::Error) -> Response {
    match error {
        markdown::Error::TooLarge => {
            (StatusCode::PAYLOAD_TOO_LARGE, "Payload Too Large").into_response()
        }
        markdown::Error::Io(error) => {
            tracing::error!(%error, "failed to read markdown file");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
        }
        markdown::Error::InvalidUtf8 | markdown::Error::TaskFailed => {
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
        }
    }
}

fn markdown_response(status: StatusCode, etag: &str, gzip: bool, body: Body) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    headers.insert(
        header::ETAG,
        HeaderValue::from_str(etag).unwrap_or_else(|_| HeaderValue::from_static("\"\"")),
    );
    if gzip {
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    response
}

/// Changes when the file, the template, the renderer or the encoding changes.
fn make_etag(encoding: &str, metadata: &std::fs::Metadata, template_hash: u64) -> String {
    let mut hasher = DefaultHasher::new();
    metadata.len().hash(&mut hasher);
    metadata.modified().ok().hash(&mut hasher);
    template_hash.hash(&mut hasher);
    env!("CARGO_PKG_VERSION").hash(&mut hasher);
    markdown::RENDER_VERSION.hash(&mut hasher);
    encoding.hash(&mut hasher);
    format!("\"{:016x}\"", hasher.finish())
}

fn if_none_match(headers: &HeaderMap, etag: &str) -> bool {
    headers.get_all(header::IF_NONE_MATCH).iter().any(|value| {
        value.to_str().is_ok_and(|value| {
            value.split(',').any(|tag| {
                let tag = tag.trim();
                tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag
            })
        })
    })
}

/// True when gzip is acceptable and not explicitly refused with `q=0`.
fn accepts_gzip(headers: &HeaderMap) -> bool {
    let mut gzip = None;
    let mut wildcard = None;
    for value in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for item in value.split(',') {
            let mut parts = item.trim().split(';');
            let name = parts.next().unwrap_or("").trim();
            let mut quality = 1.0f32;
            for parameter in parts {
                if let Some((parameter_name, value)) = parameter.trim().split_once('=')
                    && parameter_name.trim().eq_ignore_ascii_case("q")
                {
                    // A malformed or zero quality is treated as "not acceptable".
                    quality = value.trim().parse().unwrap_or(0.0);
                }
            }
            match name.to_ascii_lowercase().as_str() {
                "gzip" | "x-gzip" => gzip = Some(quality),
                "*" => wildcard = Some(quality),
                _ => {}
            }
        }
    }
    gzip.or(wildcard).is_some_and(|quality| quality > 0.0)
}

fn host_rejection(domains: &[String], headers: &HeaderMap, uri: &Uri) -> Option<Response> {
    if domains.is_empty() {
        return has_duplicate_host(headers)
            .then(|| (StatusCode::BAD_REQUEST, "Bad Request").into_response());
    }

    matched_domain(domains, headers, uri)
        .err()
        .map(|(status, message)| (status, message).into_response())
}

type HostRejection = (StatusCode, &'static str);

fn request_host(headers: &HeaderMap, uri: &Uri) -> Result<String, HostRejection> {
    if has_duplicate_host(headers) {
        return Err((StatusCode::BAD_REQUEST, "Bad Request"));
    }

    let raw = match uri.authority() {
        Some(authority) => authority.as_str(),
        None => headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
            .ok_or((StatusCode::BAD_REQUEST, "Bad Request"))?,
    };

    normalize_host(raw).ok_or((StatusCode::BAD_REQUEST, "Bad Request"))
}

fn matched_domain(
    domains: &[String],
    headers: &HeaderMap,
    uri: &Uri,
) -> Result<String, HostRejection> {
    let host = request_host(headers, uri)?;
    domains
        .iter()
        .filter_map(|domain| normalize_host(domain))
        .find(|domain| domain.eq_ignore_ascii_case(&host))
        .ok_or((StatusCode::MISDIRECTED_REQUEST, "Misdirected Request"))
}

fn has_duplicate_host(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(header::HOST).iter();
    let _ = values.next();
    values.next().is_some()
}

/// Strips the port, a trailing dot and IPv6 brackets from a Host value.
fn normalize_host(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || !value.is_ascii() {
        return None;
    }

    let (host, port) = if let Some(rest) = value.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        if host.parse::<Ipv6Addr>().is_err() {
            return None;
        }
        let port = match after {
            "" => None,
            _ => Some(after.strip_prefix(':')?),
        };
        (host, port)
    } else {
        match value.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') => (host, Some(port)),
            Some(_) => return None,
            None => (value, None),
        }
    };

    if host.is_empty()
        || host.chars().any(|character| {
            matches!(
                character,
                ' ' | '\t' | '/' | '\\' | '@' | '[' | ']' | '?' | '#' | ','
            )
        })
    {
        return None;
    }
    if let Some(port) = port
        && !port.is_empty()
        && !port.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }

    let host = host.strip_suffix('.').unwrap_or(host);
    if host.is_empty() {
        return None;
    }
    Some(host.to_string())
}

fn redirect_location(path: &str, query: Option<&str>) -> Option<HeaderValue> {
    let mut location = String::from("/");
    location.push_str(path.trim_start_matches('/'));
    location.push('/');
    if let Some(query) = query {
        location.push('?');
        location.push_str(query);
    }
    HeaderValue::from_str(&location).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::{HeaderMap, Request as HttpRequest};
    use std::fs;
    use std::path::Path;

    const HTML: &[u8] = b"<h1>hello</h1>";

    fn index() -> Vec<String> {
        ["index.md", "index.html"].map(String::from).to_vec()
    }

    fn app_with(root: &Path) -> Router {
        app(
            root.to_path_buf(),
            index(),
            vec![],
            false,
            config::Markdown::default(),
            config::Cache::default(),
        )
        .unwrap()
    }

    fn build() -> (tempfile::TempDir, Router) {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.html"), b"root index").unwrap();
        fs::write(dir.path().join("page.html"), HTML).unwrap();
        fs::write(dir.path().join("app.js"), b"console.log(1);").unwrap();
        fs::write(dir.path().join("style.css"), b"body{}").unwrap();
        fs::write(dir.path().join("pic.png"), b"\x89PNG\r\n\x1a\nrest").unwrap();
        fs::write(dir.path().join("blob.zzz"), b"\x00\x01\x02").unwrap();
        fs::write(dir.path().join("space name.txt"), b"spaced").unwrap();
        fs::write(dir.path().join(".env"), b"SECRET=1").unwrap();
        fs::write(dir.path().join("doc.md"), b"# Docs\n\nText").unwrap();
        fs::write(dir.path().join("UPPER.MD"), b"# Upper").unwrap();

        fs::create_dir(dir.path().join("folder")).unwrap();
        fs::write(dir.path().join("folder/file.md"), b"# file").unwrap();
        fs::write(dir.path().join("folder/index.md"), b"folder index md").unwrap();
        fs::write(dir.path().join("folder/index.html"), b"folder index html").unwrap();

        fs::create_dir(dir.path().join("html-only")).unwrap();
        fs::write(dir.path().join("html-only/index.html"), b"html only").unwrap();

        fs::create_dir(dir.path().join("no-index")).unwrap();
        fs::write(dir.path().join("no-index/secret.txt"), b"hidden").unwrap();

        fs::create_dir_all(dir.path().join("nested/sub")).unwrap();
        fs::write(dir.path().join("nested/sub/page.txt"), b"nested").unwrap();
        fs::write(dir.path().join("nested/a b.txt"), b"space").unwrap();
        fs::write(dir.path().join("nested/café.txt"), b"unicode").unwrap();

        let router = app_with(dir.path());
        (dir, router)
    }

    async fn send(router: &Router, request: HttpRequest<Body>) -> Response {
        router.clone().oneshot(request).await.unwrap()
    }

    async fn get(router: &Router, uri: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
        let response = send(
            router,
            HttpRequest::builder().uri(uri).body(Body::empty()).unwrap(),
        )
        .await;
        let status = response.status();
        let headers = response.headers().clone();
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        (status, headers, body)
    }

    async fn get_with_headers(router: &Router, uri: &str, headers: &[(&str, &str)]) -> Response {
        let mut builder = HttpRequest::builder().uri(uri);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        send(router, builder.body(Body::empty()).unwrap()).await
    }

    fn gunzip(bytes: &[u8]) -> Vec<u8> {
        use std::io::Read as _;
        let mut decoder = flate2::read::GzDecoder::new(bytes);
        let mut output = Vec::new();
        decoder.read_to_end(&mut output).unwrap();
        output
    }

    #[tokio::test]
    async fn adds_nosniff_header() {
        let (_dir, router) = build();

        let (status, headers, _) = get(&router, "/page.html").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");

        let (status, headers, _) = get(&router, "/missing").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    }

    #[tokio::test]
    async fn catches_handler_panics() {
        let (_dir, router) = build();
        let (status, headers, _) = get(&router, "/panic").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    }

    #[tokio::test]
    async fn serves_raw_files_with_content_types() {
        let (_dir, router) = build();
        for (uri, expected, expected_type) in [
            ("/page.html", HTML, "text/html"),
            ("/app.js", &b"console.log(1);"[..], "javascript"),
            ("/style.css", &b"body{}"[..], "text/css"),
            ("/pic.png", &b"\x89PNG\r\n\x1a\nrest"[..], "image/png"),
            (
                "/blob.zzz",
                &b"\x00\x01\x02"[..],
                "application/octet-stream",
            ),
            ("/space%20name.txt", &b"spaced"[..], "text/plain"),
            ("/nested/sub/page.txt", &b"nested"[..], "text/plain"),
            ("/nested/a%20b.txt", &b"space"[..], "text/plain"),
            ("/nested/caf%C3%A9.txt", &b"unicode"[..], "text/plain"),
        ] {
            let (status, headers, body) = get(&router, uri).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert_eq!(body, expected, "{uri}");
            let content_type = headers[header::CONTENT_TYPE].to_str().unwrap();
            assert!(
                content_type.contains(expected_type),
                "{uri}: {content_type}"
            );
        }
    }

    #[tokio::test]
    async fn renders_markdown_as_html() {
        let (_dir, router) = build();
        let (status, headers, body) = get(&router, "/doc.md").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
        let body = String::from_utf8(body).unwrap();
        assert!(body.contains("<!doctype html>"));
        assert!(body.contains("<meta charset=\"utf-8\">"));
        assert!(body.contains("width=device-width"));
        assert!(body.contains("<title>Docs</title>"));
        assert!(body.contains("<h1 id=\"docs\">Docs</h1>"));

        let (status, _, body) = get(&router, "/folder/file.md").await;
        assert_eq!(status, StatusCode::OK);
        assert!(String::from_utf8_lossy(&body).contains("<h1 id=\"file\">file</h1>"));
    }

    #[tokio::test]
    async fn serves_files_case_insensitively_when_configured() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("POKEDEX.md"), b"# Dex").unwrap();

        let sensitive = app_with(dir.path());
        let (status, _, _) = get(&sensitive, "/pokedex.md").await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let insensitive = app(
            dir.path().to_path_buf(),
            index(),
            vec![],
            true,
            config::Markdown::default(),
            config::Cache::default(),
        )
        .unwrap();
        let (status, headers, body) = get(&insensitive, "/pokedex.md").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
        assert!(String::from_utf8_lossy(&body).contains("<h1 id=\"dex\">Dex</h1>"));
    }

    #[tokio::test]
    async fn checks_the_host_header() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("page.html"), b"ok").unwrap();
        let domains = vec![
            "example.com".to_string(),
            "www.example.com".to_string(),
            "[::1]".to_string(),
        ];
        let router = app(
            dir.path().to_path_buf(),
            index(),
            domains,
            false,
            config::Markdown::default(),
            config::Cache::default(),
        )
        .unwrap();

        for (host, expected) in [
            ("example.com", StatusCode::OK),
            ("EXAMPLE.COM", StatusCode::OK),
            ("example.com:8080", StatusCode::OK),
            ("example.com.", StatusCode::OK),
            ("example.com.:8080", StatusCode::OK),
            ("www.example.com", StatusCode::OK),
            ("[::1]", StatusCode::OK),
            ("[::1]:8080", StatusCode::OK),
            ("evil.test", StatusCode::MISDIRECTED_REQUEST),
            ("example.com.evil.test", StatusCode::MISDIRECTED_REQUEST),
        ] {
            let response = send(
                &router,
                HttpRequest::builder()
                    .uri("/page.html")
                    .header(header::HOST, host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(response.status(), expected, "{host}");
        }
    }

    #[tokio::test]
    async fn rejects_missing_or_malformed_host() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("page.html"), b"ok").unwrap();
        let router = app(
            dir.path().to_path_buf(),
            index(),
            vec!["example.com".to_string()],
            false,
            config::Markdown::default(),
            config::Cache::default(),
        )
        .unwrap();

        let missing = send(
            &router,
            HttpRequest::builder()
                .uri("/page.html")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(missing.status(), StatusCode::BAD_REQUEST);

        for host in [
            "",
            " ",
            "bad host",
            "[::1",
            "[garbage]",
            "a:b:c",
            "user@example.com",
        ] {
            let response = send(
                &router,
                HttpRequest::builder()
                    .uri("/page.html")
                    .header(header::HOST, host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{host:?}");
        }
    }

    #[tokio::test]
    async fn rejects_multiple_host_headers() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("page.html"), b"ok").unwrap();

        let router = app(
            dir.path().to_path_buf(),
            index(),
            vec!["example.com".to_string()],
            false,
            config::Markdown::default(),
            config::Cache::default(),
        )
        .unwrap();
        let request = HttpRequest::builder()
            .uri("/page.html")
            .header(header::HOST, "example.com")
            .header(header::HOST, "evil.test")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            send(&router, request).await.status(),
            StatusCode::BAD_REQUEST
        );

        let open = app_with(dir.path());
        let request = HttpRequest::builder()
            .uri("/page.html")
            .header(header::HOST, "evil.test")
            .header(header::HOST, "example.com")
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&open, request).await.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn checks_the_uri_authority() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("page.html"), b"ok").unwrap();
        let router = app(
            dir.path().to_path_buf(),
            index(),
            vec!["example.com".to_string()],
            false,
            config::Markdown::default(),
            config::Cache::default(),
        )
        .unwrap();

        let request = HttpRequest::builder()
            .uri("https://example.com/page.html")
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&router, request).await.status(), StatusCode::OK);

        let request = HttpRequest::builder()
            .uri("https://evil.test/page.html")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            send(&router, request).await.status(),
            StatusCode::MISDIRECTED_REQUEST
        );
    }

    #[tokio::test]
    async fn redirects_http_to_https() {
        let router = redirect_app(vec!["example.com".to_string()], 443);

        let response = send(
            &router,
            HttpRequest::builder()
                .uri("/page?x=1")
                .header(header::HOST, "EXAMPLE.COM:8080")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::PERMANENT_REDIRECT);
        assert_eq!(
            response.headers()[header::LOCATION],
            "https://example.com/page?x=1"
        );
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff"
        );

        let response = send(
            &router,
            HttpRequest::builder()
                .uri("https://example.com/page")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::PERMANENT_REDIRECT);
        assert_eq!(
            response.headers()[header::LOCATION],
            "https://example.com/page"
        );

        let response = send(
            &router,
            HttpRequest::builder()
                .uri("/")
                .header(header::HOST, "evil.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::MISDIRECTED_REQUEST);

        let response = send(
            &router,
            HttpRequest::builder().uri("/").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let response = send(
            &router,
            HttpRequest::builder()
                .method(Method::POST)
                .uri("/")
                .header(header::HOST, "example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);

        let router = redirect_app(vec!["example.com".to_string()], 8443);
        let response = send(
            &router,
            HttpRequest::builder()
                .uri("/x")
                .header(header::HOST, "example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(
            response.headers()[header::LOCATION],
            "https://example.com:8443/x"
        );
    }

    #[tokio::test]
    async fn empty_domain_list_accepts_any_host() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("page.html"), b"ok").unwrap();
        let router = app_with(dir.path());

        for host in [None, Some("evil.test")] {
            let mut builder = HttpRequest::builder().uri("/page.html");
            if let Some(host) = host {
                builder = builder.header(header::HOST, host);
            }
            let response = send(&router, builder.body(Body::empty()).unwrap()).await;
            assert_eq!(response.status(), StatusCode::OK, "{host:?}");
        }
    }

    #[tokio::test]
    async fn custom_template_reloads_without_restart() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("doc.md"), b"# Doc").unwrap();
        let template = dir.path().join("template.html");

        fs::write(&template, "<p>one {{title}} | {{content}}</p>").unwrap();
        let router = app(
            dir.path().to_path_buf(),
            index(),
            vec![],
            false,
            config::Markdown {
                template: Some(template.clone()),
                ..Default::default()
            },
            config::Cache::default(),
        )
        .unwrap();
        let (_, _, body) = get(&router, "/doc.md").await;
        assert!(String::from_utf8_lossy(&body).contains("<p>one Doc |"));

        fs::write(&template, "<p>two-longer {{title}} | {{content}}</p>").unwrap();
        let (_, _, body) = get(&router, "/doc.md").await;
        assert!(String::from_utf8_lossy(&body).contains("<p>two-longer Doc |"));

        fs::write(&template, "<p>bad</p>").unwrap();
        let (_, _, body) = get(&router, "/doc.md").await;
        assert!(String::from_utf8_lossy(&body).contains("<p>two-longer Doc |"));

        fs::write(&template, "<p>three {{title}} | {{content}}</p>").unwrap();
        let (_, _, body) = get(&router, "/doc.md").await;
        assert!(String::from_utf8_lossy(&body).contains("<p>three Doc |"));
    }

    #[test]
    fn invalid_template_stops_startup() {
        let dir = tempfile::tempdir().unwrap();
        let template = dir.path().join("template.html");
        fs::write(&template, "<p>no placeholders</p>").unwrap();
        assert!(
            app(
                dir.path().to_path_buf(),
                index(),
                vec![],
                false,
                config::Markdown {
                    template: Some(template),
                    ..Default::default()
                },
                config::Cache::default(),
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn renders_uppercase_markdown_extension() {
        let (_dir, router) = build();
        let (status, headers, body) = get(&router, "/UPPER.MD").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
        assert!(String::from_utf8_lossy(&body).contains("<h1 id=\"upper\">Upper</h1>"));
    }

    #[tokio::test]
    async fn markdown_edits_show_on_refresh() {
        let (dir, router) = build();
        let (_, _, body) = get(&router, "/doc.md").await;
        assert!(String::from_utf8_lossy(&body).contains("<h1 id=\"docs\">Docs</h1>"));

        fs::write(dir.path().join("doc.md"), b"# Changed").unwrap();
        let (_, _, body) = get(&router, "/doc.md").await;
        let body = String::from_utf8(body).unwrap();
        assert!(body.contains("<h1 id=\"changed\">Changed</h1>"));
        assert!(!body.contains("<h1 id=\"docs\">Docs</h1>"));
    }

    #[tokio::test]
    async fn repeat_requests_revalidate_with_etags() {
        let (_dir, router) = build();
        let (status, headers, body) = get(&router, "/doc.md").await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.is_empty());
        assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
        assert_eq!(headers[header::VARY], "accept-encoding");
        let etag = headers[header::ETAG].to_str().unwrap().to_string();

        let response = get_with_headers(
            &router,
            "/doc.md",
            &[(header::IF_NONE_MATCH.as_str(), &etag)],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(response.headers()[header::ETAG], etag.as_str());
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(body.is_empty());

        let response = get_with_headers(&router, "/doc.md", &[("accept-encoding", "gzip")]).await;
        let gzip_etag = response.headers()[header::ETAG]
            .to_str()
            .unwrap()
            .to_string();
        assert_ne!(gzip_etag, etag);
        let response = get_with_headers(
            &router,
            "/doc.md",
            &[
                ("accept-encoding", "gzip"),
                (header::IF_NONE_MATCH.as_str(), &gzip_etag),
            ],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    }

    #[tokio::test]
    async fn etags_change_with_the_file_and_template() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("doc.md"), b"# Doc").unwrap();
        let template = dir.path().join("template.html");
        fs::write(
            &template,
            "<title>{{title}}</title><main>{{content}}</main>",
        )
        .unwrap();
        let router = app(
            dir.path().to_path_buf(),
            index(),
            vec![],
            false,
            config::Markdown {
                template: Some(template.clone()),
                ..Default::default()
            },
            config::Cache::default(),
        )
        .unwrap();

        let (_, headers, _) = get(&router, "/doc.md").await;
        let first = headers[header::ETAG].clone();

        fs::write(dir.path().join("doc.md"), b"# Doc changed").unwrap();
        let (_, headers, _) = get(&router, "/doc.md").await;
        let second = headers[header::ETAG].clone();
        assert_ne!(first, second);

        fs::write(
            &template,
            "<title>{{title}}</title><article>{{content}}</article>",
        )
        .unwrap();
        let (_, headers, _) = get(&router, "/doc.md").await;
        let third = headers[header::ETAG].clone();
        assert_ne!(second, third);
    }

    #[tokio::test]
    async fn head_requests_do_not_render() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("doc.md"), b"# Doc").unwrap();
        let path = fs::canonicalize(dir.path().join("doc.md")).unwrap();
        let router = app_with(dir.path());

        let response = send(
            &router,
            HttpRequest::builder()
                .method(Method::HEAD)
                .uri("/doc.md")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().contains_key(header::ETAG));
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(body.is_empty());
        assert_eq!(markdown::render_count(&path), 0);

        let (status, _, body) = get(&router, "/doc.md").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(markdown::render_count(&path), 1);

        let response = send(
            &router,
            HttpRequest::builder()
                .method(Method::HEAD)
                .uri("/doc.md")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            body.len().to_string()
        );
        assert_eq!(markdown::render_count(&path), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_misses_render_once() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("doc.md"), b"# Doc\n\nText").unwrap();
        let path = fs::canonicalize(dir.path().join("doc.md")).unwrap();
        let router = app_with(dir.path());

        let mut tasks = Vec::new();
        for _ in 0..100 {
            let router = router.clone();
            tasks.push(tokio::spawn(async move {
                let request = HttpRequest::builder()
                    .uri("/doc.md")
                    .body(Body::empty())
                    .unwrap();
                router.oneshot(request).await.unwrap().status()
            }));
        }
        for task in tasks {
            assert_eq!(task.await.unwrap(), StatusCode::OK);
        }
        assert_eq!(markdown::render_count(&path), 1);
    }

    #[tokio::test]
    async fn deleted_markdown_returns_404_at_once() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("gone.md"), b"# Gone").unwrap();
        let router = app_with(dir.path());

        let (status, _, _) = get(&router, "/gone.md").await;
        assert_eq!(status, StatusCode::OK);

        fs::remove_file(dir.path().join("gone.md")).unwrap();
        let (status, _, _) = get(&router, "/gone.md").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn serves_markdown_with_the_cache_disabled() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("doc.md"), b"# Doc").unwrap();
        let router = app(
            dir.path().to_path_buf(),
            index(),
            vec![],
            false,
            config::Markdown::default(),
            config::Cache {
                enabled: false,
                ..Default::default()
            },
        )
        .unwrap();

        for _ in 0..2 {
            let (status, _, body) = get(&router, "/doc.md").await;
            assert_eq!(status, StatusCode::OK);
            assert!(String::from_utf8_lossy(&body).contains("<h1 id=\"doc\">Doc</h1>"));
        }
    }

    #[tokio::test]
    async fn serves_gzip_markdown_when_accepted() {
        let (_dir, router) = build();
        let response = get_with_headers(&router, "/doc.md", &[("accept-encoding", "gzip")]).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(response.headers()[header::VARY], "accept-encoding");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-cache");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..2], &[0x1f, 0x8b]);
        let html = String::from_utf8(gunzip(&body)).unwrap();
        assert!(html.contains("<h1 id=\"docs\">Docs</h1>"));

        for value in ["gzip;q=0", "gzip;Q=0", "gzip; q=0.0", "identity", "br"] {
            let response =
                get_with_headers(&router, "/doc.md", &[("accept-encoding", value)]).await;
            assert!(
                response.headers().get(header::CONTENT_ENCODING).is_none(),
                "{value}"
            );
        }
        let response =
            get_with_headers(&router, "/doc.md", &[("accept-encoding", "gzip;q=0.5")]).await;
        assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
        let response = get_with_headers(&router, "/doc.md", &[("accept-encoding", "*")]).await;
        assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
    }

    #[tokio::test]
    async fn pokedex_gzip_is_under_100_kb() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let router = app_with(&fixtures);

        let response =
            get_with_headers(&router, "/POKEDEX.md", &[("accept-encoding", "gzip")]).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(body.len() < 100 * 1024, "gzip is {} bytes", body.len());
    }

    #[tokio::test]
    async fn compresses_large_static_text_files() {
        let dir = tempfile::tempdir().unwrap();
        let text = "console.log('hello');\n".repeat(50);
        fs::write(dir.path().join("app.js"), &text).unwrap();
        let router = app_with(dir.path());

        let response = get_with_headers(&router, "/app.js", &[("accept-encoding", "gzip")]).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(gunzip(&body), text.as_bytes());
    }

    #[tokio::test]
    async fn range_requests_are_not_compressed() {
        let dir = tempfile::tempdir().unwrap();
        let text = "abcdefghij".repeat(20);
        fs::write(dir.path().join("big.txt"), &text).unwrap();
        let router = app_with(dir.path());

        let response = get_with_headers(
            &router,
            "/big.txt",
            &[("accept-encoding", "gzip"), ("range", "bytes=10-19")],
        )
        .await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert!(response.headers().get(header::CONTENT_ENCODING).is_none());
        assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 10-19/200");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..], b"abcdefghij");
    }

    #[tokio::test]
    async fn rejects_oversized_markdown() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("big.md"), b"# big").unwrap();
        let router = app(
            dir.path().to_path_buf(),
            index(),
            vec![],
            false,
            config::Markdown {
                max_file_mb: 0,
                ..Default::default()
            },
            config::Cache::default(),
        )
        .unwrap();
        let (status, _, _) = get(&router, "/big.md").await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn invalid_utf8_markdown_returns_500() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("bad.md"), [0xff, 0xfe]).unwrap();
        let router = app_with(dir.path());
        let (status, _, _) = get(&router, "/bad.md").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn serves_folder_indexes() {
        let (_dir, router) = build();

        let (status, _, body) = get(&router, "/").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"root index");

        let (status, headers, body) = get(&router, "/folder/").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
        assert!(String::from_utf8_lossy(&body).contains("folder index md"));

        let (status, _, body) = get(&router, "/html-only/").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"html only");
    }

    #[tokio::test]
    async fn redirects_folder_urls_and_keeps_query() {
        let (_dir, router) = build();
        for (uri, expected) in [
            ("/folder", "/folder/"),
            ("/folder?x=1&y=2", "/folder/?x=1&y=2"),
            ("/no-index", "/no-index/"),
        ] {
            let (status, headers, _) = get(&router, uri).await;
            assert_eq!(status, StatusCode::PERMANENT_REDIRECT, "{uri}");
            assert_eq!(headers[header::LOCATION], expected, "{uri}");
        }
    }

    #[tokio::test]
    async fn folder_without_index_returns_404() {
        let (dir, router) = build();
        let (status, _, body) = get(&router, "/no-index/").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let body = std::str::from_utf8(&body).unwrap();
        assert!(body.contains("404 Not Found"));
        assert!(!body.contains("secret.txt"));
        assert!(!body.contains(dir.path().to_str().unwrap()));
    }

    #[test]
    fn redirect_location_stays_on_this_host() {
        assert_eq!(
            redirect_location("//evil.test/folder", Some("x=1")).unwrap(),
            "/evil.test/folder/?x=1"
        );
        assert_eq!(redirect_location("/folder", None).unwrap(), "/folder/");
    }

    #[tokio::test]
    async fn head_has_headers_but_no_body() {
        let (_dir, router) = build();
        let response = send(
            &router,
            HttpRequest::builder()
                .method(Method::HEAD)
                .uri("/page.html")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            HTML.len().to_string().as_str()
        );
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(body.is_empty());
    }

    #[tokio::test]
    async fn range_requests_work() {
        let (_dir, router) = build();
        let response = send(
            &router,
            HttpRequest::builder()
                .uri("/page.html")
                .header(header::RANGE, "bytes=0-3")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 0-3/14");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..], b"<h1>");
    }

    #[tokio::test]
    async fn if_modified_since_returns_304() {
        let (_dir, router) = build();
        let (status, headers, _) = get(&router, "/page.html").await;
        assert_eq!(status, StatusCode::OK);
        let last_modified = headers[header::LAST_MODIFIED].clone();
        let response = send(
            &router,
            HttpRequest::builder()
                .uri("/page.html")
                .header(header::IF_MODIFIED_SINCE, last_modified)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(body.is_empty());
    }

    #[tokio::test]
    async fn rejects_methods_other_than_get_and_head() {
        let (_dir, router) = build();
        let response = send(
            &router,
            HttpRequest::builder()
                .method(Method::POST)
                .uri("/page.html")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(response.headers()[header::ALLOW], "GET, HEAD");
    }

    #[tokio::test]
    async fn blocks_unsafe_paths() {
        let (_dir, router) = build();
        for uri in [
            "/../etc/passwd",
            "/%2e%2e/etc/passwd",
            "/%252e%252e/etc/passwd",
            "/.env",
            "/missing.txt",
        ] {
            let (status, _, body) = get(&router, uri).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
            assert_ne!(body, b"SECRET=1", "{uri}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn blocks_escaping_symlink() {
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), b"outside").unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            dir.path().join("link.txt"),
        )
        .unwrap();
        let router = app_with(dir.path());

        let (status, _, body) = get(&router, "/link.txt").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_ne!(body, b"outside");
    }
}
