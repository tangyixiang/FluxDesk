use std::sync::{Arc, Mutex};
use std::time::Duration;

use fluxdesk_proto::ClipboardPayload;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

/// Stateful loop-suppressed clipboard applicator for incoming peer clipboard updates.
#[derive(Default)]
pub struct ClipboardSink {
    last_hash: Arc<Mutex<Option<String>>>,
}

impl ClipboardSink {
    pub fn apply(&self, payload: ClipboardPayload) {
        if let ClipboardPayload::Text {
            content, sha256, ..
        } = payload
        {
            let should_apply = self
                .last_hash
                .lock()
                .map(|g| g.as_deref() != Some(sha256.as_str()))
                .unwrap_or(true);
            if should_apply {
                if let Ok(mut cb) = arboard::Clipboard::new() {
                    if cb.set_text(content).is_ok() {
                        if let Ok(mut g) = self.last_hash.lock() {
                            *g = Some(sha256);
                        }
                    }
                }
            }
        }
    }
}

/// Spawn a lightweight local clipboard watcher that emits hashed text changes during an active session.
pub fn spawn_clipboard_watcher(
    origin_device_id: String,
    tx: mpsc::UnboundedSender<ClipboardPayload>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last_hash: Option<String> = None;
        let mut ticker = tokio::time::interval(Duration::from_millis(600));
        loop {
            ticker.tick().await;
            let text = tokio::task::spawn_blocking(|| {
                arboard::Clipboard::new()
                    .ok()
                    .and_then(|mut c| c.get_text().ok())
            })
            .await
            .ok()
            .flatten();

            if let Some(content) = text {
                let sha = hex::encode(Sha256::digest(content.as_bytes()));
                if last_hash.as_deref() != Some(sha.as_str()) {
                    last_hash = Some(sha.clone());
                    let _ = tx.send(ClipboardPayload::Text {
                        content,
                        sha256: sha,
                        origin_device_id: origin_device_id.clone(),
                    });
                }
            }
        }
    })
}
