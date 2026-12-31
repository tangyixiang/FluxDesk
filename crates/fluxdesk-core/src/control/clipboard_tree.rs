use std::collections::HashSet;
#[cfg(any(target_os = "windows", test))]
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, bail};
use fluxdesk_platform::LOG_TRANSFER;
use fluxdesk_proto::{ClipboardPayload, ControlMessage};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tracing::{info, warn};

use super::clipboard::{
    ClipboardSink, MAX_STAGED_CLIPBOARD_BATCHES, clipboard_staging_root, sanitize_file_name,
    staged_batch_dir_name, unique_staged_name,
};

pub(crate) const MAX_CLIPBOARD_TREE_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
pub(crate) const MAX_CLIPBOARD_TREE_ENTRIES: usize = 2_000;
pub(crate) const MAX_CLIPBOARD_TREE_DEPTH: usize = 32;
pub(crate) const MAX_STAGED_CLIPBOARD_BYTES: u64 = 256 * 1024 * 1024;
pub(crate) const CLIPBOARD_STREAM_CHUNK_BYTES: usize = 256 * 1024;
pub(crate) const LEGACY_INLINE_FILES_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// A single regular file discovered during local clipboard tree scanning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalClipboardTreeFile {
    pub rel_path: String,
    pub src_path: PathBuf,
    pub size: u64,
    pub executable: bool,
}

/// Metadata-only manifest of a local clipboard selection (files, folders, and empty directories).
/// File bytes are streamed lazily from disk in 256 KB chunks so peak memory stays bounded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalClipboardTree {
    pub origin_device_id: String,
    pub top_level_names: Vec<String>,
    pub dirs: Vec<String>,
    pub files: Vec<LocalClipboardTreeFile>,
    pub total_bytes: u64,
}

impl LocalClipboardTree {
    pub fn has_dirs(&self) -> bool {
        !self.dirs.is_empty()
    }

    pub fn entry_count(&self) -> usize {
        self.dirs.len() + self.files.len()
    }
}

/// Outbound clipboard item produced by local watchers or the Windows user-token clipboard bridge.
#[derive(Debug, Clone)]
pub enum ClipboardOutbound {
    Legacy(ClipboardPayload),
    Tree(LocalClipboardTree),
}

#[cfg(target_os = "windows")]
fn is_windows_illegal_segment_char(c: char) -> bool {
    matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') || (c as u32) < 0x20
}

/// Validate a single top-level entry name (must be a clean, non-traversal single path segment).
pub fn validate_top_level_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        bail!("invalid clipboard top-level entry name: {name:?}");
    }
    #[cfg(target_os = "windows")]
    if name.chars().any(is_windows_illegal_segment_char) {
        bail!("clipboard entry name contains Windows-illegal characters: {name:?}");
    }
    Ok(())
}

/// Strictly validate a POSIX relative path received over the wire and convert it into a safe
/// relative `PathBuf` guaranteed not to escape its batch staging directory.
pub fn validate_relative_tree_path(rel_path: &str) -> Result<PathBuf> {
    if rel_path.is_empty()
        || rel_path.starts_with('/')
        || rel_path.ends_with('/')
        || rel_path.contains('\\')
        || rel_path.contains('\0')
    {
        bail!("invalid clipboard relative path: {rel_path:?}");
    }
    let mut out = PathBuf::new();
    let mut depth = 0usize;
    for seg in rel_path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            bail!("unsafe clipboard relative path segment in {rel_path:?}");
        }
        if depth == 0 && seg.contains(':') {
            bail!("drive-prefixed clipboard path rejected: {rel_path:?}");
        }
        #[cfg(target_os = "windows")]
        if seg.chars().any(is_windows_illegal_segment_char) {
            bail!("clipboard path contains Windows-illegal characters: {rel_path:?}");
        }
        let seg_path = Path::new(seg);
        let mut comps = seg_path.components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(os)), None) => out.push(os),
            _ => bail!("non-normal clipboard path component in {rel_path:?}"),
        }
        depth += 1;
        if depth > MAX_CLIPBOARD_TREE_DEPTH + 1 {
            bail!(
                "clipboard relative path exceeds max depth {}: {rel_path}",
                MAX_CLIPBOARD_TREE_DEPTH
            );
        }
    }
    if out.as_os_str().is_empty() {
        bail!("empty clipboard relative path");
    }
    Ok(out)
}

fn is_unix_executable(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

fn apply_executable_bit(path: &Path, executable: bool) {
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path) {
            let mut perms = meta.permissions();
            let mode = perms.mode() | 0o755;
            perms.set_mode(mode);
            let _ = std::fs::set_permissions(path, perms);
        }
    }
    #[cfg(not(unix))]
    let _ = (path, executable);
}

struct TreeScanState {
    dirs: Vec<String>,
    files: Vec<LocalClipboardTreeFile>,
    total_bytes: u64,
    entry_count: usize,
    skipped_symlinks: usize,
}

