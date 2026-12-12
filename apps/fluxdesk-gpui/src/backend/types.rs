use std::path::PathBuf;

use fluxdesk_core::runtime::{DownloadProgress, RuntimeKind};
use fluxdesk_core::{
    AppConfig, DeviceSnapshot, EasyTierPeer, PendingPairRequest, StreamPreset, TransferRecord,
};
use fluxdesk_platform::PermissionCheck;
use fluxdesk_proto::NodeCapabilities;

#[derive(Debug, Clone)]
pub struct UiSnapshot {
    pub revision: u64,
    pub capabilities: NodeCapabilities,
    pub permissions: PermissionCheck,
    pub config: AppConfig,
    pub devices: Vec<DeviceSnapshot>,
    pub easytier_peers: Vec<EasyTierPeer>,
    pub easytier_running: bool,
    pub transfers: Vec<TransferRecord>,
    pub pending_pair: Option<PendingPairRequest>,
    pub download_progress: Option<DownloadProgress>,
    pub status_message: Option<String>,
    pub last_error: Option<String>,
    pub active_stream_device: Option<String>,
}

#[derive(Debug)]
pub enum BackendCommand {
    Refresh,
    DismissError,
    ReportError(String),
    SaveConfig(AppConfig),
    DisconnectEasyTier,
    ToggleHost(bool),
    InstallRuntime(RuntimeKind),
    CheckAllUpdates,
    RollbackRuntime(RuntimeKind),
    ConnectDevice {
        device: DeviceSnapshot,
        app: String,
        preset: Option<StreamPreset>,
    },
    PairDevice(DeviceSnapshot),
    RespondPair {
        request_id: String,
        approved: bool,
    },
    SendFile {
        device: DeviceSnapshot,
        path: PathBuf,
    },
    OpenPermission(String),
}
