use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use futures_util::StreamExt as _;
use rustls::ServerConfig;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls_acme::AcmeConfig;
use rustls_acme::caches::DirCache;
use rustls_acme::is_tls_alpn_challenge;
use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpStream;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::{LazyConfigAcceptor, TlsStream};

use crate::config::Tls as TlsConfig;

const DEFAULT_CACHE: &str = "/var/lib/drizzleserv/acme";

pub enum Acceptor {
    Manual(TlsAcceptor),
    Acme(AcmeAcceptor),
}

pub struct AcmeAcceptor {
    regular: Arc<ServerConfig>,
    challenge: Arc<ServerConfig>,
}

impl Acceptor {
    /// Returns the TLS stream, or None when the connection was a TLS-ALPN-01 challenge.
    pub async fn accept(&self, stream: TcpStream) -> anyhow::Result<Option<TlsStream<TcpStream>>> {
        match self {
            Self::Manual(acceptor) => Ok(Some(acceptor.accept(stream).await?)),
            Self::Acme(acme) => {
                let start = LazyConfigAcceptor::new(Default::default(), stream).await?;
                if is_tls_alpn_challenge(&start.client_hello()) {
                    let mut challenge = start.into_stream(acme.challenge.clone()).await?;
                    let _ = challenge.shutdown().await;
                    Ok(None)
                } else {
                    Ok(Some(start.into_stream(acme.regular.clone()).await?))
                }
            }
        }
    }
}

pub fn validate(tls: &TlsConfig, content_root: &Path) -> anyhow::Result<()> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let root = content_root.canonicalize().with_context(|| {
        format!(
            "failed to canonicalize content.root {}",
            content_root.display()
        )
    })?;

    match (&tls.cert, &tls.key) {
        (Some(cert), Some(key)) => {
            let cert = checked_path(cert, &root)?;
            let key = checked_path(key, &root)?;
            manual_config(&cert, &key)?;
        }
        (None, None) => {
            let cache = tls
                .cache
                .clone()
                .unwrap_or_else(|| PathBuf::from(DEFAULT_CACHE));
            let absolute = std::path::absolute(&cache).unwrap_or_else(|_| cache.clone());
            anyhow::ensure!(
                !absolute.starts_with(&root),
                "server.tls.cache {} is inside content.root",
                cache.display()
            );
        }
        _ => anyhow::bail!("server.tls.cert and server.tls.key must be set together"),
    }

    Ok(())
}

pub fn setup(tls: &TlsConfig, domains: &[String], content_root: &Path) -> anyhow::Result<Acceptor> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let root = content_root.canonicalize().with_context(|| {
        format!(
            "failed to canonicalize content.root {}",
            content_root.display()
        )
    })?;

    match (&tls.cert, &tls.key) {
        (Some(cert), Some(key)) => {
            let cert = checked_path(cert, &root)?;
            let key = checked_path(key, &root)?;
            let config = manual_config(&cert, &key)?;
            Ok(Acceptor::Manual(TlsAcceptor::from(Arc::new(config))))
        }
        (None, None) => {
            let cache = tls
                .cache
                .clone()
                .unwrap_or_else(|| PathBuf::from(DEFAULT_CACHE));
            let absolute = std::path::absolute(&cache).unwrap_or_else(|_| cache.clone());
            anyhow::ensure!(
                !absolute.starts_with(&root),
                "server.tls.cache {} is inside content.root",
                cache.display()
            );
            std::fs::create_dir_all(&cache)
                .with_context(|| format!("failed to create ACME cache {}", cache.display()))?;
            let cache = cache.canonicalize()?;
            anyhow::ensure!(
                !cache.starts_with(&root),
                "server.tls.cache {} is inside content.root",
                cache.display()
            );

            setup_acme(tls, domains, cache)
        }
        _ => anyhow::bail!("server.tls.cert and server.tls.key must be set together"),
    }
}

fn setup_acme(tls: &TlsConfig, domains: &[String], cache: PathBuf) -> anyhow::Result<Acceptor> {
    let mut config = AcmeConfig::new(domains.iter())
        .cache(DirCache::new(cache))
        .directory_lets_encrypt(!tls.staging);
    if let Some(email) = &tls.email {
        config = config.contact_push(format!("mailto:{email}"));
    }

    let mut state = config.state();
    let mut regular = ServerConfig::builder()
        .with_no_client_auth()
        .with_cert_resolver(state.resolver());
    regular.alpn_protocols = alpn();
    let regular = Arc::new(regular);
    let challenge = state.challenge_rustls_config();

    tokio::spawn(async move {
        while let Some(event) = state.next().await {
            match event {
                Ok(event) => tracing::info!(?event, "acme event"),
                Err(error) => tracing::error!(?error, "acme error"),
            }
        }
        tracing::warn!("acme event stream ended");
    });

    Ok(Acceptor::Acme(AcmeAcceptor { regular, challenge }))
}

fn checked_path(path: &Path, root: &Path) -> anyhow::Result<PathBuf> {
    let path = path
        .canonicalize()
        .with_context(|| format!("cannot read TLS file {}", path.display()))?;
    anyhow::ensure!(
        !path.starts_with(root),
        "TLS certificate or key {} is inside content.root",
        path.display()
    );
    Ok(path)
}

fn manual_config(cert: &Path, key: &Path) -> anyhow::Result<ServerConfig> {
    let certs = CertificateDer::pem_file_iter(cert)
        .with_context(|| format!("cannot read TLS certificate {}", cert.display()))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("failed to parse TLS certificate {}", cert.display()))?;
    anyhow::ensure!(
        !certs.is_empty(),
        "no certificates found in {}",
        cert.display()
    );

    let key = PrivateKeyDer::from_pem_file(key)
        .with_context(|| format!("failed to parse TLS key {}", key.display()))?;

    let mut config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    config.alpn_protocols = alpn();
    Ok(config)
}

fn alpn() -> Vec<Vec<u8>> {
    vec![b"h2".to_vec(), b"http/1.1".to_vec()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/tls")
            .join(name)
    }

    fn manual(cert: PathBuf, key: PathBuf) -> TlsConfig {
        TlsConfig {
            cert: Some(cert),
            key: Some(key),
            ..Default::default()
        }
    }

    #[test]
    fn validates_manual_certificates() {
        let root = tempfile::tempdir().unwrap();
        let tls = manual(fixture("server.pem"), fixture("server.key"));
        validate(&tls, root.path()).unwrap();
    }

    #[test]
    fn rejects_keys_inside_the_content_root() {
        let root = tempfile::tempdir().unwrap();
        std::fs::copy(fixture("server.key"), root.path().join("server.key")).unwrap();
        let tls = manual(fixture("server.pem"), root.path().join("server.key"));
        assert!(validate(&tls, root.path()).is_err());
    }

    #[test]
    fn validates_an_acme_cache_outside_the_content_root() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let tls = TlsConfig {
            cache: Some(cache.path().to_path_buf()),
            ..Default::default()
        };
        validate(&tls, root.path()).unwrap();
    }

    #[test]
    fn rejects_an_acme_cache_inside_the_content_root() {
        let root = tempfile::tempdir().unwrap();
        let tls = TlsConfig {
            cache: Some(root.path().join("acme")),
            ..Default::default()
        };
        assert!(validate(&tls, root.path()).is_err());
    }
}