impl TreeScanState {
    fn walk_dir(&mut self, dir_path: &Path, rel_prefix: &str, depth: usize) -> Result<()> {
        if depth > MAX_CLIPBOARD_TREE_DEPTH {
            bail!(
                "clipboard directory {} exceeds max depth {}",
                dir_path.display(),
                MAX_CLIPBOARD_TREE_DEPTH
            );
        }
        let mut children: Vec<(String, PathBuf)> = std::fs::read_dir(dir_path)
            .with_context(|| format!("failed to read clipboard directory {}", dir_path.display()))?
            .filter_map(|e| e.ok())
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
            .collect();
        children.sort_by(|a, b| a.0.cmp(&b.0));

        for (child_name, child_path) in children {
            let meta = match std::fs::symlink_metadata(&child_path) {
                Ok(m) => m,
                Err(err) => {
                    warn!(
                        target: LOG_TRANSFER,
                        "skipping unreadable clipboard entry {}: {err}",
                        child_path.display()
                    );
                    continue;
                }
            };
            if meta.file_type().is_symlink() {
                self.skipped_symlinks += 1;
                continue;
            }
            if child_name.is_empty()
                || child_name == "."
                || child_name == ".."
                || child_name.contains('/')
                || child_name.contains('\\')
                || child_name.contains('\0')
            {
                continue;
            }
            let child_rel = format!("{rel_prefix}/{child_name}");
            if meta.is_dir() {
                if self.entry_count >= MAX_CLIPBOARD_TREE_ENTRIES {
                    bail!(
                        "clipboard folder batch exceeded max {} entries",
                        MAX_CLIPBOARD_TREE_ENTRIES
                    );
                }
                self.entry_count += 1;
                self.dirs.push(child_rel.clone());
                self.walk_dir(&child_path, &child_rel, depth + 1)?;
            } else if meta.is_file() {
                if self.entry_count >= MAX_CLIPBOARD_TREE_ENTRIES {
                    bail!(
                        "clipboard folder batch exceeded max {} entries",
                        MAX_CLIPBOARD_TREE_ENTRIES
                    );
                }
                let len = meta.len();
                let next_total = self.total_bytes.saturating_add(len);
                if next_total > MAX_CLIPBOARD_TREE_TOTAL_BYTES {
                    bail!(
                        "clipboard folder batch exceeded {} bytes limit at {}",
                        MAX_CLIPBOARD_TREE_TOTAL_BYTES,
                        child_path.display()
                    );
                }
                self.entry_count += 1;
                self.total_bytes = next_total;
                self.files.push(LocalClipboardTreeFile {
                    rel_path: child_rel,
                    src_path: child_path,
                    size: len,
                    executable: is_unix_executable(&meta),
                });
            }
        }
        Ok(())
    }
}

/// Scan a local OS clipboard file/folder list into a bounded, validated metadata tree without
/// reading file contents into memory. Returns `None` if nothing valid was found or limits failed.
pub fn scan_clipboard_tree(
    raw_paths: &[PathBuf],
    origin_device_id: String,
) -> Option<LocalClipboardTree> {
    if raw_paths.is_empty() {
        return None;
    }
    if raw_paths.len() > MAX_CLIPBOARD_TREE_ENTRIES {
        warn!(
            target: LOG_TRANSFER,
            "clipboard selection has {} items exceeding max {}; skipping",
            raw_paths.len(),
            MAX_CLIPBOARD_TREE_ENTRIES
        );
        return None;
    }

    let mut used_top_names = HashSet::with_capacity(raw_paths.len());
    let mut top_level_names = Vec::with_capacity(raw_paths.len());
    let mut state = TreeScanState {
        dirs: Vec::new(),
        files: Vec::new(),
        total_bytes: 0,
        entry_count: 0,
        skipped_symlinks: 0,
    };

    for path in raw_paths {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(err) => {
                warn!(
                    target: LOG_TRANSFER,
                    "skipping unreadable clipboard item {}: {err}",
                    path.display()
                );
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            state.skipped_symlinks += 1;
            continue;
        }
        let safe_name = sanitize_file_name(&path.to_string_lossy());
        let top_name = unique_staged_name(&mut used_top_names, &safe_name);
        if validate_top_level_name(&top_name).is_err() {
            continue;
        }

        if meta.is_dir() {
            if state.entry_count >= MAX_CLIPBOARD_TREE_ENTRIES {
                warn!(
                    target: LOG_TRANSFER,
                    "clipboard folder batch exceeded max {} entries; aborting batch",
                    MAX_CLIPBOARD_TREE_ENTRIES
                );
                return None;
            }
            state.entry_count += 1;
            state.dirs.push(top_name.clone());
            if let Err(err) = state.walk_dir(path, &top_name, 1) {
                warn!(target: LOG_TRANSFER, "{err:#}; aborting clipboard batch");
                return None;
            }
            top_level_names.push(top_name);
        } else if meta.is_file() {
            if state.entry_count >= MAX_CLIPBOARD_TREE_ENTRIES {
                warn!(
                    target: LOG_TRANSFER,
                    "clipboard batch exceeded max {} entries; aborting batch",
                    MAX_CLIPBOARD_TREE_ENTRIES
                );
                return None;
            }
            let len = meta.len();
            let next_total = state.total_bytes.saturating_add(len);
            if next_total > MAX_CLIPBOARD_TREE_TOTAL_BYTES {
                warn!(
                    target: LOG_TRANSFER,
                    "clipboard batch exceeded {} bytes limit at {}; aborting batch",
                    MAX_CLIPBOARD_TREE_TOTAL_BYTES,
                    path.display()
                );
                return None;
            }
            state.entry_count += 1;
            state.total_bytes = next_total;
            state.files.push(LocalClipboardTreeFile {
                rel_path: top_name.clone(),
                src_path: path.clone(),
                size: len,
                executable: is_unix_executable(&meta),
            });
            top_level_names.push(top_name);
        }
    }

    if state.skipped_symlinks > 0 {
        warn!(
            target: LOG_TRANSFER,
            "skipped {} symlink(s) while scanning clipboard tree",
            state.skipped_symlinks
        );
    }
    if top_level_names.is_empty() {
        return None;
    }

    Some(LocalClipboardTree {
        origin_device_id,
        top_level_names,
        dirs: state.dirs,
        files: state.files,
        total_bytes: state.total_bytes,
    })
}

