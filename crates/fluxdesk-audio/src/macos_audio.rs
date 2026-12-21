#![cfg(target_os = "macos")]

use std::cell::{OnceCell, UnsafeCell};
use std::collections::VecDeque;
use std::ffi::{CStr, c_char, c_void};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use block2::RcBlock;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use objc2::encode::{Encode, Encoding};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, Bool, NSObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_foundation::{NSArray, NSError, NSString};
use tracing::{info, warn};

use crate::opus_codec::{OPUS_SAMPLE_RATE, OpusAudioEncoder};
use crate::resampler::StereoResampler;
use crate::ring::{SpscConsumer, SpscProducer, create_spsc_ring};
use crate::rms::RmsSilenceDetector;
use crate::{AudioCapturer, AudioCodecConfig, EncodedAudioPacket};

type CMSampleBufferRef = *mut c_void;
type CMBlockBufferRef = *mut c_void;
type DispatchQueueRef = *mut c_void;

// SCStreamOutputTypeAudio = 1
const SC_STREAM_OUTPUT_TYPE_AUDIO: isize = 1;
const K_CM_SAMPLE_BUFFER_FLAG_BLOCK_BUFFER_ALWAYS_COPY: u32 = 0;

#[repr(C)]
#[derive(Clone, Copy)]
struct NsOperatingSystemVersion {
    major: isize,
    minor: isize,
    patch: isize,
}

unsafe impl Encode for NsOperatingSystemVersion {
    const ENCODING: Encoding = Encoding::Struct(
        "?",
        &[isize::ENCODING, isize::ENCODING, isize::ENCODING],
    );
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CmTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

unsafe impl Encode for CmTime {
    const ENCODING: Encoding = Encoding::Struct(
        "?",
        &[
            i64::ENCODING,
            i32::ENCODING,
            u32::ENCODING,
            i64::ENCODING,
        ],
    );
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioBufferC {
    number_channels: u32,
    data_byte_size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct AudioBufferList8 {
    number_buffers: u32,
    buffers: [AudioBufferC; 8],
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sbuf: CMSampleBufferRef,
        buffer_list_size_needed_out: *mut usize,
        buffer_list_out: *mut c_void,
        buffer_list_size: usize,
        block_buffer_structure_allocator: *const c_void,
        block_buffer_memory_allocator: *const c_void,
        flags: u32,
        block_buffer_out: *mut CMBlockBufferRef,
    ) -> i32;
}

#[link(name = "ScreenCaptureKit", kind = "framework")]
unsafe extern "C" {}

unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> DispatchQueueRef;
    fn dispatch_release(object: DispatchQueueRef);
}

/// Query macOS `(major, minor, patch)` version via `NSProcessInfo.processInfo.operatingSystemVersion`.
pub fn macos_os_version() -> (isize, isize, isize) {
    autoreleasepool(|_| {
        let Some(cls) = AnyClass::get(c"NSProcessInfo") else {
            return (14, 2, 0);
        };
        unsafe {
            let info: *mut AnyObject = msg_send![cls, processInfo];
            if info.is_null() {
                return (14, 2, 0);
            }
            let ver: NsOperatingSystemVersion = msg_send![info, operatingSystemVersion];
            (ver.major, ver.minor, ver.patch)
        }
    })
}

/// Returns true on macOS 14.2+ where Core Audio Process Taps (`AudioHardwareCreateProcessTap`)
/// are natively supported without third-party virtual audio drivers.
pub fn supports_coreaudio_process_tap() -> bool {
    let (major, minor, _) = macos_os_version();
    major > 14 || (major == 14 && minor >= 2)
}

#[derive(Default)]
struct SckAudioDelegateIvars {
    // Only accessed serially from the dedicated SCK audio GCD serial queue.
    producer: OnceCell<UnsafeCell<SpscProducer>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "FluxDeskSckAudioOutput"]
    #[ivars = SckAudioDelegateIvars]
    struct SckAudioOutputDelegate;

