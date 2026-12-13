pub mod opus_codec;
pub mod player;
pub mod resampler;
pub mod ring;
pub mod rms;
#[cfg(target_os = "macos")]
pub mod macos_audio;
#[cfg(target_os = "windows")]
pub mod windows_wasapi;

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

/// Encoded Opus packet ready for QUIC datagram transmission.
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
}

/// Create the native host system audio loopback capturer for the current OS.
pub fn create_default_audio_capturer(cfg: AudioCodecConfig) -> Result<Box<dyn AudioCapturer>> {
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(windows_wasapi::WasapiLoopbackCapturer::new(cfg)?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos_audio::MacOsAudioCapturer::new(cfg)?))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = cfg;
        anyhow::bail!("native system audio loopback capture not implemented on this OS")
    }
}

/// Create the native low-latency `cpal` audio playback engine for the current OS.
pub fn create_default_audio_player(cfg: AudioCodecConfig) -> Result<Box<dyn AudioPlayer>> {
    Ok(Box::new(CpalAudioPlayer::new(cfg)?))
}
