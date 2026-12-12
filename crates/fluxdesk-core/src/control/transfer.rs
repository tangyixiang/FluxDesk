use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use fluxdesk_proto::ControlMessage;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use crate::control::ControlClient;

const CHUNK_SIZE: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferDirection {
    Send,
    Receive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferStatus {
    InProgress,
    Verified,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferRecord {
    pub transfer_id: String,
    pub direction: TransferDirection,
    pub peer_name: String,
    pub file_name: String,
    pub transferred_bytes: u64,
    pub total_bytes: u64,
    pub status: TransferStatus,
}

struct ActiveTransfer {
    path: PathBuf,
    file_name: String,
    peer_name: String,
    total_bytes: u64,
    received_bytes: u64,
    expected_sha256: String,
    hasher: Sha256,
    file: std::fs::File,
}

/// Handles incoming chunked file transfers with SHA256 integrity verification.
pub struct TransferReceiver {
    transfers_dir: PathBuf,
    active: HashMap<String, ActiveTransfer>,
}

impl TransferReceiver {
    pub fn new(transfers_dir: PathBuf) -> Self {
        Self {
            transfers_dir,
            active: HashMap::new(),
        }
    }

    pub fn begin(
        &mut self,
        transfer_id: String,
        peer_name: String,
        file_name: &str,
        total_bytes: u64,
        sha256: String,
    ) -> Result<TransferRecord> {
        let safe_name = Path::new(file_name)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("invalid file name in FileOffer"))?
            .to_string();
        std::fs::create_dir_all(&self.transfers_dir)?;
        let dest = self.transfers_dir.join(&safe_name);
        let file = std::fs::File::create(&dest)?;
        let record = TransferRecord {
            transfer_id: transfer_id.clone(),
            direction: TransferDirection::Receive,
            peer_name: peer_name.clone(),
            file_name: safe_name.clone(),
            transferred_bytes: 0,
            total_bytes,
            status: TransferStatus::InProgress,
        };
        self.active.insert(
            transfer_id,
            ActiveTransfer {
                path: dest,
                file_name: safe_name,
                peer_name,
                total_bytes,
                received_bytes: 0,
                expected_sha256: sha256,
                hasher: Sha256::new(),
                file,
            },
        );
        Ok(record)
    }

    pub fn write_chunk(&mut self, transfer_id: &str, data: &[u8]) -> Result<Option<TransferRecord>> {
        let Some(tr) = self.active.get_mut(transfer_id) else {
            return Ok(None);
        };
        tr.file.write_all(data)?;
        tr.hasher.update(data);
        tr.received_bytes += data.len() as u64;
        Ok(Some(TransferRecord {
            transfer_id: transfer_id.to_string(),
            direction: TransferDirection::Receive,
            peer_name: tr.peer_name.clone(),
            file_name: tr.file_name.clone(),
            transferred_bytes: tr.received_bytes,
            total_bytes: tr.total_bytes,
            status: TransferStatus::InProgress,
        }))
    }

    pub fn finish(&mut self, transfer_id: &str) -> Option<(bool, Option<String>, TransferRecord)> {
        let mut tr = self.active.remove(transfer_id)?;
        let _ = tr.file.flush();
        let actual = hex::encode(tr.hasher.finalize());
        let verified = actual.eq_ignore_ascii_case(&tr.expected_sha256);
        let (error, status) = if !verified {
            let _ = std::fs::remove_file(&tr.path);
            let msg = "SHA256 mismatch".to_string();
            (Some(msg.clone()), TransferStatus::Failed(msg))
        } else {
            (None, TransferStatus::Verified)
        };
        let record = TransferRecord {
            transfer_id: transfer_id.to_string(),
            direction: TransferDirection::Receive,
            peer_name: tr.peer_name,
            file_name: tr.file_name,
            transferred_bytes: tr.received_bytes,
            total_bytes: tr.total_bytes,
            status,
        };
        Some((verified, error, record))
    }
}

/// Streams a local file over an authenticated FluxDesk ControlClient with chunked
/// progress callbacks and end-to-end SHA256 verification.
pub async fn send_file_over_control<F>(
    client: &mut ControlClient,
    path: &Path,
    peer_name: &str,
    mut on_progress: F,
) -> Result<TransferRecord>
where
    F: FnMut(TransferRecord),
{
    let meta = std::fs::metadata(path)
        .with_context(|| format!("failed to stat {}", path.display()))?;
    if !meta.is_file() {
        bail!("path is not a regular file: {}", path.display());
    }
    let total_bytes = meta.len();
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("invalid file name for {}", path.display()))?
        .to_string();

    let path_for_hash = path.to_path_buf();
    let sha256 = tokio::task::spawn_blocking(move || compute_file_sha256(&path_for_hash)).await??;
    let transfer_id = uuid::Uuid::new_v4().to_string();

    let mut record = TransferRecord {
        transfer_id: transfer_id.clone(),
        direction: TransferDirection::Send,
        peer_name: peer_name.to_string(),
        file_name: file_name.clone(),
        transferred_bytes: 0,
        total_bytes,
        status: TransferStatus::InProgress,
    };
    on_progress(record.clone());

    client
        .send_message(&ControlMessage::FileOffer {
            transfer_id: transfer_id.clone(),
            file_name,
            total_bytes,
            sha256,
        })
        .await?;

    match client.recv_message().await? {
        ControlMessage::FileAccept {
            accepted: true, ..
        } => {}
        ControlMessage::FileAccept {
            accepted: false,
            reason,
            ..
        } => {
            let msg = reason.unwrap_or_else(|| "peer rejected transfer".to_string());
            record.status = TransferStatus::Failed(msg.clone());
            on_progress(record);
            bail!("{msg}");
        }
        other => bail!("unexpected response to FileOffer: {other:?}"),
    }

    let mut file = tokio::fs::File::open(path).await?;
    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut offset: u64 = 0;

    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        client
            .send_message(&ControlMessage::FileChunk {
                transfer_id: transfer_id.clone(),
                offset,
                data: buf[..n].to_vec(),
            })
            .await?;
        offset += n as u64;
        record.transferred_bytes = offset;
        on_progress(record.clone());
    }

    client
        .send_message(&ControlMessage::FileComplete {
            transfer_id: transfer_id.clone(),
            verified: false,
            error: None,
        })
        .await?;

    match client.recv_message().await? {
        ControlMessage::FileComplete {
            verified: true, ..
        } => {
            record.status = TransferStatus::Verified;
            on_progress(record.clone());
            Ok(record)
        }
        ControlMessage::FileComplete {
            verified: false,
            error,
            ..
        } => {
            let msg = error.unwrap_or_else(|| "remote SHA256 verification failed".to_string());
            record.status = TransferStatus::Failed(msg.clone());
            on_progress(record);
            bail!("{msg}");
        }
        other => bail!("unexpected response to FileComplete: {other:?}"),
    }
}

fn compute_file_sha256(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; CHUNK_SIZE];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}