/// Scan an already-snapshotted staging root directory back into a `LocalClipboardTree` for
/// streaming transmission (used by `FluxDeskHostWorker` after receiving `LocalStagedRoot`).
pub fn scan_staged_root(
    staged_dir: &Path,
    top_level_names: &[String],
    origin_device_id: String,
) -> Result<LocalClipboardTree> {
    if top_level_names.is_empty() {
        bail!("staged clipboard root has empty top_level_names");
    }
    let mut paths = Vec::with_capacity(top_level_names.len());
    for name in top_level_names {
        validate_top_level_name(name)?;
        paths.push(staged_dir.join(name));
    }
    scan_clipboard_tree(&paths, origin_device_id)
        .ok_or_else(|| anyhow::anyhow!("staged clipboard root {} yielded no valid entries", staged_dir.display()))
}

fn seed_tree_batch_hasher(top_level_names: &[String], dirs: &[String]) -> Sha256 {
    let mut hasher = Sha256::new();
    hasher.update(b"fluxdesk-clipboard-tree-v1:");
    for name in top_level_names {
        hasher.update(b"T:");
        hasher.update(name.as_bytes());
        hasher.update([0]);
    }
    for dir in dirs {
        hasher.update(b"D:");
        hasher.update(dir.as_bytes());
        hasher.update([0]);
    }
    hasher
}

fn feed_tree_file_hash(batch_hasher: &mut Sha256, rel_path: &str, file_sha256: &str) {
    batch_hasher.update(b"F:");
    batch_hasher.update(rel_path.as_bytes());
    batch_hasher.update([0]);
    batch_hasher.update(file_sha256.as_bytes());
    batch_hasher.update([0]);
}

/// Snapshot a scanned `LocalClipboardTree` into a staging directory under `staging_root` in
/// 256 KB streaming chunks (constant RAM), returning `(staged_dir, batch_hash, total_bytes)`.
#[cfg(any(target_os = "windows", test))]
pub fn snapshot_tree_into_staging_root(
    tree: &LocalClipboardTree,
    staging_root: &Path,
) -> Result<(PathBuf, String, u64)> {
    std::fs::create_dir_all(staging_root)?;
    let temp_name = format!(".inprogress_{}", uuid::Uuid::new_v4().simple());
    let temp_dir = staging_root.join(&temp_name);
    std::fs::create_dir_all(&temp_dir)?;

    let res = (|| -> Result<(String, u64)> {
        for dir in &tree.dirs {
            let rel = validate_relative_tree_path(dir)?;
            std::fs::create_dir_all(temp_dir.join(rel))?;
        }

        let mut batch_hasher = seed_tree_batch_hasher(&tree.top_level_names, &tree.dirs);
        let mut buf = vec![0u8; CLIPBOARD_STREAM_CHUNK_BYTES];
        let mut copied_total = 0u64;

        for file in &tree.files {
            let rel = validate_relative_tree_path(&file.rel_path)?;
            let dest = temp_dir.join(rel);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut src = std::fs::File::open(&file.src_path).with_context(|| {
                format!("failed to open clipboard file {}", file.src_path.display())
            })?;
            let mut dst = std::fs::File::create(&dest)?;
            let mut file_hasher = Sha256::new();
            loop {
                let n = src.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                copied_total = copied_total.saturating_add(n as u64);
                if copied_total > MAX_CLIPBOARD_TREE_TOTAL_BYTES {
                    bail!(
                        "clipboard file batch exceeded {} bytes while snapshotting",
                        MAX_CLIPBOARD_TREE_TOTAL_BYTES
                    );
                }
                dst.write_all(&buf[..n])?;
                file_hasher.update(&buf[..n]);
            }
            dst.flush()?;
            drop(dst);
            apply_executable_bit(&dest, file.executable);
            let file_sha = hex::encode(file_hasher.finalize());
            feed_tree_file_hash(&mut batch_hasher, &file.rel_path, &file_sha);
        }

        Ok((hex::encode(batch_hasher.finalize()), copied_total))
    })();

    let (batch_hash, copied_total) = match res {
        Ok(ok) => ok,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&temp_dir);
            return Err(err);
        }
    };

    let final_dir = commit_temp_staging_dir(staging_root, &temp_dir, &batch_hash, 0)?;
    let keep_name = final_dir
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    prune_staged_batches_with_quota(
        staging_root,
        &keep_name,
        MAX_STAGED_CLIPBOARD_BATCHES,
        MAX_STAGED_CLIPBOARD_BYTES,
    );
    Ok((final_dir, batch_hash, copied_total))
}

