use std::path::PathBuf;

use fluxdesk_core::{
    AppConfig, DeviceSnapshot, EasyTierPeer, IncomingHostSessionInfo, PendingPairRequest,
    StreamPreset, TransferRecord,
};
use fluxdesk_platform::PermissionCheck;
use fluxdesk_proto::NodeCapabilities;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveStreamSummary {
    pub session_id: String,
    pub device_id: String,
    pub hostname: String,
    pub route_label: String,
}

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
    pub active_streams: Vec<ActiveStreamSummary>,
    pub connecting_device_ids: Vec<String>,
    pub incoming_host_session: Option<IncomingHostSessionInfo>,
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
    DisconnectStream {
        session_id: String,
    },
    #[allow(dead_code)]
    DisconnectAllStreams,
    DisconnectIncomingHost,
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
    OpenLogsDir,
    Shutdown(tokio::sync::oneshot::Sender<()>),
}