    impl SckAudioOutputDelegate {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output_audio_sample_buffer(
            &self,
            _stream: *mut AnyObject,
            sample_buffer: CMSampleBufferRef,
            output_type: isize,
        ) {
            if output_type != SC_STREAM_OUTPUT_TYPE_AUDIO || sample_buffer.is_null() {
                return;
            }
            let Some(cell) = self.ivars().producer.get() else {
                return;
            };
            let mut abl = AudioBufferList8 {
                number_buffers: 8,
                buffers: [
                    AudioBufferC {
                        number_channels: 0,
                        data_byte_size: 0,
                        data: std::ptr::null_mut(),
                    };
                    8
                ],
            };
            let mut needed_bytes: usize = 0;
            let mut block_buf: CMBlockBufferRef = std::ptr::null_mut();
            let status = unsafe {
                CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
                    sample_buffer,
                    &mut needed_bytes,
                    (&mut abl as *mut AudioBufferList8).cast::<c_void>(),
                    std::mem::size_of::<AudioBufferList8>(),
                    std::ptr::null(),
                    std::ptr::null(),
                    K_CM_SAMPLE_BUFFER_FLAG_BLOCK_BUFFER_ALWAYS_COPY,
                    &mut block_buf,
                )
            };
            if status == 0 {
                // SAFETY: SCK dispatches audio callbacks on our single serial GCD queue.
                let producer = unsafe { &mut *cell.get() };
                let count = (abl.number_buffers as usize).min(abl.buffers.len());
                push_audio_buffers_f32(&abl.buffers[..count], producer);
            } else if needed_bytes > std::mem::size_of::<AudioBufferList8>() {
                let words = needed_bytes.div_ceil(std::mem::size_of::<u64>());
                let mut dyn_buf = vec![0u64; words];
                let retry = unsafe {
                    CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
                        sample_buffer,
                        std::ptr::null_mut(),
                        dyn_buf.as_mut_ptr().cast::<c_void>(),
                        needed_bytes,
                        std::ptr::null(),
                        std::ptr::null(),
                        K_CM_SAMPLE_BUFFER_FLAG_BLOCK_BUFFER_ALWAYS_COPY,
                        &mut block_buf,
                    )
                };
                if retry == 0 {
                    let base = dyn_buf.as_ptr() as *const u8;
                    let num_buffers = unsafe { *(base as *const u32) } as usize;
                    let buffers_offset = std::mem::offset_of!(AudioBufferList8, buffers);
                    let max_buffers = needed_bytes
                        .saturating_sub(buffers_offset)
                        / std::mem::size_of::<AudioBufferC>();
                    let count = num_buffers.min(max_buffers);
                    let buffers = unsafe {
                        std::slice::from_raw_parts(
                            base.add(buffers_offset) as *const AudioBufferC,
                            count,
                        )
                    };
                    let producer = unsafe { &mut *cell.get() };
                    push_audio_buffers_f32(buffers, producer);
                }
            }
            if !block_buf.is_null() {
                unsafe {
                    CFRelease(block_buf);
                }
            }
        }
    }
);

impl SckAudioOutputDelegate {
    fn new(producer: SpscProducer) -> Retained<Self> {
        let this = Self::alloc().set_ivars(SckAudioDelegateIvars::default());
        let obj: Retained<Self> = unsafe { msg_send![super(this), init] };
        let _ = obj.ivars().producer.set(UnsafeCell::new(producer));
        obj
    }
}

