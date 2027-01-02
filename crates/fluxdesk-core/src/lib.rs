pub mod config;
pub mod control;
pub mod discovery;
pub mod identity_store;
pub mod mux;
pub mod negotiation;
pub mod pipeline;
pub mod runtime;
pub mod screenshot;
pub mod service;
pub mod session;
pub mod transport;

pub use config::{
    AppConfig, EasyTierConfig, EasyTierNodeMode, HudMode, StreamPreset, ThemeMode, TransportMode,
    VideoScaleMode,
};
pub use control::{
    TransferDirection, TransferRecord, TransferStatus, WindowsClipboardBridge,
    run_windows_clipboard_agent,
};
pub use discovery::DeviceSnapshot;
#[cfg(target_os = "windows")]
pub use fluxdesk_codec::D3D11DecodedFrame;
pub use fluxdesk_codec::{
    CodecCapabilityCache, DecodedVideoFrame, backend_cli_name, load_cached_capabilities_only,
    load_or_probe_capabilities, parse_backend_name as parse_codec_backend_name,
    probe_available_encoder_backends, probe_hardware_decoders,
    run_probe_cli as run_codec_probe_cli,
};
pub use fluxdesk_input::hid_map::{
    gpui_key_to_hid_usage, macos_keycode_to_hid_usage, win_scancode_to_hid_usage,
};
#[cfg(target_os = "windows")]
pub use fluxdesk_input::windows_input::{CursorLookup, WindowsCursorCache};
pub use fluxdesk_input::{KeyMappingMode, MouseCoalescer, ScrollCoalescer};
pub use negotiation::build_profile_ladder;
pub use pipeline::{
    CONTROL_HEARTBEAT_INTERVAL, ClientPipelineParams, CursorShapeSink, DecodedFrameSink,
    DecoderFactory, EncoderFactory, HostPipelineParams, LiveStreamHudStats, StreamExitReason,
    StreamPhase, StreamUiState,
};
pub use runtime::EasyTierPeer;
pub use screenshot::save_decoded_frame_png;
pub use service::{
    EasyTierSlot, EngineEvent, FluxDeskEngine, IncomingHostSessionInfo, stop_easytier_slot,
};
pub use session::ActiveStreamSession;
pub use transport::{PortForwardBackend, RouteKind, StreamEndpoint};
