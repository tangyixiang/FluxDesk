#[cfg(any(target_os = "windows", test))]
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Result, bail};
use fluxdesk_platform::LOG_TRANSFER;
#[cfg(any(target_os = "windows", test))]
use fluxdesk_proto::ClipboardFileEntry;
use fluxdesk_proto::ClipboardPayload;
use serde::{Deserialize, Serialize};
#[cfg(any(target_os = "windows", test))]
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
#[cfg(any(target_os = "windows", test))]
use tracing::info;
use tracing::warn;

#[cfg(any(target_os = "windows", test))]
use super::clipboard::{compute_files_batch_hash, sanitize_file_name, unique_staged_name};
use super::clipboard::{
    MAX_CLIPBOARD_FILE_COUNT, MAX_CLIPBOARD_FILES_TOTAL_BYTES, MAX_CLIPBOARD_IMAGE_BYTES,
    prune_old_staged_batches, stage_clipboard_files_into, staged_batch_dir_name,
    warn_clipboard_throttled,
};
use super::clipboard_tree::ClipboardOutbound;
#[cfg(any(target_os = "windows", test))]
use super::clipboard_tree::scan_staged_root;

const MAX_CLIPBOARD_IPC_FRAME_BYTES: usize = 4 * 1024 * 1024;
const MAX_CLIPBOARD_TEXT_IPC_BYTES: usize = 2 * 1024 * 1024;

/// Reference to a clipboard file staged on local NTFS for zero-copy IPC handoff between
/// the interactive user-token clipboard agent and the `LocalSystem` host worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedClipboardFileRef {
    pub file_name: String,
    pub path: PathBuf,
    pub sha256: String,
}

/// Messages sent from the interactive user-token clipboard agent to `FluxDeskHostWorker`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ClipboardAgentToHost {
    Hello {
        pid: u32,
    },
    LocalText {
        content: String,
        sha256: String,
    },
    LocalPngImage {
        path: PathBuf,
        sha256: String,
    },
    LocalFiles {
        batch_hash: String,
        files: Vec<StagedClipboardFileRef>,
    },
    LocalStagedRoot {
        batch_hash: String,
        staged_dir: PathBuf,
        top_level_names: Vec<String>,
        total_bytes: u64,
    },
}

/// Messages sent from `FluxDeskHostWorker` to the interactive user-token clipboard agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ClipboardHostToAgent {
    SetSyncEnabled {
        enabled: bool,
    },
    ApplyText {
        content: String,
        sha256: String,
    },
    ApplyPngImage {
        path: PathBuf,
        sha256: String,
    },
    ApplyFiles {
        batch_hash: String,
        files: Vec<StagedClipboardFileRef>,
    },
    ApplyStagedRoot {
        batch_hash: String,
        handoff_dir: PathBuf,
        top_level_names: Vec<String>,
        total_bytes: u64,
    },
}

pub async fn write_ipc_msg<W, T>(writer: &mut W, msg: &T) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = serde_json::to_vec(msg)?;
    if payload.len() > MAX_CLIPBOARD_IPC_FRAME_BYTES {
        bail!(
            "clipboard IPC payload {} exceeds max {}",
            payload.len(),
            MAX_CLIPBOARD_IPC_FRAME_BYTES
        );
    }
    let len = payload.len() as u32;
    writer.write_all(&len.to_le_bytes()).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_ipc_msg<R, T>(reader: &mut R) -> Result<T>
where
    R: AsyncRead + Unpin,
    T: serde::de::DeserializeOwned,
{
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_CLIPBOARD_IPC_FRAME_BYTES {
        bail!("invalid clipboard IPC frame length: {len}");
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    Ok(serde_json::from_slice(&payload)?)
}

pub(crate) fn host_incoming_handoff_root() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Ok(paths) = fluxdesk_platform::FluxDeskPaths::discover() {
            return paths.transfers_dir.join("clipboard_in");
        }
    }
    std::env::temp_dir().join("fluxdesk_clipboard_in")
}

#[cfg(any(target_os = "windows", test))]
fn load_staged_files_for_host(
    refs: &[StagedClipboardFileRef],
) -> Result<(Vec<ClipboardFileEntry>, String)> {
    if refs.is_empty() {
        bail!("empty clipboard file batch from agent");
    }
    if refs.len() > MAX_CLIPBOARD_FILE_COUNT {
        bail!(
            "clipboard file count {} exceeds max {}",
            refs.len(),
            MAX_CLIPBOARD_FILE_COUNT
        );
    }
    let mut total_bytes = 0usize;
    let mut entries = Vec::with_capacity(refs.len());
    let mut used_names = HashSet::with_capacity(refs.len());
    for item in refs {
        let meta = std::fs::metadata(&item.path)?;
        if !meta.is_file() {
            continue;
        }
        let len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
        if total_bytes.saturating_add(len) > MAX_CLIPBOARD_FILES_TOTAL_BYTES {
            bail!(
                "staged clipboard file batch exceeded {} bytes limit",
                MAX_CLIPBOARD_FILES_TOTAL_BYTES
            );
        }
        let bytes = std::fs::read(&item.path)?;
        if total_bytes.saturating_add(bytes.len()) > MAX_CLIPBOARD_FILES_TOTAL_BYTES {
            bail!(
                "staged clipboard file batch exceeded {} bytes limit",
                MAX_CLIPBOARD_FILES_TOTAL_BYTES
            );
        }
        let actual_sha = hex::encode(Sha256::digest(&bytes));
        if !actual_sha.eq_ignore_ascii_case(&item.sha256) {
            warn!(
                target: LOG_TRANSFER,
                "skipping staged clipboard file {} due to SHA256 mismatch",
                item.file_name
            );
            continue;
        }
        total_bytes += bytes.len();
        let safe_name = sanitize_file_name(&item.file_name);
        let unique_name = unique_staged_name(&mut used_names, &safe_name);
        entries.push(ClipboardFileEntry {
            file_name: unique_name,
            bytes,
            sha256: actual_sha,
        });
    }
    if entries.is_empty() {
        bail!("no readable staged clipboard files remained");
    }
    let batch_hash = compute_files_batch_hash(&entries);
    Ok((entries, batch_hash))
}

#[allow(dead_code)]
struct ActiveSessionHook {
    id: u64,
    origin_device_id: String,
    outgoing_tx: mpsc::UnboundedSender<ClipboardOutbound>,
    last_hash: Arc<Mutex<Option<String>>>,
    enabled: Arc<AtomicBool>,
}

struct BridgeState {
    next_session_id: u64,
    agent_tx: Option<mpsc::UnboundedSender<ClipboardHostToAgent>>,
    active_session: Option<ActiveSessionHook>,
}

/// Host-side bridge inside `LocalSystem` `FluxDeskHostWorker` that relays clipboard events to/from
/// the interactive user-token `FluxDeskClipboardAgent` over `\\.\pipe\FluxDeskClipboardIpc`.
pub struct WindowsClipboardBridge {
    state: Arc<Mutex<BridgeState>>,
    #[cfg(target_os = "windows")]
    server_started: AtomicBool,
}

