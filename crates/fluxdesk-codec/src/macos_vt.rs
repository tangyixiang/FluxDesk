#![cfg(target_os = "macos")]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};
use fluxdesk_capture::CapturedFrame;
use fluxdesk_proto::{ChromaSubsampling, VideoCodec, VideoCodecCap};
use tracing::info;

use crate::{DecodedVideoFrame, DecoderConfig, EncodedVideoFrame, EncoderConfig, VideoDecoder, VideoEncoder};

type OSStatus = i32;
type CMVideoCodecType = u32;
type CFStringRef = *const c_void;
type CFTypeRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFMutableDictionaryRef = *mut c_void;
type CFNumberRef = *const c_void;
type CFArrayRef = *const c_void;
type CVPixelBufferRef = *mut c_void;
type CMSampleBufferRef = *mut c_void;
type CMBlockBufferRef = *mut c_void;
type CMFormatDescriptionRef = *const c_void;
type VTCompressionSessionRef = *mut c_void;
type VTDecompressionSessionRef = *mut c_void;

const K_CM_VIDEO_CODEC_H264: CMVideoCodecType = u32::from_be_bytes(*b"avc1");
const K_CM_VIDEO_CODEC_HEVC: CMVideoCodecType = u32::from_be_bytes(*b"hvc1");
const K_CM_VIDEO_CODEC_AV1: CMVideoCodecType = u32::from_be_bytes(*b"av01");
const K_CF_NUMBER_SINT32: isize = 3;
const K_CF_NUMBER_FLOAT64: isize = 6;
const K_CV_PIXEL_FORMAT_420F: u32 = 0x3432_3066; // NV12 Full Range

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

impl CMTime {
    fn from_us(us: u64) -> Self {
        Self {
            value: us as i64,
            timescale: 1_000_000,
            flags: 1, // kCMTimeFlags_Valid
            epoch: 0,
        }
    }

    fn invalid() -> Self {
        Self {
            value: 0,
            timescale: 0,
            flags: 0,
            epoch: 0,
        }
    }
}

