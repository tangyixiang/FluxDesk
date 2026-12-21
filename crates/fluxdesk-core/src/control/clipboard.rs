use std::borrow::Cow;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use fluxdesk_proto::{ClipboardFileEntry, ClipboardPayload};
use image::{ColorType, ImageEncoder, ImageFormat, codecs::png::PngEncoder};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tracing::warn;

const MAX_CLIPBOARD_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_CLIPBOARD_FILES_TOTAL_BYTES: usize = 50 * 1024 * 1024;
const MAX_CLIPBOARD_FILE_COUNT: usize = 20;
const MAX_STAGED_CLIPBOARD_BATCHES: usize = 8;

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
            ClipboardPayload::Files { files, sha256, .. } => {
                if !self.should_apply(&sha256) || files.is_empty() || files.len() > MAX_CLIPBOARD_FILE_COUNT {
                    return;
                }
                let total_bytes: usize = files.iter().map(|f| f.bytes.len()).sum();
                if total_bytes > MAX_CLIPBOARD_FILES_TOTAL_BYTES {
                    return;
                }
                let Ok(staged_paths) = stage_clipboard_files(&files, &sha256) else {
                    warn!("failed to stage incoming clipboard files");
                    return;
                };
                if staged_paths.is_empty() {
                    return;
                }
                if let Ok(mut cb) = arboard::Clipboard::new() {
                    if cb.set().file_list(&staged_paths).is_ok() {
                        self.remember_hash(sha256);
                    }
                }
            }
        }
    }
}

/// Spawn a lightweight local clipboard watcher that emits hashed text, PNG image, and file changes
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
        let mut last_file_meta_sig: Option<String> = None;
        loop {
            ticker.tick().await;
            if !enabled.load(Ordering::Relaxed) {
                continue;
            }
            let origin = origin_device_id.clone();
            let prev_hash = shared_hash.lock().ok().and_then(|g| g.clone());
            let prev_meta = last_file_meta_sig.clone();
            let result = tokio::task::spawn_blocking(move || {
                read_clipboard_payload(origin, prev_hash, prev_meta)
            })
            .await
            .ok();

            let Some((snapshot, next_meta)) = result else {
                continue;
            };
            last_file_meta_sig = next_meta;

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
    prev_file_meta_sig: Option<String>,
) -> (Option<(ClipboardPayload, String)>, Option<String>) {
    let Ok(mut cb) = arboard::Clipboard::new() else {
        return (None, prev_file_meta_sig);
    };

    // Check file list FIRST: on macOS Finder, copying a file also places its filename string
    // on the pasteboard, so checking text first would shadow file copy-paste.
    if let Ok(file_paths) = cb.get().file_list() {
        let regular_files: Vec<PathBuf> = file_paths
            .into_iter()
            .filter(|p| p.is_file())
            .take(MAX_CLIPBOARD_FILE_COUNT)
            .collect();
        if !regular_files.is_empty() {
            let meta_sig = compute_file_list_meta_sig(&regular_files);
            if prev_file_meta_sig.as_deref() == Some(meta_sig.as_str()) {
                return (None, Some(meta_sig));
            }
            if let Some((files, batch_hash)) = load_clipboard_files(&regular_files) {
                if prev_hash.as_deref() != Some(batch_hash.as_str()) {
                    return (
                        Some((
                            ClipboardPayload::Files {
                                files,
                                sha256: batch_hash.clone(),
                                origin_device_id,
                            },
                            batch_hash,
                        )),
                        Some(meta_sig),
                    );
                }
            }
            return (None, Some(meta_sig));
        }
    }

    if let Ok(content) = cb.get_text() {
        let sha = hex::encode(Sha256::digest(content.as_bytes()));
        if prev_hash.as_deref() != Some(sha.as_str()) {
            return (
                Some((
                    ClipboardPayload::Text {
                        content,
                        sha256: sha.clone(),
                        origin_device_id,
                    },
                    sha,
                )),
                None,
            );
        }
        return (None, None);
    }

    let Ok(img) = cb.get_image() else {
        return (None, None);
    };
    if img.width == 0 || img.height == 0 || img.bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return (None, None);
    }
    let rgba_hash = hex::encode(Sha256::digest(img.bytes.as_ref()));
    if prev_hash.as_deref() == Some(rgba_hash.as_str()) {
        return (None, None);
    }
    let Ok(bytes) = encode_rgba_to_png(img.width as u32, img.height as u32, img.bytes.as_ref())
    else {
        return (None, None);
    };
    if bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return (None, None);
    }
    (
        Some((
            ClipboardPayload::PngImage {
                bytes,
                sha256: rgba_hash.clone(),
                origin_device_id,
            },
            rgba_hash,
        )),
        None,
    )
}

fn sanitize_file_name(raw: &str) -> String {
    Path::new(raw)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty() && s != "." && s != "..")
        .unwrap_or_else(|| "clipboard_file.bin".to_string())
}

