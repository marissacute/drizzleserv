use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tokio::time::timeout;
use tower::ServiceExt as _;

use crate::tls::Acceptor;

#[derive(Clone, Copy)]
pub struct Limits {
    pub max_connections: usize,
    pub header_timeout: Duration,
    pub shutdown_grace: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_connections: 1024,
            header_timeout: Duration::from_secs(10),
            shutdown_grace: Duration::from_secs(5),
        }
    }
}

pub async fn serve(
    listener: TcpListener,
    router: Router,
    limits: Limits,
    shutdown: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    run(listener, router, limits, shutdown, None).await
}

pub async fn serve_tls(
    listener: TcpListener,
    router: Router,
    limits: Limits,
    shutdown: impl Future<Output = ()>,
    tls: Acceptor,
) -> anyhow::Result<()> {
    run(listener, router, limits, shutdown, Some(Arc::new(tls))).await
}

async fn run(
    listener: TcpListener,
    router: Router,
    limits: Limits,
    shutdown: impl Future<Output = ()>,
    tls: Option<Arc<Acceptor>>,
) -> anyhow::Result<()> {
    let permits = Arc::new(Semaphore::new(limits.max_connections));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut connections = tokio::task::JoinSet::new();
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            () = &mut shutdown => break,
            accepted = listener.accept() => {
                let (stream, peer) = accepted.context("failed to accept a connection")?;
                let Ok(permit) = permits.clone().try_acquire_owned() else {
                    tracing::debug!("connection limit reached; closing new connection");
                    continue;
                };

                let router = router.clone();
                let tls = tls.clone();
                let shutdown_rx = shutdown_rx.clone();
                let header_timeout = limits.header_timeout;
                let shutdown_grace = limits.shutdown_grace;
                connections.spawn(async move {
                    let _permit = permit;
                    match tls {
                        None => {
                            serve_connection(
                                stream,
                                peer,
                                router,
                                header_timeout,
                                shutdown_rx,
                                shutdown_grace,
                            )
                            .await;
                        }
                        Some(acceptor) => {
                            match timeout(header_timeout, acceptor.accept(stream)).await {
                                Ok(Ok(Some(stream))) => {
                                    serve_connection(
                                        stream,
                                        peer,
                                        router,
                                        header_timeout,
                                        shutdown_rx,
                                        shutdown_grace,
                                    )
                                    .await;
                                }
                                Ok(Ok(None)) => {}
                                Ok(Err(error)) => {
                                    tracing::debug!(%error, "TLS handshake failed");
                                }
                                Err(_) => {
                                    tracing::debug!("TLS handshake timed out");
                                }
                            }
                        }
                    }
                });
            }
        }
    }

    let _ = shutdown_tx.send(true);
    let deadline = tokio::time::sleep(limits.shutdown_grace);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            () = &mut deadline => {
                tracing::warn!("shutdown grace period expired; aborting remaining connections");
                connections.abort_all();
                break;
            }
            joined = connections.join_next() => {
                let Some(joined) = joined else {
                    break;
                };
                if let Err(error) = joined
                    && !error.is_cancelled()
                {
                    tracing::debug!(%error, "connection task failed");
                }
            }
        }
    }

    Ok(())
}

async fn serve_connection<I>(
    io: I,
    peer: SocketAddr,
    router: Router,
    header_timeout: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
    shutdown_grace: Duration,
) where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let service = service_fn(move |request: hyper::Request<Incoming>| {
        let router = router.clone();
        async move {
            let mut request = request.map(Body::new);
            request.extensions_mut().insert(ConnectInfo(peer));
            let response = match router.oneshot(request).await {
                Ok(response) => response,
                Err(never) => match never {},
            };
            Ok::<_, Infallible>(response)
        }
    });

    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(header_timeout);
    let connection = builder.serve_connection(TokioIo::new(io), service);
    tokio::pin!(connection);

    tokio::select! {
        result = &mut connection => {
            if let Err(error) = result {
                tracing::debug!(%error, "connection ended with an error");
            }
        }
        _ = shutdown_rx.changed() => {
            connection.as_mut().graceful_shutdown();
            if timeout(shutdown_grace, &mut connection).await.is_err() {
                tracing::debug!("connection exceeded the shutdown grace period");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use rustls::pki_types::pem::PemObject as _;
    use std::fs;
    use std::path::Path;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::oneshot;
    use tokio::task::JoinHandle;

    fn router() -> Router {
        Router::new().route("/", get(|| async { "ok" }))
    }

    async fn start(
        limits: Limits,
    ) -> (
        SocketAddr,
        oneshot::Sender<()>,
        JoinHandle<anyhow::Result<()>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server = tokio::spawn(serve(listener, router(), limits, async move {
            let _ = shutdown_rx.await;
        }));
        (addr, shutdown_tx, server)
    }

    async fn wait_for_close(stream: &mut TcpStream) {
        timeout(Duration::from_secs(2), async {
            loop {
                let mut buffer = [0u8; 1024];
                match stream.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        })
        .await
        .expect("connection stayed open");
    }

    #[tokio::test]
    async fn serves_a_request_and_stops_on_shutdown() {
        let (addr, shutdown, server) = start(Limits::default()).await;

        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        let response = String::from_utf8_lossy(&response);
        assert!(response.contains("200 OK"), "{response}");
        assert!(response.contains("ok"), "{response}");

        shutdown.send(()).unwrap();
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn closes_connections_that_do_not_send_headers() {
        let (addr, shutdown, server) = start(Limits {
            max_connections: 8,
            header_timeout: Duration::from_millis(100),
            shutdown_grace: Duration::from_secs(1),
        })
        .await;

        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n")
            .await
            .unwrap();
        wait_for_close(&mut stream).await;

        shutdown.send(()).unwrap();
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn drops_connections_over_the_limit() {
        let (addr, shutdown, server) = start(Limits {
            max_connections: 1,
            header_timeout: Duration::from_secs(5),
            shutdown_grace: Duration::from_secs(1),
        })
        .await;

        let mut first = TcpStream::connect(addr).await.unwrap();
        first
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        let mut second = TcpStream::connect(addr).await.unwrap();
        wait_for_close(&mut second).await;

        drop(first);
        shutdown.send(()).unwrap();
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn serves_https_with_manual_certificates() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.html"), b"over tls").unwrap();

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tls");
        let tls_config = crate::config::Tls {
            port: 0,
            cert: Some(fixture.join("server.pem")),
            key: Some(fixture.join("server.key")),
            ..Default::default()
        };
        let acceptor =
            crate::tls::setup(&tls_config, &["localhost".to_string()], dir.path()).unwrap();
        let app = crate::router::app(
            dir.path().to_path_buf(),
            vec!["index.html".to_string()],
            vec!["localhost".to_string()],
            false,
            crate::config::Markdown::default(),
            crate::config::Cache::default(),
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server = tokio::spawn(serve_tls(
            listener,
            app,
            Limits::default(),
            async move {
                let _ = shutdown_rx.await;
            },
            acceptor,
        ));

        let mut roots = rustls::RootCertStore::empty();
        for cert in
            rustls::pki_types::CertificateDer::pem_file_iter(fixture.join("ca.pem")).unwrap()
        {
            roots.add(cert.unwrap()).unwrap();
        }
        let mut client_config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        client_config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));
        let stream = TcpStream::connect(addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("localhost".to_string()).unwrap();
        let mut stream = connector.connect(name, stream).await.unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        let response = String::from_utf8_lossy(&response);
        assert!(response.contains("200 OK"), "{response}");
        assert!(response.contains("over tls"), "{response}");

        shutdown_tx.send(()).unwrap();
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
