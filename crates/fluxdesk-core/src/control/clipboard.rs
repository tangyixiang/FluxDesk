use std::borrow::Cow;
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fluxdesk_proto::ClipboardPayload;
use image::{ColorType, ImageEncoder, ImageFormat, codecs::png::PngEncoder};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

const MAX_CLIPBOARD_IMAGE_BYTES: usize = 16 * 1024 * 1024;

/// Stateful loop-suppressed clipboard applicator for incoming peer clipboard updates.
pub struct ClipboardSink {
    last_hash: Arc<Mutex<Option<String>>>,
    enabled: Arc<AtomicBool>,
}

impl Default for ClipboardSink {
    fn default() -> Self {
        Self {
            last_hash: Arc::new(Mutex::new(None)),
            enabled: Arc::new(AtomicBool::new(true)),
        }
    }
}

impl ClipboardSink {
    pub fn with_enabled(enabled: Arc<AtomicBool>) -> Self {
        Self {
            last_hash: Arc::new(Mutex::new(None)),
            enabled,
        }
    }

    pub fn with_hash_and_enabled(
        last_hash: Arc<Mutex<Option<String>>>,
        enabled: Arc<AtomicBool>,
    ) -> Self {
        Self { last_hash, enabled }
    }

    pub fn shared_hash(&self) -> Arc<Mutex<Option<String>>> {
        Arc::clone(&self.last_hash)
    }

    fn should_apply(&self, sha256: &str) -> bool {
        if !self.enabled.load(Ordering::Relaxed) {
            return false;
        }
        self.last_hash
            .lock()
            .map(|g| g.as_deref() != Some(sha256))
            .unwrap_or(true)
    }

    fn remember_hash(&self, sha256: String) {
        if let Ok(mut g) = self.last_hash.lock() {
            *g = Some(sha256);
        }
    }

    pub fn apply(&self, payload: ClipboardPayload) {
        match payload {
            ClipboardPayload::Text {
                content, sha256, ..
            } => {
                if !self.should_apply(&sha256) {
                    return;
                }
                if let Ok(mut cb) = arboard::Clipboard::new() {
                    if cb.set_text(content).is_ok() {
                        self.remember_hash(sha256);
                    }
                }
            }
            ClipboardPayload::PngImage { bytes, sha256, .. } => {
                if !self.should_apply(&sha256) || bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                    return;
                }
                if let Ok((w, h, rgba)) = decode_png_to_rgba(&bytes) {
                    if let Ok(mut cb) = arboard::Clipboard::new() {
                        let img = arboard::ImageData {
                            width: w as usize,
                            height: h as usize,
                            bytes: Cow::Owned(rgba),
                        };
                        if cb.set_image(img).is_ok() {
                            self.remember_hash(sha256);
                        }
                    }
                }
            }
        }
    }
}

/// Spawn a lightweight local clipboard watcher that emits hashed text and PNG image changes
/// during an active session.
pub fn spawn_clipboard_watcher(
    origin_device_id: String,
    tx: mpsc::UnboundedSender<ClipboardPayload>,
) -> tokio::task::JoinHandle<()> {
    spawn_clipboard_watcher_with_hash(origin_device_id, tx, Arc::new(Mutex::new(None)))
}

/// Spawn a local clipboard watcher sharing a `last_hash` cell with `ClipboardSink` so incoming
/// remote clipboard writes are not echoed back to the peer.
pub fn spawn_clipboard_watcher_with_hash(
    origin_device_id: String,
    tx: mpsc::UnboundedSender<ClipboardPayload>,
    shared_hash: Arc<Mutex<Option<String>>>,
) -> tokio::task::JoinHandle<()> {
    spawn_clipboard_watcher_controlled(
        origin_device_id,
        tx,
        shared_hash,
        Arc::new(AtomicBool::new(true)),
    )
}

/// Spawn a dynamically toggleable local clipboard watcher sharing `last_hash` with `ClipboardSink`.
pub fn spawn_clipboard_watcher_controlled(
    origin_device_id: String,
    tx: mpsc::UnboundedSender<ClipboardPayload>,
    shared_hash: Arc<Mutex<Option<String>>>,
    enabled: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(600));
        loop {
            ticker.tick().await;
            if !enabled.load(Ordering::Relaxed) {
                continue;
            }
            let origin = origin_device_id.clone();
            let prev_hash = shared_hash.lock().ok().and_then(|g| g.clone());
            let snapshot = tokio::task::spawn_blocking(move || read_clipboard_payload(origin, prev_hash))
                .await
                .ok()
                .flatten();

            if let Some((payload, sha)) = snapshot {
                if !enabled.load(Ordering::Relaxed) {
                    continue;
                }
                if let Ok(mut g) = shared_hash.lock() {
                    *g = Some(sha);
                }
                if tx.send(payload).is_err() {
                    break;
                }
            }
        }
    })
}

fn read_clipboard_payload(
    origin_device_id: String,
    prev_hash: Option<String>,
) -> Option<(ClipboardPayload, String)> {
    let mut cb = arboard::Clipboard::new().ok()?;
    if let Ok(content) = cb.get_text() {
        let sha = hex::encode(Sha256::digest(content.as_bytes()));
        if prev_hash.as_deref() != Some(sha.as_str()) {
            return Some((
                ClipboardPayload::Text {
                    content,
                    sha256: sha.clone(),
                    origin_device_id,
                },
                sha,
            ));
        }
        return None;
    }

    let img = cb.get_image().ok()?;
    if img.width == 0 || img.height == 0 || img.bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return None;
    }
    let rgba_hash = hex::encode(Sha256::digest(img.bytes.as_ref()));
    if prev_hash.as_deref() == Some(rgba_hash.as_str()) {
        return None;
    }
    let bytes = encode_rgba_to_png(img.width as u32, img.height as u32, img.bytes.as_ref()).ok()?;
    if bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return None;
    }
    Some((
        ClipboardPayload::PngImage {
            bytes,
            sha256: rgba_hash.clone(),
            origin_device_id,
        },
        rgba_hash,
    ))
}

fn encode_rgba_to_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, image::ImageError> {
    let mut out = Vec::new();
    PngEncoder::new(Cursor::new(&mut out)).write_image(rgba, width, height, ColorType::Rgba8.into())?;
    Ok(out)
}

fn decode_png_to_rgba(png_bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), image::ImageError> {
    let dyn_img = image::load_from_memory_with_format(png_bytes, ImageFormat::Png)?;
    let rgba = dyn_img.into_rgba8();
    let (w, h) = rgba.dimensions();
    Ok((w, h, rgba.into_raw()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_clipboard_roundtrip_and_loop_suppression() {
        let rgba = vec![
            255, 0, 0, 255, //
            0, 255, 0, 255, //
            0, 0, 255, 255, //
            255, 255, 255, 255,
        ];
        let png = encode_rgba_to_png(2, 2, &rgba).expect("encode png");
        let (w, h, decoded) = decode_png_to_rgba(&png).expect("decode png");
        assert_eq!((w, h), (2, 2));
        assert_eq!(decoded, rgba);

        let sink = ClipboardSink::default();
        assert!(sink.should_apply("abc123"));
        sink.remember_hash("abc123".to_string());
        assert!(!sink.should_apply("abc123"));
        assert!(sink.should_apply("def456"));

        let toggle = Arc::new(AtomicBool::new(false));
        let controlled = ClipboardSink::with_enabled(Arc::clone(&toggle));
        assert!(!controlled.should_apply("new_hash"));
        toggle.store(true, Ordering::Relaxed);
        assert!(controlled.should_apply("new_hash"));
    }
}
