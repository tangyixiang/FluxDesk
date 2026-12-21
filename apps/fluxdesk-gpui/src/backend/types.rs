use std::path::PathBuf;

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
    pub status_message: Option<String>,
    pub last_error: Option<String>,
    pub active_stream_device: Option<String>,
    pub active_stream_session_id: Option<String>,
    pub connecting_device_id: Option<String>,
}

#[derive(Debug)]
pub enum BackendCommand {
    Refresh,
    DismissError,
    ReportError(String),
    SaveConfig(AppConfig),
    DisconnectEasyTier,
    ToggleHost(bool),
    ConnectDevice {
        device: DeviceSnapshot,
        preset: Option<StreamPreset>,
    },
    DisconnectStream,
    #[allow(dead_code)]
    PairDevice(DeviceSnapshot),
    RespondPair {
        request_id: String,
        approved: bool,
    },
    SendFile {
        device: DeviceSnapshot,
        path: PathBuf,
    },
    OpenTransferFile(PathBuf),
    RevealTransferFile(PathBuf),
    OpenPermission(String),
    Shutdown(tokio::sync::oneshot::Sender<()>),
}
