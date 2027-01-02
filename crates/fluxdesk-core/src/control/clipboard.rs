use std::borrow::Cow;
use std::collections::HashSet;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use fluxdesk_platform::{is_running_as_system, with_active_console_user_impersonation};
#[cfg(target_os = "windows")]
use fluxdesk_platform::{
    FluxDeskPaths, WindowsClipboardStaRunner, attach_thread_to_default_desktop,
    is_secure_desktop_active, read_windows_clipboard_files, set_windows_clipboard_files,
    windows_clipboard_format_summary, windows_clipboard_sequence_number,
};
use fluxdesk_proto::{ClipboardFileEntry, ClipboardPayload};
use image::{ColorType, ImageEncoder, ImageFormat, codecs::png::PngEncoder};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tracing::{info, warn};

#[cfg(target_os = "windows")]
use super::clipboard_ipc::WindowsClipboardBridge;
use super::clipboard_tree::{
    ClipboardOutbound, LEGACY_INLINE_FILES_MAX_BYTES, MAX_STAGED_CLIPBOARD_BYTES,
    prune_staged_batches_with_quota, scan_clipboard_tree,
};

pub(crate) const MAX_CLIPBOARD_IMAGE_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_CLIPBOARD_FILES_TOTAL_BYTES: usize = 50 * 1024 * 1024;
pub(crate) const MAX_CLIPBOARD_FILE_COUNT: usize = 100;
pub(crate) const MAX_STAGED_CLIPBOARD_BATCHES: usize = 8;
const CLIPBOARD_WARN_THROTTLE: Duration = Duration::from_secs(10);

pub(crate) fn warn_clipboard_throttled(message: impl std::fmt::Display) {
    static LAST_WARN: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    let lock = LAST_WARN.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        let should_log = guard
            .map(|t| t.elapsed() >= CLIPBOARD_WARN_THROTTLE)
            .unwrap_or(true);
        if should_log {
            *guard = Some(Instant::now());
            warn!("{message}");
        }
    }
}

/// Stateful loop-suppressed clipboard applicator for incoming peer clipboard updates.
#[derive(Clone)]
pub struct ClipboardSink {
    last_hash: Arc<Mutex<Option<String>>>,
    enabled: Arc<AtomicBool>,
    apply_lock: Arc<Mutex<()>>,
}

impl Default for ClipboardSink {
    fn default() -> Self {
        Self {
            last_hash: Arc::new(Mutex::new(None)),
            enabled: Arc::new(AtomicBool::new(true)),
            apply_lock: Arc::new(Mutex::new(())),
        }
    }
}

