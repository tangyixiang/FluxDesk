use std::sync::Arc;

use anyhow::{Context, Result};
use fluxdesk_proto::DeviceIdentity;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, ServerConfig, SignatureScheme};
use tokio_rustls::{TlsAcceptor, TlsConnector};

pub fn ensure_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

pub fn build_rustls_server_config(
    identity: &DeviceIdentity,
    hostname: &str,
) -> Result<ServerConfig> {
    ensure_crypto_provider();
    let tls = identity.build_self_signed_tls(hostname)?;
    let cert_chain = vec![CertificateDer::from(tls.cert_der)];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(tls.key_der));

    ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(cert_chain, key)
        .context("failed to build TLS server config")
}

pub fn build_rustls_client_config() -> ClientConfig {
    ensure_crypto_provider();
    ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(SelfSignedEd25519Verifier))
        .with_no_client_auth()
}

pub fn build_tls_acceptor(identity: &DeviceIdentity, hostname: &str) -> Result<TlsAcceptor> {
    let server_cfg = build_rustls_server_config(identity, hostname)?;
    Ok(TlsAcceptor::from(Arc::new(server_cfg)))
}

pub fn build_tls_connector() -> TlsConnector {
    TlsConnector::from(Arc::new(build_rustls_client_config()))
}

/// Verifier for self-signed FluxDesk peer certificates. Mutual trust is enforced immediately
/// after TLS handshake via `Hello.auth_proof` bound to the shared network secret and Ed25519 device_id.
#[derive(Debug)]
struct SelfSignedEd25519Verifier;

impl ServerCertVerifier for SelfSignedEd25519Verifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::ED25519,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::RSA_PSS_SHA256,
        ]
    }
}
