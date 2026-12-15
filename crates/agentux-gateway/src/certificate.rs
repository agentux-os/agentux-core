//! The node's TLS client certificate (agentux ADR 0031, agentux-protocol
//! ADR 0023): its key, made here and never sent; the request Command signs;
//! checking what Command answers; when to renew; and the TLS configuration
//! that presents it.
//!
//! The key is an Ed25519 key kept in `node.json` beside its certificate
//! (mode 0600, written durably), so the two are always replaced together.
//! A TPM-held key comes later.

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};

use crate::{NodeCertificate, NodeConfig, PendingCertificate};

/// A new key and its certificate request.
pub fn new_key() -> Result<PendingCertificate, String> {
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519)
        .map_err(|e| format!("cannot create the node key: {e}"))?;
    let request = rcgen::CertificateParams::new(Vec::<String>::new())
        .and_then(|params| params.serialize_request(&key))
        .map_err(|e| format!("cannot create the certificate request: {e}"))?;
    Ok(PendingCertificate {
        key: URL_SAFE_NO_PAD.encode(key.serialize_der()),
        request: URL_SAFE_NO_PAD.encode(request.der()),
    })
}

/// The certificate Command answered for `pending`, checked: it names this
/// node of this Command, and it is for `pending`'s key.
pub fn take(
    config: &NodeConfig,
    pending: &PendingCertificate,
    certificate: &str,
) -> Result<NodeCertificate, String> {
    use x509_parser::prelude::*;
    let der = URL_SAFE_NO_PAD
        .decode(certificate)
        .map_err(|e| format!("the certificate is not base64url: {e}"))?;
    let (_, parsed) =
        X509Certificate::from_der(&der).map_err(|e| format!("not a certificate: {e}"))?;
    let instance = config
        .command_instance_id
        .as_deref()
        .ok_or("this node has no Command instance pinned")?;
    let expected = auxp::certificate::node_uri(instance, &config.organization_id, &config.node_id)
        .ok_or("this node has no certificate identity")?;
    let uris: Vec<&str> = parsed
        .subject_alternative_name()
        .ok()
        .flatten()
        .map(|names| {
            names
                .value
                .general_names
                .iter()
                .filter_map(|name| match name {
                    GeneralName::URI(uri) => Some(*uri),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    if uris != [expected.as_str()] {
        return Err(format!("the certificate is not for {expected}"));
    }
    let key = URL_SAFE_NO_PAD
        .decode(&pending.key)
        .map_err(|e| e.to_string())?;
    let pair = rcgen::KeyPair::try_from(key.as_slice()).map_err(|e| e.to_string())?;
    if parsed.public_key().subject_public_key.data.as_ref() != pair.public_key_raw() {
        return Err("the certificate is not for this node's key".into());
    }
    let time = |t: ASN1Time| {
        jiff_auxp::Timestamp::from_second(t.timestamp())
            .map(|t| t.to_string())
            .map_err(|e| e.to_string())
    };
    Ok(NodeCertificate {
        certificate: URL_SAFE_NO_PAD.encode(&der),
        key: pending.key.clone(),
        not_before: time(parsed.validity().not_before)?,
        not_after: time(parsed.validity().not_after)?,
    })
}

/// Whether the node should renew `certificate` now: a third of its
/// lifetime left, or past it.
pub fn renewal_due(certificate: &NodeCertificate, now: jiff_auxp::Timestamp) -> bool {
    match (
        certificate.not_before.parse(),
        certificate.not_after.parse(),
    ) {
        (Ok(from), Ok(until)) => auxp::certificate::renewal_due(from, until, now),
        _ => true,
    }
}

/// The TLS configuration for Command: presenting the node's certificate
/// when it has one.
pub fn tls_config(config: &NodeConfig) -> Result<Arc<rustls::ClientConfig>, String> {
    match &config.certificate {
        Some(held) => {
            let decode = |value: &str| URL_SAFE_NO_PAD.decode(value).map_err(|e| e.to_string());
            agentux_tls::client_config_with_identity(decode(&held.certificate)?, decode(&held.key)?)
        }
        None => agentux_tls::client_config(),
    }
}

/// `node.certificate.renew` for `pending`'s request.
pub fn renew_message(config: &NodeConfig, pending: &PendingCertificate) -> Value {
    let now = jiff_auxp::Timestamp::now();
    let id = format!("renew-{}", now.as_millisecond());
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": auxp::certificate::RENEW,
        "params": {
            "protocolVersion": auxp::PROTOCOL_VERSION,
            "organizationId": config.organization_id,
            "nodeId": config.node_id,
            "messageId": id,
            "occurredAt": now.to_string(),
            "certificateRequest": pending.request,
        },
    })
}

/// What Command does with a request: a certificate for `uri`, valid from
/// 2026-12-01 for `days`. For tests.
#[cfg(test)]
pub(crate) fn issue(request: &str, uri: &str, days: u64) -> String {
    let ca_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut ca = rcgen::CertificateParams::default();
    ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let issuer = rcgen::Issuer::new(ca, ca_key);
    let request = rcgen::CertificateSigningRequestParams::from_der(
        &URL_SAFE_NO_PAD.decode(request).unwrap().into(),
    )
    .unwrap();
    let mut params = rcgen::CertificateParams::default();
    params.subject_alt_names = vec![rcgen::SanType::URI(uri.to_string().try_into().unwrap())];
    let start = rcgen::date_time_ymd(2026, 12, 1);
    params.not_before = start;
    params.not_after = start + std::time::Duration::from_secs(days * 86_400);
    let certificate = rcgen::CertificateSigningRequestParams {
        params,
        public_key: request.public_key,
    }
    .signed_by(&issuer)
    .unwrap();
    URL_SAFE_NO_PAD.encode(certificate.der())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> NodeConfig {
        NodeConfig {
            command_url: "https://command.example.org".into(),
            organization_id: "acme".into(),
            node_id: "node-01".into(),
            token: "t".into(),
            command_instance_id: Some("cmd-0123456789abcdef".into()),
            ..Default::default()
        }
    }

    fn issue(pending: &PendingCertificate, uri: &str, days: u64) -> String {
        super::issue(&pending.request, uri, days)
    }

    #[test]
    fn a_node_takes_only_a_certificate_for_itself_and_its_key() {
        let config = config();
        let pending = new_key().unwrap();
        let uri = "agentux://cmd-0123456789abcdef/acme/node-01";
        let held = take(&config, &pending, &issue(&pending, uri, 30)).unwrap();
        assert_eq!(held.key, pending.key);
        assert_eq!(held.not_before, "2026-12-01T00:00:00Z");
        assert_eq!(held.not_after, "2026-12-31T00:00:00Z");

        let other = "agentux://cmd-0123456789abcdef/acme/node-02";
        assert!(take(&config, &pending, &issue(&pending, other, 30)).is_err());
        let another_key = new_key().unwrap();
        assert!(take(&config, &another_key, &issue(&pending, uri, 30)).is_err());
        assert!(take(&config, &pending, "not base64!").is_err());

        let at = |day: &str| format!("2026-12-{day}T00:00:00Z").parse().unwrap();
        assert!(!renewal_due(&held, at("01")));
        assert!(!renewal_due(&held, at("20")));
        assert!(renewal_due(&held, at("21")));
    }

    #[test]
    fn the_renewal_carries_the_pending_request() {
        let pending = new_key().unwrap();
        let message = renew_message(&config(), &pending);
        auxp::validate_with_capabilities(&message, &[auxp::certificate::CAPABILITY]).unwrap();
        assert_eq!(message["params"]["certificateRequest"], pending.request);
    }
}
