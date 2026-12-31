use std::path::PathBuf;

use fluxdesk_core::{
    AppConfig, DeviceSnapshot, EasyTierPeer, IncomingHostSessionInfo, StreamPreset, TransferRecord,
};
use fluxdesk_platform::PermissionCheck;
use fluxdesk_proto::{NodeCapabilities, PowerActionKind};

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
    pub status_message: Option<String>,
    pub last_error: Option<String>,
    pub active_streams: Vec<ActiveStreamSummary>,
    pub connecting_device_ids: Vec<String>,
    pub incoming_host_session: Option<IncomingHostSessionInfo>,
    pub autostart_enabled: bool,
    pub system_service_status: String,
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
    ReconnectStream {
        session_id: String,
    },
    DisconnectIncomingHost,
    SendFile {
        device: DeviceSnapshot,
        path: PathBuf,
    },
    OpenTransferFile(PathBuf),
    RevealTransferFile(PathBuf),
    OpenPermission(String),
    OpenLogsDir,
    SendPowerAction {
        device: DeviceSnapshot,
        action: PowerActionKind,
    },
    ToggleAutostart(bool),
    Shutdown(tokio::sync::oneshot::Sender<()>),
}