impl Default for WindowsClipboardBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsClipboardBridge {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(BridgeState {
                next_session_id: 1,
                agent_tx: None,
                active_session: None,
            })),
            #[cfg(target_os = "windows")]
            server_started: AtomicBool::new(false),
        }
    }

    pub fn global() -> &'static Self {
        static BRIDGE: OnceLock<WindowsClipboardBridge> = OnceLock::new();
        BRIDGE.get_or_init(WindowsClipboardBridge::new)
    }

    /// Ensure the Windows Named Pipe IPC server is listening when running under `LocalSystem`.
    pub fn ensure_server_started(&self) {
        #[cfg(target_os = "windows")]
        {
            if !fluxdesk_platform::is_running_as_system() {
                return;
            }
            if self
                .server_started
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return;
            }
            let state = Arc::clone(&self.state);
            tokio::spawn(async move {
                windows_server::run_clipboard_ipc_server(state).await;
            });
        }
    }

    /// Attach an active incoming remote-control session to the user-token clipboard bridge.
    pub fn attach_session(
        &self,
        origin_device_id: String,
        outgoing_tx: mpsc::UnboundedSender<ClipboardOutbound>,
        last_hash: Arc<Mutex<Option<String>>>,
        enabled: Arc<AtomicBool>,
    ) -> HostClipboardBridgeGuard {
        self.ensure_server_started();
        let initial_enabled = enabled.load(Ordering::Relaxed);
        let session_id = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let id = guard.next_session_id;
            guard.next_session_id = guard.next_session_id.wrapping_add(1).max(1);
            guard.active_session = Some(ActiveSessionHook {
                id,
                origin_device_id,
                outgoing_tx,
                last_hash,
                enabled: Arc::clone(&enabled),
            });
            if let Some(ref tx) = guard.agent_tx {
                let _ = tx.send(ClipboardHostToAgent::SetSyncEnabled {
                    enabled: initial_enabled,
                });
            }
            id
        };
        HostClipboardBridgeGuard {
            state: Arc::clone(&self.state),
            session_id,
            enabled,
        }
    }

    /// Notify the connected user-token clipboard agent when clipboard sync is toggled mid-session.
    pub fn notify_sync_enabled(&self, enabled: bool) {
        if let Ok(guard) = self.state.lock() {
            if let Some(ref tx) = guard.agent_tx {
                let _ = tx.send(ClipboardHostToAgent::SetSyncEnabled { enabled });
            }
        }
    }

    /// Stage an incoming remote clipboard payload and dispatch it to the connected user-token agent.
    pub fn apply_incoming_in_background(
        &self,
        payload: ClipboardPayload,
        last_hash: Arc<Mutex<Option<String>>>,
        enabled: Arc<AtomicBool>,
    ) {
        let state = Arc::clone(&self.state);
        tokio::task::spawn_blocking(move || {
            dispatch_incoming_to_agent(&state, payload, &last_hash, &enabled);
        });
    }

    /// Dispatch a streamed incoming directory tree handoff directory to the user-token agent so
    /// it can materialize the tree under `%LOCALAPPDATA%` and publish top-level `CF_HDROP` paths.
    pub fn apply_staged_root_in_background(
        &self,
        batch_hash: String,
        handoff_dir: PathBuf,
        top_level_names: Vec<String>,
        total_bytes: u64,
        last_hash: Arc<Mutex<Option<String>>>,
        enabled: Arc<AtomicBool>,
    ) {
        if !enabled.load(Ordering::Relaxed) {
            return;
        }
        let agent_tx = self.state.lock().ok().and_then(|g| g.agent_tx.clone());
        let Some(agent_tx) = agent_tx else {
            warn_clipboard_throttled(
                "Windows user-token clipboard agent is not connected; skipping incoming clipboard folder apply",
            );
            return;
        };
        if last_hash
            .lock()
            .ok()
            .is_some_and(|g| g.as_deref() == Some(batch_hash.as_str()))
        {
            return;
        }
        let prev = last_hash.lock().ok().and_then(|mut g| g.replace(batch_hash.clone()));
        let cmd = ClipboardHostToAgent::ApplyStagedRoot {
            batch_hash,
            handoff_dir,
            top_level_names,
            total_bytes,
        };
        if agent_tx.send(cmd).is_err() {
            if let Ok(mut g) = last_hash.lock() {
                *g = prev;
            }
            warn_clipboard_throttled(
                "failed to dispatch incoming clipboard folder to Windows user-token agent (disconnected)",
            );
        }
    }
}

pub struct HostClipboardBridgeGuard {
    state: Arc<Mutex<BridgeState>>,
    session_id: u64,
    enabled: Arc<AtomicBool>,
}

impl HostClipboardBridgeGuard {
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
        if let Ok(guard) = self.state.lock() {
            if guard
                .active_session
                .as_ref()
                .is_some_and(|s| s.id == self.session_id)
            {
                if let Some(ref tx) = guard.agent_tx {
                    let _ = tx.send(ClipboardHostToAgent::SetSyncEnabled { enabled });
                }
            }
        }
    }
}

impl Drop for HostClipboardBridgeGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.lock() {
            if guard
                .active_session
                .as_ref()
                .is_some_and(|s| s.id == self.session_id)
            {
                guard.active_session = None;
                if let Some(ref tx) = guard.agent_tx {
                    let _ = tx.send(ClipboardHostToAgent::SetSyncEnabled { enabled: false });
                }
            }
        }
    }
}

fn dispatch_incoming_to_agent(
    state: &Arc<Mutex<BridgeState>>,
    payload: ClipboardPayload,
    last_hash: &Arc<Mutex<Option<String>>>,
    enabled: &Arc<AtomicBool>,
) {
    if !enabled.load(Ordering::Relaxed) {
        return;
    }
    let agent_tx = state
        .lock()
        .ok()
        .and_then(|g| g.agent_tx.clone());
    let Some(agent_tx) = agent_tx else {
        warn_clipboard_throttled(
            "Windows user-token clipboard agent is not connected; skipping incoming clipboard apply",
        );
        return;
    };

    let sha256 = match &payload {
        ClipboardPayload::Text { sha256, .. }
        | ClipboardPayload::PngImage { sha256, .. }
        | ClipboardPayload::Files { sha256, .. } => sha256.clone(),
    };
    if last_hash
        .lock()
        .ok()
        .is_some_and(|g| g.as_deref() == Some(sha256.as_str()))
    {
        return;
    }

    let cmd = match payload {
        ClipboardPayload::Text {
            content, sha256, ..
        } => {
            if content.len() > MAX_CLIPBOARD_TEXT_IPC_BYTES {
                warn!(
                    target: LOG_TRANSFER,
                    "dropping incoming clipboard text ({} bytes exceeds IPC limit {})",
                    content.len(),
                    MAX_CLIPBOARD_TEXT_IPC_BYTES
                );
                return;
            }
            ClipboardHostToAgent::ApplyText { content, sha256 }
        }
        ClipboardPayload::PngImage { bytes, sha256, .. } => {
            if bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                return;
            }
            let root = host_incoming_handoff_root();
            let dir_name = format!("img_{}", staged_batch_dir_name(&sha256));
            let batch_dir = root.join(&dir_name);
            if let Err(err) = std::fs::create_dir_all(&batch_dir) {
                warn!(
                    target: LOG_TRANSFER,
                    "failed to prepare incoming clipboard image handoff dir: {err}"
                );
                return;
            }
            let dest = batch_dir.join("clipboard.png");
            if let Err(err) = std::fs::write(&dest, &bytes) {
                warn!(
                    target: LOG_TRANSFER,
                    "failed to write incoming clipboard image handoff file: {err}"
                );
                return;
            }
            prune_old_staged_batches(&root, &dir_name);
            ClipboardHostToAgent::ApplyPngImage { path: dest, sha256 }
        }
        ClipboardPayload::Files { files, sha256, .. } => {
            if files.is_empty() || files.len() > MAX_CLIPBOARD_FILE_COUNT {
                return;
            }
            let total_bytes: usize = files.iter().map(|f| f.bytes.len()).sum();
            if total_bytes > MAX_CLIPBOARD_FILES_TOTAL_BYTES {
                return;
            }
            let root = host_incoming_handoff_root();
            let staged = match stage_clipboard_files_into(&root, &files, &sha256) {
                Ok(paths) if !paths.is_empty() => paths,
                Ok(_) => return,
                Err(err) => {
                    warn!(
                        target: LOG_TRANSFER,
                        "failed to stage incoming clipboard files for agent handoff: {err}"
                    );
                    return;
                }
            };
            let refs = staged
                .into_iter()
                .zip(files.iter())
                .map(|(path, entry)| StagedClipboardFileRef {
                    file_name: entry.file_name.clone(),
                    path,
                    sha256: entry.sha256.clone(),
                })
                .collect();
            ClipboardHostToAgent::ApplyFiles {
                batch_hash: sha256.clone(),
                files: refs,
            }
        }
    };

    let prev = last_hash.lock().ok().and_then(|mut g| g.replace(sha256));
    if agent_tx.send(cmd).is_err() {
        if let Ok(mut g) = last_hash.lock() {
            *g = prev;
        }
        warn_clipboard_throttled(
            "failed to dispatch incoming clipboard payload to Windows user-token agent (disconnected)",
        );
    }
}