impl ClipboardSink {
    pub fn with_enabled(enabled: Arc<AtomicBool>) -> Self {
        Self {
            last_hash: Arc::new(Mutex::new(None)),
            enabled,
            apply_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn with_hash_and_enabled(
        last_hash: Arc<Mutex<Option<String>>>,
        enabled: Arc<AtomicBool>,
    ) -> Self {
        Self {
            last_hash,
            enabled,
            apply_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn shared_hash(&self) -> Arc<Mutex<Option<String>>> {
        Arc::clone(&self.last_hash)
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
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

    fn remember_hash(&self, sha256: String) -> Option<String> {
        self.last_hash
            .lock()
            .ok()
            .and_then(|mut g| g.replace(sha256))
    }

    fn restore_hash(&self, prev: Option<String>) {
        if let Ok(mut g) = self.last_hash.lock() {
            *g = prev;
        }
    }

    /// Offload incoming clipboard staging and OS clipboard writes onto a blocking thread (or
    /// forward to the interactive Windows user-token clipboard agent when running as `LocalSystem`)
    /// so large file batches never stall the control loop and Windows desktop/OLE rules hold.
    pub fn apply_in_background(&self, payload: ClipboardPayload) {
        #[cfg(target_os = "windows")]
        if is_running_as_system() {
            WindowsClipboardBridge::global().apply_incoming_in_background(
                payload,
                Arc::clone(&self.last_hash),
                Arc::clone(&self.enabled),
            );
            return;
        }
        let sink = self.clone();
        tokio::task::spawn_blocking(move || sink.apply(payload));
    }

    /// Publish an already-staged incoming clipboard directory tree (`staged_dir`) onto the local OS
    /// clipboard using ONLY its top-level entries (`top_level_names`), or hand it off to the
    /// interactive Windows user-token clipboard agent when executing under `LocalSystem`.
    pub fn apply_staged_root_in_background(
        &self,
        batch_hash: String,
        staged_dir: PathBuf,
        top_level_names: Vec<String>,
        total_bytes: u64,
    ) {
        #[cfg(target_os = "windows")]
        if is_running_as_system() {
            WindowsClipboardBridge::global().apply_staged_root_in_background(
                batch_hash,
                staged_dir,
                top_level_names,
                total_bytes,
                Arc::clone(&self.last_hash),
                Arc::clone(&self.enabled),
            );
            return;
        }
        let sink = self.clone();
        tokio::task::spawn_blocking(move || {
            sink.apply_staged_top_level_paths(batch_hash, staged_dir, top_level_names, total_bytes);
        });
    }

    fn apply_staged_top_level_paths(
        &self,
        batch_hash: String,
        staged_dir: PathBuf,
        top_level_names: Vec<String>,
        total_bytes: u64,
    ) {
        let _serial = self.apply_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !self.should_apply(&batch_hash) || top_level_names.is_empty() {
            return;
        }

        #[cfg(target_os = "windows")]
        {
            if is_secure_desktop_active() {
                warn_clipboard_throttled(
                    "skipping incoming clipboard apply while Windows secure desktop is active",
                );
                return;
            }
            if let Err(err) = attach_thread_to_default_desktop() {
                warn!("failed to attach clipboard apply thread to Default desktop: {err:#}");
                return;
            }
        }

        let top_paths: Vec<PathBuf> = top_level_names
            .iter()
            .map(|name| staged_dir.join(name))
            .filter(|p| p.exists())
            .collect();
        if top_paths.is_empty() {
            return;
        }
        let prev = self.remember_hash(batch_hash);
        #[cfg(target_os = "windows")]
        {
            match set_windows_clipboard_files(&top_paths) {
                Ok(()) => {
                    info!(
                        "applied {} incoming clipboard item(s) ({} bytes) in {}",
                        top_paths.len(),
                        total_bytes,
                        staged_dir.display()
                    );
                }
                Err(err) => {
                    self.restore_hash(prev);
                    warn!(
                        "failed to set {} clipboard item(s): {err:#}",
                        top_paths.len()
                    );
                }
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            match arboard::Clipboard::new() {
                Ok(mut cb) => {
                    let _ = cb.clear();
                    match cb.set().file_list(&top_paths) {
                        Ok(()) => {
                            info!(
                                "applied {} incoming clipboard item(s) ({} bytes) in {}",
                                top_paths.len(),
                                total_bytes,
                                staged_dir.display()
                            );
                        }
                        Err(err) => {
                            self.restore_hash(prev);
                            warn!(
                                "failed to set {} clipboard item(s): {err}",
                                top_paths.len()
                            );
                        }
                    }
                }
                Err(err) => {
                    self.restore_hash(prev);
                    warn!("failed to open clipboard for incoming items: {err}");
                }
            }
        }
    }

    pub fn apply(&self, payload: ClipboardPayload) {
        let _serial = self.apply_lock.lock().unwrap_or_else(|e| e.into_inner());

        #[cfg(target_os = "windows")]
        {
            if is_secure_desktop_active() {
                warn_clipboard_throttled(
                    "skipping incoming clipboard apply while Windows secure desktop is active",
                );
                return;
            }
            if let Err(err) = attach_thread_to_default_desktop() {
                warn!("failed to attach clipboard apply thread to Default desktop: {err:#}");
                return;
            }
        }

        match payload {
            ClipboardPayload::Text {
                content, sha256, ..
            } => {
                if !self.should_apply(&sha256) {
                    return;
                }
                let prev = self.remember_hash(sha256);
                match arboard::Clipboard::new() {
                    Ok(mut cb) => {
                        if let Err(err) = cb.set_text(content) {
                            self.restore_hash(prev);
                            warn!("failed to set incoming clipboard text: {err}");
                        }
                    }
                    Err(err) => {
                        self.restore_hash(prev);
                        warn!("failed to open clipboard for incoming text: {err}");
                    }
                }
            }
            ClipboardPayload::PngImage { bytes, sha256, .. } => {
                if !self.should_apply(&sha256) || bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                    return;
                }
                let Ok((w, h, rgba)) = decode_png_to_rgba(&bytes) else {
                    warn!("failed to decode incoming clipboard PNG image");
                    return;
                };
                let prev = self.remember_hash(sha256);
                match arboard::Clipboard::new() {
                    Ok(mut cb) => {
                        let img = arboard::ImageData {
                            width: w as usize,
                            height: h as usize,
                            bytes: Cow::Owned(rgba),
                        };
                        if let Err(err) = cb.set_image(img) {
                            self.restore_hash(prev);
                            warn!("failed to set incoming clipboard image: {err}");
                        }
                    }
                    Err(err) => {
                        self.restore_hash(prev);
                        warn!("failed to open clipboard for incoming image: {err}");
                    }
                }
            }
            ClipboardPayload::Files { files, sha256, .. } => {
                if !self.should_apply(&sha256) || files.is_empty() {
                    return;
                }
                if files.len() > MAX_CLIPBOARD_FILE_COUNT {
                    warn!(
                        "dropping incoming clipboard batch: {} files exceeds max {}",
                        files.len(),
                        MAX_CLIPBOARD_FILE_COUNT
                    );
                    return;
                }
                let total_bytes: usize = files.iter().map(|f| f.bytes.len()).sum();
                if total_bytes > MAX_CLIPBOARD_FILES_TOTAL_BYTES {
                    warn!(
                        "dropping incoming clipboard batch: {} bytes exceeds max {}",
                        total_bytes, MAX_CLIPBOARD_FILES_TOTAL_BYTES
                    );
                    return;
                }
                let staged_paths = match stage_clipboard_files(&files, &sha256) {
                    Ok(paths) => paths,
                    Err(err) => {
                        warn!("failed to stage incoming clipboard files: {err}");
                        return;
                    }
                };
                if staged_paths.is_empty() {
                    return;
                }
                let prev = self.remember_hash(sha256);
                #[cfg(target_os = "windows")]
                {
                    match set_windows_clipboard_files(&staged_paths) {
                        Ok(()) => {
                            info!(
                                "applied {} incoming clipboard file(s) ({} bytes) in {}",
                                staged_paths.len(),
                                total_bytes,
                                staged_paths[0]
                                    .parent()
                                    .map(|p| p.display().to_string())
                                    .unwrap_or_default()
                            );
                        }
                        Err(err) => {
                            self.restore_hash(prev);
                            warn!(
                                "failed to set {} clipboard file(s): {err:#}",
                                staged_paths.len()
                            );
                        }
                    }
                }
                #[cfg(not(target_os = "windows"))]
                {
                    match arboard::Clipboard::new() {
                        Ok(mut cb) => {
                            let _ = cb.clear();
                            match cb.set().file_list(&staged_paths) {
                                Ok(()) => {
                                    info!(
                                        "applied {} incoming clipboard file(s) ({} bytes)",
                                        staged_paths.len(),
                                        total_bytes
                                    );
                                }
                                Err(err) => {
                                    self.restore_hash(prev);
                                    warn!(
                                        "failed to set {} clipboard file(s): {err}",
                                        staged_paths.len()
                                    );
                                }
                            }
                        }
                        Err(err) => {
                            self.restore_hash(prev);
                            warn!("failed to open clipboard for incoming files: {err}");
                        }
                    }
                }
            }
        }
    }
}

/// Update a session's clipboard sync toggle and immediately notify the Windows user-token
/// clipboard agent when executing inside `LocalSystem`.
pub fn set_clipboard_sync_enabled(flag: &AtomicBool, enabled: bool) {
    flag.store(enabled, Ordering::Relaxed);
    #[cfg(target_os = "windows")]
    if is_running_as_system() {
        WindowsClipboardBridge::global().notify_sync_enabled(enabled);
    }
}

/// Spawn a dynamically toggleable local clipboard watcher sharing `last_hash` with `ClipboardSink`.
pub fn spawn_clipboard_watcher_controlled(
    origin_device_id: String,
    tx: mpsc::UnboundedSender<ClipboardOutbound>,
    shared_hash: Arc<Mutex<Option<String>>>,
    enabled: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    #[cfg(target_os = "windows")]
    if is_running_as_system() {
        return tokio::spawn(async move {
            let _bridge_guard = WindowsClipboardBridge::global().attach_session(
                origin_device_id,
                tx,
                shared_hash,
                enabled,
            );
            // Keep the RAII bridge guard alive until the streaming session aborts this task.
            std::future::pending::<()>().await;
        });
    }

    #[cfg(target_os = "windows")]
    {
        return tokio::spawn(async move {
            let change_notify = Arc::new(tokio::sync::Notify::new());
            let notify_cb = Arc::clone(&change_notify);
            let sta = match WindowsClipboardStaRunner::spawn(50, move || {
                notify_cb.notify_one();
            }) {
                Ok(runner) => Some(Arc::new(runner)),
                Err(err) => {
                    warn!("Windows STA clipboard listener unavailable ({err:#}); falling back to polling");
                    None
                }
            };

            let mut ticker = tokio::time::interval(Duration::from_millis(600));
            let mut last_file_meta_sig: Option<String> = None;
            let mut last_win_seq: Option<u32> = None;
            let mut was_enabled = false;
            loop {
                if sta.is_some() {
                    tokio::select! {
                        _ = change_notify.notified() => {}
                        // Slow safety tick only to detect mid-session enabled toggles (0 work while unchanged).
                        _ = ticker.tick() => {
                            let now_enabled = enabled.load(Ordering::Relaxed);
                            if now_enabled == was_enabled {
                                continue;
                            }
                        }
                    }
                } else {
                    ticker.tick().await;
                }

                let now_enabled = enabled.load(Ordering::Relaxed);
                if !now_enabled {
                    was_enabled = false;
                    last_win_seq = None;
                    continue;
                }
                if !was_enabled {
                    // Seed current Windows clipboard sequence number as baseline so pre-existing
                    // clipboard content is never auto-synced unsolicited on connect.
                    let seq = windows_clipboard_sequence_number();
                    if seq != 0 {
                        was_enabled = true;
                        last_win_seq = Some(seq);
                    }
                    continue;
                }

                let origin = origin_device_id.clone();
                let prev_hash = shared_hash.lock().ok().and_then(|g| g.clone());
                let prev_meta = last_file_meta_sig.clone();
                let prev_seq = last_win_seq;
                let sta_opt = sta.clone();
                let result = tokio::task::spawn_blocking(move || match sta_opt {
                    Some(runner) => runner
                        .run_on_sta(move || {
                            read_clipboard_payload(origin, prev_hash, prev_meta, prev_seq)
                        })
                        .ok(),
                    None => Some(read_clipboard_payload(
                        origin, prev_hash, prev_meta, prev_seq,
                    )),
                })
                .await
                .ok()
                .flatten();

                let Some((snapshot, next_meta, next_seq)) = result else {
                    continue;
                };
                last_file_meta_sig = next_meta;
                last_win_seq = next_seq;

                if let Some((outbound, maybe_sha)) = snapshot {
                    if !enabled.load(Ordering::Relaxed) {
                        continue;
                    }
                    if let Some(sha) = maybe_sha {
                        if let Ok(mut g) = shared_hash.lock() {
                            *g = Some(sha);
                        }
                    }
                    if tx.send(outbound).is_err() {
                        break;
                    }
                }
            }
        });
    }

    #[cfg(not(target_os = "windows"))]
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(600));
        let mut last_file_meta_sig: Option<String> = None;
        let mut last_win_seq: Option<u32> = None;
        let mut was_enabled = false;
        loop {
            ticker.tick().await;
            if !enabled.load(Ordering::Relaxed) {
                was_enabled = false;
                last_win_seq = None;
                continue;
            }
            if !was_enabled {
                // Seed current OS clipboard state as baseline on session start / re-enable so
                // pre-existing clipboard files or text are never auto-synced unsolicited.
                if let Ok((base_hash, base_meta)) =
                    tokio::task::spawn_blocking(capture_clipboard_baseline).await
                {
                    was_enabled = true;
                    last_file_meta_sig = base_meta;
                    if let Some(sha) = base_hash {
                        if let Ok(mut g) = shared_hash.lock() {
                            if g.is_none() {
                                *g = Some(sha);
                            }
                        }
                    }
                }
                continue;
            }
            let origin = origin_device_id.clone();
            let prev_hash = shared_hash.lock().ok().and_then(|g| g.clone());
            let prev_meta = last_file_meta_sig.clone();
            let prev_seq = last_win_seq;
            let result = tokio::task::spawn_blocking(move || {
                read_clipboard_payload(origin, prev_hash, prev_meta, prev_seq)
            })
            .await
            .ok();

            let Some((snapshot, next_meta, next_seq)) = result else {
                continue;
            };
            last_file_meta_sig = next_meta;
            last_win_seq = next_seq;

            if let Some((outbound, maybe_sha)) = snapshot {
                if !enabled.load(Ordering::Relaxed) {
                    continue;
                }
                if let Some(sha) = maybe_sha {
                    if let Ok(mut g) = shared_hash.lock() {
                        *g = Some(sha);
                    }
                }
                if tx.send(outbound).is_err() {
                    break;
                }
            }
        }
    })
}

/// Capture the current OS clipboard identity as a baseline on non-Windows hosts without reading
/// file contents or encoding PNGs, so pre-existing clipboard items are never auto-synced on connect.
#[cfg(not(target_os = "windows"))]
fn capture_clipboard_baseline() -> (Option<String>, Option<String>) {
    let Ok(mut cb) = arboard::Clipboard::new() else {
        return (None, None);
    };
    if let Ok(file_paths) = cb.get().file_list() {
        if !file_paths.is_empty() {
            return (None, Some(compute_file_list_meta_sig(&file_paths)));
        }
    }
    if let Ok(content) = cb.get_text() {
        return (Some(hex::encode(Sha256::digest(content.as_bytes()))), None);
    }
    if let Ok(img) = cb.get_image() {
        if img.width > 0 && img.height > 0 && img.bytes.len() <= MAX_CLIPBOARD_IMAGE_BYTES {
            return (Some(hex::encode(Sha256::digest(img.bytes.as_ref()))), None);
        }
    }
    (None, None)
}

fn read_clipboard_payload(
    origin_device_id: String,
    prev_hash: Option<String>,
    prev_file_meta_sig: Option<String>,
    prev_win_seq: Option<u32>,
) -> (
    Option<(ClipboardOutbound, Option<String>)>,
    Option<String>,
    Option<u32>,
) {
    #[cfg(target_os = "windows")]
    let next_win_seq: Option<u32> = {
        if is_secure_desktop_active() {
            warn_clipboard_throttled(
                "skipping Windows clipboard poll while secure desktop is active",
            );
            return (None, prev_file_meta_sig, prev_win_seq);
        }
        if let Err(err) = attach_thread_to_default_desktop() {
            warn_clipboard_throttled(format!(
                "clipboard watcher failed to attach Default desktop: {err:#}"
            ));
            return (None, prev_file_meta_sig, prev_win_seq);
        }
        let seq = windows_clipboard_sequence_number();
        if seq == 0 {
            warn_clipboard_throttled(
                "Windows GetClipboardSequenceNumber returned 0 (window station clipboard access may be restricted)",
            );
            None
        } else if prev_win_seq == Some(seq) {
            return (None, prev_file_meta_sig, Some(seq));
        } else {
            Some(seq)
        }
    };
    #[cfg(not(target_os = "windows"))]
    let next_win_seq: Option<u32> = prev_win_seq;

    // Check file list FIRST: on macOS Finder, copying a file also places its filename string
    // on the pasteboard, so checking text first would shadow file copy-paste.
    #[cfg(target_os = "windows")]
    {
        match read_windows_clipboard_files() {
            Ok(Some(file_paths)) if !file_paths.is_empty() => {
                let (payload, meta_sig) = collect_and_load_clipboard_files(
                    &file_paths,
                    origin_device_id,
                    prev_hash,
                    prev_file_meta_sig,
                );
                if payload.is_none() && prev_win_seq.is_some() {
                    info!(
                        "Windows clipboard seq {:?} -> {:?}: CF_HDROP had {} path(s) (first={}), skipped by dedup/staging",
                        prev_win_seq,
                        next_win_seq,
                        file_paths.len(),
                        file_paths[0].display()
                    );
                }
                return (payload, meta_sig, next_win_seq);
            }
            Ok(_) => {}
            Err(err) => {
                warn_clipboard_throttled(format!(
                    "failed to read Windows clipboard file list: {err:#}"
                ));
                return (None, prev_file_meta_sig, prev_win_seq);
            }
        }
    }

    let mut cb = match arboard::Clipboard::new() {
        Ok(cb) => cb,
        Err(err) => {
            warn_clipboard_throttled(format!("failed to initialize clipboard reader: {err}"));
            return (None, prev_file_meta_sig, prev_win_seq);
        }
    };

    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(file_paths) = cb.get().file_list() {
            if !file_paths.is_empty() {
                let (payload, meta_sig) = collect_and_load_clipboard_files(
                    &file_paths,
                    origin_device_id,
                    prev_hash,
                    prev_file_meta_sig,
                );
                return (payload, meta_sig, next_win_seq);
            }
        }
    }

    match cb.get_text() {
        Ok(content) => {
            let sha = hex::encode(Sha256::digest(content.as_bytes()));
            if prev_hash.as_deref() != Some(sha.as_str()) {
                return (
                    Some((
                        ClipboardOutbound::Legacy(ClipboardPayload::Text {
                            content,
                            sha256: sha.clone(),
                            origin_device_id,
                        }),
                        Some(sha),
                    )),
                    None,
                    next_win_seq,
                );
            }
            return (None, None, next_win_seq);
        }
        Err(arboard::Error::ContentNotAvailable) => {}
        Err(arboard::Error::ClipboardOccupied) => {
            warn_clipboard_throttled("clipboard busy while reading text; will retry next tick");
            return (None, prev_file_meta_sig, prev_win_seq);
        }
        Err(err) => {
            warn_clipboard_throttled(format!("failed to read clipboard text: {err}"));
        }
    }

    let img = match cb.get_image() {
        Ok(img) => img,
        Err(arboard::Error::ContentNotAvailable) => {
            #[cfg(target_os = "windows")]
            if prev_win_seq.is_some() && prev_win_seq != next_win_seq {
                info!(
                    "Windows clipboard seq {:?} -> {:?} had no CF_HDROP/text/image (formats: {})",
                    prev_win_seq,
                    next_win_seq,
                    windows_clipboard_format_summary()
                );
            }
            return (None, None, next_win_seq);
        }
        Err(arboard::Error::ClipboardOccupied) => {
            warn_clipboard_throttled("clipboard busy while reading image; will retry next tick");
            return (None, prev_file_meta_sig, prev_win_seq);
        }
        Err(err) => {
            warn_clipboard_throttled(format!("failed to read clipboard image: {err}"));
            return (None, None, next_win_seq);
        }
    };
    if img.width == 0 || img.height == 0 || img.bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return (None, None, next_win_seq);
    }
    let rgba_hash = hex::encode(Sha256::digest(img.bytes.as_ref()));
    if prev_hash.as_deref() == Some(rgba_hash.as_str()) {
        return (None, None, next_win_seq);
    }
    let Ok(bytes) = encode_rgba_to_png(img.width as u32, img.height as u32, img.bytes.as_ref())
    else {
        return (None, None, next_win_seq);
    };
    if bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return (None, None, next_win_seq);
    }
    (
        Some((
            ClipboardOutbound::Legacy(ClipboardPayload::PngImage {
                bytes,
                sha256: rgba_hash.clone(),
                origin_device_id,
            }),
            Some(rgba_hash),
        )),
        None,
        next_win_seq,
    )
}

