mod config;
mod markdown;
mod resolve;
mod router;
mod server;
mod template;
mod tls;

use std::net::SocketAddr;

use anyhow::Context as _;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = config::Args::parse(std::env::args_os().skip(1))?;
    let config = config::Config::load(&args.config)?;

    if args.check {
        template::load(config.markdown.template.as_deref())?;
        if let Some(tls) = &config.server.tls {
            tls::validate(tls, &config.content.root)?;
        }
        println!("config OK: {}", args.config.display());
        return Ok(());
    }

    let tls_acceptor = match &config.server.tls {
        Some(tls) => Some(tls::setup(
            tls,
            &config.server.domains,
            &config.content.root,
        )?),
        None => None,
    };
    let redirect_domains = config.server.domains.clone();
    let app = router::app(
        config.content.root,
        config.content.index,
        config.server.domains,
        config.content.case_insensitive,
        config.markdown.max_file_mb,
        config.markdown.max_concurrent_renders,
        config.markdown.template,
    )?;
    let addr = SocketAddr::new(config.server.bind, config.server.port);
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind {addr}"))?;
    let local_addr = listener
        .local_addr()
        .context("failed to read the bound address")?;
    tracing::info!("listening on http://{local_addr}");

    if let Some(tls) = &config.server.tls {
        let Some(acceptor) = tls_acceptor else {
            anyhow::bail!("TLS setup was not created");
        };
        let tls_addr = SocketAddr::new(config.server.bind, tls.port);
        let tls_listener = TcpListener::bind(tls_addr)
            .await
            .with_context(|| format!("failed to bind {tls_addr}"))?;
        let tls_local_addr = tls_listener
            .local_addr()
            .context("failed to read the bound TLS address")?;
        tracing::info!("listening on https://{tls_local_addr}");

        let redirect = router::redirect_app(redirect_domains, tls.port);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        tokio::spawn(async move {
            shutdown_signal().await;
            let _ = shutdown_tx.send(true);
        });

        let limits = server::Limits::default();
        tokio::try_join!(
            server::serve(
                listener,
                redirect,
                limits,
                wait_for_shutdown(shutdown_rx.clone()),
            ),
            server::serve_tls(
                tls_listener,
                app,
                limits,
                wait_for_shutdown(shutdown_rx),
                acceptor,
            ),
        )
        .context("server error")?;
    } else {
        server::serve(listener, app, server::Limits::default(), shutdown_signal())
            .await
            .context("server error")?;
    }

    tracing::info!("shut down cleanly");
    Ok(())
}

async fn wait_for_shutdown(mut shutdown: watch::Receiver<bool>) {
    while !*shutdown.borrow() {
        if shutdown.changed().await.is_err() {
            break;
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("shutdown signal received");
}
