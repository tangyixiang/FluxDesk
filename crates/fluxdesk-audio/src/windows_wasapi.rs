use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    DEVICE_STATE, EDataFlow, ERole, IAudioCaptureClient, IAudioClient, IAudioRenderClient,
    IMMDevice, IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl,
    MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eConsole, eRender,
};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{GUID, PCWSTR, implement};

use crate::opus_codec::{OPUS_SAMPLE_RATE, OpusAudioEncoder};
use crate::resampler::StereoResampler;
use crate::rms::RmsSilenceDetector;
use crate::{AudioCapturer, AudioCodecConfig, EncodedAudioPacket};

const WAVE_FORMAT_PCM_TAG: u16 = 1;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
// Standard KSDATAFORMAT_SUBTYPE_PCM ({00000001-0000-0010-8000-00aa00389b71}).
const KSDATAFORMAT_SUBTYPE_PCM_GUID: GUID =
    GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
// Standard KSDATAFORMAT_SUBTYPE_IEEE_FLOAT ({00000003-0000-0010-8000-00aa00389b71}).
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT_GUID: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

#[implement(IMMNotificationClient)]
struct DefaultRenderChangeWatcher {
    device_changed: Arc<AtomicBool>,
}

impl IMMNotificationClient_Impl for DefaultRenderChangeWatcher_Impl {
    fn OnDeviceStateChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _dwnewstate: DEVICE_STATE,
    ) -> windows::core::Result<()> {
        self.device_changed.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        self.device_changed.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == eRender && role == eConsole {
            self.device_changed.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _key: &windows::Win32::Foundation::PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SampleLayout {
    F32,
    I16,
    I24Packed,
    I32,
}

struct ActiveWasapiSession {
    capture_client_audio: IAudioClient,
    capture_client: IAudioCaptureClient,
    /// Optional silent shared render client keeping the WASAPI loopback clock pumping
    /// even when no app is playing audio (eliminates the Windows silent-stop-packet trap).
    silent_render_audio: Option<IAudioClient>,
    event_handle: Option<HANDLE>,
    sample_rate: u32,
    channels: usize,
    layout: SampleLayout,
}

impl Drop for ActiveWasapiSession {
    fn drop(&mut self) {
        unsafe {
            let _ = self.capture_client_audio.Stop();
            if let Some(ref render) = self.silent_render_audio {
                let _ = render.Stop();
            }
            if let Some(handle) = self.event_handle {
                if !handle.is_invalid() {
                    let _ = CloseHandle(handle);
                }
            }
        }
    }
}

/// Native Windows WASAPI Loopback capturer with:
/// 1) Silent render pump solving the Windows silent-stop-packet trap;
/// 2) `IMMNotificationClient` default render endpoint hot-swap & automatic rebuild;
/// 3) Graceful backoff/recovery on `AUDCLNT_E_DEVICE_IN_USE` (exclusive pro-audio mode);
/// 4) Resampling to 48 kHz stereo + low-delay Opus encoding (5 ms / 10 ms).
pub struct WasapiLoopbackCapturer {
    cfg: AudioCodecConfig,
    enumerator: IMMDeviceEnumerator,
    notification_client: IMMNotificationClient,
    device_changed: Arc<AtomicBool>,
    session: Option<ActiveWasapiSession>,
    last_rebuild_attempt: Instant,
    resampler: StereoResampler,
    encoder: OpusAudioEncoder,
    rms: RmsSilenceDetector,
    started_at: Instant,
    next_pts_us: Option<u64>,
    raw_f32_buf: Vec<f32>,
    pcm_48k_queue: Vec<f32>,
    pending_packets: std::collections::VecDeque<EncodedAudioPacket>,
}

// SAFETY: COM apartment is initialized MTA (`COINIT_MULTITHREADED`) and `WasapiLoopbackCapturer`
// is exclusively owned by the host audio capture thread.
unsafe impl Send for WasapiLoopbackCapturer {}

impl WasapiLoopbackCapturer {
    pub fn new(cfg: AudioCodecConfig) -> Result<Self> {
        Self::new_with_clock(cfg, Instant::now())
    }

    pub fn new_with_clock(cfg: AudioCodecConfig, started_at: Instant) -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let enumerator: IMMDeviceEnumerator = unsafe {
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .context("CoCreateInstance(MMDeviceEnumerator) failed")?
        };
        let device_changed = Arc::new(AtomicBool::new(false));
        let watcher = DefaultRenderChangeWatcher {
            device_changed: Arc::clone(&device_changed),
        };
        let notification_client: IMMNotificationClient = watcher.into();
        unsafe {
            let _ = enumerator.RegisterEndpointNotificationCallback(&notification_client);
        }

        let encoder = OpusAudioEncoder::new(cfg)?;
        let mut capturer = Self {
            cfg,
            enumerator,
            notification_client,
            device_changed,
            session: None,
            last_rebuild_attempt: Instant::now() - Duration::from_secs(5),
            resampler: StereoResampler::new(),
            encoder,
            rms: RmsSilenceDetector::default(),
            started_at,
            next_pts_us: None,
            raw_f32_buf: Vec::with_capacity(4096),
            pcm_48k_queue: Vec::with_capacity(8192),
            pending_packets: std::collections::VecDeque::new(),
        };
        if let Err(err) = capturer.rebuild_session() {
            warn!("initial WASAPI loopback open deferred: {err:#}");
        }
        Ok(capturer)
    }

    fn rebuild_session(&mut self) -> Result<()> {
        self.session = None;
        self.resampler.reset();
        self.pcm_48k_queue.clear();
        self.next_pts_us = None;
        self.last_rebuild_attempt = Instant::now();
        self.device_changed.store(false, Ordering::Relaxed);

        let device: IMMDevice = unsafe {
            self.enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .context("no default WASAPI render endpoint found")?
        };

        let mut capture_client_audio: IAudioClient = unsafe {
            device
                .Activate(CLSCTX_ALL, None)
                .context("IMMDevice::Activate(IAudioClient) failed")?
        };

        let mix_ptr = unsafe {
            capture_client_audio
                .GetMixFormat()
                .context("IAudioClient::GetMixFormat failed")?
        };
        let format_res = unsafe { parse_wave_format(mix_ptr) };
        let (sample_rate, channels, layout) = match format_res {
            Ok(parsed) => parsed,
            Err(err) => {
                unsafe {
                    CoTaskMemFree(Some(mix_ptr as *const _));
                }
                return Err(err);
            }
        };

        let event_handle = unsafe {
            CreateEventW(None, false, false, None).context("CreateEventW for WASAPI failed")?
        };

        // 20 ms buffer duration (in 100-ns HNS units) for ultra-low-latency loopback
        let hns_buffer_duration: i64 = 200_000;
        let init_res = unsafe {
            capture_client_audio.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                hns_buffer_duration,
                0,
                mix_ptr,
                None,
            )
        };

        let active_event = match init_res {
            Ok(()) => {
                unsafe {
                    CoTaskMemFree(Some(mix_ptr as *const _));
                }
                if let Err(err) = unsafe { capture_client_audio.SetEventHandle(event_handle) } {
                    unsafe {
                        let _ = CloseHandle(event_handle);
                    }
                    return Err(err).context("IAudioClient::SetEventHandle failed");
                }
                Some(event_handle)
            }
            Err(err) if err.code() == AUDCLNT_E_DEVICE_IN_USE => {
                unsafe {
                    CoTaskMemFree(Some(mix_ptr as *const _));
                    let _ = CloseHandle(event_handle);
                }
                bail!("WASAPI render device is in exclusive mode (AUDCLNT_E_DEVICE_IN_USE)");
            }
            Err(event_err) => {
                unsafe {
                    let _ = CloseHandle(event_handle);
                }
                warn!(
                    "WASAPI loopback EVENTCALLBACK unsupported ({event_err}); retrying timer-driven loopback"
                );
                capture_client_audio = unsafe {
                    device
                        .Activate(CLSCTX_ALL, None)
                        .context("IMMDevice::Activate(IAudioClient) retry failed")?
                };
                let retry_res = unsafe {
                    capture_client_audio.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_LOOPBACK,
                        hns_buffer_duration,
                        0,
                        mix_ptr,
                        None,
                    )
                };
                unsafe {
                    CoTaskMemFree(Some(mix_ptr as *const _));
                }
                if let Err(err) = retry_res {
                    if err.code() == AUDCLNT_E_DEVICE_IN_USE {
                        bail!("WASAPI render device is in exclusive mode (AUDCLNT_E_DEVICE_IN_USE)");
                    }
                    return Err(err).context("IAudioClient::Initialize(LOOPBACK) failed");
                }
                None
            }
        };

        let capture_client: IAudioCaptureClient = unsafe {
            capture_client_audio
                .GetService()
                .context("IAudioClient::GetService(IAudioCaptureClient) failed")?
        };

        // Attach a zero-filled silent render client on the same endpoint so WASAPI keeps
        // delivering loopback clock ticks even when the host desktop is silent.
        let silent_render_audio = open_silent_render_pump(&device).ok();

        unsafe {
            capture_client_audio
                .Start()
                .context("IAudioClient::Start(LOOPBACK) failed")?;
        }

        info!(
            "WASAPI loopback active: {} Hz {}ch {:?} (event_cb={}, silent_pump={})",
            sample_rate,
            channels,
            layout,
            active_event.is_some(),
            silent_render_audio.is_some()
        );

        self.session = Some(ActiveWasapiSession {
            capture_client_audio,
            capture_client,
            silent_render_audio,
            event_handle: active_event,
            sample_rate,
            channels,
            layout,
        });
        Ok(())
    }

    fn drain_capture_packets(&mut self) -> Result<()> {
        let Some(sess) = self.session.as_mut() else {
            return Ok(());
        };
        if let Some(event_handle) = sess.event_handle {
            let wait_ms = u32::from(self.cfg.frame_ms.max(5)) * 2;
            unsafe {
                let _ = WaitForSingleObject(event_handle, wait_ms);
            }
        } else {
            let poll_ms = u64::from((self.cfg.frame_ms / 2).max(2));
            std::thread::sleep(Duration::from_millis(poll_ms));
        }

        loop {
            let packet_frames = match unsafe { sess.capture_client.GetNextPacketSize() } {
                Ok(n) => n,
                Err(err) if err.code() == AUDCLNT_E_DEVICE_INVALIDATED || err.code() == AUDCLNT_E_DEVICE_IN_USE => {
                    warn!("WASAPI loopback invalidated ({err}); scheduling rebuild");
                    self.device_changed.store(true, Ordering::Relaxed);
                    break;
                }
                Err(err) => return Err(err.into()),
            };
            if packet_frames == 0 {
                break;
            }

            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut flags: u32 = 0;
            if let Err(err) = unsafe {
                sess.capture_client
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
            } {
                if err.code() == AUDCLNT_E_DEVICE_INVALIDATED || err.code() == AUDCLNT_E_DEVICE_IN_USE {
                    self.device_changed.store(true, Ordering::Relaxed);
                    break;
                }
                return Err(err.into());
            }

            let total_samples = (num_frames as usize) * sess.channels;
            self.raw_f32_buf.clear();
            if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                self.raw_f32_buf.resize(total_samples, 0.0);
            } else {
                let bytes_per_sample = match sess.layout {
                    SampleLayout::F32 | SampleLayout::I32 => 4,
                    SampleLayout::I16 => 2,
                    SampleLayout::I24Packed => 3,
                };
                let raw_bytes = unsafe {
                    std::slice::from_raw_parts(data_ptr, total_samples * bytes_per_sample)
                };
                decode_pcm_into_f32(sess.layout, raw_bytes, total_samples, &mut self.raw_f32_buf);
            }

            unsafe {
                let _ = sess.capture_client.ReleaseBuffer(num_frames);
            }

            self.resampler.process_into(
                &self.raw_f32_buf,
                sess.channels,
                sess.sample_rate,
                OPUS_SAMPLE_RATE,
                1.0,
                &mut self.pcm_48k_queue,
            );
        }

        let frame_samples = self.encoder.frame_samples_interleaved();
        let batch_frames = (self.pcm_48k_queue.len() / frame_samples) as u64;
        let frame_us = u64::from(self.encoder.frame_ms()) * 1000;
        if batch_frames > 0 {
            let now_us = self.started_at.elapsed().as_micros() as u64;
            let expected_start =
                now_us.saturating_sub(frame_us.saturating_mul(batch_frames.saturating_sub(1)));
            let needs_resync = match self.next_pts_us {
                Some(next) => next.abs_diff(expected_start) > 80_000,
                None => true,
            };
            if needs_resync {
                self.next_pts_us = Some(expected_start);
            }
        }

        while self.pcm_48k_queue.len() >= frame_samples {
            let chunk: Vec<f32> = self.pcm_48k_queue.drain(..frame_samples).collect();
            let _ = self.rms.observe(&chunk);
            let encoded = self.encoder.encode_frame(&chunk)?;
            let pts_us = self
                .next_pts_us
                .unwrap_or_else(|| self.started_at.elapsed().as_micros() as u64);
            self.next_pts_us = Some(pts_us.saturating_add(frame_us));
            self.pending_packets.push_back(EncodedAudioPacket {
                pts_us,
                frame_ms: self.encoder.frame_ms(),
                data: encoded,
            });
        }
        Ok(())
    }
}