fn collect_and_load_clipboard_files(
    raw_paths: &[PathBuf],
    origin_device_id: String,
    prev_hash: Option<String>,
    prev_file_meta_sig: Option<String>,
) -> (Option<(ClipboardOutbound, Option<String>)>, Option<String>) {
    let meta_sig = compute_file_list_meta_sig(raw_paths);
    if prev_file_meta_sig.as_deref() == Some(meta_sig.as_str()) {
        return (None, Some(meta_sig));
    }
    if is_in_clipboard_staging_root(raw_paths)
        || is_recently_applied_staged_batch(raw_paths, prev_hash.as_deref())
    {
        return (None, Some(meta_sig));
    }

    let Some(tree) = scan_clipboard_tree(raw_paths, origin_device_id.clone()) else {
        return (None, Some(meta_sig));
    };

    // Keep legacy inline single-frame payload for small regular-file-only selections so older
    // peers remain compatible; stream all directories and large batches via chunked tree messages.
    if !tree.has_dirs()
        && tree.total_bytes <= LEGACY_INLINE_FILES_MAX_BYTES
        && tree.files.len() <= MAX_CLIPBOARD_FILE_COUNT
    {
        if let Some((files, batch_hash)) = load_clipboard_files(raw_paths) {
            if prev_hash.as_deref() != Some(batch_hash.as_str()) {
                return (
                    Some((
                        ClipboardOutbound::Legacy(ClipboardPayload::Files {
                            files,
                            sha256: batch_hash.clone(),
                            origin_device_id,
                        }),
                        Some(batch_hash),
                    )),
                    Some(meta_sig),
                );
            }
        }
        return (None, Some(meta_sig));
    }

    info!(
        "captured clipboard tree ({} top-level, {} dirs, {} files, {} bytes) for streaming sync",
        tree.top_level_names.len(),
        tree.dirs.len(),
        tree.files.len(),
        tree.total_bytes
    );
    (Some((ClipboardOutbound::Tree(tree), None)), Some(meta_sig))
}

