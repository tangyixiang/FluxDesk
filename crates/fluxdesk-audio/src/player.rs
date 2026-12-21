use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use tracing::{info, warn};

use crate::opus_codec::{OPUS_SAMPLE_RATE, OpusAudioDecoder};
use crate::resampler::StereoResampler;
use crate::ring::{SpscProducer, create_spsc_ring};
use crate::{AudioCodecConfig, AudioPlayer, EncodedAudioPacket};

const UNDERRUN_FADEOUT_FRAMES: usize = 32;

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
    stream_failed: Arc<AtomicBool>,
    last_rebuild_attempt: Instant,
    decode_scratch: Vec<f32>,
    resample_scratch: Vec<f32>,
    device_scratch: Vec<f32>,
}

// SAFETY: `cpal::Stream` is kept alive for the lifetime of `CpalAudioPlayer` and dropped on the
// same audio pipeline thread that owns `CpalAudioPlayer`; no concurrent access occurs.
unsafe impl Send for CpalAudioPlayer {}

struct OpenedOutputStream {
    stream: Stream,
    producer: SpscProducer,
    out_sample_rate: u32,
    out_channels: usize,
}

fn open_default_output_stream(
    muted: &Arc<AtomicBool>,
    stream_failed: &Arc<AtomicBool>,
) -> Result<OpenedOutputStream> {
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

    // ~160 ms lock-free ring capacity in device interleaved samples (page-touched upfront).
    let min_samples = ((out_sample_rate as usize) * out_channels * 160) / 1000;
    let (producer, mut consumer) = create_spsc_ring(min_samples.max(4096));
    let muted_cb = Arc::clone(muted);
    let failed_cb = Arc::clone(stream_failed);
    stream_failed.store(false, Ordering::Relaxed);

    // Strictly zero logging/allocation inside the RT error callback.
    let err_fn = move |_err| {
        failed_cb.store(true, Ordering::Relaxed);
    };

    let ch = out_channels;
    let stream = match sample_format {
        SampleFormat::F32 => {
            let mut last_frame = vec![0.0f32; ch];
            device.build_output_stream(
                &stream_cfg,
                move |data: &mut [f32], _| {
                    let read = consumer.pop_slice(data);
                    let aligned_read = (read / ch) * ch;
                    if aligned_read >= ch {
                        last_frame.copy_from_slice(&data[aligned_read - ch..aligned_read]);
                    }
                    if aligned_read < data.len() {
                        fill_underrun_fadeout_f32(&mut data[aligned_read..], ch, &mut last_frame);
                    }
                    if muted_cb.load(Ordering::Relaxed) {
                        data.fill(0.0);
                        last_frame.fill(0.0);
                    }
                },
                err_fn,
                None,
            )?
        }
        SampleFormat::I16 => {
            let mut last_frame = vec![0.0f32; ch];
            device.build_output_stream(
                &stream_cfg,
                move |data: &mut [i16], _| {
                    let is_muted = muted_cb.load(Ordering::Relaxed);
                    let mut tmp = [0.0f32; 256];
                    let chunk_cap = (tmp.len() / ch).max(1) * ch;
                    let mut offset = 0;
                    while offset < data.len() {
                        let chunk = (data.len() - offset).min(chunk_cap);
                        let n = consumer.pop_slice(&mut tmp[..chunk]);
                        let aligned_n = (n / ch) * ch;
                        if aligned_n >= ch {
                            last_frame.copy_from_slice(&tmp[aligned_n - ch..aligned_n]);
                        }
                        if aligned_n < chunk {
                            fill_underrun_fadeout_f32(&mut tmp[aligned_n..chunk], ch, &mut last_frame);
                        }
                        if is_muted {
                            data[offset..offset + chunk].fill(0);
                            last_frame.fill(0.0);
                        } else {
                            for i in 0..chunk {
                                data[offset + i] =
                                    (tmp[i].clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16;
                            }
                        }
                        offset += chunk;
                    }
                },
                err_fn,
                None,
            )?
        }
        SampleFormat::U16 => {
            let mut last_frame = vec![0.0f32; ch];
            device.build_output_stream(
                &stream_cfg,
                move |data: &mut [u16], _| {
                    let is_muted = muted_cb.load(Ordering::Relaxed);
                    let mut tmp = [0.0f32; 256];
                    let chunk_cap = (tmp.len() / ch).max(1) * ch;
                    let mut offset = 0;
                    while offset < data.len() {
                        let chunk = (data.len() - offset).min(chunk_cap);
                        let n = consumer.pop_slice(&mut tmp[..chunk]);
                        let aligned_n = (n / ch) * ch;
                        if aligned_n >= ch {
                            last_frame.copy_from_slice(&tmp[aligned_n - ch..aligned_n]);
                        }
                        if aligned_n < chunk {
                            fill_underrun_fadeout_f32(&mut tmp[aligned_n..chunk], ch, &mut last_frame);
                        }
                        if is_muted {
                            data[offset..offset + chunk].fill(u16::MAX / 2);
                            last_frame.fill(0.0);
                        } else {
                            for i in 0..chunk {
                                let norm =
                                    (tmp[i].clamp(-1.0, 1.0) * 0.5 + 0.5) * f32::from(u16::MAX);
                                data[offset + i] = norm as u16;
                            }
                        }
                        offset += chunk;
                    }
                },
                err_fn,
                None,
            )?
        }
        other => anyhow::bail!("unsupported cpal output sample format: {other:?}"),
    };

    stream.play().context("failed to start cpal output stream")?;
    info!(
        "cpal audio output started: {} Hz {}ch ({:?})",
        out_sample_rate, out_channels, sample_format
    );

    Ok(OpenedOutputStream {
        stream,
        producer,
        out_sample_rate,
        out_channels,
    })
}

#[inline]
fn fill_underrun_fadeout_f32(dst: &mut [f32], channels: usize, last_frame: &mut [f32]) {
    let ch = channels.max(1);
    let total_frames = dst.len() / ch;
    let fade_frames = total_frames.min(UNDERRUN_FADEOUT_FRAMES);
    let has_energy = last_frame.iter().any(|&s| s.abs() > 1e-5);
    if has_energy && fade_frames > 0 {
        for f in 0..fade_frames {
            let gain = 1.0 - ((f + 1) as f32 / (fade_frames + 1) as f32);
            let base = f * ch;
            for c in 0..ch {
                dst[base + c] = last_frame[c] * gain;
            }
        }
        let rem_start = fade_frames * ch;
        if rem_start < dst.len() {
            dst[rem_start..].fill(0.0);
        }
    } else {
        dst.fill(0.0);
    }
    last_frame.fill(0.0);
}

impl CpalAudioPlayer {
    pub fn new(cfg: AudioCodecConfig) -> Result<Self> {
        let muted = Arc::new(AtomicBool::new(false));
        let stream_failed = Arc::new(AtomicBool::new(false));
        let opened = open_default_output_stream(&muted, &stream_failed)?;

        Ok(Self {
            _stream: opened.stream,
            producer: opened.producer,
            decoder: OpusAudioDecoder::new(cfg.frame_ms)?,
            resampler: StereoResampler::new(),
            out_sample_rate: opened.out_sample_rate,
            out_channels: opened.out_channels,
            playback_rate: 1.0,
            muted,
            stream_failed,
            last_rebuild_attempt: Instant::now() - Duration::from_secs(2),
            decode_scratch: Vec::with_capacity(1920),
            resample_scratch: Vec::with_capacity(4096),
            device_scratch: Vec::with_capacity(4096),
        })
    }

    fn maybe_recover_output_stream(&mut self) {
        if !self.stream_failed.load(Ordering::Relaxed) {
            return;
        }
        if self.last_rebuild_attempt.elapsed() < Duration::from_millis(500) {
            return;
        }
        self.last_rebuild_attempt = Instant::now();
        match open_default_output_stream(&self.muted, &self.stream_failed) {
            Ok(opened) => {
                self._stream = opened.stream;
                self.producer = opened.producer;
                self.out_sample_rate = opened.out_sample_rate;
                self.out_channels = opened.out_channels;
                self.resampler.reset();
                info!("recovered cpal audio output stream after device change/error");
            }
            Err(err) => {
                warn!("cpal audio output recovery deferred: {err:#}");
            }
        }
    }

    fn enqueue_decoded_stereo(&mut self) {
        self.maybe_recover_output_stream();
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
            let _ = self.producer.push_frames_aligned(&self.resample_scratch, 2);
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
        let _ = self
            .producer
            .push_frames_aligned(&self.device_scratch, self.out_channels);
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

    fn buffered_ms(&self) -> u32 {
        let samples_per_ms = (self.out_sample_rate as usize * self.out_channels) / 1000;
        if samples_per_ms == 0 {
            return 0;
        }
        (self.producer.queued_len() / samples_per_ms) as u32
    }
}
