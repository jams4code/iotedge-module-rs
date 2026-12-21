//! TLS configuration for connections to edgeHub.
//!
//! edgeHub presents a server certificate issued by the device's edge CA for
//! the device hostname. The only trusted roots are the ones the workload API
//! returns; the operating system store is never consulted, so a module cannot
//! be redirected to another server that holds a publicly trusted certificate.

use std::sync::Arc;

use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject as _;

use crate::{Error, Result};

/// Builds a client configuration that trusts exactly the certificates in `trust_bundle_pem`.
pub(crate) fn client_config(trust_bundle_pem: &str) -> Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore::empty();
    for certificate in CertificateDer::pem_slice_iter(trust_bundle_pem.as_bytes()) {
        let certificate = certificate
            .map_err(|error| Error::Tls(format!("trust bundle is not valid PEM: {error}")))?;
        roots.add(certificate).map_err(|error| {
            Error::Tls(format!(
                "trust bundle holds an unusable certificate: {error}"
            ))
        })?;
    }
    if roots.is_empty() {
        return Err(Error::Tls(
            "the workload API returned a trust bundle without certificates".into(),
        ));
    }
    let config = ClientConfig::builder_with_provider(Arc::new(provider()))
        .with_safe_default_protocol_versions()
        .map_err(|error| Error::Tls(error.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// The ring provider. rustls deprecated its constructor in 0.23.48 because ring
/// has no post-quantum key exchange. edgeHub does not offer one, and the
/// replacement, aws-lc-rs, would put `CMake` back in every cross-build.
#[allow(deprecated, reason = "ring keeps cross-builds free of CMake")]
pub(crate) fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Server name to verify: the gateway hostname the module connects to.
pub(crate) fn server_name(hostname: &str) -> Result<rustls_pki_types::ServerName<'static>> {
    rustls_pki_types::ServerName::try_from(hostname.to_owned()).map_err(|_| {
        Error::Environment(format!(
            "IOTEDGE_GATEWAYHOSTNAME {hostname:?} is not a valid hostname"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::TestPki;

    #[test]
    fn accepts_a_bundle_with_the_edge_ca() {
        let pki = TestPki::new("gateway01");
        assert!(client_config(&pki.ca_pem).is_ok());
    }

    #[test]
    fn rejects_an_empty_bundle() {
        let error = client_config("").unwrap_err().to_string();
        assert!(error.contains("without certificates"), "{error}");
    }

    #[test]
    fn rejects_garbage() {
        assert!(
            client_config("-----BEGIN CERTIFICATE-----\n!!!\n-----END CERTIFICATE-----\n").is_err()
        );
    }
}
