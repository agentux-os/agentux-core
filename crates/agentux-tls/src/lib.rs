//! The TLS client configuration of every AgentUX connection out of a node
//! (the gateway to AgentUX Command, MCP probes): one place, so all of them
//! agree.
//!
//! - **Post-quantum key exchange.** The `aws-lc-rs` provider offers the
//!   hybrid X25519MLKEM768 first, so traffic recorded today cannot be
//!   decrypted later with a quantum computer, and falls back to X25519 and
//!   the NIST curves for servers that do not have it yet.
//! - **The system's trust store**, not a list compiled into the binary: a
//!   Command served with an organization's own CA is trusted once that CA is
//!   in the system store (`update-ca-trust` on AgentUX OS), and
//!   `SSL_CERT_FILE` / `SSL_CERT_DIR` work as with other tools.

use std::sync::{Arc, OnceLock};

use rustls::crypto::{CryptoProvider, aws_lc_rs};
use rustls::{ClientConfig, RootCertStore};

/// Key exchange groups, preferred first.
pub fn key_exchange_groups() -> Vec<&'static dyn rustls::crypto::SupportedKxGroup> {
    vec![
        aws_lc_rs::kx_group::X25519MLKEM768,
        aws_lc_rs::kx_group::X25519,
        aws_lc_rs::kx_group::SECP256R1,
        aws_lc_rs::kx_group::SECP384R1,
    ]
}

/// The crypto provider: `aws-lc-rs` with [`key_exchange_groups`].
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(CryptoProvider {
        kx_groups: key_exchange_groups(),
        ..aws_lc_rs::default_provider()
    })
}

/// The system's trust anchors. Certificates the system store has but rustls
/// cannot parse are skipped, as other TLS clients do.
pub fn system_roots() -> Result<RootCertStore, String> {
    let found = rustls_native_certs::load_native_certs();
    let mut roots = RootCertStore::empty();
    let (_added, _skipped) = roots.add_parsable_certificates(found.certs);
    if roots.is_empty() {
        let why = found
            .errors
            .first()
            .map(|e| format!(": {e}"))
            .unwrap_or_default();
        return Err(format!(
            "no trusted certificate authority on this system{why}"
        ));
    }
    Ok(roots)
}

/// A client configuration trusting `roots`.
pub fn client_config_with(roots: RootCertStore) -> Result<ClientConfig, String> {
    ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())
        .map(|b| b.with_root_certificates(roots).with_no_client_auth())
}

/// [`client_config`] that also presents `certificate` (DER) with its key
/// (PKCS#8 DER) when the server asks for a client certificate: a node's
/// identity at its Command (agentux ADR 0031).
pub fn client_config_with_identity(
    certificate: Vec<u8>,
    key: Vec<u8>,
) -> Result<Arc<ClientConfig>, String> {
    static ROOTS: OnceLock<Result<RootCertStore, String>> = OnceLock::new();
    let roots = ROOTS.get_or_init(system_roots).clone()?;
    ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_client_auth_cert(
            vec![rustls::pki_types::CertificateDer::from(certificate)],
            rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(
                key,
            )),
        )
        .map(Arc::new)
        .map_err(|e| format!("cannot use the node certificate: {e}"))
}

/// The configuration every connection uses, built once.
pub fn client_config() -> Result<Arc<ClientConfig>, String> {
    static CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| system_roots().and_then(client_config_with).map(Arc::new))
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
    use rustls::{NamedGroup, ServerConfig};
    use std::net::Ipv4Addr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    /// A server with a fresh CA's certificate for `localhost`, offering only
    /// `groups`; the CA, for the client to trust.
    fn server(
        groups: Vec<&'static dyn rustls::crypto::SupportedKxGroup>,
    ) -> (ServerConfig, RootCertStore) {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let der = CertificateDer::from(cert.cert.der().to_vec());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()));
        let provider = CryptoProvider {
            kx_groups: groups,
            ..aws_lc_rs::default_provider()
        };
        let config = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![der.clone()], key)
            .unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(der).unwrap();
        (config, roots)
    }

    /// Connects with our client configuration; the group agreed.
    async fn agreed(
        server_groups: Vec<&'static dyn rustls::crypto::SupportedKxGroup>,
    ) -> Option<NamedGroup> {
        let (config, roots) = server(server_groups);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let served = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(tcp).await.unwrap();
            let mut byte = [0u8; 1];
            tls.read_exact(&mut byte).await.unwrap();
            tls.write_all(&byte).await.unwrap();
        });
        let connector = TlsConnector::from(Arc::new(client_config_with(roots).unwrap()));
        let tcp = TcpStream::connect(addr).await.unwrap();
        let mut tls = connector
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap();
        tls.write_all(b"x").await.unwrap();
        let mut byte = [0u8; 1];
        tls.read_exact(&mut byte).await.unwrap();
        served.await.unwrap();
        tls.get_ref()
            .1
            .negotiated_key_exchange_group()
            .map(|g| g.name())
    }

    #[tokio::test]
    async fn a_server_with_ml_kem_agrees_on_the_hybrid_group() {
        let both = vec![
            aws_lc_rs::kx_group::X25519,
            aws_lc_rs::kx_group::X25519MLKEM768,
        ];
        assert_eq!(agreed(both).await, Some(NamedGroup::X25519MLKEM768));
    }

    #[tokio::test]
    async fn a_server_without_it_still_connects_with_x25519() {
        assert_eq!(
            agreed(vec![aws_lc_rs::kx_group::X25519]).await,
            Some(NamedGroup::X25519)
        );
    }

    #[test]
    fn the_hybrid_group_is_offered_first() {
        assert_eq!(key_exchange_groups()[0].name(), NamedGroup::X25519MLKEM768);
    }
}