/// Recursively copy a validated directory tree from `src_dir` into `dst_dir` in streaming chunks
/// (used by Windows user-token clipboard agent to materialize ProgramData handoffs with native
/// user ownership/ACLs).
#[cfg(any(target_os = "windows", test))]
pub fn copy_staged_tree_recursive(
    src_dir: &Path,
    dst_dir: &Path,
    top_level_names: &[String],
) -> Result<(Vec<PathBuf>, u64)> {
    std::fs::create_dir_all(dst_dir)?;
    let mut top_paths = Vec::with_capacity(top_level_names.len());
    let mut total_bytes = 0u64;
    let mut entry_count = 0usize;
    let mut buf = vec![0u8; CLIPBOARD_STREAM_CHUNK_BYTES];

    fn copy_entry(
        src: &Path,
        dst: &Path,
        depth: usize,
        entry_count: &mut usize,
        total_bytes: &mut u64,
        buf: &mut [u8],
    ) -> Result<()> {
        if depth > MAX_CLIPBOARD_TREE_DEPTH + 1 {
            bail!("staged tree exceeded max depth {}", MAX_CLIPBOARD_TREE_DEPTH);
        }
        let meta = std::fs::symlink_metadata(src)?;
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        if *entry_count >= MAX_CLIPBOARD_TREE_ENTRIES {
            bail!(
                "staged tree exceeded max {} entries",
                MAX_CLIPBOARD_TREE_ENTRIES
            );
        }
        *entry_count += 1;

        if meta.is_dir() {
            std::fs::create_dir_all(dst)?;
            for item in std::fs::read_dir(src)? {
                let item = item?;
                copy_entry(
                    &item.path(),
                    &dst.join(item.file_name()),
                    depth + 1,
                    entry_count,
                    total_bytes,
                    buf,
                )?;
            }
        } else if meta.is_file() {
            let mut r = std::fs::File::open(src)?;
            let mut w = std::fs::File::create(dst)?;
            loop {
                let n = r.read(buf)?;
                if n == 0 {
                    break;
                }
                *total_bytes = total_bytes.saturating_add(n as u64);
                if *total_bytes > MAX_CLIPBOARD_TREE_TOTAL_BYTES {
                    bail!("staged tree exceeded max {} bytes", MAX_CLIPBOARD_TREE_TOTAL_BYTES);
                }
                w.write_all(&buf[..n])?;
            }
            w.flush()?;
            apply_executable_bit(dst, is_unix_executable(&meta));
        }
        Ok(())
    }

    for name in top_level_names {
        validate_top_level_name(name)?;
        let src = src_dir.join(name);
        let dst = dst_dir.join(name);
        copy_entry(&src, &dst, 0, &mut entry_count, &mut total_bytes, &mut buf)?;
        top_paths.push(dst);
    }
    Ok((top_paths, total_bytes))
}

fn commit_temp_staging_dir(
    staging_root: &Path,
    temp_dir: &Path,
    batch_hash: &str,
    fallback_suffix: u64,
) -> Result<PathBuf> {
    let base_name = staged_batch_dir_name(batch_hash);
    let primary = staging_root.join(&base_name);
    if primary.exists() {
        let _ = std::fs::remove_dir_all(&primary);
    }
    if std::fs::rename(temp_dir, &primary).is_ok() {
        return Ok(primary);
    }
    let alt_name = format!(
        "{base_name}_{}",
        if fallback_suffix == 0 {
            uuid::Uuid::new_v4().simple().to_string()[..6].to_string()
        } else {
            fallback_suffix.to_string()
        }
    );
    let alt = staging_root.join(alt_name);
    if alt.exists() {
        let _ = std::fs::remove_dir_all(&alt);
    }
    std::fs::rename(temp_dir, &alt)
        .with_context(|| format!("failed to commit clipboard staging dir {}", alt.display()))?;
    Ok(alt)
}

fn directory_size_bytes(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let Ok(rd) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut sum = 0u64;
    for entry in rd.flatten() {
        sum = sum.saturating_add(directory_size_bytes(&entry.path()));
    }
    sum
}

/// Prune historical clipboard staging directories by BOTH batch count (`max_batches`) and total
/// disk footprint (`max_total_bytes`), always preserving `keep_name` and any `.inprogress_*` dirs.
pub(crate) fn prune_staged_batches_with_quota(
    root: &Path,
    keep_name: &str,
    max_batches: usize,
    max_total_bytes: u64,
) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    let keep_bytes = directory_size_bytes(&root.join(keep_name));
    let mut dirs: Vec<(std::time::SystemTime, u64, PathBuf)> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name == keep_name || name.starts_with(".inprogress_") {
                return None;
            }
            let p = e.path();
            if !p.is_dir() {
                return None;
            }
            let mtime = e
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(UNIX_EPOCH);
            let bytes = directory_size_bytes(&p);
            Some((mtime, bytes, p))
        })
        .collect();

    dirs.sort_by_key(|(t, _, _)| *t);
    let mut total_bytes: u64 = keep_bytes
        .saturating_add(dirs.iter().map(|(_, b, _)| *b).sum::<u64>());
    let mut remaining_count = dirs.len();

    for (_, bytes, p) in dirs {
        let over_count = remaining_count >= max_batches.max(1);
        let over_bytes = total_bytes > max_total_bytes;
        if !over_count && !over_bytes {
            break;
        }
        let _ = std::fs::remove_dir_all(&p);
        total_bytes = total_bytes.saturating_sub(bytes);
        remaining_count = remaining_count.saturating_sub(1);
    }
}