impl Drop for WasapiLoopbackCapturer {
    fn drop(&mut self) {
        self.session = None;
        unsafe {
            let _ = self
                .enumerator
                .UnregisterEndpointNotificationCallback(&self.notification_client);
        }
    }
}

impl AudioCapturer for WasapiLoopbackCapturer {
    fn backend_name(&self) -> &'static str {
        "wasapi-loopback-opus"
    }

    fn read_encoded(&mut self) -> Result<Option<EncodedAudioPacket>> {
        if let Some(pkt) = self.pending_packets.pop_front() {
            return Ok(Some(pkt));
        }

        if self.device_changed.load(Ordering::Relaxed) || self.session.is_none() {
            if self.last_rebuild_attempt.elapsed() >= Duration::from_millis(250) {
                if let Err(err) = self.rebuild_session() {
                    debug!("WASAPI loopback rebuild retry pending: {err:#}");
                    std::thread::sleep(Duration::from_millis(20));
                    return Ok(None);
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
                return Ok(None);
            }
        }

        self.drain_capture_packets()?;
        Ok(self.pending_packets.pop_front())
    }

    fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) {
        let _ = self.encoder.set_bitrate_kbps(bitrate_kbps);
    }

    fn set_expected_loss_pct(&mut self, loss_pct: u8) {
        self.encoder.set_expected_loss_pct(loss_pct);
    }
}