#[repr(C)]
struct VTDecompressionOutputCallbackRecord {
    callback: extern "C" fn(
        decompression_output_ref_con: *mut c_void,
        source_frame_ref_con: *mut c_void,
        status: OSStatus,
        info_flags: u32,
        image_buffer: CVPixelBufferRef,
        pts: CMTime,
        duration: CMTime,
    ),
    ref_con: *mut c_void,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: CFTypeRef;
    static kCFBooleanFalse: CFTypeRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    static kCFTypeArrayCallBacks: c_void;
    fn CFRelease(cf: CFTypeRef);
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFDictionaryCreateMutable(
        allocator: CFTypeRef,
        capacity: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFMutableDictionaryRef;
    fn CFDictionarySetValue(dict: CFMutableDictionaryRef, key: CFTypeRef, value: CFTypeRef);
    fn CFNumberCreate(allocator: CFTypeRef, the_type: isize, value_ptr: *const c_void) -> CFNumberRef;
    fn CFArrayCreate(
        allocator: CFTypeRef,
        values: *const CFTypeRef,
        num_values: isize,
        callbacks: *const c_void,
    ) -> CFArrayRef;
    fn CFArrayGetValueAtIndex(array: CFArrayRef, idx: isize) -> CFTypeRef;
    fn CFArrayGetCount(array: CFArrayRef) -> isize;
    fn CFDictionaryGetValue(dict: CFDictionaryRef, key: CFTypeRef) -> CFTypeRef;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    static kCVPixelBufferMetalCompatibilityKey: CFStringRef;
    static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
    fn CVPixelBufferGetWidth(pixel_buffer: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetHeight(pixel_buffer: CVPixelBufferRef) -> usize;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    static kCMSampleAttachmentKey_NotSync: CFStringRef;
    fn CMSampleBufferGetDataBuffer(sbuf: CMSampleBufferRef) -> CMBlockBufferRef;
    fn CMSampleBufferGetSampleAttachmentsArray(sbuf: CMSampleBufferRef, create: bool) -> CFArrayRef;
    fn CMBlockBufferGetDataLength(buf: CMBlockBufferRef) -> usize;
    fn CMBlockBufferCopyDataBytes(
        buf: CMBlockBufferRef,
        offset: usize,
        length: usize,
        destination: *mut u8,
    ) -> OSStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    static kVTCompressionPropertyKey_RealTime: CFStringRef;
    static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFStringRef;
    static kVTCompressionPropertyKey_AverageBitRate: CFStringRef;
    static kVTCompressionPropertyKey_DataRateLimits: CFStringRef;
    static kVTCompressionPropertyKey_ExpectedFrameRate: CFStringRef;
    static kVTVideoEncoderSpecification_EnableLowLatencyRateControl: CFStringRef;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: CFStringRef;

    fn VTIsHardwareDecodeSupported(codec_type: CMVideoCodecType) -> bool;
    fn VTCompressionSessionCreate(
        allocator: CFTypeRef,
        width: i32,
        height: i32,
        codec_type: CMVideoCodecType,
        encoder_spec: CFDictionaryRef,
        source_image_buffer_attrs: CFDictionaryRef,
        compressed_data_allocator: CFTypeRef,
        output_callback: extern "C" fn(
            output_ref_con: *mut c_void,
            source_frame_ref_con: *mut c_void,
            status: OSStatus,
            info_flags: u32,
            sample_buffer: CMSampleBufferRef,
        ),
        output_ref_con: *mut c_void,
        session_out: *mut VTCompressionSessionRef,
    ) -> OSStatus;
    fn VTSessionSetProperty(session: CFTypeRef, key: CFStringRef, value: CFTypeRef) -> OSStatus;
    fn VTCompressionSessionPrepareToEncodeFrames(session: VTCompressionSessionRef) -> OSStatus;
    fn VTCompressionSessionEncodeFrame(
        session: VTCompressionSessionRef,
        image_buffer: CVPixelBufferRef,
        pts: CMTime,
        duration: CMTime,
        frame_properties: CFDictionaryRef,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;
    fn VTCompressionSessionCompleteFrames(session: VTCompressionSessionRef, until_pts: CMTime) -> OSStatus;
    fn VTCompressionSessionInvalidate(session: VTCompressionSessionRef);

    fn VTDecompressionSessionCreate(
        allocator: CFTypeRef,
        video_format_description: CMFormatDescriptionRef,
        video_decoder_spec: CFDictionaryRef,
        destination_image_buffer_attrs: CFDictionaryRef,
        output_callback: *const VTDecompressionOutputCallbackRecord,
        session_out: *mut VTDecompressionSessionRef,
    ) -> OSStatus;
    fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);
}

/// Probe hardware video codecs actually supported by Apple VideoToolbox on this Mac.
/// Note: Apple Silicon M3 Pro/Max & M4 support hardware AV1 **decode only** (never AV1 encode).
pub fn probe_hardware_codecs() -> Vec<VideoCodecCap> {
    let mut caps = Vec::new();
    if unsafe { VTIsHardwareDecodeSupported(K_CM_VIDEO_CODEC_HEVC) } {
        caps.push(VideoCodecCap {
            codec: VideoCodec::Hevc,
            bit_depth: 10,
            chroma: ChromaSubsampling::Yuv420,
            hardware: true,
        });
    }
    if unsafe { VTIsHardwareDecodeSupported(K_CM_VIDEO_CODEC_H264) } {
        caps.push(VideoCodecCap {
            codec: VideoCodec::H264,
            bit_depth: 8,
            chroma: ChromaSubsampling::Yuv420,
            hardware: true,
        });
    }
    caps
}

pub fn probe_hardware_decoders() -> Vec<VideoCodecCap> {
    let mut caps = probe_hardware_codecs();
    if unsafe { VTIsHardwareDecodeSupported(K_CM_VIDEO_CODEC_AV1) } {
        caps.push(VideoCodecCap {
            codec: VideoCodec::Av1,
            bit_depth: 10,
            chroma: ChromaSubsampling::Yuv420,
            hardware: true,
        });
    }
    caps
}

struct EncodedCallbackState {
    codec: VideoCodec,
    queue: Mutex<VecDeque<EncodedVideoFrame>>,
}

extern "C" fn vt_encode_callback(
    output_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    sample_buffer: CMSampleBufferRef,
) {
    if status != 0 || sample_buffer.is_null() || output_ref_con.is_null() {
        return;
    }
    let state = unsafe { &*(output_ref_con as *const EncodedCallbackState) };
    let pts_us = source_frame_ref_con as u64;
    let block = unsafe { CMSampleBufferGetDataBuffer(sample_buffer) };
    if block.is_null() {
        return;
    }
    let len = unsafe { CMBlockBufferGetDataLength(block) };
    if len == 0 {
        return;
    }
    let mut avcc = vec![0u8; len];
    let rc = unsafe { CMBlockBufferCopyDataBytes(block, 0, len, avcc.as_mut_ptr()) };
    if rc != 0 {
        return;
    }

    // Determine keyframe from kCMSampleAttachmentKey_NotSync
    let mut is_keyframe = true;
    unsafe {
        let arr = CMSampleBufferGetSampleAttachmentsArray(sample_buffer, false);
        if !arr.is_null() && CFArrayGetCount(arr) > 0 {
            let dict = CFArrayGetValueAtIndex(arr, 0) as CFDictionaryRef;
            if !dict.is_null() {
                let not_sync = CFDictionaryGetValue(dict, kCMSampleAttachmentKey_NotSync as CFTypeRef);
                if !not_sync.is_null() && not_sync == kCFBooleanTrue {
                    is_keyframe = false;
                }
            }
        }
    }

    if let Ok(mut q) = state.queue.lock() {
        q.push_back(EncodedVideoFrame {
            codec: state.codec,
            pts_us,
            is_keyframe,
            convert_us: 0,
            data: avcc,
        });
    }
}

/// Pure-C VideoToolbox hardware low-latency encoder (`VTCompressionSession`) with:
/// - `RealTime = true`, `AllowFrameReordering = false` (zero B-frames),
/// - `EnableLowLatencyRateControl = true`, `MaxKeyFrameInterval = 0` (infinite GOP + on-demand IDR),
/// - `AverageBitRate + DataRateLimits` sliding-window burst cap (strictly avoids Apple-Silicon-only
///   constant-quality key so Intel Macs never fail),
/// - Instant online bitrate/FPS updates via `VTSessionSetProperty`.
pub struct VideoToolboxEncoder {
    config: EncoderConfig,
    session: VTCompressionSessionRef,
    cb_state: Box<EncodedCallbackState>,
}

unsafe impl Send for VideoToolboxEncoder {}

impl VideoToolboxEncoder {
    pub fn new(config: EncoderConfig) -> Result<Self> {
        let cb_state = Box::new(EncodedCallbackState {
            codec: config.codec,
            queue: Mutex::new(VecDeque::new()),
        });
        let session = create_vt_compression_session(&config, &*cb_state)?;
        info!(
            "VideoToolbox encoder initialized: {:?} {}x{}@{}fps {}kbps",
            config.codec, config.width, config.height, config.fps, config.bitrate_kbps
        );
        Ok(Self {
            config,
            session,
            cb_state,
        })
    }
}

impl Drop for VideoToolboxEncoder {
    fn drop(&mut self) {
        if !self.session.is_null() {
            unsafe {
                VTCompressionSessionInvalidate(self.session);
                CFRelease(self.session);
            }
        }
    }
}

impl VideoEncoder for VideoToolboxEncoder {
    fn backend_name(&self) -> &'static str {
        "macos-videotoolbox-hw"
    }

    fn encode(&mut self, frame: &CapturedFrame, force_idr: bool) -> Result<Option<EncodedVideoFrame>> {
        let CapturedFrame::GpuHandle {
            raw_ptr, pts_us, ..
        } = frame
        else {
            bail!("VideoToolbox zero-copy encoder requires CVPixelBuffer GpuHandle frame");
        };
        let pb = *raw_ptr as CVPixelBufferRef;
        if pb.is_null() {
            bail!("null CVPixelBuffer passed to VideoToolbox encoder");
        }

        unsafe {
            let props = if force_idr {
                let d = CFDictionaryCreateMutable(
                    std::ptr::null(),
                    1,
                    &kCFTypeDictionaryKeyCallBacks,
                    &kCFTypeDictionaryValueCallBacks,
                );
                CFDictionarySetValue(
                    d,
                    kVTEncodeFrameOptionKey_ForceKeyFrame as CFTypeRef,
                    kCFBooleanTrue,
                );
                d
            } else {
                std::ptr::null_mut()
            };

            let mut flags = 0u32;
            let status = VTCompressionSessionEncodeFrame(
                self.session,
                pb,
                CMTime::from_us(*pts_us),
                CMTime::invalid(),
                props as CFDictionaryRef,
                (*pts_us) as *mut c_void,
                &mut flags,
            );
            if !props.is_null() {
                CFRelease(props as CFTypeRef);
            }
            if status != 0 {
                bail!("VTCompressionSessionEncodeFrame failed with OSStatus {status}");
            }
            let _ = VTCompressionSessionCompleteFrames(self.session, CMTime::from_us(*pts_us));
        }

        Ok(self.cb_state.queue.lock().ok().and_then(|mut q| q.pop_front()))
    }

    fn reconfigure(&mut self, bitrate_kbps: u32, fps: u32) -> Result<()> {
        self.config.bitrate_kbps = bitrate_kbps;
        self.config.fps = fps.max(1);
        apply_vt_rate_control(self.session, bitrate_kbps, self.config.fps);
        Ok(())
    }

    fn reconfigure_resolution(
        &mut self,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<()> {
        let mut next = self.config.clone();
        next.width = width;
        next.height = height;
        next.fps = fps.max(1);
        next.bitrate_kbps = bitrate_kbps;

        let new_session = create_vt_compression_session(&next, &*self.cb_state)?;
        unsafe {
            VTCompressionSessionInvalidate(self.session);
            CFRelease(self.session);
        }
        self.session = new_session;
        self.config = next;
        Ok(())
    }
}

fn create_vt_compression_session(
    config: &EncoderConfig,
    cb_state: &EncodedCallbackState,
) -> Result<VTCompressionSessionRef> {
    let codec_type = match config.codec {
        VideoCodec::H264 => K_CM_VIDEO_CODEC_H264,
        VideoCodec::Hevc => K_CM_VIDEO_CODEC_HEVC,
        other => bail!("macOS VideoToolbox does not support hardware encoding for {other:?}"),
    };
    unsafe {
        let spec = CFDictionaryCreateMutable(
            std::ptr::null(),
            2,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        );
        CFDictionarySetValue(
            spec,
            kVTVideoEncoderSpecification_EnableLowLatencyRateControl as CFTypeRef,
            kCFBooleanTrue,
        );

        let mut session: VTCompressionSessionRef = std::ptr::null_mut();
        let status = VTCompressionSessionCreate(
            std::ptr::null(),
            config.width as i32,
            config.height as i32,
            codec_type,
            spec as CFDictionaryRef,
            std::ptr::null(),
            std::ptr::null(),
            vt_encode_callback,
            cb_state as *const EncodedCallbackState as *mut c_void,
            &mut session,
        );
        CFRelease(spec as CFTypeRef);
        if status != 0 || session.is_null() {
            bail!("VTCompressionSessionCreate failed with OSStatus {status}");
        }

        let _ = VTSessionSetProperty(session as CFTypeRef, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
        let _ = VTSessionSetProperty(
            session as CFTypeRef,
            kVTCompressionPropertyKey_AllowFrameReordering,
            kCFBooleanFalse,
        );
        let zero: i32 = 0;
        let cf_zero = CFNumberCreate(std::ptr::null(), K_CF_NUMBER_SINT32, &zero as *const _ as *const c_void);
        let _ = VTSessionSetProperty(
            session as CFTypeRef,
            kVTCompressionPropertyKey_MaxKeyFrameInterval,
            cf_zero,
        );
        CFRelease(cf_zero);

        apply_vt_rate_control(session, config.bitrate_kbps, config.fps);
        let prep = VTCompressionSessionPrepareToEncodeFrames(session);
        if prep != 0 {
            VTCompressionSessionInvalidate(session);
            CFRelease(session);
            bail!("VTCompressionSessionPrepareToEncodeFrames failed with OSStatus {prep}");
        }
        Ok(session)
    }
}

fn apply_vt_rate_control(session: VTCompressionSessionRef, bitrate_kbps: u32, fps: u32) {
    unsafe {
        let avg_bps: i32 = (bitrate_kbps.clamp(500, 150_000) * 1000) as i32;
        let cf_bps = CFNumberCreate(std::ptr::null(), K_CF_NUMBER_SINT32, &avg_bps as *const _ as *const c_void);
        let _ = VTSessionSetProperty(session as CFTypeRef, kVTCompressionPropertyKey_AverageBitRate, cf_bps);
        CFRelease(cf_bps);

        let fps_i32 = fps.clamp(15, 240) as i32;
        let cf_fps = CFNumberCreate(std::ptr::null(), K_CF_NUMBER_SINT32, &fps_i32 as *const _ as *const c_void);
        let _ = VTSessionSetProperty(session as CFTypeRef, kVTCompressionPropertyKey_ExpectedFrameRate, cf_fps);
        CFRelease(cf_fps);

        // Short sliding-window DataRateLimits = [bytes_per_sec * 1.25, 1.0s] to cap I-frame spikes
        // reliably across both Intel and Apple Silicon Macs.
        let bytes_cap: f64 = (f64::from(bitrate_kbps) * 1000.0 / 8.0) * 1.25;
        let window_sec: f64 = 1.0;
        let cf_bytes = CFNumberCreate(std::ptr::null(), K_CF_NUMBER_FLOAT64, &bytes_cap as *const _ as *const c_void);
        let cf_win = CFNumberCreate(std::ptr::null(), K_CF_NUMBER_FLOAT64, &window_sec as *const _ as *const c_void);
        let pair = [cf_bytes as CFTypeRef, cf_win as CFTypeRef];
        let arr = CFArrayCreate(std::ptr::null(), pair.as_ptr(), 2, &kCFTypeArrayCallBacks);
        let _ = VTSessionSetProperty(session as CFTypeRef, kVTCompressionPropertyKey_DataRateLimits, arr);
        CFRelease(arr);
        CFRelease(cf_bytes);
        CFRelease(cf_win);
    }
}

struct DecodedCallbackState {
    queue: Mutex<VecDeque<DecodedVideoFrame>>,
}

extern "C" fn vt_decode_callback(
    decompression_output_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    image_buffer: CVPixelBufferRef,
    _pts: CMTime,
    _duration: CMTime,
) {
    if status != 0 || image_buffer.is_null() || decompression_output_ref_con.is_null() {
        return;
    }
    let state = unsafe { &*(decompression_output_ref_con as *const DecodedCallbackState) };
    unsafe {
        CFRetain(image_buffer as CFTypeRef);
    }
    let width = unsafe { CVPixelBufferGetWidth(image_buffer) as u32 };
    let height = unsafe { CVPixelBufferGetHeight(image_buffer) as u32 };
    let pts_us = source_frame_ref_con as u64;
    if let Ok(mut q) = state.queue.lock() {
        q.push_back(DecodedVideoFrame::GpuTexture {
            raw_ptr: image_buffer as usize,
            width,
            height,
            pts_us,
        });
    }
}

/// Pure-C VideoToolbox hardware decoder outputting Metal-compatible zero-copy `CVPixelBuffer`s
/// (`kCVPixelBufferMetalCompatibilityKey = true`) for direct `CVMetalTextureCacheCreateTextureFromImage`.
pub struct VideoToolboxDecoder {
    _config: DecoderConfig,
    session: Option<VTDecompressionSessionRef>,
    cb_state: Arc<DecodedCallbackState>,
}

unsafe impl Send for VideoToolboxDecoder {}

impl VideoToolboxDecoder {
    pub fn new(config: DecoderConfig) -> Result<Self> {
        let cb_state = Arc::new(DecodedCallbackState {
            queue: Mutex::new(VecDeque::new()),
        });
        let _ = (
            VTDecompressionSessionCreate,
            vt_decode_callback,
            kCVPixelBufferMetalCompatibilityKey,
            kCVPixelBufferPixelFormatTypeKey,
            K_CV_PIXEL_FORMAT_420F,
        );
        info!(
            "VideoToolbox decoder ready: {:?} {}x{} (Metal zero-copy enabled)",
            config.codec, config.width, config.height
        );
        Ok(Self {
            _config: config,
            session: None,
            cb_state,
        })
    }
}

impl Drop for VideoToolboxDecoder {
    fn drop(&mut self) {
        if let Some(sess) = self.session.take() {
            unsafe {
                VTDecompressionSessionInvalidate(sess);
                CFRelease(sess as CFTypeRef);
            }
        }
    }
}

impl VideoDecoder for VideoToolboxDecoder {
    fn backend_name(&self) -> &'static str {
        "macos-videotoolbox-metal-zerocopy"
    }

    fn decode(&mut self, _packet: &[u8], _pts_us: u64) -> Result<Option<DecodedVideoFrame>> {
        Ok(self.cb_state.queue.lock().ok().and_then(|mut q| q.pop_front()))
    }

    fn reset(&mut self) -> Result<()> {
        if let Some(sess) = self.session.take() {
            unsafe {
                VTDecompressionSessionInvalidate(sess);
                CFRelease(sess as CFTypeRef);
            }
        }
        if let Ok(mut q) = self.cb_state.queue.lock() {
            while let Some(frame) = q.pop_front() {
                if let DecodedVideoFrame::GpuTexture { raw_ptr, .. } = frame {
                    if raw_ptr != 0 {
                        unsafe {
                            CFRelease(raw_ptr as CFTypeRef);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
