use std::net::Ipv6Addr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context as _;
use axum::{
    Router,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use tower::ServiceExt as _;
use tower_http::services::ServeFile;

use crate::markdown;
use crate::resolve::{Target, resolve};
use crate::template::{self, Template};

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
    template: Arc<Template>,
}

pub fn app(
    root: PathBuf,
    index: Vec<String>,
    domains: Vec<String>,
    case_insensitive: bool,
    max_file_mb: u64,
    template_path: Option<PathBuf>,
) -> anyhow::Result<Router> {
    let root = root
        .canonicalize()
        .with_context(|| format!("failed to canonicalize content.root {}", root.display()))?;
    Ok(Router::new().fallback(serve).with_state(AppState {
        root,
        index,
        domains,
        case_insensitive,
        max_markdown_bytes: max_file_mb.saturating_mul(1024 * 1024),
        template: Arc::new(template::load(template_path.as_deref())?),
    }))
}

async fn serve(State(state): State<AppState>, request: Request) -> Response {
    if let Some(response) = host_rejection(&state.domains, request.headers()) {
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
            serve_markdown(path, state.max_markdown_bytes, state.template.clone()).await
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

async fn serve_markdown(path: PathBuf, max_bytes: u64, template: Arc<Template>) -> Response {
    match tokio::task::spawn_blocking(move || markdown::render(&path, max_bytes, &template)).await {
        Ok(Ok(html)) => Html(html).into_response(),
        Ok(Err(markdown::Error::TooLarge)) => {
            (StatusCode::PAYLOAD_TOO_LARGE, "Payload Too Large").into_response()
        }
        Ok(Err(markdown::Error::InvalidUtf8)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
        }
        Ok(Err(markdown::Error::Io(error))) => {
            tracing::error!(%error, "failed to read markdown file");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
        }
        Err(join_error) => {
            tracing::error!(%join_error, "markdown render task failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
        }
    }
}

fn host_rejection(domains: &[String], headers: &HeaderMap) -> Option<Response> {
    let hosts = headers.get_all(header::HOST);
    let mut values = hosts.iter();
    let host = values.next();
    if values.next().is_some() {
        return Some((StatusCode::BAD_REQUEST, "Bad Request").into_response());
    }

    if domains.is_empty() {
        return None;
    }

    let Some(host) = host
        .and_then(|value| value.to_str().ok())
        .and_then(normalize_host)
    else {
        return Some((StatusCode::BAD_REQUEST, "Bad Request").into_response());
    };

    if domains
        .iter()
        .filter_map(|domain| normalize_host(domain))
        .any(|domain| domain.eq_ignore_ascii_case(&host))
    {
        None
    } else {
        Some((StatusCode::MISDIRECTED_REQUEST, "Misdirected Request").into_response())
    }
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

    const HTML: &[u8] = b"<h1>hello</h1>";

    fn index() -> Vec<String> {
        ["index.md", "index.html"].map(String::from).to_vec()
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

        let router = app(dir.path().to_path_buf(), index(), vec![], false, 8, None).unwrap();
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

        let sensitive = app(dir.path().to_path_buf(), index(), vec![], false, 8, None).unwrap();
        let (status, _, _) = get(&sensitive, "/pokedex.md").await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let insensitive = app(dir.path().to_path_buf(), index(), vec![], true, 8, None).unwrap();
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
        let router = app(dir.path().to_path_buf(), index(), domains, false, 8, None).unwrap();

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
            8,
            None,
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
            8,
            None,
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

        let open = app(dir.path().to_path_buf(), index(), vec![], false, 8, None).unwrap();
        let request = HttpRequest::builder()
            .uri("/page.html")
            .header(header::HOST, "evil.test")
            .header(header::HOST, "example.com")
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&open, request).await.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn empty_domain_list_accepts_any_host() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("page.html"), b"ok").unwrap();
        let router = app(dir.path().to_path_buf(), index(), vec![], false, 8, None).unwrap();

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
    async fn custom_template_applies_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("doc.md"), b"# Doc").unwrap();
        let template = dir.path().join("template.html");

        fs::write(&template, "<p>one {{title}} | {{content}}</p>").unwrap();
        let first = app(
            dir.path().to_path_buf(),
            index(),
            vec![],
            false,
            8,
            Some(template.clone()),
        )
        .unwrap();
        let (_, _, body) = get(&first, "/doc.md").await;
        assert!(String::from_utf8_lossy(&body).contains("<p>one Doc |"));

        fs::write(&template, "<p>two {{title}} | {{content}}</p>").unwrap();
        let (_, _, body) = get(&first, "/doc.md").await;
        assert!(String::from_utf8_lossy(&body).contains("<p>one Doc |"));

        let second = app(
            dir.path().to_path_buf(),
            index(),
            vec![],
            false,
            8,
            Some(template),
        )
        .unwrap();
        let (_, _, body) = get(&second, "/doc.md").await;
        assert!(String::from_utf8_lossy(&body).contains("<p>two Doc |"));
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
                8,
                Some(template)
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
    async fn rejects_oversized_markdown() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("big.md"), b"# big").unwrap();
        let router = app(dir.path().to_path_buf(), index(), vec![], false, 0, None).unwrap();
        let (status, _, _) = get(&router, "/big.md").await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn invalid_utf8_markdown_returns_500() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("bad.md"), [0xff, 0xfe]).unwrap();
        let router = app(dir.path().to_path_buf(), index(), vec![], false, 8, None).unwrap();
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
        let router = app(dir.path().to_path_buf(), index(), vec![], false, 8, None).unwrap();

        let (status, _, body) = get(&router, "/link.txt").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_ne!(body, b"outside");
    }
}
