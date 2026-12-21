pub mod opus_codec;
pub mod player;
pub mod resampler;
pub mod ring;
pub mod rms;
#[cfg(target_os = "macos")]
pub mod macos_audio;
#[cfg(target_os = "windows")]
pub mod windows_wasapi;

use std::time::Instant;

use anyhow::Result;

pub use opus_codec::{OPUS_CHANNELS, OPUS_SAMPLE_RATE, OpusAudioDecoder, OpusAudioEncoder, frame_samples_interleaved};
pub use player::CpalAudioPlayer;
pub use resampler::StereoResampler;
pub use ring::{SpscConsumer, SpscProducer, create_spsc_ring};
pub use rms::RmsSilenceDetector;

/// Opus audio configuration (48 kHz stereo, restricted low-delay mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioCodecConfig {
    pub sample_rate: u32,
    pub channels: u16,
    pub frame_ms: u8,
    pub bitrate_kbps: u32,
    pub enable_fec: bool,
    pub enable_dtx: bool,
}

impl Default for AudioCodecConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 2,
            frame_ms: 5,
            bitrate_kbps: 128,
            enable_fec: true,
            enable_dtx: true,
        }
    }
}

/// Encoded Opus packet ready for media datagram transmission.
#[derive(Debug, Clone)]
pub struct EncodedAudioPacket {
    pub pts_us: u64,
    pub frame_ms: u8,
    pub data: Vec<u8>,
}

/// System audio loopback capture interface (WASAPI on Windows, Process Tap / SCK on macOS).
pub trait AudioCapturer: Send {
    fn backend_name(&self) -> &'static str;
    fn read_encoded(&mut self) -> Result<Option<EncodedAudioPacket>>;
    fn set_bitrate_kbps(&mut self, _bitrate_kbps: u32) {}
    fn set_expected_loss_pct(&mut self, _loss_pct: u8) {}
}

/// Low-latency audio output playback interface.
pub trait AudioPlayer: Send {
    fn backend_name(&self) -> &'static str;
    fn push_packet(&mut self, packet: &EncodedAudioPacket) -> Result<()>;
    fn push_plc(&mut self) -> Result<()>;
    fn set_playback_rate(&mut self, _rate: f32) {}
    fn set_muted(&mut self, _muted: bool) {}
    /// Current buffered playback audio depth in milliseconds inside the output ring buffer.
    fn buffered_ms(&self) -> u32 {
        0
    }
}

/// Create the native host system audio loopback capturer for the current OS.
pub fn create_default_audio_capturer(cfg: AudioCodecConfig) -> Result<Box<dyn AudioCapturer>> {
    create_default_audio_capturer_with_clock(cfg, Instant::now())
}

/// Create the native host system audio loopback capturer anchored to a shared session clock
/// so audio and video presentation timestamps share the exact same monotonic origin.
pub fn create_default_audio_capturer_with_clock(
    cfg: AudioCodecConfig,
    session_clock: Instant,
) -> Result<Box<dyn AudioCapturer>> {
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(windows_wasapi::WasapiLoopbackCapturer::new_with_clock(
            cfg,
            session_clock,
        )?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos_audio::MacOsAudioCapturer::new_with_clock(
            cfg,
            session_clock,
        )?))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (cfg, session_clock);
        anyhow::bail!("native system audio loopback capture not implemented on this OS")
    }
}

/// Create the native low-latency `cpal` audio playback engine for the current OS.
pub fn create_default_audio_player(cfg: AudioCodecConfig) -> Result<Box<dyn AudioPlayer>> {
    Ok(Box::new(CpalAudioPlayer::new(cfg)?))
}