pub(crate) fn sanitize_file_name(raw: &str) -> String {
    Path::new(raw)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty() && s != "." && s != "..")
        .unwrap_or_else(|| "clipboard_file.bin".to_string())
}

/// Hash only the clipboard file path list (never live disk size/mtime) so actively growing
/// files left on the clipboard (such as FluxDesk's own log file) do not trigger an infinite
/// self-feeding re-sync loop over the TCP control plane.
pub(crate) fn compute_file_list_meta_sig(paths: &[PathBuf]) -> String {
    let mut hasher = Sha256::new();
    for p in paths {
        hasher.update(p.to_string_lossy().as_bytes());
        hasher.update([0]);
    }
    hex::encode(hasher.finalize())
}

pub(crate) fn compute_files_batch_hash_from_meta<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"fluxdesk-clipboard-files-v1:");
    for (file_name, sha256) in entries {
        hasher.update(file_name.as_bytes());
        hasher.update([0]);
        hasher.update(sha256.as_bytes());
        hasher.update([0]);
    }
    hex::encode(hasher.finalize())
}

pub(crate) fn compute_files_batch_hash(entries: &[ClipboardFileEntry]) -> String {
    compute_files_batch_hash_from_meta(
        entries
            .iter()
            .map(|e| (e.file_name.as_str(), e.sha256.as_str())),
    )
}

