use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use tracing::{info, warn};

use crate::opus_codec::{OPUS_SAMPLE_RATE, OpusAudioDecoder};
use crate::resampler::StereoResampler;
use crate::ring::{SpscProducer, create_spsc_ring};
use crate::{AudioCodecConfig, AudioPlayer, EncodedAudioPacket};

/// Cross-platform low-latency audio output player backed by `cpal` (WASAPI on Windows,
/// CoreAudio on macOS) and a lock-free pre-allocated SPSC ring buffer.
/// The real-time OS playback callback performs strictly zero allocations, zero locks,
/// and zero logging.
pub struct CpalAudioPlayer {
    _stream: Stream,
    producer: SpscProducer,
    decoder: OpusAudioDecoder,
    resampler: StereoResampler,
    out_sample_rate: u32,
    out_channels: usize,
    playback_rate: f32,
    muted: Arc<AtomicBool>,
    decode_scratch: Vec<f32>,
    resample_scratch: Vec<f32>,
    device_scratch: Vec<f32>,
}

// SAFETY: `cpal::Stream` is kept alive for the lifetime of `CpalAudioPlayer` and dropped on the
// same audio pipeline thread that owns `CpalAudioPlayer`; no concurrent access occurs.
unsafe impl Send for CpalAudioPlayer {}

impl CpalAudioPlayer {
    pub fn new(cfg: AudioCodecConfig) -> Result<Self> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .context("no default audio output device available")?;
        let supported = device
            .default_output_config()
            .context("failed to query default audio output format")?;
        let out_sample_rate = supported.sample_rate();
        let out_channels = usize::from(supported.channels()).max(1);
        let sample_format = supported.sample_format();
        let stream_cfg: StreamConfig = supported.into();

        // ~120 ms lock-free ring capacity in device interleaved samples (page-touched upfront).
        let min_samples = ((out_sample_rate as usize) * out_channels * 120) / 1000;
        let (producer, mut consumer) = create_spsc_ring(min_samples.max(4096));
        let muted = Arc::new(AtomicBool::new(false));
        let muted_cb = Arc::clone(&muted);

        let err_fn = |err| {
            warn!("cpal audio output stream error: {err}");
        };

        let stream = match sample_format {
            SampleFormat::F32 => device.build_output_stream(
                &stream_cfg,
                move |data: &mut [f32], _| {
                    let read = consumer.pop_slice(data);
                    if read < data.len() {
                        data[read..].fill(0.0);
                    }
                    if muted_cb.load(Ordering::Relaxed) {
                        data.fill(0.0);
                    }
                },
                err_fn,
                None,
            )?,
            SampleFormat::I16 => device.build_output_stream(
                &stream_cfg,
                move |data: &mut [i16], _| {
                    let is_muted = muted_cb.load(Ordering::Relaxed);
                    let mut tmp = [0.0f32; 256];
                    let mut offset = 0;
                    while offset < data.len() {
                        let chunk = (data.len() - offset).min(tmp.len());
                        let n = consumer.pop_slice(&mut tmp[..chunk]);
                        if is_muted {
                            data[offset..offset + chunk].fill(0);
                        } else {
                            for i in 0..n {
                                data[offset + i] =
                                    (tmp[i].clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16;
                            }
                            if n < chunk {
                                data[offset + n..offset + chunk].fill(0);
                            }
                        }
                        offset += chunk;
                    }
                },
                err_fn,
                None,
            )?,
            SampleFormat::U16 => device.build_output_stream(
                &stream_cfg,
                move |data: &mut [u16], _| {
                    let is_muted = muted_cb.load(Ordering::Relaxed);
                    let mut tmp = [0.0f32; 256];
                    let mut offset = 0;
                    while offset < data.len() {
                        let chunk = (data.len() - offset).min(tmp.len());
                        let n = consumer.pop_slice(&mut tmp[..chunk]);
                        if is_muted {
                            data[offset..offset + chunk].fill(u16::MAX / 2);
                        } else {
                            for i in 0..n {
                                let norm = (tmp[i].clamp(-1.0, 1.0) * 0.5 + 0.5) * f32::from(u16::MAX);
                                data[offset + i] = norm as u16;
                            }
                            if n < chunk {
                                data[offset + n..offset + chunk].fill(u16::MAX / 2);
                            }
                        }
                        offset += chunk;
                    }
                },
                err_fn,
                None,
            )?,
            other => anyhow::bail!("unsupported cpal output sample format: {other:?}"),
        };

        stream.play().context("failed to start cpal output stream")?;
        info!(
            "cpal audio output started: {} Hz {}ch ({:?})",
            out_sample_rate, out_channels, sample_format
        );

        Ok(Self {
            _stream: stream,
            producer,
            decoder: OpusAudioDecoder::new(cfg.frame_ms)?,
            resampler: StereoResampler::new(),
            out_sample_rate,
            out_channels,
            playback_rate: 1.0,
            muted,
            decode_scratch: Vec::with_capacity(1920),
            resample_scratch: Vec::with_capacity(4096),
            device_scratch: Vec::with_capacity(4096),
        })
    }

    fn enqueue_decoded_stereo(&mut self) {
        self.resample_scratch.clear();
        self.resampler.process_into(
            &self.decode_scratch,
            2,
            OPUS_SAMPLE_RATE,
            self.out_sample_rate,
            self.playback_rate,
            &mut self.resample_scratch,
        );

        if self.out_channels == 2 {
            let _ = self.producer.push_slice(&self.resample_scratch);
            return;
        }

        let frames = self.resample_scratch.len() / 2;
        self.device_scratch.clear();
        self.device_scratch.reserve(frames * self.out_channels);
        for f in 0..frames {
            let l = self.resample_scratch[f * 2];
            let r = self.resample_scratch[f * 2 + 1];
            if self.out_channels == 1 {
                self.device_scratch.push((l + r) * 0.5);
            } else {
                self.device_scratch.push(l);
                self.device_scratch.push(r);
                for _ in 2..self.out_channels {
                    self.device_scratch.push(0.0);
                }
            }
        }
        let _ = self.producer.push_slice(&self.device_scratch);
    }
}

impl AudioPlayer for CpalAudioPlayer {
    fn backend_name(&self) -> &'static str {
        #[cfg(target_os = "windows")]
        {
            "cpal-wasapi-output"
        }
        #[cfg(target_os = "macos")]
        {
            "cpal-coreaudio-output"
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            "cpal-output"
        }
    }

    fn push_packet(&mut self, packet: &EncodedAudioPacket) -> Result<()> {
        if packet.frame_ms > 0 {
            self.decoder.set_frame_ms(packet.frame_ms);
        }
        self.decoder
            .decode_packet(&packet.data, false, &mut self.decode_scratch)?;
        self.enqueue_decoded_stereo();
        Ok(())
    }

    fn push_plc(&mut self) -> Result<()> {
        self.decoder.decode_plc(&mut self.decode_scratch)?;
        self.enqueue_decoded_stereo();
        Ok(())
    }

    fn set_playback_rate(&mut self, rate: f32) {
        self.playback_rate = rate.clamp(0.95, 1.10);
    }

    fn set_muted(&mut self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }
}