/// Target sink for `stream_clipboard_tree`: bounded channel on the dedicated clipboard TCP stream
/// (providing true TCP backpressure so peak RAM stays <= 4 MB even over slow WAN links), or
/// unbounded primary control channel fallback when no secondary channel is attached.
#[derive(Clone)]
pub enum ClipboardStreamDest {
    Dedicated(mpsc::Sender<ControlMessage>),
    Fallback(mpsc::UnboundedSender<ControlMessage>),
}

impl ClipboardStreamDest {
    pub async fn send(&self, msg: ControlMessage) -> Result<()> {
        match self {
            Self::Dedicated(tx) => tx
                .send(msg)
                .await
                .map_err(|_| anyhow::anyhow!("dedicated clipboard channel closed")),
            Self::Fallback(tx) => tx
                .send(msg)
                .map_err(|_| anyhow::anyhow!("fallback control channel closed")),
        }
    }

    pub fn try_send_abort(&self, batch_id: u64) {
        let msg = ControlMessage::ClipboardBatchAbort { batch_id };
        match self {
            Self::Dedicated(tx) => {
                let _ = tx.try_send(msg);
            }
            Self::Fallback(tx) => {
                let _ = tx.send(msg);
            }
        }
    }
}

/// Stream a `LocalClipboardTree` in 256 KB single-pass chunks with bounded channel backpressure,
/// returning the verified `batch_hash` on completion. On mid-stream read error, emits `Abort`.
pub async fn stream_clipboard_tree(
    session_id: String,
    batch_id: u64,
    tree: LocalClipboardTree,
    dest: ClipboardStreamDest,
) -> Result<String> {
    dest.send(ControlMessage::ClipboardBatchBegin {
        session_id,
        batch_id,
        origin_device_id: tree.origin_device_id.clone(),
        top_level_names: tree.top_level_names.clone(),
        dirs: tree.dirs.clone(),
    })
    .await?;

    let mut batch_hasher = seed_tree_batch_hasher(&tree.top_level_names, &tree.dirs);
    let mut total_sent = 0u64;
    let mut buf = vec![0u8; CLIPBOARD_STREAM_CHUNK_BYTES];

    for file in &tree.files {
        let mut reader = match tokio::fs::File::open(&file.src_path).await {
            Ok(f) => f,
            Err(err) => {
                dest.try_send_abort(batch_id);
                bail!(
                    "failed to open clipboard tree file {}: {err}",
                    file.src_path.display()
                );
            }
        };

        dest.send(ControlMessage::ClipboardBatchFileStart {
            batch_id,
            rel_path: file.rel_path.clone(),
            size: file.size,
            executable: file.executable,
        })
        .await?;

        let mut file_hasher = Sha256::new();
        loop {
            let n = match reader.read(&mut buf).await {
                Ok(n) => n,
                Err(err) => {
                    dest.try_send_abort(batch_id);
                    bail!(
                        "failed reading clipboard tree file {}: {err}",
                        file.src_path.display()
                    );
                }
            };
            if n == 0 {
                break;
            }
            total_sent = total_sent.saturating_add(n as u64);
            if total_sent > MAX_CLIPBOARD_TREE_TOTAL_BYTES {
                dest.try_send_abort(batch_id);
                bail!(
                    "clipboard tree stream exceeded {} bytes while reading {}",
                    MAX_CLIPBOARD_TREE_TOTAL_BYTES,
                    file.src_path.display()
                );
            }
            file_hasher.update(&buf[..n]);
            dest.send(ControlMessage::ClipboardBatchFileChunk {
                batch_id,
                data: buf[..n].to_vec(),
            })
            .await?;
        }

        let file_sha = hex::encode(file_hasher.finalize());
        feed_tree_file_hash(&mut batch_hasher, &file.rel_path, &file_sha);
        dest.send(ControlMessage::ClipboardBatchFileEnd {
            batch_id,
            sha256: file_sha,
        })
        .await?;
    }

    let batch_hash = hex::encode(batch_hasher.finalize());
    dest.send(ControlMessage::ClipboardBatchEnd {
        batch_id,
        batch_hash: batch_hash.clone(),
    })
    .await?;
    info!(
        target: LOG_TRANSFER,
        "streamed clipboard tree batch_id={} ({} top-level, {} dirs, {} files, {} bytes)",
        batch_id,
        tree.top_level_names.len(),
        tree.dirs.len(),
        tree.files.len(),
        total_sent
    );
    Ok(batch_hash)
}

struct ActiveIncomingFile {
    rel_path: String,
    dest_path: PathBuf,
    executable: bool,
    file: tokio::fs::File,
    hasher: Sha256,
}

struct ActiveIncomingBatch {
    batch_id: u64,
    temp_dir: PathBuf,
    top_level_names: Vec<String>,
    batch_hasher: Sha256,
    current_file: Option<ActiveIncomingFile>,
    total_bytes: u64,
    entry_count: usize,
}

