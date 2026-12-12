use anyhow::{Result, bail};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::messages::ControlMessage;

pub const MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;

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
}