pub(crate) fn unique_staged_name(used: &mut HashSet<String>, base_name: &str) -> String {
    let lower = base_name.to_ascii_lowercase();
    if used.insert(lower) {
        return base_name.to_string();
    }
    let path = Path::new(base_name);
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "clipboard_file".to_string());
    let ext = path
        .extension()
        .map(|s| s.to_string_lossy().to_string());
    let mut index = 1usize;
    loop {
        let candidate = match &ext {
            Some(e) if !e.is_empty() => format!("{stem} ({index}).{e}"),
            _ => format!("{stem} ({index})"),
        };
        if used.insert(candidate.to_ascii_lowercase()) {
            return candidate;
        }
        index += 1;
    }
}

enum LocalClipboardRead {
    File(Vec<u8>),
    Directory,
    SizeExceeded,
    Unreadable(std::io::Error),
}

fn inspect_and_read_local_file(path: &Path, remaining_budget: usize) -> LocalClipboardRead {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(err) => return LocalClipboardRead::Unreadable(err),
    };
    if meta.is_dir() {
        return LocalClipboardRead::Directory;
    }
    if !meta.is_file() {
        return LocalClipboardRead::Unreadable(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let Ok(len) = usize::try_from(meta.len()) else {
        return LocalClipboardRead::SizeExceeded;
    };
    if len > remaining_budget {
        return LocalClipboardRead::SizeExceeded;
    }
    match std::fs::read(path) {
        Ok(bytes) => {
            if bytes.len() > remaining_budget {
                LocalClipboardRead::SizeExceeded
            } else {
                LocalClipboardRead::File(bytes)
            }
        }
        Err(err) => LocalClipboardRead::Unreadable(err),
    }
}

fn read_local_clipboard_file(path: &Path, remaining_budget: usize) -> LocalClipboardRead {
    let first = with_active_console_user_impersonation(|| {
        inspect_and_read_local_file(path, remaining_budget)
    });
    match first {
        LocalClipboardRead::Unreadable(ref err)
            if err.kind() == std::io::ErrorKind::PermissionDenied && is_running_as_system() =>
        {
            inspect_and_read_local_file(path, remaining_budget)
        }
        other => other,
    }
}

fn load_clipboard_files(paths: &[PathBuf]) -> Option<(Vec<ClipboardFileEntry>, String)> {
    let mut total_bytes: usize = 0;
    let mut entries = Vec::with_capacity(paths.len());
    let mut used_names = HashSet::with_capacity(paths.len());
    for path in paths {
        let remaining = MAX_CLIPBOARD_FILES_TOTAL_BYTES.saturating_sub(total_bytes);
        let bytes = match read_local_clipboard_file(path, remaining) {
            LocalClipboardRead::File(b) => b,
            LocalClipboardRead::Directory => {
                warn!(
                    "skipping clipboard directory {}: only regular files are synced via clipboard",
                    path.display()
                );
                continue;
            }
            LocalClipboardRead::SizeExceeded => {
                warn!(
                    "clipboard file batch exceeded {} bytes limit at {}; aborting batch",
                    MAX_CLIPBOARD_FILES_TOTAL_BYTES,
                    path.display()
                );
                return None;
            }
            LocalClipboardRead::Unreadable(err) => {
                warn!("skipping unreadable clipboard file {}: {err}", path.display());
                continue;
            }
        };
        total_bytes += bytes.len();
        let safe_name = sanitize_file_name(&path.to_string_lossy());
        let file_name = unique_staged_name(&mut used_names, &safe_name);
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
    info!(
        "captured {} local clipboard file(s) ({} bytes) for sync",
        entries.len(),
        total_bytes
    );
    let batch_hash = compute_files_batch_hash(&entries);
    Some((entries, batch_hash))
}

pub(crate) fn clipboard_staging_root() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if FluxDeskPaths::is_installed_windows_app() {
            if let Ok(paths) = FluxDeskPaths::discover() {
                return paths.transfers_dir.join("clipboard");
            }
        }
    }
    std::env::temp_dir().join("fluxdesk_clipboard")
}