#[cfg(any(target_os = "windows", test))]
async fn handle_agent_message(state: &Arc<Mutex<BridgeState>>, msg: ClipboardAgentToHost) {
    match msg {
        ClipboardAgentToHost::Hello { pid } => {
            info!(
                target: LOG_TRANSFER,
                "Windows user-token clipboard agent connected (pid={pid})"
            );
        }
        ClipboardAgentToHost::LocalText { content, sha256 } => {
            let target = snapshot_enabled_session(state);
            let Some((origin, tx, last_hash)) = target else {
                return;
            };
            if should_dedup_and_record(&last_hash, &sha256) {
                return;
            }
            let _ = tx.send(ClipboardOutbound::Legacy(ClipboardPayload::Text {
                content,
                sha256,
                origin_device_id: origin,
            }));
        }
        ClipboardAgentToHost::LocalPngImage { path, sha256 } => {
            let target = snapshot_enabled_session(state);
            let Some((origin, tx, last_hash)) = target else {
                return;
            };
            if last_hash
                .lock()
                .ok()
                .is_some_and(|g| g.as_deref() == Some(sha256.as_str()))
            {
                return;
            }
            let read_res = tokio::task::spawn_blocking(move || std::fs::read(&path)).await;
            let Ok(Ok(bytes)) = read_res else {
                warn!(
                    target: LOG_TRANSFER,
                    "failed to read staged clipboard PNG from user agent"
                );
                return;
            };
            if bytes.is_empty() || bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                return;
            }
            if should_dedup_and_record(&last_hash, &sha256) {
                return;
            }
            let _ = tx.send(ClipboardOutbound::Legacy(ClipboardPayload::PngImage {
                bytes,
                sha256,
                origin_device_id: origin,
            }));
        }
        ClipboardAgentToHost::LocalFiles { batch_hash, files } => {
            let target = snapshot_enabled_session(state);
            let Some((origin, tx, last_hash)) = target else {
                return;
            };
            if last_hash
                .lock()
                .ok()
                .is_some_and(|g| g.as_deref() == Some(batch_hash.as_str()))
            {
                return;
            }
            let loaded =
                tokio::task::spawn_blocking(move || load_staged_files_for_host(&files)).await;
            let Ok(Ok((entries, verified_batch_hash))) = loaded else {
                warn!(
                    target: LOG_TRANSFER,
                    "failed to load staged clipboard files from user agent"
                );
                return;
            };
            let total_bytes: usize = entries.iter().map(|e| e.bytes.len()).sum();
            if should_dedup_and_record(&last_hash, &verified_batch_hash) {
                return;
            }
            info!(
                target: LOG_TRANSFER,
                "bridged {} user clipboard file(s) ({} bytes) from user-token agent",
                entries.len(),
                total_bytes
            );
            let _ = tx.send(ClipboardOutbound::Legacy(ClipboardPayload::Files {
                files: entries,
                sha256: verified_batch_hash,
                origin_device_id: origin,
            }));
        }
        ClipboardAgentToHost::LocalStagedRoot {
            batch_hash,
            staged_dir,
            top_level_names,
            total_bytes,
        } => {
            let target = snapshot_enabled_session(state);
            let Some((origin, tx, last_hash)) = target else {
                return;
            };
            if last_hash
                .lock()
                .ok()
                .is_some_and(|g| g.as_deref() == Some(batch_hash.as_str()))
            {
                return;
            }
            let origin_scan = origin.clone();
            let scanned = tokio::task::spawn_blocking(move || {
                scan_staged_root(&staged_dir, &top_level_names, origin_scan)
            })
            .await;
            let Ok(Ok(tree)) = scanned else {
                warn!(
                    target: LOG_TRANSFER,
                    "failed to scan staged clipboard tree from user agent"
                );
                return;
            };
            if should_dedup_and_record(&last_hash, &batch_hash) {
                return;
            }
            info!(
                target: LOG_TRANSFER,
                "bridged user clipboard tree ({} top-level, {} dirs, {} files, {} bytes) from user-token agent",
                tree.top_level_names.len(),
                tree.dirs.len(),
                tree.files.len(),
                total_bytes
            );
            let _ = tx.send(ClipboardOutbound::Tree(tree));
        }
    }
}

#[cfg(any(target_os = "windows", test))]
fn snapshot_enabled_session(
    state: &Arc<Mutex<BridgeState>>,
) -> Option<(
    String,
    mpsc::UnboundedSender<ClipboardOutbound>,
    Arc<Mutex<Option<String>>>,
)> {
    let guard = state.lock().ok()?;
    let sess = guard.active_session.as_ref()?;
    if !sess.enabled.load(Ordering::Relaxed) {
        return None;
    }
    Some((
        sess.origin_device_id.clone(),
        sess.outgoing_tx.clone(),
        Arc::clone(&sess.last_hash),
    ))
}

#[cfg(any(target_os = "windows", test))]
fn should_dedup_and_record(last_hash: &Arc<Mutex<Option<String>>>, sha256: &str) -> bool {
    let Ok(mut guard) = last_hash.lock() else {
        return false;
    };
    if guard.as_deref() == Some(sha256) {
        return true;
    }
    *guard = Some(sha256.to_string());
    false
}

/// Serve a single connected clipboard agent transport stream (split out so tests can exercise the
/// exact bridge protocol over in-memory duplex streams on non-Windows hosts as well).
#[cfg(any(target_os = "windows", test))]
async fn serve_agent_connection<S>(state: Arc<Mutex<BridgeState>>, stream: S)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut rd, mut wr) = tokio::io::split(stream);
    let (agent_tx, mut agent_rx) = mpsc::unbounded_channel::<ClipboardHostToAgent>();
    let my_tx = agent_tx.clone();

    {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let initial_enabled = guard
            .active_session
            .as_ref()
            .is_some_and(|s| s.enabled.load(Ordering::Relaxed));
        guard.agent_tx = Some(agent_tx);
        let _ = my_tx.send(ClipboardHostToAgent::SetSyncEnabled {
            enabled: initial_enabled,
        });
    }

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = agent_rx.recv().await {
            if write_ipc_msg(&mut wr, &msg).await.is_err() {
                break;
            }
        }
    });

    while let Ok(msg) = read_ipc_msg::<_, ClipboardAgentToHost>(&mut rd).await {
        handle_agent_message(&state, msg).await;
    }

    writer_task.abort();
    if let Ok(mut guard) = state.lock() {
        if guard
            .agent_tx
            .as_ref()
            .is_some_and(|cur| cur.same_channel(&my_tx))
        {
            guard.agent_tx = None;
        }
    }
}