fn decode_pcm_into_f32(
    layout: SampleLayout,
    raw_bytes: &[u8],
    total_samples: usize,
    out: &mut Vec<f32>,
) {
    out.reserve(total_samples);
    match layout {
        SampleLayout::F32 => {
            for chunk in raw_bytes.chunks_exact(4).take(total_samples) {
                let s = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                let clean = if s.is_finite() {
                    s.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                out.push(clean);
            }
        }
        SampleLayout::I16 => {
            for chunk in raw_bytes.chunks_exact(2).take(total_samples) {
                let s = i16::from_le_bytes([chunk[0], chunk[1]]);
                out.push((f32::from(s) / 32768.0).clamp(-1.0, 1.0));
            }
        }
        SampleLayout::I24Packed => {
            for chunk in raw_bytes.chunks_exact(3).take(total_samples) {
                let sign = if (chunk[2] & 0x80) != 0 { 0xFF } else { 0x00 };
                let s = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], sign]);
                out.push(((s as f32) / 8_388_608.0).clamp(-1.0, 1.0));
            }
        }
        SampleLayout::I32 => {
            for chunk in raw_bytes.chunks_exact(4).take(total_samples) {
                let s = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                out.push(((s as f32) / 2_147_483_648.0).clamp(-1.0, 1.0));
            }
        }
    }
}