#[inline]
fn sanitize_sample(s: f32) -> f32 {
    if s.is_finite() {
        s.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// Zero-allocation helper pushing interleaved or non-interleaved (planar) float32 PCM from
/// ScreenCaptureKit's `AudioBufferList` into the lock-free SPSC ring buffer as stereo interleaved.
fn push_audio_buffers_f32(buffers: &[AudioBufferC], producer: &mut SpscProducer) {
    if buffers.is_empty() {
        return;
    }
    if buffers.len() == 1 {
        let buf = buffers[0];
        if buf.data.is_null() || buf.data_byte_size < 4 {
            return;
        }
        let samples = (buf.data_byte_size as usize) / std::mem::size_of::<f32>();
        let slice = unsafe { std::slice::from_raw_parts(buf.data as *const f32, samples) };
        let ch = (buf.number_channels as usize).max(1);
        push_interleaved_to_stereo(slice, ch, producer);
    } else {
        let left_buf = buffers[0];
        let right_buf = buffers[1];
        if left_buf.data.is_null() || right_buf.data.is_null() {
            return;
        }
        let frames_l = (left_buf.data_byte_size as usize) / std::mem::size_of::<f32>();
        let frames_r = (right_buf.data_byte_size as usize) / std::mem::size_of::<f32>();
        let frames = frames_l.min(frames_r);
        let left = unsafe { std::slice::from_raw_parts(left_buf.data as *const f32, frames) };
        let right = unsafe { std::slice::from_raw_parts(right_buf.data as *const f32, frames) };
        push_planar_stereo_interleaved(left, right, producer);
    }
}

fn push_interleaved_to_stereo(slice: &[f32], channels: usize, producer: &mut SpscProducer) {
    let mut tmp = [0.0f32; 512];
    let frames = slice.len() / channels.max(1);
    let mut idx = 0usize;
    while idx < frames {
        let batch = (frames - idx).min(tmp.len() / 2);
        match channels {
            1 => {
                for i in 0..batch {
                    let s = sanitize_sample(slice[idx + i]);
                    tmp[i * 2] = s;
                    tmp[i * 2 + 1] = s;
                }
            }
            2 => {
                for i in 0..batch {
                    let base = (idx + i) * 2;
                    tmp[i * 2] = sanitize_sample(slice[base]);
                    tmp[i * 2 + 1] = sanitize_sample(slice[base + 1]);
                }
            }
            ch => {
                for i in 0..batch {
                    let base = (idx + i) * ch;
                    tmp[i * 2] = sanitize_sample(slice[base]);
                    tmp[i * 2 + 1] = sanitize_sample(slice[base + 1]);
                }
            }
        }
        let _ = producer.push_frames_aligned(&tmp[..batch * 2], 2);
        idx += batch;
    }
}

fn push_planar_stereo_interleaved(left: &[f32], right: &[f32], producer: &mut SpscProducer) {
    let mut tmp = [0.0f32; 512];
    let frames = left.len().min(right.len());
    let mut idx = 0usize;
    while idx < frames {
        let batch = (frames - idx).min(tmp.len() / 2);
        for i in 0..batch {
            tmp[i * 2] = sanitize_sample(left[idx + i]);
            tmp[i * 2 + 1] = sanitize_sample(right[idx + i]);
        }
        let _ = producer.push_frames_aligned(&tmp[..batch * 2], 2);
        idx += batch;
    }
}

struct SckAudioStreamHandle {
    stream: Retained<AnyObject>,
    _delegate: Retained<SckAudioOutputDelegate>,
    queue: DispatchQueueRef,
}

unsafe impl Send for SckAudioStreamHandle {}

impl Drop for SckAudioStreamHandle {
    fn drop(&mut self) {
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        let completion = RcBlock::new(move |_err: *mut NSError| {
            let _ = tx.send(());
        });
        unsafe {
            let _: () = msg_send![&*self.stream, stopCaptureWithCompletionHandler: &*completion];
        }
        let _ = rx.recv_timeout(Duration::from_secs(2));
        if !self.queue.is_null() {
            unsafe {
                dispatch_release(self.queue);
            }
            self.queue = std::ptr::null_mut();
        }
    }
}

#[allow(dead_code)]
enum AudioBackendHandle {
    ProcessTap(Stream),
    ScreenCaptureKit(SckAudioStreamHandle),
}

/// macOS system audio loopback capturer:
/// - macOS 14.2+: uses Core Audio Process Tap (`cpal` loopback on default output device),
///   respecting all three production redlines (background TCC start with timeout, lock-free
///   page-touched SPSC ring buffer, short-term RMS all-zero detection);
/// - macOS 12.3–14.1 (or when Process Tap initialization fails): automatically falls back to
///   `ScreenCaptureKit` `SCStreamOutputTypeAudio` (`48 kHz` stereo) feeding the same SPSC + Opus pipeline.
pub struct MacOsAudioCapturer {
    _cfg: AudioCodecConfig,
    backend: AudioBackendHandle,
    consumer: SpscConsumer,
    in_sample_rate: u32,
    in_channels: usize,
    resampler: StereoResampler,
    encoder: OpusAudioEncoder,
    rms: RmsSilenceDetector,
    all_zero_warned: bool,
    started_at: Instant,
    next_pts_us: Option<u64>,
    pull_buf: Vec<f32>,
    pcm_48k_queue: Vec<f32>,
    pending_packets: VecDeque<EncodedAudioPacket>,
}

unsafe impl Send for MacOsAudioCapturer {}

impl MacOsAudioCapturer {
    pub fn new(cfg: AudioCodecConfig) -> Result<Self> {
        Self::new_with_clock(cfg, Instant::now())
    }

    pub fn new_with_clock(cfg: AudioCodecConfig, started_at: Instant) -> Result<Self> {
        if supports_coreaudio_process_tap() {
            match Self::try_init_process_tap(cfg, started_at) {
                Ok(cap) => return Ok(cap),
                Err(err) => {
                    warn!(
                        "macOS CoreAudio Process Tap unavailable ({err:#}); falling back to ScreenCaptureKit Audio"
                    );
                }
            }
        } else {
            let (maj, min, patch) = macos_os_version();
            info!(
                "macOS {maj}.{min}.{patch} (< 14.2) detected; using ScreenCaptureKit Audio loopback fallback"
            );
        }

        Self::init_sck_audio_fallback(cfg, started_at)
    }

    fn try_init_process_tap(cfg: AudioCodecConfig, started_at: Instant) -> Result<Self> {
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
                                let _ = producer.push_frames_aligned(data, in_channels);
                            },
                            err_fn,
                            None,
                        )?,
                        SampleFormat::I16 => device.build_input_stream(
                            &stream_cfg,
                            move |data: &[i16], _| {
                                let mut tmp = [0.0f32; 256];
                                let batch_cap = (tmp.len() / in_channels).max(1) * in_channels;
                                let mut offset = 0;
                                while offset + in_channels <= data.len() {
                                    let avail = data.len() - offset;
                                    let n = (avail.min(batch_cap) / in_channels) * in_channels;
                                    for i in 0..n {
                                        tmp[i] = f32::from(data[offset + i]) / 32768.0;
                                    }
                                    let _ = producer.push_frames_aligned(&tmp[..n], in_channels);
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
            _cfg: cfg,
            backend: AudioBackendHandle::ProcessTap(stream),
            consumer,
            in_sample_rate,
            in_channels,
            resampler: StereoResampler::new(),
            encoder,
            rms: RmsSilenceDetector::default(),
            all_zero_warned: false,
            started_at,
            next_pts_us: None,
            pull_buf: vec![0.0f32; 4096],
            pcm_48k_queue: Vec::with_capacity(8192),
            pending_packets: VecDeque::new(),
        })
    }

    fn init_sck_audio_fallback(cfg: AudioCodecConfig, started_at: Instant) -> Result<Self> {
        let in_sample_rate = OPUS_SAMPLE_RATE;
        let in_channels = 2usize;
        let min_samples = ((in_sample_rate as usize) * in_channels * 160) / 1000;
        let (producer, consumer) = create_spsc_ring(min_samples.max(4096));

        let handle = start_sck_audio_stream(producer)?;
        let encoder = OpusAudioEncoder::new(cfg)?;
        info!(
            "macOS ScreenCaptureKit Audio fallback active: {} Hz {}ch",
            in_sample_rate, in_channels
        );

        Ok(Self {
            _cfg: cfg,
            backend: AudioBackendHandle::ScreenCaptureKit(handle),
            consumer,
            in_sample_rate,
            in_channels,
            resampler: StereoResampler::new(),
            encoder,
            rms: RmsSilenceDetector::default(),
            all_zero_warned: false,
            started_at,
            next_pts_us: None,
            pull_buf: vec![0.0f32; 4096],
            pcm_48k_queue: Vec::with_capacity(8192),
            pending_packets: VecDeque::new(),
        })
    }
}

fn start_sck_audio_stream(producer: SpscProducer) -> Result<SckAudioStreamHandle> {
    autoreleasepool(|_| {
        let content_cls = AnyClass::get(c"SCShareableContent")
            .ok_or_else(|| anyhow::anyhow!("ScreenCaptureKit unavailable (requires macOS 12.3+)"))?;
        let filter_cls = AnyClass::get(c"SCContentFilter")
            .ok_or_else(|| anyhow::anyhow!("SCContentFilter unavailable"))?;
        let cfg_cls = AnyClass::get(c"SCStreamConfiguration")
            .ok_or_else(|| anyhow::anyhow!("SCStreamConfiguration unavailable"))?;
        let stream_cls = AnyClass::get(c"SCStream")
            .ok_or_else(|| anyhow::anyhow!("SCStream unavailable"))?;

        let (tx, rx) = mpsc::sync_channel::<Result<Retained<AnyObject>, String>>(1);
        let completion = RcBlock::new(move |content: *mut AnyObject, err: *mut NSError| {
            let res = if !err.is_null() {
                Err(describe_ns_error(err))
            } else if content.is_null() {
                Err("SCShareableContent returned null".to_string())
            } else {
                match unsafe { Retained::retain(content) } {
                    Some(c) => Ok(c),
                    None => Err("failed to retain SCShareableContent".to_string()),
                }
            };
            let _ = tx.send(res);
        });

        unsafe {
            let _: () = msg_send![
                content_cls,
                getShareableContentExcludingDesktopWindows: Bool::NO,
                onScreenWindowsOnly: Bool::YES,
                completionHandler: &*completion
            ];
        }

        let content = match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(c)) => c,
            Ok(Err(msg)) => bail!("SCK Audio SCShareableContent failed: {msg}"),
            Err(_) => bail!("SCK Audio SCShareableContent timed out"),
        };

        unsafe {
            let displays: *mut AnyObject = msg_send![&*content, displays];
            if displays.is_null() {
                bail!("SCK Audio: SCShareableContent.displays is null");
            }
            let count: usize = msg_send![displays, count];
            if count == 0 {
                bail!("SCK Audio: no displays available");
            }
            let first_display: *mut AnyObject = msg_send![displays, objectAtIndex: 0usize];
            let display = Retained::retain(first_display)
                .ok_or_else(|| anyhow::anyhow!("SCK Audio: failed to retain display"))?;

            let empty_windows = NSArray::<AnyObject>::new();
            let filter_alloc: *mut AnyObject = msg_send![filter_cls, alloc];
            let filter: Retained<AnyObject> = Retained::from_raw(msg_send![
                filter_alloc,
                initWithDisplay: &*display,
                excludingWindows: &*empty_windows
            ])
            .ok_or_else(|| anyhow::anyhow!("SCK Audio: SCContentFilter init failed"))?;

            let cfg_alloc: *mut AnyObject = msg_send![cfg_cls, alloc];
            let sc_cfg: Retained<AnyObject> = Retained::from_raw(msg_send![cfg_alloc, init])
                .ok_or_else(|| anyhow::anyhow!("SCK Audio: SCStreamConfiguration init failed"))?;

            // Minimal video footprint since only SCStreamOutputTypeAudio is attached.
            let _: () = msg_send![&*sc_cfg, setWidth: 2usize];
            let _: () = msg_send![&*sc_cfg, setHeight: 2usize];
            let _: () = msg_send![
                &*sc_cfg,
                setMinimumFrameInterval: CmTime {
                    value: 1,
                    timescale: 1,
                    flags: 1,
                    epoch: 0,
                }
            ];
            let _: () = msg_send![&*sc_cfg, setCapturesAudio: Bool::YES];
            let _: () = msg_send![&*sc_cfg, setExcludesCurrentProcessAudio: Bool::YES];
            let _: () = msg_send![&*sc_cfg, setSampleRate: OPUS_SAMPLE_RATE as isize];
            let _: () = msg_send![&*sc_cfg, setChannelCount: 2isize];

            let stream_alloc: *mut AnyObject = msg_send![stream_cls, alloc];
            let stream: Retained<AnyObject> = Retained::from_raw(msg_send![
                stream_alloc,
                initWithFilter: &*filter,
                configuration: &*sc_cfg,
                delegate: std::ptr::null_mut::<AnyObject>()
            ])
            .ok_or_else(|| anyhow::anyhow!("SCK Audio: SCStream init failed"))?;

            let delegate = SckAudioOutputDelegate::new(producer);
            let label = CStr::from_bytes_with_nul(b"io.fluxdesk.sck.audio\0").unwrap();
            let queue = dispatch_queue_create(label.as_ptr(), std::ptr::null());
            if queue.is_null() {
                bail!("SCK Audio: dispatch_queue_create failed");
            }

            let mut ns_err: *mut NSError = std::ptr::null_mut();
            let added: Bool = msg_send![
                &*stream,
                addStreamOutput: &*delegate,
                type: SC_STREAM_OUTPUT_TYPE_AUDIO,
                sampleHandlerQueue: queue,
                error: &mut ns_err
            ];
            if !added.as_bool() {
                let msg = describe_ns_error(ns_err);
                dispatch_release(queue);
                bail!("SCK Audio addStreamOutput failed: {msg}");
            }

            let (start_tx, start_rx) = mpsc::sync_channel::<Result<(), String>>(1);
            let start_cb = RcBlock::new(move |err: *mut NSError| {
                let res = if err.is_null() {
                    Ok(())
                } else {
                    Err(describe_ns_error(err))
                };
                let _ = start_tx.send(res);
            });
            let _: () = msg_send![&*stream, startCaptureWithCompletionHandler: &*start_cb];

            match start_rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Ok(())) => Ok(SckAudioStreamHandle {
                    stream,
                    _delegate: delegate,
                    queue,
                }),
                Ok(Err(msg)) => {
                    dispatch_release(queue);
                    bail!("SCK Audio startCapture failed: {msg}");
                }
                Err(_) => {
                    dispatch_release(queue);
                    bail!("SCK Audio startCapture timed out");
                }
            }
        }
    })
}

