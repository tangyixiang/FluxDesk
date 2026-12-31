mod abr;
mod client;
mod client_decode;
mod clipboard_bridge;
mod host;
mod host_capture;
mod types;

#[cfg(test)]
mod tests;

use std::time::Duration;

pub use client::spawn_client_media_pipeline;
pub use host::spawn_host_media_pipeline;
pub use types::{
    ClientPipelineParams, CursorShapeSink, DecodedFrameSink, DecoderFactory, EncoderFactory,
    HostPipelineParams, LiveStreamHudStats, StreamExitReason, StreamPhase, StreamUiState,
};

pub const DEFAULT_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(3);
pub const DEFAULT_RECONFIG_TIMEOUT: Duration = Duration::from_secs(5);
pub const CONSECUTIVE_ERROR_FALLBACK_THRESHOLD: u32 = 5;
/// Application-level control-plane heartbeat interval.
pub const CONTROL_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
/// Client-side silence threshold before declaring the remote connection lost (10 s Ping + 6 s grace).
pub const CLIENT_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(16);
/// Client-side silence threshold before surfacing a transient unstable-network notice.
pub const CLIENT_NETWORK_UNSTABLE_THRESHOLD: Duration = Duration::from_secs(4);
/// Host-side silence threshold before releasing capture/encoder for a vanished client.
pub const HOST_CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(25);
const ABR_EPOCH_WARMUP: Duration = Duration::from_secs(4);
const NACK_RING_CAPACITY: usize = 48;
const NACK_RING_MAX_BYTES: usize = 16 * 1024 * 1024;
const DIRECT_P2P_SAFE_PAYLOAD_BYTES: usize = 1280;
/// Conservative initial bitrate cap while a WAN session is still on an unpromoted EasyTier
/// tunnel (which may start on a narrow public Relay). Prevents an initial 16 Mbps 4K IDR flood
/// from congesting the relay and starving mTLS-TCP `UdpPunchOffer` signaling before direct UDP
/// P2P upgrades; immediately restored to full negotiated bitrate once direct UDP activates.
const WAN_TUNNEL_BOOTSTRAP_BITRATE_KBPS: u32 = 4_500;

fn smooth_rtt_ms(prev_ms: f32, sample_ms: f32) -> f32 {
    if !sample_ms.is_finite() || sample_ms <= 0.0 {
        return prev_ms;
    }
    if prev_ms <= 0.0 || !prev_ms.is_finite() {
        sample_ms
    } else {
        prev_ms * 0.75 + sample_ms * 0.25
    }
}