unsafe fn parse_wave_format(mix_ptr: *const WAVEFORMATEX) -> Result<(u32, usize, SampleLayout)> {
    let wf = unsafe { *mix_ptr };
    let sample_rate = wf.nSamplesPerSec;
    let channels = usize::from(wf.nChannels).max(1);
    let tag = wf.wFormatTag;
    let bits = wf.wBitsPerSample;

    let layout = if tag == WAVE_FORMAT_IEEE_FLOAT as u16 && bits == 32 {
        SampleLayout::F32
    } else if tag == WAVE_FORMAT_PCM_TAG {
        match bits {
            16 => SampleLayout::I16,
            24 => SampleLayout::I24Packed,
            32 => SampleLayout::I32,
            other => bail!("unsupported WASAPI PCM bit depth: {other}"),
        }
    } else if tag == WAVE_FORMAT_EXTENSIBLE_TAG {
        let ext = unsafe { *(mix_ptr as *const WAVEFORMATEXTENSIBLE) };
        let sub = ext.SubFormat;
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT_GUID && bits == 32 {
            SampleLayout::F32
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM_GUID {
            match bits {
                16 => SampleLayout::I16,
                24 => SampleLayout::I24Packed,
                32 => SampleLayout::I32,
                other => bail!("unsupported WASAPI extensible PCM bit depth: {other}"),
            }
        } else {
            bail!(
                "unsupported WASAPI extensible mix format (bits={bits}, subformat={sub:?})"
            );
        }
    } else {
        bail!("unsupported WASAPI mix format (tag=0x{tag:04x}, bits={bits})");
    };
    Ok((sample_rate, channels, layout))
}

fn open_silent_render_pump(device: &IMMDevice) -> Result<IAudioClient> {
    let render_audio: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };
    let mix_ptr = unsafe { render_audio.GetMixFormat()? };
    let init_res = unsafe {
        render_audio.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            0,
            200_000,
            0,
            mix_ptr,
            None,
        )
    };
    unsafe {
        CoTaskMemFree(Some(mix_ptr as *const _));
    }
    init_res?;

    let frames = unsafe { render_audio.GetBufferSize()? };
    let render_client: IAudioRenderClient = unsafe { render_audio.GetService()? };
    unsafe {
        let ptr = render_client.GetBuffer(frames)?;
        if !ptr.is_null() {
            render_client.ReleaseBuffer(frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
        }
        render_audio.Start()?;
    }
    Ok(render_audio)
}
