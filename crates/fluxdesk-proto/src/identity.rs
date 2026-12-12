use anyhow::{Context, Result};
use base64::Engine;
use ed25519_dalek::{
    SigningKey, VerifyingKey,
    pkcs8::{DecodePrivateKey, EncodePrivateKey, spki::EncodePublicKey},
};
use rand::rngs::OsRng;
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, SanType};
use sha2::{Digest, Sha256};

const PEM_HEADER: &str = "-----BEGIN PRIVATE KEY-----";
const PEM_FOOTER: &str = "-----END PRIVATE KEY-----";

#[derive(Clone)]
pub struct DeviceIdentity {
    signing_key: SigningKey,
    device_id: String,
}

pub struct TlsIdentityMaterial {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
}

impl DeviceIdentity {
    pub fn generate() -> Self {
        let signing_key = SigningKey::generate(&mut OsRng);
        let device_id = device_id_from_public_key(&signing_key.verifying_key());
        Self {
            signing_key,
            device_id,
        }
    }

    pub fn from_pkcs8_pem(pem: &str) -> Result<Self> {
        let b64: String = pem
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("-----"))
            .collect();
        let der = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .context("failed to base64 decode Ed25519 PKCS8 PEM")?;
        let signing_key =
            SigningKey::from_pkcs8_der(&der).context("failed to parse Ed25519 PKCS8 DER")?;
        let device_id = device_id_from_public_key(&signing_key.verifying_key());
        Ok(Self {
            signing_key,
            device_id,
        })
    }

    pub fn to_pkcs8_pem(&self) -> Result<String> {
        let doc = self
            .signing_key
            .to_pkcs8_der()
            .context("failed to encode Ed25519 PKCS8 DER")?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(doc.as_bytes());
        Ok(format!("{PEM_HEADER}\n{b64}\n{PEM_FOOTER}\n"))
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn verifying_key(&self) -> VerifyingKey {
        self.signing_key.verifying_key()
    }

    pub fn public_key_spki_der(&self) -> Result<Vec<u8>> {
        let der = self
            .signing_key
            .verifying_key()
            .to_public_key_der()
            .context("failed to encode public key SPKI DER")?;
        Ok(der.as_bytes().to_vec())
    }

    pub fn build_self_signed_tls(&self, hostname: &str) -> Result<TlsIdentityMaterial> {
        let pem = self.to_pkcs8_pem()?;
        let key_pair = KeyPair::from_pem(&pem).context("failed to load Ed25519 key into rcgen")?;

        let mut params = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, self.device_id.clone());
        dn.push(DnType::OrganizationName, "FluxDesk");
        params.distinguished_name = dn;
        params.subject_alt_names = vec![
            SanType::DnsName(
                format!("{}.fluxdesk.local", self.device_id)
                    .try_into()
                    .context("invalid SAN dns name")?,
            ),
            SanType::DnsName(
                sanitize_dns_label(hostname)
                    .try_into()
                    .context("invalid hostname SAN")?,
            ),
        ];

        let cert = params
            .self_signed(&key_pair)
            .context("failed to generate self-signed TLS certificate")?;
        Ok(TlsIdentityMaterial {
            cert_der: cert.der().to_vec(),
            key_der: key_pair.serialize_der(),
        })
    }
}

pub fn device_id_from_public_key(key: &VerifyingKey) -> String {
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    let digest = hasher.finalize();
    hex::encode(&digest[..8])
}

pub fn device_id_from_cert_der(cert_der: &[u8]) -> Result<String> {
    let (_, cert) = x509_parser::parse_x509_certificate(cert_der)
        .map_err(|e| anyhow::anyhow!("failed to parse peer X.509 cert: {e}"))?;
    let pub_key_bytes = cert.public_key().subject_public_key.data.as_ref();
    let verifying = VerifyingKey::try_from(pub_key_bytes)
        .map_err(|e| anyhow::anyhow!("peer cert public key is not Ed25519: {e}"))?;
    Ok(device_id_from_public_key(&verifying))
}

fn sanitize_dns_label(input: &str) -> String {
    let cleaned: String = input
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(48)
        .collect();
    if cleaned.is_empty() {
        "fluxdesk-node".to_string()
    } else {
        cleaned.to_ascii_lowercase()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_roundtrip_and_tls_cert() {
        let id1 = DeviceIdentity::generate();
        let pem = id1.to_pkcs8_pem().unwrap();
        let id2 = DeviceIdentity::from_pkcs8_pem(&pem).unwrap();
        assert_eq!(id1.device_id(), id2.device_id());
        assert_eq!(id1.device_id().len(), 16);

        let tls = id1.build_self_signed_tls("MacBook-Pro").unwrap();
        let extracted = device_id_from_cert_der(&tls.cert_der).unwrap();
        assert_eq!(extracted, id1.device_id());
    }
}
