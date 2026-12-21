use anyhow::{Result, bail};
use audiopus::coder::{Decoder, Encoder};
use audiopus::{Application, Bitrate, Channels, SampleRate};

use crate::AudioCodecConfig;

pub const OPUS_SAMPLE_RATE: u32 = 48_000;
pub const OPUS_CHANNELS: usize = 2;

/// Number of stereo interleaved `f32` samples per Opus frame (48 kHz * frame_ms / 1000 * 2).
pub fn frame_samples_interleaved(frame_ms: u8) -> usize {
    let ms = match frame_ms {
        2 | 3 => 240,  // 2.5 ms @ 48 kHz = 120 frames * 2 ch
        5 => 480,      // 5 ms @ 48 kHz = 240 frames * 2 ch
        10 => 960,     // 10 ms @ 48 kHz = 480 frames * 2 ch
        20 => 1_920,   // 20 ms @ 48 kHz = 960 frames * 2 ch
        _ => 480,      // default 5 ms
    };
    ms
}

/// Real `libopus` low-delay stereo encoder (`OPUS_APPLICATION_RESTRICTED_LOWDELAY`)
/// configured for 48 kHz stereo with In-band FEC, DTX, and dynamic 64-192 kbps bitrate.
pub struct OpusAudioEncoder {
    encoder: Encoder,
    frame_ms: u8,
    frame_samples: usize,
    out_buf: Vec<u8>,
}

impl OpusAudioEncoder {
    pub fn new(cfg: AudioCodecConfig) -> Result<Self> {
        if cfg.sample_rate != OPUS_SAMPLE_RATE {
            bail!(
                "Opus encoder requires 48000 Hz resampled input (got {} Hz)",
                cfg.sample_rate
            );
        }
        let channels = if cfg.channels == 1 {
            Channels::Mono
        } else {
            Channels::Stereo
        };
        let mut encoder = Encoder::new(SampleRate::Hz48000, channels, Application::LowDelay)
            .map_err(|e| anyhow::anyhow!("failed to initialize libopus encoder: {e}"))?;

        let bitrate_bps = (cfg.bitrate_kbps.clamp(64, 192) * 1000) as i32;
        encoder
            .set_bitrate(Bitrate::BitsPerSecond(bitrate_bps))
            .map_err(|e| anyhow::anyhow!("failed to set Opus bitrate: {e}"))?;
        let _ = encoder.set_inband_fec(cfg.enable_fec);
        let _ = encoder.set_packet_loss_perc(if cfg.enable_fec { 10 } else { 0 });
        // OPUS_SET_DTX_REQUEST = 4016: let libopus handle DTX natively without starving decoder state.
        let _ = encoder.set_encoder_ctl_request(4016, i32::from(cfg.enable_dtx));

        let frame_ms = match cfg.frame_ms {
            2 | 3 => 2,
            5 => 5,
            10 => 10,
            20 => 20,
            _ => 5,
        };
        let frame_samples = frame_samples_interleaved(frame_ms);

        Ok(Self {
            encoder,
            frame_ms,
            frame_samples,
            out_buf: vec![0u8; 4000],
        })
    }

    pub fn frame_ms(&self) -> u8 {
        self.frame_ms
    }

    pub fn frame_samples_interleaved(&self) -> usize {
        self.frame_samples
    }

    pub fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<()> {
        let bps = (kbps.clamp(64, 192) * 1000) as i32;
        self.encoder
            .set_bitrate(Bitrate::BitsPerSecond(bps))
            .map_err(|e| anyhow::anyhow!("failed to update Opus bitrate: {e}"))
    }

    pub fn set_expected_loss_pct(&mut self, pct: u8) {
        let _ = self.encoder.set_packet_loss_perc(pct.min(50));
    }