fn compute_file_list_meta_sig(paths: &[PathBuf]) -> String {
    let mut hasher = Sha256::new();
    for p in paths {
        hasher.update(p.to_string_lossy().as_bytes());
        hasher.update([0]);
        if let Ok(meta) = std::fs::metadata(p) {
            hasher.update(meta.len().to_le_bytes());
            if let Ok(modified) = meta.modified() {
                if let Ok(dur) = modified.duration_since(UNIX_EPOCH) {
                    hasher.update(dur.as_nanos().to_le_bytes());
                }
            }
        }
    }
    hex::encode(hasher.finalize())
}

fn compute_files_batch_hash(entries: &[ClipboardFileEntry]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"fluxdesk-clipboard-files-v1:");
    for entry in entries {
        hasher.update(entry.file_name.as_bytes());
        hasher.update([0]);
        hasher.update(entry.sha256.as_bytes());
        hasher.update([0]);
    }
    hex::encode(hasher.finalize())
}

fn load_clipboard_files(paths: &[PathBuf]) -> Option<(Vec<ClipboardFileEntry>, String)> {
    let mut total_bytes: usize = 0;
    let mut entries = Vec::with_capacity(paths.len());
    for path in paths {
        let meta = std::fs::metadata(path).ok()?;
        let len = usize::try_from(meta.len()).ok()?;
        if total_bytes.checked_add(len)? > MAX_CLIPBOARD_FILES_TOTAL_BYTES {
            return None;
        }
        let bytes = std::fs::read(path).ok()?;
        total_bytes += bytes.len();
        let file_name = sanitize_file_name(&path.to_string_lossy());
        let sha256 = hex::encode(Sha256::digest(&bytes));
        entries.push(ClipboardFileEntry {
            file_name,
            bytes,
            sha256,
        });
    }
    if entries.is_empty() {
        return None;
    }
    let batch_hash = compute_files_batch_hash(&entries);
    Some((entries, batch_hash))
}

fn clipboard_staging_root() -> PathBuf {
    std::env::temp_dir().join("fluxdesk_clipboard")
}

fn stage_clipboard_files(files: &[ClipboardFileEntry], batch_hash: &str) -> std::io::Result<Vec<PathBuf>> {
    let root = clipboard_staging_root();
    let short_hash: String = batch_hash
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .take(16)
        .collect();
    let batch_dir_name = if short_hash.is_empty() {
        "batch".to_string()
    } else {
        short_hash
    };
    let batch_dir = root.join(&batch_dir_name);
    std::fs::create_dir_all(&batch_dir)?;

    let mut staged = Vec::with_capacity(files.len());
    for entry in files {
        let actual_sha = hex::encode(Sha256::digest(&entry.bytes));
        if !actual_sha.eq_ignore_ascii_case(&entry.sha256) {
            warn!("skipping clipboard file {} due to SHA256 mismatch", entry.file_name);
            continue;
        }
        let safe_name = sanitize_file_name(&entry.file_name);
        let dest = batch_dir.join(&safe_name);
        std::fs::write(&dest, &entry.bytes)?;
        staged.push(dest);
    }

    prune_old_staged_batches(&root, &batch_dir_name);
    Ok(staged)
}

fn prune_old_staged_batches(root: &Path, keep_name: &str) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = rd
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy() != keep_name)
        .filter_map(|e| {
            let p = e.path();
            if !p.is_dir() {
                return None;
            }
            let mtime = e.metadata().ok().and_then(|m| m.modified().ok()).unwrap_or(UNIX_EPOCH);
            Some((mtime, p))
        })
        .collect();
    if dirs.len() < MAX_STAGED_CLIPBOARD_BATCHES {
        return;
    }
    dirs.sort_by_key(|(t, _)| *t);
    let to_remove = dirs.len().saturating_sub(MAX_STAGED_CLIPBOARD_BATCHES - 1);
    for (_, p) in dirs.into_iter().take(to_remove) {
        let _ = std::fs::remove_dir_all(p);
    }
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

    #[test]
    fn clipboard_files_roundtrip_preserves_batch_hash_for_loop_suppression() {
        let tmp = std::env::temp_dir().join(format!("fluxdesk_clip_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let src = tmp.join("hello.txt");
        std::fs::write(&src, b"fluxdesk file clipboard test").unwrap();

        let (entries, batch_hash) = load_clipboard_files(&[src.clone()]).expect("load files");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].file_name, "hello.txt");

        let staged = stage_clipboard_files(&entries, &batch_hash).expect("stage files");
        assert_eq!(staged.len(), 1);
        assert_eq!(
            std::fs::read(&staged[0]).unwrap(),
            b"fluxdesk file clipboard test"
        );

        let (_, roundtrip_hash) = load_clipboard_files(&staged).expect("reload staged");
        assert_eq!(roundtrip_hash, batch_hash);

        let _ = std::fs::remove_dir_all(&tmp);
        if let Some(parent) = staged[0].parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}