#[cfg(target_os = "windows")]
mod windows_server {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use fluxdesk_platform::{
        CLIPBOARD_AGENT_IPC_PIPE_NAME, LOG_TRANSFER, verify_named_pipe_peer,
        with_ipc_pipe_security_attributes,
    };
    use tokio::net::windows::named_pipe::{PipeMode, ServerOptions};
    use tracing::{info, warn};

    use super::{BridgeState, serve_agent_connection};

    pub async fn run_clipboard_ipc_server(state: Arc<Mutex<BridgeState>>) {
        let Ok(service_exe) = std::env::current_exe() else {
            warn!(
                target: LOG_TRANSFER,
                "failed to resolve current_exe for Windows clipboard IPC server"
            );
            return;
        };
        info!(
            target: LOG_TRANSFER,
            "hardened clipboard IPC listening on {CLIPBOARD_AGENT_IPC_PIPE_NAME}"
        );

        loop {
            let server = with_ipc_pipe_security_attributes(true, |sa| {
                let mut opts = ServerOptions::new();
                opts.pipe_mode(PipeMode::Byte)
                    .reject_remote_clients(true)
                    .in_buffer_size(65_536)
                    .out_buffer_size(65_536);
                let pipe = unsafe {
                    opts.create_with_security_attributes_raw(CLIPBOARD_AGENT_IPC_PIPE_NAME, sa)
                }?;
                Ok(pipe)
            });

            let server = match server {
                Ok(s) => s,
                Err(err) => {
                    warn!(
                        target: LOG_TRANSFER,
                        "failed to create clipboard IPC pipe {CLIPBOARD_AGENT_IPC_PIPE_NAME}: {err:#}"
                    );
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    continue;
                }
            };

            if let Err(err) = server.connect().await {
                warn!(
                    target: LOG_TRANSFER,
                    "clipboard IPC pipe accept failed: {err:#}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }

            let raw_handle = server.as_raw_handle() as *mut c_void;
            if let Err(reason) = verify_named_pipe_peer(raw_handle, &service_exe) {
                warn!(
                    target: LOG_TRANSFER,
                    "rejected untrusted clipboard IPC peer: {reason:#}"
                );
                continue;
            }

            let conn_state = Arc::clone(&state);
            tokio::spawn(async move {
                serve_agent_connection(conn_state, server).await;
                info!(
                    target: LOG_TRANSFER,
                    "Windows user-token clipboard agent disconnected"
                );
            });
        }
    }
}

/// Interactive Windows user-token clipboard agent entrypoint (`fluxdesk-gpui.exe --clipboard-agent`).
/// Runs inside the logged-in user's desktop session with a dedicated OLE STA clipboard listener
/// (`AddClipboardFormatListener` + `OleGetClipboard(IDataObject)` + `CF_HDROP`), communicating
/// with `LocalSystem` `FluxDeskHostWorker` over `\\.\pipe\FluxDeskClipboardIpc`.
pub async fn run_windows_clipboard_agent() -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        windows_agent::run().await
    }
    #[cfg(not(target_os = "windows"))]
    {
        bail!("Windows clipboard agent is only supported on Windows")
    }
}

#[cfg(target_os = "windows")]
mod windows_agent {
    use std::borrow::Cow;
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::Result;
    use fluxdesk_platform::{
        CLIPBOARD_AGENT_IPC_PIPE_NAME, FluxDeskPaths, LOG_TRANSFER, WindowsClipboardStaRunner,
        read_windows_clipboard_files, set_windows_clipboard_files,
        windows_clipboard_format_summary, windows_clipboard_sequence_number,
    };
    use sha2::{Digest, Sha256};
    use tokio::net::windows::named_pipe::ClientOptions;
    use tokio::sync::{Notify, mpsc};
    use tracing::{info, warn};

    use super::{
        ClipboardAgentToHost, ClipboardHostToAgent, MAX_CLIPBOARD_TEXT_IPC_BYTES,
        StagedClipboardFileRef, read_ipc_msg, write_ipc_msg,
    };
    use crate::control::clipboard::{
        MAX_CLIPBOARD_FILE_COUNT, MAX_CLIPBOARD_FILES_TOTAL_BYTES, MAX_CLIPBOARD_IMAGE_BYTES,
        MAX_STAGED_CLIPBOARD_BATCHES, compute_file_list_meta_sig,
        compute_files_batch_hash_from_meta, decode_png_to_rgba, encode_rgba_to_png,
        prune_old_staged_batches, sanitize_file_name, staged_batch_dir_name, unique_staged_name,
        warn_clipboard_throttled,
    };
    use crate::control::clipboard_tree::{
        LEGACY_INLINE_FILES_MAX_BYTES, MAX_STAGED_CLIPBOARD_BYTES, copy_staged_tree_recursive,
        prune_staged_batches_with_quota, scan_clipboard_tree, snapshot_tree_into_staging_root,
    };

    const CLIPBOARD_DEBOUNCE_MS: u32 = 50;

