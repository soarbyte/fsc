use anyhow::{Context, Result, ensure};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use std::{fs::File, io::BufReader, path::Path, sync::Arc};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::Connector;

// Rustls still supports ring; its default-provider helper is deprecated because
// ring lacks post-quantum key exchange. Keep that compatibility choice explicit.
#[allow(deprecated)]
pub fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

fn certificates(path: &Path) -> Result<Vec<rustls::pki_types::CertificateDer<'static>>> {
    let certs = rustls_pemfile::certs(&mut BufReader::new(File::open(path)?))
        .collect::<std::io::Result<Vec<_>>>()?;
    ensure!(
        !certs.is_empty(),
        "certificate file contains no certificates"
    );
    Ok(certs)
}

pub fn server_config(cert: &Path, key: &Path) -> Result<ServerConfig> {
    let key = rustls_pemfile::private_key(&mut BufReader::new(File::open(key)?))?
        .context("no private key in PEM file")?;
    let config = ServerConfig::builder_with_provider(Arc::new(provider()))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certificates(cert)?, key)?;
    Ok(config)
}

pub fn acceptor(cert: &Path, key: &Path) -> Result<TlsAcceptor> {
    Ok(TlsAcceptor::from(Arc::new(server_config(cert, key)?)))
}

pub fn client_config(ca: Option<&Path>) -> Result<ClientConfig> {
    let mut roots = RootCertStore::empty();
    if let Some(ca) = ca {
        for cert in certificates(ca)? {
            roots.add(cert)?;
        }
    } else {
        let native = rustls_native_certs::load_native_certs();
        for cert in native.certs {
            let _ = roots.add(cert);
        }
    }
    ensure!(!roots.is_empty(), "no trusted CA certificates available");
    Ok(ClientConfig::builder_with_provider(Arc::new(provider()))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

pub fn connector(ca: Option<&Path>) -> Result<Option<Connector>> {
    let Some(ca) = ca else { return Ok(None) };
    let config = client_config(Some(ca))?;
    Ok(Some(Connector::Rustls(Arc::new(config))))
}