pub(crate) fn staged_batch_dir_name(batch_hash: &str) -> String {
    let short_hash: String = batch_hash
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .take(16)
        .collect();
    if short_hash.is_empty() {
        "batch".to_string()
    } else {
        short_hash
    }
}

fn is_in_clipboard_staging_root(paths: &[PathBuf]) -> bool {
    if paths.is_empty() {
        return false;
    }
    let root = clipboard_staging_root();
    let canonical_root = std::fs::canonicalize(&root).unwrap_or(root);
    paths.iter().all(|p| {
        let canonical_p = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        canonical_p.starts_with(&canonical_root)
    })
}

fn is_recently_applied_staged_batch(paths: &[PathBuf], prev_hash: Option<&str>) -> bool {
    let Some(hash) = prev_hash else {
        return false;
    };
    if paths.is_empty() {
        return false;
    }
    let expected_dir = clipboard_staging_root().join(staged_batch_dir_name(hash));
    let canonical_expected = std::fs::canonicalize(&expected_dir).unwrap_or(expected_dir);
    paths.iter().all(|p| {
        let canonical_p = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        canonical_p
            .parent()
            .is_some_and(|parent| parent == canonical_expected)
    })
}

pub(crate) fn stage_clipboard_files_into(
    root: &Path,
    files: &[ClipboardFileEntry],
    batch_hash: &str,
) -> std::io::Result<Vec<PathBuf>> {
    let batch_dir_name = staged_batch_dir_name(batch_hash);
    let batch_dir = root.join(&batch_dir_name);
    std::fs::create_dir_all(&batch_dir)?;

    let mut staged = Vec::with_capacity(files.len());
    let mut used_names = HashSet::with_capacity(files.len());
    for entry in files {
        let actual_sha = hex::encode(Sha256::digest(&entry.bytes));
        if !actual_sha.eq_ignore_ascii_case(&entry.sha256) {
            warn!("skipping clipboard file {} due to SHA256 mismatch", entry.file_name);
            continue;
        }
        let safe_name = sanitize_file_name(&entry.file_name);
        let unique_name = unique_staged_name(&mut used_names, &safe_name);
        let dest = batch_dir.join(&unique_name);
        std::fs::write(&dest, &entry.bytes)?;
        staged.push(dest);
    }

    prune_old_staged_batches(root, &batch_dir_name);
    Ok(staged)
}

