use anyhow::{Result, bail};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::RngCore;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::messages::ControlMessage;

pub const MAX_FRAME_SIZE: usize = 64 * 1024 * 1024;
/// Stable machine-readable prefix in `HelloAck::reason` when the host requires a valid access password.
pub const AUTH_PASSWORD_REQUIRED_PREFIX: &str = "[AUTH_PASSWORD_REQUIRED] ";

pub fn encode_frame(msg: &ControlMessage) -> Result<Vec<u8>> {
    let payload = postcard::to_stdvec(msg)?;
    if payload.len() > MAX_FRAME_SIZE {
        bail!(
            "frame payload {} exceeds max limit {}",
            payload.len(),
            MAX_FRAME_SIZE
        );
    }
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

pub fn decode_frame(payload: &[u8]) -> Result<ControlMessage> {
    if payload.len() > MAX_FRAME_SIZE {
        bail!(
            "frame payload {} exceeds max limit {}",
            payload.len(),
            MAX_FRAME_SIZE
        );
    }
    Ok(postcard::from_bytes(payload)?)
}

pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &ControlMessage,
) -> Result<()> {
    let bytes = encode_frame(msg)?;
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<ControlMessage> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_SIZE {
        bail!("invalid frame length: {len}");
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    decode_frame(&payload)
}

pub fn compute_auth_proof(device_id: &str, network_name: &str, network_secret: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"fluxdesk-auth-v1:");
    hasher.update(device_id.as_bytes());
    hasher.update(b":");
    hasher.update(network_name.as_bytes());
    hasher.update(b":");
    hasher.update(network_secret.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn verify_auth_proof(
    proof: &str,
    device_id: &str,
    network_name: &str,
    network_secret: &str,
) -> bool {
    let expected = compute_auth_proof(device_id, network_name, network_secret);
    constant_time_eq(proof.as_bytes(), expected.as_bytes())
}

/// Hash a host access password with a fresh 16-byte random salt (`v1$<salt_hex>$<sha256_hex>`).
/// Never stores plaintext passwords in configuration files.
pub fn hash_access_password(password: &str) -> String {
    let mut salt = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut salt);
    let salt_hex = hex::encode(salt);
    let digest = compute_salted_password_digest(&salt_hex, password);
    format!("v1${salt_hex}${digest}")
}

/// Verify a candidate access password against a stored `v1$<salt_hex>$<sha256_hex>` hash
/// using constant-time byte comparison.
pub fn verify_access_password(password: &str, stored_hash: &str) -> bool {
    let mut parts = stored_hash.split('$');
    let (Some("v1"), Some(salt_hex), Some(expected_hex), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if salt_hex.len() < 16 || expected_hex.len() != 64 {
        return false;
    }
    let actual_hex = compute_salted_password_digest(salt_hex, password);
    constant_time_eq(actual_hex.as_bytes(), expected_hex.as_bytes())
}

fn compute_salted_password_digest(salt_hex: &str, password: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"fluxdesk-access-pw-v1:");
    hasher.update(salt_hex.as_bytes());
    hasher.update(b":");
    hasher.update(password.as_bytes());
    hex::encode(hasher.finalize())
}

/// Encode the `Hello::auth_proof` payload over the already-encrypted mTLS-TCP tunnel.
/// Without an access password, emits the legacy 64-char hex mesh proof unchanged;
/// with an access password, emits `v2:<mesh_proof_hex>:<base64url_password>`.
pub fn encode_hello_auth_proof(
    device_id: &str,
    network_name: &str,
    network_secret: &str,
    access_password: Option<&str>,
) -> String {
    let mesh_proof = compute_auth_proof(device_id, network_name, network_secret);
    match access_password.filter(|pw| !pw.is_empty()) {
        Some(pw) => {
            let encoded = URL_SAFE_NO_PAD.encode(pw.as_bytes());
            format!("v2:{mesh_proof}:{encoded}")
        }
        None => mesh_proof,
    }
}

/// Parse a `Hello::auth_proof` payload into `(mesh_proof_hex, optional_access_password)`.
pub fn parse_hello_auth_proof(raw: &str) -> (&str, Option<String>) {
    if let Some(rest) = raw.strip_prefix("v2:") {
        if let Some((mesh_proof, pw_b64)) = rest.split_once(':') {
            let decoded = URL_SAFE_NO_PAD
                .decode(pw_b64.as_bytes())
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .filter(|s| !s.is_empty());
            return (mesh_proof, decoded);
        }
    }
    (raw, None)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frame_roundtrip() {
        let msg = ControlMessage::Ping {
            nonce: 42,
            sent_at_ms: 1700000000,
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, &msg).await.unwrap();

        let mut slice: &[u8] = &buf;
        let decoded = read_frame(&mut slice).await.unwrap();
        assert_eq!(msg, decoded);
    }

    #[test]
    fn auth_proof_verification() {
        let proof = compute_auth_proof("abcd1234", "my-net", "secret-key");
        assert!(verify_auth_proof(&proof, "abcd1234", "my-net", "secret-key"));
        assert!(!verify_auth_proof(&proof, "abcd1234", "my-net", "wrong"));
    }

    #[test]
    fn access_password_hashing_and_hello_proof_roundtrip() {
        let h1 = hash_access_password("s3cr3t-pass!");
        let h2 = hash_access_password("s3cr3t-pass!");
        assert_ne!(h1, h2, "each password hash must use a unique random salt");
        assert!(!h1.contains("s3cr3t-pass!"));
        assert!(verify_access_password("s3cr3t-pass!", &h1));
        assert!(verify_access_password("s3cr3t-pass!", &h2));
        assert!(!verify_access_password("wrong-pass", &h1));
        assert!(!verify_access_password("", &h1));
        assert!(!verify_access_password("s3cr3t-pass!", "malformed"));

        let legacy = encode_hello_auth_proof("dev1", "net", "sec", None);
        let (mesh_only, pw_none) = parse_hello_auth_proof(&legacy);
        assert!(verify_auth_proof(mesh_only, "dev1", "net", "sec"));
        assert_eq!(pw_none, None);

        let with_pw = encode_hello_auth_proof("dev1", "net", "sec", Some("p@ss:word/中文"));
        let (mesh_v2, pw_v2) = parse_hello_auth_proof(&with_pw);
        assert!(verify_auth_proof(mesh_v2, "dev1", "net", "sec"));
        assert_eq!(pw_v2.as_deref(), Some("p@ss:word/中文"));
    }
}
