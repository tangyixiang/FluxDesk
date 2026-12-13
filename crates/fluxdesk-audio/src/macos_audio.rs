#![cfg(target_os = "macos")]

use std::collections::VecDeque;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use tracing::{info, warn};

use crate::opus_codec::{OPUS_SAMPLE_RATE, OpusAudioEncoder};
use crate::resampler::StereoResampler;
use crate::ring::{SpscConsumer, create_spsc_ring};
use crate::rms::RmsSilenceDetector;
use crate::{AudioCapturer, AudioCodecConfig, EncodedAudioPacket};

/// macOS Core Audio Process Tap (macOS 14.2+, via `cpal` 0.17+ loopback capture on default
/// output device) respecting all three production redlines:
/// 1) `stream.play()` / `AudioDeviceStart` executes on a background thread with timeout protection
///    so synchronous TCC permission prompts never block the GPUI main thread;
/// 2) Lock-free pre-allocated, page-touched SPSC ring buffer (strictly zero heap alloc/locks/logs
///    inside the hard real-time Core Audio IOProc callback);
/// 3) Short-term RMS energy detector warns when sustained all-zero buffers indicate denied TCC.
pub struct MacOsAudioCapturer {
    cfg: AudioCodecConfig,
    _stream: Stream,
    consumer: SpscConsumer,
    in_sample_rate: u32,
    in_channels: usize,
    resampler: StereoResampler,
    encoder: OpusAudioEncoder,
    rms: RmsSilenceDetector,
    all_zero_warned: bool,
    started_at: Instant,
    pull_buf: Vec<f32>,
    pcm_48k_queue: Vec<f32>,
    pending_packets: VecDeque<EncodedAudioPacket>,
}

unsafe impl Send for MacOsAudioCapturer {}

impl MacOsAudioCapturer {
    pub fn new(cfg: AudioCodecConfig) -> Result<Self> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .context("no default CoreAudio output device for Process Tap loopback")?;
        let supported = device
            .default_output_config()
            .context("failed to query default CoreAudio output format")?;

        let in_sample_rate = supported.sample_rate();
        let in_channels = usize::from(supported.channels()).max(1);
        let sample_format = supported.sample_format();
        let stream_cfg: StreamConfig = supported.into();

        // Pre-allocate & page-touch ~160 ms of interleaved f32 samples before starting IOProc.
        let min_samples = ((in_sample_rate as usize) * in_channels * 160) / 1000;
        let (mut producer, consumer) = create_spsc_ring(min_samples.max(4096));

        // Build Process Tap input stream on a dedicated setup thread with timeout guard because
        // macOS `AudioDeviceStart` blocks synchronously while the TCC permission sheet is open.
        let (tx, rx) = mpsc::channel::<Result<Stream>>();
        std::thread::Builder::new()
            .name("fluxdesk-macos-audiotap-init".to_string())
            .spawn(move || {
                let res = (|| -> Result<Stream> {
                    let err_fn = |_err| {
                        // Never log or allocate inside CoreAudio error callbacks on RT threads.
                    };
                    let stream = match sample_format {
                        SampleFormat::F32 => device.build_input_stream(
                            &stream_cfg,
                            move |data: &[f32], _| {
                                let _ = producer.push_slice(data);
                            },
                            err_fn,
                            None,
                        )?,
                        SampleFormat::I16 => device.build_input_stream(
                            &stream_cfg,
                            move |data: &[i16], _| {
                                let mut tmp = [0.0f32; 256];
                                let mut offset = 0;
                                while offset < data.len() {
                                    let n = (data.len() - offset).min(tmp.len());
                                    for i in 0..n {
                                        tmp[i] = f32::from(data[offset + i]) / 32768.0;
                                    }
                                    let _ = producer.push_slice(&tmp[..n]);
                                    offset += n;
                                }
                            },
                            err_fn,
                            None,
                        )?,
                        other => bail!("unsupported CoreAudio loopback sample format: {other:?}"),
                    };
                    stream.play().context("CoreAudio Process Tap play failed")?;
                    Ok(stream)
                })();
                let _ = tx.send(res);
            })?;

        let stream = match rx.recv_timeout(Duration::from_secs(12)) {
            Ok(Ok(s)) => s,
            Ok(Err(err)) => return Err(err),
            Err(_) => bail!(
                "CoreAudio AudioDeviceStart timed out waiting for macOS System Audio TCC approval"
            ),
        };

        let encoder = OpusAudioEncoder::new(cfg)?;
        info!(
            "macOS CoreAudio Process Tap active: {} Hz {}ch",
            in_sample_rate, in_channels
        );

        Ok(Self {
            cfg,
            _stream: stream,
            consumer,
            in_sample_rate,
            in_channels,
            resampler: StereoResampler::new(),
            encoder,
            rms: RmsSilenceDetector::default(),
            all_zero_warned: false,
            started_at: Instant::now(),
            pull_buf: vec![0.0f32; 4096],
            pcm_48k_queue: Vec::with_capacity(8192),
            pending_packets: VecDeque::new(),
        })
    }
}

impl AudioCapturer for MacOsAudioCapturer {
    fn backend_name(&self) -> &'static str {
        "macos-coreaudio-process-tap-opus"
    }

    fn read_encoded(&mut self) -> Result<Option<EncodedAudioPacket>> {
        if let Some(pkt) = self.pending_packets.pop_front() {
            return Ok(Some(pkt));
        }

        let n = self.consumer.pop_slice(&mut self.pull_buf);
        if n == 0 {
            std::thread::sleep(Duration::from_millis(2));
            return Ok(None);
        }

        self.resampler.process_into(
            &self.pull_buf[..n],
            self.in_channels,
            self.in_sample_rate,
            OPUS_SAMPLE_RATE,
            1.0,
            &mut self.pcm_48k_queue,
        );

        let frame_samples = self.encoder.frame_samples_interleaved();
        while self.pcm_48k_queue.len() >= frame_samples {
            let chunk: Vec<f32> = self.pcm_48k_queue.drain(..frame_samples).collect();
            let active = self.rms.observe(&chunk);
            if !self.all_zero_warned && self.rms.is_suspected_all_zero_stall(self.encoder.frame_ms()) {
                self.all_zero_warned = true;
                warn!(
                    "macOS Process Tap produced sustained all-zero audio (>3s); verify NSAudioCaptureUsageDescription and System Audio TCC permission"
                );
            } else if active {
                self.all_zero_warned = false;
            }
            if !active && self.cfg.enable_dtx && self.rms.consecutive_silent_frames() > 40 {
                continue;
            }
            let encoded = self.encoder.encode_frame(&chunk)?;
            let pts_us = self.started_at.elapsed().as_micros() as u64;
            self.pending_packets.push_back(EncodedAudioPacket {
                pts_us,
                frame_ms: self.encoder.frame_ms(),
                data: encoded,
            });
        }

        Ok(self.pending_packets.pop_front())
    }

    fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) {
        let _ = self.encoder.set_bitrate_kbps(bitrate_kbps);
    }

    fn set_expected_loss_pct(&mut self, loss_pct: u8) {
        self.encoder.set_expected_loss_pct(loss_pct);
    }
}