impl Drop for ActiveIncomingBatch {
    fn drop(&mut self) {
        self.current_file = None;
        if self.temp_dir.exists() {
            let _ = std::fs::remove_dir_all(&self.temp_dir);
        }
    }
}

/// Stateful streaming receiver for incoming `ClipboardBatch*` frames. Writes directly to disk
/// inside a temporary `.inprogress_<batch_id>` directory and commits atomically on verified hash.
pub struct ClipboardTreeReceiver {
    sink: ClipboardSink,
    staging_root: PathBuf,
    active: Option<ActiveIncomingBatch>,
}

impl ClipboardTreeReceiver {
    pub fn new(sink: ClipboardSink) -> Self {
        let staging_root = incoming_tree_staging_root();
        Self {
            sink,
            staging_root,
            active: None,
        }
    }

    #[cfg(test)]
    pub fn with_staging_root(sink: ClipboardSink, staging_root: PathBuf) -> Self {
        Self {
            sink,
            staging_root,
            active: None,
        }
    }

    pub async fn handle_message(&mut self, msg: ControlMessage) -> bool {
        match msg {
            ControlMessage::ClipboardBatchBegin {
                batch_id,
                top_level_names,
                dirs,
                ..
            } => {
                self.handle_begin(batch_id, top_level_names, dirs).await;
                true
            }
            ControlMessage::ClipboardBatchFileStart {
                batch_id,
                rel_path,
                size,
                executable,
            } => {
                self.handle_file_start(batch_id, rel_path, size, executable)
                    .await;
                true
            }
            ControlMessage::ClipboardBatchFileChunk { batch_id, data } => {
                self.handle_file_chunk(batch_id, &data).await;
                true
            }
            ControlMessage::ClipboardBatchFileEnd { batch_id, sha256 } => {
                self.handle_file_end(batch_id, &sha256).await;
                true
            }
            ControlMessage::ClipboardBatchEnd {
                batch_id,
                batch_hash,
            } => {
                self.handle_end(batch_id, batch_hash).await;
                true
            }
            ControlMessage::ClipboardBatchAbort { batch_id } => {
                if self.active.as_ref().is_some_and(|b| b.batch_id == batch_id) {
                    self.active = None;
                }
                true
            }
            _ => false,
        }
    }

    async fn handle_begin(
        &mut self,
        batch_id: u64,
        top_level_names: Vec<String>,
        dirs: Vec<String>,
    ) {
        // Supersede and discard any prior incomplete batch immediately.
        self.active = None;
        if !self.sink.is_enabled() {
            return;
        }
        if top_level_names.is_empty() || dirs.len() > MAX_CLIPBOARD_TREE_ENTRIES {
            warn!(
                target: LOG_TRANSFER,
                "rejecting incoming clipboard tree batch_id={batch_id}: invalid manifest counts"
            );
            return;
        }
        for name in &top_level_names {
            if let Err(err) = validate_top_level_name(name) {
                warn!(target: LOG_TRANSFER, "rejecting incoming clipboard batch: {err:#}");
                return;
            }
        }
        let mut validated_dirs = Vec::with_capacity(dirs.len());
        for dir in &dirs {
            match validate_relative_tree_path(dir) {
                Ok(rel) => validated_dirs.push(rel),
                Err(err) => {
                    warn!(target: LOG_TRANSFER, "rejecting incoming clipboard batch: {err:#}");
                    return;
                }
            }
        }

        let temp_dir = self.staging_root.join(format!(
            ".inprogress_{batch_id}_{}",
            &uuid::Uuid::new_v4().simple().to_string()[..6]
        ));
        if let Err(err) = tokio::fs::create_dir_all(&temp_dir).await {
            warn!(
                target: LOG_TRANSFER,
                "failed to create incoming clipboard tree temp dir: {err}"
            );
            return;
        }
        for rel in validated_dirs {
            if let Err(err) = tokio::fs::create_dir_all(temp_dir.join(rel)).await {
                warn!(
                    target: LOG_TRANSFER,
                    "failed to create incoming clipboard subdir: {err}"
                );
                let _ = std::fs::remove_dir_all(&temp_dir);
                return;
            }
        }

        let batch_hasher = seed_tree_batch_hasher(&top_level_names, &dirs);
        self.active = Some(ActiveIncomingBatch {
            batch_id,
            temp_dir,
            top_level_names,
            batch_hasher,
            current_file: None,
            total_bytes: 0,
            entry_count: dirs.len(),
        });
    }

