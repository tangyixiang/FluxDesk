use std::sync::Arc;

use anyhow::{Context, Result};
use fluxdesk_proto::{DeviceIdentity, device_id_from_cert_der};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{ClientConfig, DigitallySignedStruct, DistinguishedName, ServerConfig, SignatureScheme};
use tokio_rustls::{TlsAcceptor, TlsConnector};

pub fn ensure_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// Build an mTLS server config presenting our self-signed Ed25519 identity cert
/// and requiring a valid Ed25519 client certificate with cryptographic TLS signature verification.
pub fn build_rustls_server_config(
    identity: &DeviceIdentity,
    hostname: &str,
) -> Result<ServerConfig> {
    ensure_crypto_provider();
    let tls = identity.build_self_signed_tls(hostname)?;
    let cert_chain = vec![CertificateDer::from(tls.cert_der)];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(tls.key_der));

    ServerConfig::builder()
        .with_client_cert_verifier(Arc::new(FluxDeskClientCertVerifier))
        .with_single_cert(cert_chain, key)
        .context("failed to build mTLS server config")
}

/// Build an mTLS client config presenting `identity`'s Ed25519 certificate and verifying
/// the server's Ed25519 certificate (and optionally pinning `expected_peer_device_id`).
pub fn build_rustls_client_config_with_identity(
    identity: &DeviceIdentity,
    hostname: &str,
    expected_peer_device_id: Option<String>,
) -> Result<ClientConfig> {
    ensure_crypto_provider();
    let tls = identity.build_self_signed_tls(hostname)?;
    let cert_chain = vec![CertificateDer::from(tls.cert_der)];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(tls.key_der));

    ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(FluxDeskServerCertVerifier {
            expected_peer_device_id,
        }))
        .with_client_auth_cert(cert_chain, key)
        .context("failed to build mTLS client config")
}

/// Build a client config using an ephemeral Ed25519 identity for utility/control connections
/// that still enforce full Ed25519 peer certificate and handshake signature verification.
pub fn build_rustls_client_config() -> ClientConfig {
    let ephemeral = DeviceIdentity::generate();
    build_rustls_client_config_with_identity(&ephemeral, "fluxdesk-client", None)
        .expect("ephemeral Ed25519 client mTLS config")
}

pub fn build_tls_acceptor(identity: &DeviceIdentity, hostname: &str) -> Result<TlsAcceptor> {
    let server_cfg = build_rustls_server_config(identity, hostname)?;
    Ok(TlsAcceptor::from(Arc::new(server_cfg)))
}

pub fn build_tls_connector() -> TlsConnector {
    TlsConnector::from(Arc::new(build_rustls_client_config()))
}

/// Extract verified FluxDesk Ed25519 `device_id` from a rustls peer certificate chain.
pub fn extract_verified_peer_device_id(certs: &[CertificateDer<'_>]) -> Result<String> {
    let leaf = certs
        .first()
        .context("peer presented no TLS certificate during mTLS handshake")?;
    device_id_from_cert_der(leaf.as_ref())
}

#[derive(Debug)]
struct FluxDeskServerCertVerifier {
    expected_peer_device_id: Option<String>,
}

impl ServerCertVerifier for FluxDeskServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let actual_id = device_id_from_cert_der(end_entity.as_ref()).map_err(|_| {
            rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding)
        })?;
        if let Some(expected) = &self.expected_peer_device_id {
            if !expected.is_empty() && expected != &actual_id {
                return Err(rustls::Error::InvalidCertificate(
                    rustls::CertificateError::NotValidForName,
                ));
            }
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        let algs = rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms;
        verify_tls12_signature(message, cert, dss, &algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        let algs = rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms;
        verify_tls13_signature(message, cert, dss, &algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

#[derive(Debug)]
struct FluxDeskClientCertVerifier;

impl ClientCertVerifier for FluxDeskClientCertVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> std::result::Result<ClientCertVerified, rustls::Error> {
        device_id_from_cert_der(end_entity.as_ref()).map_err(|_| {
            rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding)
        })?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        let algs = rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms;
        verify_tls12_signature(message, cert, dss, &algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        let algs = rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms;
        verify_tls13_signature(message, cert, dss, &algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mtls_verifier_enforces_peer_device_id_and_rejects_corrupt_cert() {
        let id_a = DeviceIdentity::generate();
        let id_b = DeviceIdentity::generate();
        let tls_a = id_a.build_self_signed_tls("host-a").unwrap();
        let cert_a = CertificateDer::from(tls_a.cert_der);
        let sni = ServerName::try_from("fluxdesk.local".to_string()).unwrap();

        let ok_verifier = FluxDeskServerCertVerifier {
            expected_peer_device_id: Some(id_a.device_id().to_string()),
        };
        assert!(
            ok_verifier
                .verify_server_cert(&cert_a, &[], &sni, &[], UnixTime::now())
                .is_ok()
        );

        let wrong_verifier = FluxDeskServerCertVerifier {
            expected_peer_device_id: Some(id_b.device_id().to_string()),
        };
        assert!(
            wrong_verifier
                .verify_server_cert(&cert_a, &[], &sni, &[], UnixTime::now())
                .is_err()
        );

        let corrupt = CertificateDer::from(vec![0u8; 32]);
        assert!(
            FluxDeskClientCertVerifier
                .verify_client_cert(&corrupt, &[], UnixTime::now())
                .is_err()
        );
    }
}