fn stage_clipboard_files(files: &[ClipboardFileEntry], batch_hash: &str) -> std::io::Result<Vec<PathBuf>> {
    let root = clipboard_staging_root();
    stage_clipboard_files_into(&root, files, batch_hash)
}

pub(crate) fn prune_old_staged_batches(root: &Path, keep_name: &str) {
    prune_staged_batches_with_quota(
        root,
        keep_name,
        MAX_STAGED_CLIPBOARD_BATCHES,
        MAX_STAGED_CLIPBOARD_BYTES,
    );
}

pub(crate) fn encode_rgba_to_png(
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<Vec<u8>, image::ImageError> {
    let mut out = Vec::new();
    PngEncoder::new(Cursor::new(&mut out)).write_image(rgba, width, height, ColorType::Rgba8.into())?;
    Ok(out)
}

pub(crate) fn decode_png_to_rgba(png_bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), image::ImageError> {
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
        assert!(is_recently_applied_staged_batch(&staged, Some(&batch_hash)));
        assert!(!is_recently_applied_staged_batch(&staged, Some("0000000000000000")));
        assert!(!is_recently_applied_staged_batch(&[src], Some(&batch_hash)));

        let _ = std::fs::remove_dir_all(&tmp);
        if let Some(parent) = staged[0].parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }

    #[test]
    fn multi_file_clipboard_batch_deduplicates_colliding_names_and_preserves_all_files() {
        let tmp = std::env::temp_dir().join(format!("fluxdesk_clip_multi_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let dir_a = tmp.join("a");
        let dir_b = tmp.join("b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        let f1 = dir_a.join("report.txt");
        let f2 = dir_b.join("report.txt");
        let f3 = dir_a.join("notes.md");
        std::fs::write(&f1, b"first report").unwrap();
        std::fs::write(&f2, b"second report").unwrap();
        std::fs::write(&f3, b"third notes").unwrap();

        let (entries, batch_hash) =
            load_clipboard_files(&[f1, f2, f3]).expect("load multi-file batch");
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].file_name, "report.txt");
        assert_eq!(entries[1].file_name, "report (1).txt");
        assert_eq!(entries[2].file_name, "notes.md");

        let staged = stage_clipboard_files(&entries, &batch_hash).expect("stage multi-file batch");
        assert_eq!(staged.len(), 3);
        assert_eq!(std::fs::read(&staged[0]).unwrap(), b"first report");
        assert_eq!(std::fs::read(&staged[1]).unwrap(), b"second report");
        assert_eq!(std::fs::read(&staged[2]).unwrap(), b"third notes");

        let (_, roundtrip_hash) = load_clipboard_files(&staged).expect("reload staged multi-file");
        assert_eq!(roundtrip_hash, batch_hash);

        let _ = std::fs::remove_dir_all(&tmp);
        if let Some(parent) = staged[0].parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}