    async fn handle_file_start(
        &mut self,
        batch_id: u64,
        rel_path: String,
        size: u64,
        executable: bool,
    ) {
        let Some(batch) = self.active.as_mut() else {
            return;
        };
        if batch.batch_id != batch_id {
            return;
        }
        if batch.current_file.is_some()
            || batch.entry_count >= MAX_CLIPBOARD_TREE_ENTRIES
            || size > MAX_CLIPBOARD_TREE_TOTAL_BYTES
        {
            warn!(
                target: LOG_TRANSFER,
                "aborting incoming clipboard batch_id={batch_id}: invalid file start state or limits"
            );
            self.active = None;
            return;
        }
        let rel = match validate_relative_tree_path(&rel_path) {
            Ok(p) => p,
            Err(err) => {
                warn!(target: LOG_TRANSFER, "aborting incoming clipboard batch: {err:#}");
                self.active = None;
                return;
            }
        };
        let dest_path = batch.temp_dir.join(rel);
        if let Some(parent) = dest_path.parent() {
            if let Err(err) = tokio::fs::create_dir_all(parent).await {
                warn!(
                    target: LOG_TRANSFER,
                    "failed creating parent dir for incoming clipboard file: {err}"
                );
                self.active = None;
                return;
            }
        }
        let file = match tokio::fs::File::create(&dest_path).await {
            Ok(f) => f,
            Err(err) => {
                warn!(
                    target: LOG_TRANSFER,
                    "failed creating incoming clipboard file {}: {err}",
                    dest_path.display()
                );
                self.active = None;
                return;
            }
        };
        batch.entry_count += 1;
        batch.current_file = Some(ActiveIncomingFile {
            rel_path,
            dest_path,
            executable,
            file,
            hasher: Sha256::new(),
        });
    }

    async fn handle_file_chunk(&mut self, batch_id: u64, data: &[u8]) {
        let Some(batch) = self.active.as_mut() else {
            return;
        };
        if batch.batch_id != batch_id {
            return;
        }
        let next_total = batch.total_bytes.saturating_add(data.len() as u64);
        if next_total > MAX_CLIPBOARD_TREE_TOTAL_BYTES {
            warn!(
                target: LOG_TRANSFER,
                "aborting incoming clipboard batch_id={batch_id}: exceeded {} bytes limit",
                MAX_CLIPBOARD_TREE_TOTAL_BYTES
            );
            self.active = None;
            return;
        }
        let Some(active_file) = batch.current_file.as_mut() else {
            self.active = None;
            return;
        };
        if let Err(err) = active_file.file.write_all(data).await {
            warn!(
                target: LOG_TRANSFER,
                "failed writing incoming clipboard chunk: {err}"
            );
            self.active = None;
            return;
        }
        active_file.hasher.update(data);
        batch.total_bytes = next_total;
    }

    async fn handle_file_end(&mut self, batch_id: u64, expected_sha256: &str) {
        let Some(batch) = self.active.as_mut() else {
            return;
        };
        if batch.batch_id != batch_id {
            return;
        }
        let Some(mut active_file) = batch.current_file.take() else {
            self.active = None;
            return;
        };
        if let Err(err) = active_file.file.flush().await {
            warn!(
                target: LOG_TRANSFER,
                "failed flushing incoming clipboard file: {err}"
            );
            self.active = None;
            return;
        }
        drop(active_file.file);
        let actual_sha = hex::encode(active_file.hasher.finalize());
        if !actual_sha.eq_ignore_ascii_case(expected_sha256) {
            warn!(
                target: LOG_TRANSFER,
                "aborting incoming clipboard batch_id={batch_id}: SHA256 mismatch on {}",
                active_file.rel_path
            );
            self.active = None;
            return;
        }
        apply_executable_bit(&active_file.dest_path, active_file.executable);
        feed_tree_file_hash(&mut batch.batch_hasher, &active_file.rel_path, &actual_sha);
    }

    async fn handle_end(&mut self, batch_id: u64, expected_batch_hash: String) {
        let Some(mut batch) = self.active.take() else {
            return;
        };
        if batch.batch_id != batch_id || batch.current_file.is_some() {
            return;
        }
        let actual_hash = hex::encode(batch.batch_hasher.clone().finalize());
        if !actual_hash.eq_ignore_ascii_case(&expected_batch_hash) {
            warn!(
                target: LOG_TRANSFER,
                "discarding incoming clipboard batch_id={batch_id}: batch SHA256 mismatch"
            );
            return;
        }
        if !self.sink.is_enabled() {
            return;
        }

        let staging_root = self.staging_root.clone();
        let temp_dir = std::mem::take(&mut batch.temp_dir);
        let top_level_names = std::mem::take(&mut batch.top_level_names);
        let total_bytes = batch.total_bytes;

        let commit_res = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
            let final_dir = commit_temp_staging_dir(
                &staging_root,
                &temp_dir,
                &actual_hash,
                batch_id,
            )?;
            let keep_name = final_dir
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            prune_staged_batches_with_quota(
                &staging_root,
                &keep_name,
                MAX_STAGED_CLIPBOARD_BATCHES,
                MAX_STAGED_CLIPBOARD_BYTES,
            );
            Ok(final_dir)
        })
        .await;

        let Ok(Ok(final_dir)) = commit_res else {
            warn!(
                target: LOG_TRANSFER,
                "failed committing incoming clipboard tree batch_id={batch_id}"
            );
            return;
        };

        self.sink.apply_staged_root_in_background(
            expected_batch_hash,
            final_dir,
            top_level_names,
            total_bytes,
        );
    }
}