    fn user_clipboard_base_dir() -> PathBuf {
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(local_app_data).join("FluxDesk");
        }
        std::env::temp_dir().join("FluxDesk")
    }

    fn user_incoming_staging_root() -> PathBuf {
        user_clipboard_base_dir().join("clipboard")
    }

    fn user_outgoing_staging_root() -> PathBuf {
        user_clipboard_base_dir().join("clipboard_out")
    }

    fn is_in_any_fluxdesk_staging_dir(paths: &[PathBuf]) -> bool {
        if paths.is_empty() {
            return false;
        }
        let mut roots = vec![user_incoming_staging_root(), user_outgoing_staging_root()];
        if let Ok(shared) = FluxDeskPaths::discover() {
            roots.push(shared.transfers_dir.join("clipboard"));
            roots.push(shared.transfers_dir.join("clipboard_in"));
        }
        let canonical_roots: Vec<PathBuf> = roots
            .into_iter()
            .map(|r| std::fs::canonicalize(&r).unwrap_or(r))
            .collect();
        paths.iter().all(|p| {
            let canonical_p = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
            canonical_roots.iter().any(|root| canonical_p.starts_with(root))
        })
    }

    #[derive(Default)]
    struct LocalPollState {
        last_hash: Option<String>,
        last_file_meta_sig: Option<String>,
        last_win_seq: Option<u32>,
    }

    enum AgentCaptureResult {
        None,
        RetryLater,
        Msg(ClipboardAgentToHost, String),
    }

    fn snapshot_user_clipboard_on_sta(
        prev_hash: Option<String>,
        prev_file_meta_sig: Option<String>,
        prev_win_seq: Option<u32>,
    ) -> (AgentCaptureResult, Option<String>, Option<u32>) {
        let seq = windows_clipboard_sequence_number();
        let next_seq = if seq == 0 { None } else { Some(seq) };
        if seq != 0 && prev_win_seq == Some(seq) {
            return (AgentCaptureResult::None, prev_file_meta_sig, Some(seq));
        }

        // 1. Files & folders first (Win32 CF_HDROP + COM OleGetClipboard(IDataObject) fallback on STA).
        match read_windows_clipboard_files() {
            Ok(Some(file_paths)) if !file_paths.is_empty() => {
                let meta_sig = compute_file_list_meta_sig(&file_paths);
                if prev_file_meta_sig.as_deref() == Some(meta_sig.as_str()) {
                    return (AgentCaptureResult::None, Some(meta_sig), next_seq);
                }
                if is_in_any_fluxdesk_staging_dir(&file_paths) {
                    return (AgentCaptureResult::None, Some(meta_sig), next_seq);
                }
                let Some(tree) = scan_clipboard_tree(&file_paths, "host".to_string()) else {
                    return (AgentCaptureResult::None, Some(meta_sig), next_seq);
                };

                // Keep legacy flat file staging for small regular-file-only batches; stream folders
                // and larger batches via LocalStagedRoot directory handoff.
                if !tree.has_dirs()
                    && tree.total_bytes <= LEGACY_INLINE_FILES_MAX_BYTES
                    && tree.files.len() <= MAX_CLIPBOARD_FILE_COUNT
                {
                    match stage_outgoing_user_files(&file_paths) {
                        Some((batch_hash, refs, total_bytes)) => {
                            if prev_hash.as_deref() == Some(batch_hash.as_str()) {
                                return (AgentCaptureResult::None, Some(meta_sig), next_seq);
                            }
                            info!(
                                target: LOG_TRANSFER,
                                "user clipboard agent captured {} file(s) ({} bytes) for sync",
                                refs.len(),
                                total_bytes
                            );
                            return (
                                AgentCaptureResult::Msg(
                                    ClipboardAgentToHost::LocalFiles {
                                        batch_hash: batch_hash.clone(),
                                        files: refs,
                                    },
                                    batch_hash,
                                ),
                                Some(meta_sig),
                                next_seq,
                            );
                        }
                        None => return (AgentCaptureResult::None, Some(meta_sig), next_seq),
                    }
                }

                match snapshot_tree_into_staging_root(&tree, &user_outgoing_staging_root()) {
                    Ok((staged_dir, batch_hash, total_bytes)) => {
                        if prev_hash.as_deref() == Some(batch_hash.as_str()) {
                            return (AgentCaptureResult::None, Some(meta_sig), next_seq);
                        }
                        info!(
                            target: LOG_TRANSFER,
                            "user clipboard agent captured tree ({} top-level, {} dirs, {} files, {} bytes) for sync",
                            tree.top_level_names.len(),
                            tree.dirs.len(),
                            tree.files.len(),
                            total_bytes
                        );
                        return (
                            AgentCaptureResult::Msg(
                                ClipboardAgentToHost::LocalStagedRoot {
                                    batch_hash: batch_hash.clone(),
                                    staged_dir,
                                    top_level_names: tree.top_level_names,
                                    total_bytes,
                                },
                                batch_hash,
                            ),
                            Some(meta_sig),
                            next_seq,
                        );
                    }
                    Err(err) => {
                        warn!(
                            target: LOG_TRANSFER,
                            "user clipboard agent failed snapshotting clipboard tree: {err:#}"
                        );
                        return (AgentCaptureResult::None, Some(meta_sig), next_seq);
                    }
                }
            }
            Ok(_) => {}
            Err(err) => {
                warn_clipboard_throttled(format!(
                    "user clipboard agent failed to read clipboard files: {err:#}"
                ));
                return (AgentCaptureResult::RetryLater, prev_file_meta_sig, prev_win_seq);
            }
        }

        // 2. Text & Image via arboard (running cleanly inside the interactive user session).
        let mut cb = match arboard::Clipboard::new() {
            Ok(cb) => cb,
            Err(err) => {
                warn_clipboard_throttled(format!(
                    "user clipboard agent failed to open clipboard: {err}"
                ));
                return (AgentCaptureResult::RetryLater, prev_file_meta_sig, prev_win_seq);
            }
        };

        match cb.get_text() {
            Ok(content) => {
                if content.len() > MAX_CLIPBOARD_TEXT_IPC_BYTES {
                    return (AgentCaptureResult::None, None, next_seq);
                }
                let sha = hex::encode(Sha256::digest(content.as_bytes()));
                if prev_hash.as_deref() == Some(sha.as_str()) {
                    return (AgentCaptureResult::None, None, next_seq);
                }
                return (
                    AgentCaptureResult::Msg(
                        ClipboardAgentToHost::LocalText {
                            content,
                            sha256: sha.clone(),
                        },
                        sha,
                    ),
                    None,
                    next_seq,
                );
            }
            Err(arboard::Error::ContentNotAvailable) => {}
            Err(arboard::Error::ClipboardOccupied) => {
                return (AgentCaptureResult::RetryLater, prev_file_meta_sig, prev_win_seq);
            }
            Err(err) => {
                warn_clipboard_throttled(format!(
                    "user clipboard agent failed to read text: {err}"
                ));
            }
        }

        match cb.get_image() {
            Ok(img) => {
                if img.width == 0 || img.height == 0 || img.bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                    return (AgentCaptureResult::None, None, next_seq);
                }
                let rgba_hash = hex::encode(Sha256::digest(img.bytes.as_ref()));
                if prev_hash.as_deref() == Some(rgba_hash.as_str()) {
                    return (AgentCaptureResult::None, None, next_seq);
                }
                let Ok(png) =
                    encode_rgba_to_png(img.width as u32, img.height as u32, img.bytes.as_ref())
                else {
                    return (AgentCaptureResult::None, None, next_seq);
                };
                if png.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                    return (AgentCaptureResult::None, None, next_seq);
                }
                let root = user_outgoing_staging_root();
                let dir_name = format!("img_{}", staged_batch_dir_name(&rgba_hash));
                let dir = root.join(&dir_name);
                if std::fs::create_dir_all(&dir).is_err() {
                    return (AgentCaptureResult::None, None, next_seq);
                }
                let path = dir.join("clipboard.png");
                if std::fs::write(&path, &png).is_err() {
                    return (AgentCaptureResult::None, None, next_seq);
                }
                prune_old_staged_batches(&root, &dir_name);
                (
                    AgentCaptureResult::Msg(
                        ClipboardAgentToHost::LocalPngImage {
                            path,
                            sha256: rgba_hash.clone(),
                        },
                        rgba_hash,
                    ),
                    None,
                    next_seq,
                )
            }
            Err(arboard::Error::ContentNotAvailable) => {
                if prev_win_seq.is_some() && prev_win_seq != next_seq {
                    info!(
                        target: LOG_TRANSFER,
                        "user clipboard agent seq {:?} -> {:?} had no CF_HDROP/text/image (formats: {})",
                        prev_win_seq,
                        next_seq,
                        windows_clipboard_format_summary()
                    );
                }
                (AgentCaptureResult::None, None, next_seq)
            }
            Err(arboard::Error::ClipboardOccupied) => {
                (AgentCaptureResult::RetryLater, prev_file_meta_sig, prev_win_seq)
            }
            Err(err) => {
                warn_clipboard_throttled(format!(
                    "user clipboard agent failed to read image: {err}"
                ));
                (AgentCaptureResult::None, None, next_seq)
            }
        }
    }

    fn stage_outgoing_user_files(
        paths: &[PathBuf],
    ) -> Option<(String, Vec<StagedClipboardFileRef>, usize)> {
        let mut total_bytes = 0usize;
        let mut used_names = HashSet::with_capacity(paths.len());
        let mut loaded: Vec<(String, Vec<u8>, String)> = Vec::with_capacity(paths.len());

        for path in paths {
            let meta = match std::fs::metadata(path) {
                Ok(m) => m,
                Err(err) => {
                    warn!(
                        target: LOG_TRANSFER,
                        "user clipboard agent skipping unreadable file {}: {err}",
                        path.display()
                    );
                    continue;
                }
            };
            if meta.is_dir() {
                warn!(
                    target: LOG_TRANSFER,
                    "user clipboard agent skipping directory {}: only regular files are synced",
                    path.display()
                );
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            let remaining = MAX_CLIPBOARD_FILES_TOTAL_BYTES.saturating_sub(total_bytes);
            let Ok(len) = usize::try_from(meta.len()) else {
                warn!(
                    target: LOG_TRANSFER,
                    "clipboard file batch exceeded {} bytes limit at {}; aborting batch",
                    MAX_CLIPBOARD_FILES_TOTAL_BYTES,
                    path.display()
                );
                return None;
            };
            if len > remaining {
                warn!(
                    target: LOG_TRANSFER,
                    "clipboard file batch exceeded {} bytes limit at {}; aborting batch",
                    MAX_CLIPBOARD_FILES_TOTAL_BYTES,
                    path.display()
                );
                return None;
            }
            let bytes = match std::fs::read(path) {
                Ok(b) if b.len() <= remaining => b,
                Ok(_) => return None,
                Err(err) => {
                    warn!(
                        target: LOG_TRANSFER,
                        "user clipboard agent failed reading {}: {err}",
                        path.display()
                    );
                    continue;
                }
            };
            total_bytes += bytes.len();
            let safe_name = sanitize_file_name(&path.to_string_lossy());
            let unique_name = unique_staged_name(&mut used_names, &safe_name);
            let sha256 = hex::encode(Sha256::digest(&bytes));
            loaded.push((unique_name, bytes, sha256));
        }

        if loaded.is_empty() {
            return None;
        }

        let batch_hash = compute_files_batch_hash_from_meta(
            loaded
                .iter()
                .map(|(name, _, sha)| (name.as_str(), sha.as_str())),
        );

        let root = user_outgoing_staging_root();
        let dir_name = staged_batch_dir_name(&batch_hash);
        let batch_dir = root.join(&dir_name);
        if let Err(err) = std::fs::create_dir_all(&batch_dir) {
            warn!(
                target: LOG_TRANSFER,
                "user clipboard agent failed creating outgoing staging dir: {err}"
            );
            return None;
        }

        let mut refs = Vec::with_capacity(loaded.len());
        for (name, bytes, sha256) in loaded {
            let dest = batch_dir.join(&name);
            if let Err(err) = std::fs::write(&dest, &bytes) {
                warn!(
                    target: LOG_TRANSFER,
                    "user clipboard agent failed writing outgoing staged file {}: {err}",
                    dest.display()
                );
                return None;
            }
            refs.push(StagedClipboardFileRef {
                file_name: name,
                path: dest,
                sha256,
            });
        }
        prune_old_staged_batches(&root, &dir_name);
        Some((batch_hash, refs, total_bytes))
    }

    fn apply_incoming_files_on_sta(
        batch_hash: &str,
        refs: &[StagedClipboardFileRef],
    ) -> Result<(Vec<PathBuf>, usize)> {
        let root = user_incoming_staging_root();
        let dir_name = staged_batch_dir_name(batch_hash);
        let batch_dir = root.join(&dir_name);
        std::fs::create_dir_all(&batch_dir)?;

        let mut staged = Vec::with_capacity(refs.len());
        let mut used_names = HashSet::with_capacity(refs.len());
        let mut total_bytes = 0usize;
        for item in refs {
            let bytes = std::fs::read(&item.path)?;
            let actual_sha = hex::encode(Sha256::digest(&bytes));
            if !actual_sha.eq_ignore_ascii_case(&item.sha256) {
                warn!(
                    target: LOG_TRANSFER,
                    "user clipboard agent skipping {} due to SHA256 mismatch",
                    item.file_name
                );
                continue;
            }
            let safe_name = sanitize_file_name(&item.file_name);
            let unique_name = unique_staged_name(&mut used_names, &safe_name);
            let dest = batch_dir.join(&unique_name);
            std::fs::write(&dest, &bytes)?;
            total_bytes += bytes.len();
            staged.push(dest);
        }
        if staged.is_empty() {
            anyhow::bail!("no verified incoming clipboard files to apply");
        }
        prune_old_staged_batches(&root, &dir_name);
        set_windows_clipboard_files(&staged)?;

        // Best-effort cleanup of the shared ProgramData handoff directory.
        if let Some(handoff_parent) = refs.first().and_then(|r| r.path.parent()) {
            let _ = std::fs::remove_dir_all(handoff_parent);
        }
        Ok((staged, total_bytes))
    }

    fn apply_incoming_staged_root_on_sta(
        batch_hash: &str,
        handoff_dir: &PathBuf,
        top_level_names: &[String],
    ) -> Result<(Vec<PathBuf>, u64)> {
        let root = user_incoming_staging_root();
        let dir_name = staged_batch_dir_name(batch_hash);
        let target_dir = root.join(&dir_name);
        if target_dir.exists() {
            let _ = std::fs::remove_dir_all(&target_dir);
        }
        let batch_dir = if std::fs::create_dir_all(&target_dir).is_ok() {
            target_dir
        } else {
            let alt = root.join(format!(
                "{dir_name}_{}",
                &uuid::Uuid::new_v4().simple().to_string()[..6]
            ));
            std::fs::create_dir_all(&alt)?;
            alt
        };

        let (top_paths, copied_bytes) =
            copy_staged_tree_recursive(handoff_dir, &batch_dir, top_level_names)?;
        if top_paths.is_empty() {
            anyhow::bail!("no incoming clipboard tree entries to apply");
        }
        let keep_name = batch_dir
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or(dir_name);
        prune_staged_batches_with_quota(
            &root,
            &keep_name,
            MAX_STAGED_CLIPBOARD_BATCHES,
            MAX_STAGED_CLIPBOARD_BYTES,
        );
        set_windows_clipboard_files(&top_paths)?;

        // Best-effort cleanup of the shared ProgramData handoff directory.
        let _ = std::fs::remove_dir_all(handoff_dir);
        Ok((top_paths, copied_bytes))
    }

    pub async fn run() -> Result<()> {
        let change_notify = Arc::new(Notify::new());
        let notify_cb = Arc::clone(&change_notify);
        let sta = Arc::new(WindowsClipboardStaRunner::spawn(
            CLIPBOARD_DEBOUNCE_MS,
            move || {
                notify_cb.notify_one();
            },
        )?);
        info!(
            target: LOG_TRANSFER,
            "FluxDeskClipboardAgent active (pid={}, sta_listener=true, staging={})",
            std::process::id(),
            user_incoming_staging_root().display()
        );

        let mut backoff = Duration::from_millis(250);
        loop {
            let pipe = match ClientOptions::new().open(CLIPBOARD_AGENT_IPC_PIPE_NAME) {
                Ok(client) => {
                    backoff = Duration::from_millis(250);
                    client
                }
                Err(_) => {
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(2));
                    continue;
                }
            };

            let (mut pipe_rd, mut pipe_wr) = tokio::io::split(pipe);
            let (out_tx, mut out_rx) = mpsc::unbounded_channel::<ClipboardAgentToHost>();
            let _ = out_tx.send(ClipboardAgentToHost::Hello {
                pid: std::process::id(),
            });

            let writer_task = tokio::spawn(async move {
                while let Some(msg) = out_rx.recv().await {
                    if write_ipc_msg(&mut pipe_wr, &msg).await.is_err() {
                        break;
                    }
                }
            });

            let mut sync_enabled = false;
            let mut poll_state = LocalPollState::default();
            let mut retry_deadline: Option<tokio::time::Instant> = None;
            let mut retry_attempts: u8 = 0;

            loop {
                tokio::select! {
                    msg_res = read_ipc_msg::<_, ClipboardHostToAgent>(&mut pipe_rd) => {
                        let Ok(cmd) = msg_res else {
                            break;
                        };
                        match cmd {
                            ClipboardHostToAgent::SetSyncEnabled { enabled } => {
                                let turned_on = !sync_enabled && enabled;
                                sync_enabled = enabled;
                                retry_deadline = None;
                                retry_attempts = 0;
                                if turned_on {
                                    // Seed current Windows clipboard sequence number as baseline so
                                    // pre-existing host clipboard content is not auto-pushed on connect.
                                    let seq = windows_clipboard_sequence_number();
                                    poll_state.last_win_seq = (seq != 0).then_some(seq);
                                } else if !enabled {
                                    poll_state.last_win_seq = None;
                                }
                            }
                            ClipboardHostToAgent::ApplyText { content, sha256 } => {
                                if poll_state.last_hash.as_deref() == Some(sha256.as_str()) {
                                    continue;
                                }
                                let sta_c = Arc::clone(&sta);
                                let res = tokio::task::spawn_blocking(move || {
                                    sta_c.run_on_sta(move || -> Result<u32> {
                                        let mut cb = arboard::Clipboard::new()?;
                                        cb.set_text(content)?;
                                        Ok(windows_clipboard_sequence_number())
                                    })
                                })
                                .await;
                                match res {
                                    Ok(Ok(Ok(seq))) => {
                                        poll_state.last_hash = Some(sha256);
                                        poll_state.last_file_meta_sig = None;
                                        if seq != 0 {
                                            poll_state.last_win_seq = Some(seq);
                                        }
                                    }
                                    Ok(Ok(Err(err))) | Ok(Err(err)) => {
                                        warn!(
                                            target: LOG_TRANSFER,
                                            "user clipboard agent failed to apply text: {err:#}"
                                        );
                                    }
                                    Err(_) => {}
                                }
                            }
                            ClipboardHostToAgent::ApplyPngImage { path, sha256 } => {
                                if poll_state.last_hash.as_deref() == Some(sha256.as_str()) {
                                    continue;
                                }
                                let sta_c = Arc::clone(&sta);
                                let res = tokio::task::spawn_blocking(move || -> Result<u32> {
                                    let png_bytes = std::fs::read(&path)?;
                                    let (w, h, rgba) = decode_png_to_rgba(&png_bytes)?;
                                    let seq = sta_c.run_on_sta(move || -> Result<u32> {
                                        let mut cb = arboard::Clipboard::new()?;
                                        let img = arboard::ImageData {
                                            width: w as usize,
                                            height: h as usize,
                                            bytes: Cow::Owned(rgba),
                                        };
                                        cb.set_image(img)?;
                                        Ok(windows_clipboard_sequence_number())
                                    })??;
                                    if let Some(parent) = path.parent() {
                                        let _ = std::fs::remove_dir_all(parent);
                                    }
                                    Ok(seq)
                                })
                                .await;
                                match res {
                                    Ok(Ok(seq)) => {
                                        poll_state.last_hash = Some(sha256);
                                        poll_state.last_file_meta_sig = None;
                                        if seq != 0 {
                                            poll_state.last_win_seq = Some(seq);
                                        }
                                    }
                                    Ok(Err(err)) => {
                                        warn!(
                                            target: LOG_TRANSFER,
                                            "user clipboard agent failed to apply image: {err:#}"
                                        );
                                    }
                                    Err(_) => {}
                                }
                            }
                            ClipboardHostToAgent::ApplyFiles { batch_hash, files } => {
                                if poll_state.last_hash.as_deref() == Some(batch_hash.as_str()) {
                                    continue;
                                }
                                let sta_c = Arc::clone(&sta);
                                let hash_for_apply = batch_hash.clone();
                                let res = tokio::task::spawn_blocking(move || {
                                    sta_c.run_on_sta(move || -> Result<(Vec<PathBuf>, usize, u32)> {
                                        let (staged, total_bytes) =
                                            apply_incoming_files_on_sta(&hash_for_apply, &files)?;
                                        let seq = windows_clipboard_sequence_number();
                                        Ok((staged, total_bytes, seq))
                                    })
                                })
                                .await;
                                match res {
                                    Ok(Ok(Ok((staged, total_bytes, seq)))) => {
                                        info!(
                                            target: LOG_TRANSFER,
                                            "applied {} incoming clipboard file(s) ({} bytes) in {}",
                                            staged.len(),
                                            total_bytes,
                                            staged[0]
                                                .parent()
                                                .map(|p| p.display().to_string())
                                                .unwrap_or_default()
                                        );
                                        poll_state.last_file_meta_sig =
                                            Some(compute_file_list_meta_sig(&staged));
                                        poll_state.last_hash = Some(batch_hash);
                                        if seq != 0 {
                                            poll_state.last_win_seq = Some(seq);
                                        }
                                    }
                                    Ok(Ok(Err(err))) | Ok(Err(err)) => {
                                        warn!(
                                            target: LOG_TRANSFER,
                                            "user clipboard agent failed to apply incoming files: {err:#}"
                                        );
                                    }
                                    Err(_) => {}
                                }
                            }
                            ClipboardHostToAgent::ApplyStagedRoot {
                                batch_hash,
                                handoff_dir,
                                top_level_names,
                                total_bytes: _,
                            } => {
                                if poll_state.last_hash.as_deref() == Some(batch_hash.as_str()) {
                                    let _ = std::fs::remove_dir_all(&handoff_dir);
                                    continue;
                                }
                                let sta_c = Arc::clone(&sta);
                                let hash_for_apply = batch_hash.clone();
                                let res = tokio::task::spawn_blocking(move || {
                                    sta_c.run_on_sta(move || -> Result<(Vec<PathBuf>, u64, u32)> {
                                        let (top_paths, copied_bytes) =
                                            apply_incoming_staged_root_on_sta(
                                                &hash_for_apply,
                                                &handoff_dir,
                                                &top_level_names,
                                            )?;
                                        let seq = windows_clipboard_sequence_number();
                                        Ok((top_paths, copied_bytes, seq))
                                    })
                                })
                                .await;
                                match res {
                                    Ok(Ok(Ok((top_paths, copied_bytes, seq)))) => {
                                        info!(
                                            target: LOG_TRANSFER,
                                            "applied {} incoming clipboard item(s) ({} bytes) in {}",
                                            top_paths.len(),
                                            copied_bytes,
                                            top_paths[0]
                                                .parent()
                                                .map(|p| p.display().to_string())
                                                .unwrap_or_default()
                                        );
                                        poll_state.last_file_meta_sig =
                                            Some(compute_file_list_meta_sig(&top_paths));
                                        poll_state.last_hash = Some(batch_hash);
                                        if seq != 0 {
                                            poll_state.last_win_seq = Some(seq);
                                        }
                                    }
                                    Ok(Ok(Err(err))) | Ok(Err(err)) => {
                                        warn!(
                                            target: LOG_TRANSFER,
                                            "user clipboard agent failed to apply incoming folder tree: {err:#}"
                                        );
                                    }
                                    Err(_) => {}
                                }
                            }
                        }
                    }
                    _ = change_notify.notified() => {
                        retry_deadline = None;
                        retry_attempts = 0;
                        if !sync_enabled {
                            continue;
                        }
                        let sta_c = Arc::clone(&sta);
                        let prev_hash = poll_state.last_hash.clone();
                        let prev_meta = poll_state.last_file_meta_sig.clone();
                        let prev_seq = poll_state.last_win_seq;
                        let snap = tokio::task::spawn_blocking(move || {
                            sta_c.run_on_sta(move || {
                                snapshot_user_clipboard_on_sta(prev_hash, prev_meta, prev_seq)
                            })
                        })
                        .await;
                        let Ok(Ok((capture, next_meta, next_seq))) = snap else {
                            continue;
                        };
                        poll_state.last_file_meta_sig = next_meta;
                        poll_state.last_win_seq = next_seq;
                        match capture {
                            AgentCaptureResult::Msg(msg, sha) => {
                                poll_state.last_hash = Some(sha);
                                if out_tx.send(msg).is_err() {
                                    break;
                                }
                            }
                            AgentCaptureResult::RetryLater => {
                                retry_attempts = 1;
                                retry_deadline =
                                    Some(tokio::time::Instant::now() + Duration::from_millis(150));
                            }
                            AgentCaptureResult::None => {}
                        }
                    }
                    _ = async {
                        match retry_deadline {
                            Some(dl) => tokio::time::sleep_until(dl).await,
                            None => std::future::pending().await,
                        }
                    } => {
                        retry_deadline = None;
                        if !sync_enabled {
                            retry_attempts = 0;
                            continue;
                        }
                        let sta_c = Arc::clone(&sta);
                        let prev_hash = poll_state.last_hash.clone();
                        let prev_meta = poll_state.last_file_meta_sig.clone();
                        let prev_seq = poll_state.last_win_seq;
                        let snap = tokio::task::spawn_blocking(move || {
                            sta_c.run_on_sta(move || {
                                snapshot_user_clipboard_on_sta(prev_hash, prev_meta, prev_seq)
                            })
                        })
                        .await;
                        let Ok(Ok((capture, next_meta, next_seq))) = snap else {
                            continue;
                        };
                        poll_state.last_file_meta_sig = next_meta;
                        poll_state.last_win_seq = next_seq;
                        match capture {
                            AgentCaptureResult::Msg(msg, sha) => {
                                retry_attempts = 0;
                                poll_state.last_hash = Some(sha);
                                if out_tx.send(msg).is_err() {
                                    break;
                                }
                            }
                            AgentCaptureResult::RetryLater if retry_attempts < 5 => {
                                retry_attempts += 1;
                                retry_deadline =
                                    Some(tokio::time::Instant::now() + Duration::from_millis(150));
                            }
                            _ => {
                                retry_attempts = 0;
                            }
                        }
                    }
                }
            }

            writer_task.abort();
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn clipboard_ipc_frame_roundtrip_and_bridge_file_relay() {
        let tmp = std::env::temp_dir().join(format!(
            "fluxdesk_clip_ipc_test_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let file_path = tmp.join("demo.bin");
        let content = b"hello cross-process clipboard bridge";
        std::fs::write(&file_path, content).unwrap();
        let file_sha = hex::encode(Sha256::digest(content));

        let bridge = WindowsClipboardBridge::new();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel();
        let shared_hash = Arc::new(Mutex::new(None));
        let enabled = Arc::new(AtomicBool::new(true));
        let _guard = bridge.attach_session(
            "host".to_string(),
            out_tx,
            Arc::clone(&shared_hash),
            Arc::clone(&enabled),
        );

        let (server_end, mut client_end) = tokio::io::duplex(64 * 1024);
        let state_for_srv = Arc::clone(&bridge.state);
        let srv_task = tokio::spawn(async move {
            serve_agent_connection(state_for_srv, server_end).await;
        });

        // Bridge must immediately inform the newly connected agent of current sync_enabled state.
        let initial: ClipboardHostToAgent = read_ipc_msg(&mut client_end).await.unwrap();
        assert_eq!(initial, ClipboardHostToAgent::SetSyncEnabled { enabled: true });

        // Agent -> HostWorker: staged local file batch arrives as ClipboardPayload::Files.
        write_ipc_msg(
            &mut client_end,
            &ClipboardAgentToHost::LocalFiles {
                batch_hash: "ignored_recomputed".to_string(),
                files: vec![StagedClipboardFileRef {
                    file_name: "demo.bin".to_string(),
                    path: file_path.clone(),
                    sha256: file_sha.clone(),
                }],
            },
        )
        .await
        .unwrap();

        let bridged = tokio::time::timeout(std::time::Duration::from_secs(2), out_rx.recv())
            .await
            .unwrap()
            .unwrap();
        match bridged {
            ClipboardOutbound::Legacy(ClipboardPayload::Files { files, .. }) => {
                assert_eq!(files.len(), 1);
                assert_eq!(files[0].file_name, "demo.bin");
                assert_eq!(files[0].bytes, content);
                assert_eq!(files[0].sha256, file_sha);
            }
            other => panic!("expected ClipboardOutbound::Legacy(Files), got {other:?}"),
        }

        // Agent -> HostWorker: staged directory root arrives as ClipboardOutbound::Tree.
        let staged_root = tmp.join("staged_folder_batch");
        let sub_dir = staged_root.join("ProjectA/sub");
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(sub_dir.join("main.txt"), b"nested folder content").unwrap();
        write_ipc_msg(
            &mut client_end,
            &ClipboardAgentToHost::LocalStagedRoot {
                batch_hash: "tree_hash_01".to_string(),
                staged_dir: staged_root.clone(),
                top_level_names: vec!["ProjectA".to_string()],
                total_bytes: 21,
            },
        )
        .await
        .unwrap();
        let bridged_tree = tokio::time::timeout(std::time::Duration::from_secs(2), out_rx.recv())
            .await
            .unwrap()
            .unwrap();
        match bridged_tree {
            ClipboardOutbound::Tree(tree) => {
                assert_eq!(tree.top_level_names, vec!["ProjectA"]);
                assert!(tree.dirs.contains(&"ProjectA/sub".to_string()));
                assert_eq!(tree.files.len(), 1);
                assert_eq!(tree.files[0].rel_path, "ProjectA/sub/main.txt");
            }
            other => panic!("expected ClipboardOutbound::Tree, got {other:?}"),
        }

        // HostWorker -> Agent: incoming remote text arrives over the same duplex IPC channel.
        let incoming_sha = hex::encode(Sha256::digest(b"from mac"));
        bridge.apply_incoming_in_background(
            ClipboardPayload::Text {
                content: "from mac".to_string(),
                sha256: incoming_sha.clone(),
                origin_device_id: "mac".to_string(),
            },
            Arc::clone(&shared_hash),
            Arc::clone(&enabled),
        );
        let apply_cmd: ClipboardHostToAgent =
            tokio::time::timeout(std::time::Duration::from_secs(2), read_ipc_msg(&mut client_end))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(
            apply_cmd,
            ClipboardHostToAgent::ApplyText {
                content: "from mac".to_string(),
                sha256: incoming_sha,
            }
        );

        drop(client_end);
        let _ = srv_task.await;
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