    /// Encode exactly one frame of interleaved 48 kHz stereo `f32` PCM into an Opus packet.
    pub fn encode_frame(&mut self, pcm_interleaved: &[f32]) -> Result<Vec<u8>> {
        if pcm_interleaved.len() != self.frame_samples {
            bail!(
                "Opus encode expected {} interleaved samples, got {}",
                self.frame_samples,
                pcm_interleaved.len()
            );
        }
        let len = self
            .encoder
            .encode_float(pcm_interleaved, &mut self.out_buf)
            .map_err(|e| anyhow::anyhow!("libopus encode_float failed: {e}"))?;
        Ok(self.out_buf[..len].to_vec())
    }
}

/// Real `libopus` stereo decoder supporting normal packet decode, In-band FEC, and PLC.
pub struct OpusAudioDecoder {
    decoder: Decoder,
    frame_samples: usize,
}

impl OpusAudioDecoder {
    pub fn new(frame_ms: u8) -> Result<Self> {
        let decoder = Decoder::new(SampleRate::Hz48000, Channels::Stereo)
            .map_err(|e| anyhow::anyhow!("failed to initialize libopus decoder: {e}"))?;
        Ok(Self {
            decoder,
            frame_samples: frame_samples_interleaved(frame_ms),
        })
    }

    pub fn set_frame_ms(&mut self, frame_ms: u8) {
        self.frame_samples = frame_samples_interleaved(frame_ms);
    }

    /// Decode an Opus packet into interleaved 48 kHz stereo `f32` samples.
    pub fn decode_packet(&mut self, packet: &[u8], decode_fec: bool, out: &mut Vec<f32>) -> Result<usize> {
        // Max 20 ms stereo @ 48 kHz = 1920 samples
        let cap = self.frame_samples.max(1920);
        out.resize(cap, 0.0);
        let input = if packet.is_empty() { None } else { Some(packet) };
        let frames_per_ch = self
            .decoder
            .decode_float(input, out.as_mut_slice(), decode_fec)
            .map_err(|e| anyhow::anyhow!("libopus decode_float failed: {e}"))?;
        let total_samples = frames_per_ch * OPUS_CHANNELS;
        out.truncate(total_samples);
        Ok(total_samples)
    }

    /// Invoke Opus Packet Loss Concealment (PLC) to smoothly bridge a lost audio datagram.
    pub fn decode_plc(&mut self, out: &mut Vec<f32>) -> Result<usize> {
        out.resize(self.frame_samples, 0.0);
        let frames_per_ch = self
            .decoder
            .decode_float(None::<&[u8]>, out.as_mut_slice(), false)
            .map_err(|e| anyhow::anyhow!("libopus PLC decode_float failed: {e}"))?;
        let total_samples = frames_per_ch * OPUS_CHANNELS;
        out.truncate(total_samples);
        Ok(total_samples)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_lowdelay_5ms_and_10ms_roundtrip_and_plc() {
        for frame_ms in [5u8, 10u8] {
            let cfg = AudioCodecConfig {
                sample_rate: 48_000,
                channels: 2,
                frame_ms,
                bitrate_kbps: 128,
                enable_fec: true,
                enable_dtx: false,
            };
            let mut enc = OpusAudioEncoder::new(cfg).expect("init opus encoder");
            let mut dec = OpusAudioDecoder::new(frame_ms).expect("init opus decoder");
            let n_samples = enc.frame_samples_interleaved();
            let frames = n_samples / 2;

            // 440 Hz stereo sine tone
            let mut pcm = Vec::with_capacity(n_samples);
            for i in 0..frames {
                let s = (2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 48_000.0).sin() * 0.4;
                pcm.push(s);
                pcm.push(s);
            }

            let mut decoded = Vec::new();
            for _ in 0..4 {
                let pkt = enc.encode_frame(&pcm).expect("encode opus");
                assert!(!pkt.is_empty());
                let count = dec.decode_packet(&pkt, false, &mut decoded).expect("decode opus");
                assert_eq!(count, n_samples);
            }
            let rms = (decoded.iter().map(|s| s * s).sum::<f32>() / decoded.len() as f32).sqrt();
            assert!(rms > 0.1, "decoded sine RMS too low: {rms}");

            // PLC generates smooth non-empty concealment frame without error
            let plc_count = dec.decode_plc(&mut decoded).expect("plc");
            assert_eq!(plc_count, n_samples);
        }
    }
}