fn incoming_tree_staging_root() -> PathBuf {
    #[cfg(target_os = "windows")]
    if fluxdesk_platform::is_running_as_system() {
        return super::clipboard_ipc::host_incoming_handoff_root();
    }
    clipboard_staging_root()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    use super::*;

    #[test]
    fn validates_and_rejects_unsafe_relative_tree_paths() {
        assert!(validate_relative_tree_path("FluxDesk.app/Contents/Info.plist").is_ok());
        assert!(validate_relative_tree_path("notes.txt").is_ok());
        assert!(validate_relative_tree_path("").is_err());
        assert!(validate_relative_tree_path("/etc/passwd").is_err());
        assert!(validate_relative_tree_path("../escape.txt").is_err());
        assert!(validate_relative_tree_path("folder/../escape.txt").is_err());
        assert!(validate_relative_tree_path(r"folder\sub\file.txt").is_err());
        assert!(validate_relative_tree_path("C:/Windows/win.ini").is_err());
        assert!(validate_top_level_name("FluxDesk.app").is_ok());
        assert!(validate_top_level_name("..").is_err());
        assert!(validate_top_level_name("a/b").is_err());
    }

    #[tokio::test]
    async fn streams_nested_folder_with_empty_dirs_and_verifies_on_receiver() {
        let base = std::env::temp_dir().join(format!(
            "fluxdesk_tree_test_{}",
            uuid::Uuid::new_v4().simple()
        ));
        let src_root = base.join("src");
        let app_dir = src_root.join("Sample.app");
        let empty_dir = app_dir.join("Contents/Empty");
        let bin_dir = app_dir.join("Contents/MacOS");
        std::fs::create_dir_all(&empty_dir).unwrap();
        std::fs::create_dir_all(&bin_dir).unwrap();

        let bin_file = bin_dir.join("runner");
        let bin_bytes: Vec<u8> = (0..(600 * 1024)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&bin_file, &bin_bytes).unwrap();
        apply_executable_bit(&bin_file, true);

        let extra_file = src_root.join("readme.txt");
        std::fs::write(&extra_file, b"hello folder sync").unwrap();

        let tree = scan_clipboard_tree(&[app_dir.clone(), extra_file.clone()], "mac".to_string())
            .expect("scan tree");
        assert_eq!(tree.top_level_names, vec!["Sample.app", "readme.txt"]);
        assert!(tree.dirs.contains(&"Sample.app/Contents/Empty".to_string()));
        assert_eq!(tree.files.len(), 2);

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sent_hash = stream_clipboard_tree(
            "sess-1".to_string(),
            42,
            tree,
            ClipboardStreamDest::Fallback(tx),
        )
        .await
        .expect("stream tree");
        let mut msgs = Vec::new();
        while let Ok(m) = rx.try_recv() {
            msgs.push(m);
        }

        let rx_staging = base.join("rx_staging");
        let sink = ClipboardSink::with_enabled(Arc::new(AtomicBool::new(true)));
        let mut receiver = ClipboardTreeReceiver::with_staging_root(sink, rx_staging.clone());
        // Feed Begin..FileEnd through receiver, then verify directory commit manually without
        // mutating the host macOS pasteboard during cargo test.
        let end_msg = msgs.pop().unwrap();
        for m in msgs {
            assert!(receiver.handle_message(m).await);
        }
        // Disable OS clipboard apply right before End to avoid mutating the developer's pasteboard,
        // or inspect active batch verification directly:
        let active = receiver.active.as_ref().expect("active batch");
        assert_eq!(active.top_level_names, vec!["Sample.app", "readme.txt"]);
        assert_eq!(
            hex::encode(active.batch_hasher.clone().finalize()),
            sent_hash
        );
        assert!(active.temp_dir.join("Sample.app/Contents/Empty").is_dir());
        assert_eq!(
            std::fs::read(active.temp_dir.join("Sample.app/Contents/MacOS/runner")).unwrap(),
            bin_bytes
        );
        assert_eq!(
            std::fs::read(active.temp_dir.join("readme.txt")).unwrap(),
            b"hello folder sync"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(active.temp_dir.join("Sample.app/Contents/MacOS/runner"))
                .unwrap()
                .permissions()
                .mode();
            assert_ne!(mode & 0o111, 0, "executable bit must be preserved");
        }
        assert!(matches!(
            end_msg,
            ControlMessage::ClipboardBatchEnd { batch_id: 42, ref batch_hash } if batch_hash == &sent_hash
        ));

        drop(receiver);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn quota_pruning_enforces_byte_budget_while_preserving_keep_and_inprogress() {
        let base = std::env::temp_dir().join(format!(
            "fluxdesk_prune_test_{}",
            uuid::Uuid::new_v4().simple()
        ));
        let d_old = base.join("aaaa1111");
        let d_mid = base.join("bbbb2222");
        let d_keep = base.join("cccc3333");
        let d_inprog = base.join(".inprogress_99");
        for d in [&d_old, &d_mid, &d_keep, &d_inprog] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(d_old.join("a.bin"), vec![1u8; 400]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(d_mid.join("b.bin"), vec![2u8; 400]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(d_keep.join("c.bin"), vec![3u8; 400]).unwrap();
        std::fs::write(d_inprog.join("d.bin"), vec![4u8; 400]).unwrap();

        prune_staged_batches_with_quota(&base, "cccc3333", 8, 900);
        assert!(!d_old.exists(), "oldest batch should be pruned to meet byte quota");
        assert!(d_mid.exists(), "newer batch fitting in 900B quota should remain");
        assert!(d_keep.exists(), "keep batch must never be pruned");
        assert!(d_inprog.exists(), "in-progress streaming batch must never be pruned");

        let _ = std::fs::remove_dir_all(&base);
    }
}