fn describe_ns_error(err: *mut NSError) -> String {
    if err.is_null() {
        return "unknown ScreenCaptureKit audio error".to_string();
    }
    unsafe {
        let desc: Retained<NSString> = msg_send![err, localizedDescription];
        desc.to_string()
    }
}

impl AudioCapturer for MacOsAudioCapturer {
    fn backend_name(&self) -> &'static str {
        match self.backend {
            AudioBackendHandle::ProcessTap(_) => "macos-coreaudio-process-tap-opus",
            AudioBackendHandle::ScreenCaptureKit(_) => "macos-sck-audio-opus",
        }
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
            let active = self.rms.observe(&chunk);
            if !self.all_zero_warned && self.rms.is_suspected_all_zero_stall(self.encoder.frame_ms()) {
                self.all_zero_warned = true;
                warn!(
                    "macOS audio loopback produced sustained all-zero audio (>3s); verify NSAudioCaptureUsageDescription and System Audio TCC permission"
                );
            } else if active {
                self.all_zero_warned = false;
            }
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

        Ok(self.pending_packets.pop_front())
    }

    fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) {
        let _ = self.encoder.set_bitrate_kbps(bitrate_kbps);
    }

    fn set_expected_loss_pct(&mut self, loss_pct: u8) {
        self.encoder.set_expected_loss_pct(loss_pct);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_version_query_and_planar_interleave() {
        let (major, _minor, _patch) = macos_os_version();
        assert!(major >= 12, "unexpected macOS major version {major}");

        let (mut prod, mut cons) = create_spsc_ring(64);
        push_planar_stereo_interleaved(&[0.25, 0.5, 0.75], &[-0.25, -0.5, -0.75], &mut prod);
        let mut out = [0.0f32; 6];
        let n = cons.pop_slice(&mut out);
        assert_eq!(n, 6);
        assert_eq!(out, [0.25, -0.25, 0.5, -0.5, 0.75, -0.75]);
    }

    #[test]
    fn interleaved_mono_and_multichannel_normalize_to_stereo() {
        let (mut prod, mut cons) = create_spsc_ring(64);
        push_interleaved_to_stereo(&[0.5, -2.0], 1, &mut prod);
        let mut mono_out = [0.0f32; 4];
        assert_eq!(cons.pop_slice(&mut mono_out), 4);
        assert_eq!(mono_out, [0.5, 0.5, -1.0, -1.0]);

        // 6-channel interleaved (5.1): keep L/R channels only
        let surround = [0.1, -0.1, 0.9, 0.8, 0.7, 0.6, 0.2, -0.2, 0.5, 0.4, 0.3, 0.2];
        push_interleaved_to_stereo(&surround, 6, &mut prod);
        let mut stereo_out = [0.0f32; 4];
        assert_eq!(cons.pop_slice(&mut stereo_out), 4);
        assert_eq!(stereo_out, [0.1, -0.1, 0.2, -0.2]);
    }
}
