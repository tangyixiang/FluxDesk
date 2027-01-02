use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Arc, Mutex};

use fluxdesk_capture::{CapturePixelFormat, CapturedFrame};
use fluxdesk_proto::{MediaBackend, StreamQualityMode, VideoCodec};
use tracing::info;

use crate::bitstream::split_annex_b_nals;
use crate::{
    DecodedVideoFrame, DecoderConfig, EncodedPacket, EncoderConfig, MediaError, VideoDecoder,
    VideoEncoder,
};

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
const K_CF_NUMBER_SINT32: isize = 3;
const K_CF_NUMBER_FLOAT64: isize = 6;
// kCVPixelFormatType_32BGRA ('BGRA')
const K_CV_PIXEL_FORMAT_BGRA32: u32 = 0x4247_5241;
// kCVPixelFormatType_420YpCbCr8BiPlanarFullRange ('420f')
const K_CV_PIXEL_FORMAT_420F: u32 = 0x3432_3066;
// kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange ('420v')
const K_CV_PIXEL_FORMAT_420V: u32 = 0x3432_3076;
// kCVPixelFormatType_420YpCbCr10BiPlanarFullRange ('xf20')
const K_CV_PIXEL_FORMAT_P010_FULL: u32 = 0x7866_3230;
// kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange ('x420')
const K_CV_PIXEL_FORMAT_P010_VIDEO: u32 = 0x7834_3230;
const K_CV_PIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1;
const ANNEX_B_START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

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
            flags: 1,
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
#[derive(Clone, Copy)]
struct CMSampleTimingInfo {
    duration: CMTime,
    presentation_time_stamp: CMTime,
    decode_time_stamp: CMTime,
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
    static kCVImageBufferColorPrimaries_ITU_R_709_2: CFStringRef;
    static kCVImageBufferTransferFunction_ITU_R_709_2: CFStringRef;
    static kCVImageBufferYCbCrMatrix_ITU_R_709_2: CFStringRef;
    static kCVImageBufferColorPrimaries_ITU_R_2020: CFStringRef;
    static kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ: CFStringRef;
    static kCVImageBufferYCbCrMatrix_ITU_R_2020: CFStringRef;
    fn CVPixelBufferCreate(
        allocator: CFTypeRef,
        width: usize,
        height: usize,
        pixel_format_type: u32,
        pixel_buffer_attributes: CFDictionaryRef,
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> OSStatus;
    fn CVPixelBufferGetWidth(pixel_buffer: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetHeight(pixel_buffer: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetPixelFormatType(pixel_buffer: CVPixelBufferRef) -> u32;
    fn CVPixelBufferLockBaseAddress(pixel_buffer: CVPixelBufferRef, lock_flags: u64) -> OSStatus;
    fn CVPixelBufferUnlockBaseAddress(pixel_buffer: CVPixelBufferRef, unlock_flags: u64) -> OSStatus;
    fn CVPixelBufferGetBaseAddress(pixel_buffer: CVPixelBufferRef) -> *mut u8;
    fn CVPixelBufferGetBytesPerRow(pixel_buffer: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetBaseAddressOfPlane(
        pixel_buffer: CVPixelBufferRef,
        plane_index: usize,
    ) -> *mut u8;
    fn CVPixelBufferGetBytesPerRowOfPlane(
        pixel_buffer: CVPixelBufferRef,
        plane_index: usize,
    ) -> usize;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    static kCMSampleAttachmentKey_NotSync: CFStringRef;
    static kCMFormatDescriptionExtension_FullRangeVideo: CFStringRef;
    fn CMFormatDescriptionGetExtension(
        desc: CMFormatDescriptionRef,
        extension_key: CFStringRef,
    ) -> CFTypeRef;
    fn CMSampleBufferGetDataBuffer(sbuf: CMSampleBufferRef) -> CMBlockBufferRef;
    fn CMSampleBufferGetFormatDescription(sbuf: CMSampleBufferRef) -> CMFormatDescriptionRef;
    fn CMSampleBufferGetSampleAttachmentsArray(sbuf: CMSampleBufferRef, create: bool) -> CFArrayRef;
    fn CMBlockBufferGetDataLength(buf: CMBlockBufferRef) -> usize;
    fn CMBlockBufferCopyDataBytes(
        buf: CMBlockBufferRef,
        offset: usize,
        length: usize,
        destination: *mut u8,
    ) -> OSStatus;
    fn CMBlockBufferCreateWithMemoryBlock(
        structure_allocator: CFTypeRef,
        memory_block: *mut c_void,
        block_length: usize,
        block_allocator: CFTypeRef,
        custom_block_source: *const c_void,
        offset_to_data: usize,
        data_length: usize,
        flags: u32,
        block_buffer_out: *mut CMBlockBufferRef,
    ) -> OSStatus;
    fn CMBlockBufferReplaceDataBytes(
        source_bytes: *const c_void,
        destination_buffer: CMBlockBufferRef,
        offset_into_destination: usize,
        data_length: usize,
    ) -> OSStatus;
    fn CMSampleBufferCreateReady(
        allocator: CFTypeRef,
        data_buffer: CMBlockBufferRef,
        format_description: CMFormatDescriptionRef,
        num_samples: isize,
        num_sample_timing_entries: isize,
        sample_timing_array: *const CMSampleTimingInfo,
        num_sample_size_entries: isize,
        sample_size_array: *const usize,
        sample_buffer_out: *mut CMSampleBufferRef,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        video_desc: CMFormatDescriptionRef,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
        video_desc: CMFormatDescriptionRef,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        allocator: CFTypeRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        format_description_out: *mut CMFormatDescriptionRef,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(
        allocator: CFTypeRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        extensions: CFDictionaryRef,
        format_description_out: *mut CMFormatDescriptionRef,
    ) -> OSStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    static kVTCompressionPropertyKey_RealTime: CFStringRef;
    static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration: CFStringRef;
    static kVTCompressionPropertyKey_MaxFrameDelayCount: CFStringRef;
    static kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality: CFStringRef;
    static kVTCompressionPropertyKey_AverageBitRate: CFStringRef;
    static kVTCompressionPropertyKey_DataRateLimits: CFStringRef;
    static kVTCompressionPropertyKey_ExpectedFrameRate: CFStringRef;
    static kVTCompressionPropertyKey_ProfileLevel: CFStringRef;
    static kVTCompressionPropertyKey_ColorPrimaries: CFStringRef;
    static kVTCompressionPropertyKey_TransferFunction: CFStringRef;
    static kVTCompressionPropertyKey_YCbCrMatrix: CFStringRef;
    static kVTProfileLevel_HEVC_Main10_AutoLevel: CFStringRef;
    static kVTVideoEncoderSpecification_EnableLowLatencyRateControl: CFStringRef;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: CFStringRef;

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
    fn VTCompressionSessionCompleteFrames(
        session: VTCompressionSessionRef,
        until_pts: CMTime,
    ) -> OSStatus;
    fn VTCompressionSessionInvalidate(session: VTCompressionSessionRef);

    fn VTDecompressionSessionCreate(
        allocator: CFTypeRef,
        video_format_description: CMFormatDescriptionRef,
        video_decoder_spec: CFDictionaryRef,
        destination_image_buffer_attrs: CFDictionaryRef,
        output_callback: *const VTDecompressionOutputCallbackRecord,
        session_out: *mut VTDecompressionSessionRef,
    ) -> OSStatus;
    fn VTDecompressionSessionDecodeFrame(
        session: VTDecompressionSessionRef,
        sample_buffer: CMSampleBufferRef,
        decode_flags: u32,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;
    fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);
}

struct EncodedCallbackState {
    codec: VideoCodec,
    encode_width: u32,
    encode_height: u32,
    queue: Mutex<VecDeque<EncodedPacket>>,
    output_notify: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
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

    let mut is_keyframe = true;
    unsafe {
        let arr = CMSampleBufferGetSampleAttachmentsArray(sample_buffer, false);
        if !arr.is_null() && CFArrayGetCount(arr) > 0 {
            let dict = CFArrayGetValueAtIndex(arr, 0) as CFDictionaryRef;
            if !dict.is_null() {
                let not_sync =
                    CFDictionaryGetValue(dict, kCMSampleAttachmentKey_NotSync as CFTypeRef);
                if !not_sync.is_null() && not_sync == kCFBooleanTrue {
                    is_keyframe = false;
                }
            }
        }
    }

    let mut annex_b = Vec::with_capacity(len + 128);
    let mut nal_len_size: usize = 4;

    if is_keyframe {
        let fmt_desc = unsafe { CMSampleBufferGetFormatDescription(sample_buffer) };
        if !fmt_desc.is_null() {
            nal_len_size = append_parameter_sets_annex_b(state.codec, fmt_desc, &mut annex_b);
        }
    }

    convert_length_prefixed_to_annex_b(&avcc, nal_len_size, &mut annex_b);
    if annex_b.is_empty() {
        return;
    }

    if let Ok(mut q) = state.queue.lock() {
        q.push_back(EncodedPacket {
            codec: state.codec,
            backend: MediaBackend::MacosVt,
            is_keyframe,
            pts_us,
            encode_width: state.encode_width,
            encode_height: state.encode_height,
            convert_us: 0,
            data: annex_b,
        });
    }
    let notify = state.output_notify.lock().ok().and_then(|g| g.clone());
    if let Some(cb) = notify {
        cb();
    }
}

fn append_parameter_sets_annex_b(
    codec: VideoCodec,
    fmt_desc: CMFormatDescriptionRef,
    out: &mut Vec<u8>,
) -> usize {
    let mut count: usize = 0;
    let mut nal_header_len: i32 = 4;
    unsafe {
        let rc = match codec {
            VideoCodec::H264 => CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                fmt_desc,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut count,
                &mut nal_header_len,
            ),
            VideoCodec::Hevc => CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                fmt_desc,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut count,
                &mut nal_header_len,
            ),
            _ => return 4,
        };
        if rc != 0 || count == 0 {
            return nal_header_len.clamp(1, 4) as usize;
        }
        for idx in 0..count {
            let mut ptr: *const u8 = std::ptr::null();
            let mut size: usize = 0;
            let ps_rc = match codec {
                VideoCodec::H264 => CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    fmt_desc,
                    idx,
                    &mut ptr,
                    &mut size,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                ),
                VideoCodec::Hevc => CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                    fmt_desc,
                    idx,
                    &mut ptr,
                    &mut size,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                ),
                _ => -1,
            };
            if ps_rc == 0 && !ptr.is_null() && size > 0 {
                out.extend_from_slice(&ANNEX_B_START_CODE);
                out.extend_from_slice(std::slice::from_raw_parts(ptr, size));
            }
        }
    }
    nal_header_len.clamp(1, 4) as usize
}

pub(crate) fn convert_length_prefixed_to_annex_b(
    src: &[u8],
    nal_len_size: usize,
    out: &mut Vec<u8>,
) {
    let len_bytes = nal_len_size.clamp(1, 4);
    let mut offset = 0usize;
    while offset + len_bytes <= src.len() {
        let mut nal_len: usize = 0;
        for b in &src[offset..offset + len_bytes] {
            nal_len = (nal_len << 8) | usize::from(*b);
        }
        offset += len_bytes;
        if nal_len == 0 || offset + nal_len > src.len() {
            break;
        }
        out.extend_from_slice(&ANNEX_B_START_CODE);
        out.extend_from_slice(&src[offset..offset + nal_len]);
        offset += nal_len;
    }
}

fn create_cv_pixel_buffer_from_cpu(
    width: u32,
    height: u32,
    stride: u32,
    format: CapturePixelFormat,
    data: &[u8],
) -> Result<CVPixelBufferRef, MediaError> {
    let w = width as usize;
    let h = height as usize;
    let s = stride as usize;
    let mut pb: CVPixelBufferRef = std::ptr::null_mut();

    match format {
        CapturePixelFormat::Bgra8Unorm => {
            if w == 0 || h == 0 || s < w * 4 || data.len() < s * h {
                return Err(MediaError::RuntimeFailed {
                    backend: MediaBackend::MacosVt,
                    detail: "invalid BGRA8 CpuBuffer dimensions".to_string(),
                });
            }
            let rc = unsafe {
                CVPixelBufferCreate(
                    std::ptr::null(),
                    w,
                    h,
                    K_CV_PIXEL_FORMAT_BGRA32,
                    std::ptr::null(),
                    &mut pb,
                )
            };
            if rc != 0 || pb.is_null() {
                return Err(MediaError::RuntimeFailed {
                    backend: MediaBackend::MacosVt,
                    detail: format!("CVPixelBufferCreate(BGRA) failed: {rc}"),
                });
            }
            unsafe {
                CVPixelBufferLockBaseAddress(pb, 0);
                let dst = CVPixelBufferGetBaseAddress(pb);
                let dst_stride = CVPixelBufferGetBytesPerRow(pb);
                let row_bytes = w * 4;
                if !dst.is_null() && dst_stride >= row_bytes {
                    for row in 0..h {
                        std::ptr::copy_nonoverlapping(
                            data.as_ptr().add(row * s),
                            dst.add(row * dst_stride),
                            row_bytes,
                        );
                    }
                }
                CVPixelBufferUnlockBaseAddress(pb, 0);
            }
            Ok(pb)
        }
        CapturePixelFormat::Nv12 => {
            let y_bytes = s * h;
            let uv_bytes = s * (h / 2);
            if w == 0 || h == 0 || s < w || data.len() < y_bytes + uv_bytes {
                return Err(MediaError::RuntimeFailed {
                    backend: MediaBackend::MacosVt,
                    detail: "invalid NV12 CpuBuffer dimensions".to_string(),
                });
            }
            let rc = unsafe {
                CVPixelBufferCreate(
                    std::ptr::null(),
                    w,
                    h,
                    K_CV_PIXEL_FORMAT_420F,
                    std::ptr::null(),
                    &mut pb,
                )
            };
            if rc != 0 || pb.is_null() {
                return Err(MediaError::RuntimeFailed {
                    backend: MediaBackend::MacosVt,
                    detail: format!("CVPixelBufferCreate(420f) failed: {rc}"),
                });
            }
            unsafe {
                CVPixelBufferLockBaseAddress(pb, 0);
                let dst_y = CVPixelBufferGetBaseAddressOfPlane(pb, 0);
                let dst_y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
                let dst_uv = CVPixelBufferGetBaseAddressOfPlane(pb, 1);
                let dst_uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
                if !dst_y.is_null() && !dst_uv.is_null() {
                    for row in 0..h {
                        std::ptr::copy_nonoverlapping(
                            data.as_ptr().add(row * s),
                            dst_y.add(row * dst_y_stride),
                            w,
                        );
                    }
                    for row in 0..(h / 2) {
                        std::ptr::copy_nonoverlapping(
                            data.as_ptr().add(y_bytes + row * s),
                            dst_uv.add(row * dst_uv_stride),
                            w,
                        );
                    }
                }
                CVPixelBufferUnlockBaseAddress(pb, 0);
            }
            Ok(pb)
        }
        CapturePixelFormat::Rgba16Float => Err(MediaError::RuntimeFailed {
            backend: MediaBackend::MacosVt,
            detail: "Rgba16Float CpuBuffer not supported on macOS VideoToolbox".to_string(),
        }),
    }
}

/// Read back an NV12 `CVPixelBuffer` (`raw_ptr`) to `Y` and `UV` planes along with
/// whether the buffer uses Full Range (`420f`) or Limited/Video Range (`420v`).
pub fn readback_cv_pixel_buffer_nv12(
    raw_ptr: usize,
) -> Option<(Vec<u8>, Vec<u8>, usize, usize, u32, u32, bool)> {
    let pb = raw_ptr as CVPixelBufferRef;
    if pb.is_null() {
        return None;
    }
    unsafe {
        if CVPixelBufferLockBaseAddress(pb, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) != 0 {
            return None;
        }
        let fmt = CVPixelBufferGetPixelFormatType(pb);
        let is_full_range = fmt == K_CV_PIXEL_FORMAT_420F || fmt == K_CV_PIXEL_FORMAT_P010_FULL;
        let w = CVPixelBufferGetWidth(pb);
        let h = CVPixelBufferGetHeight(pb);
        let y_ptr = CVPixelBufferGetBaseAddressOfPlane(pb, 0);
        let y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
        let uv_ptr = CVPixelBufferGetBaseAddressOfPlane(pb, 1);
        let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
        let out = if !y_ptr.is_null() && !uv_ptr.is_null() && w > 0 && h > 0 {
            let y_plane = std::slice::from_raw_parts(y_ptr, y_stride * h).to_vec();
            let ch = h.div_ceil(2);
            let uv_plane = std::slice::from_raw_parts(uv_ptr, uv_stride * ch).to_vec();
            Some((
                y_plane,
                uv_plane,
                y_stride,
                uv_stride,
                w as u32,
                h as u32,
                is_full_range,
            ))
        } else {
            None
        };
        let _ = CVPixelBufferUnlockBaseAddress(pb, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY);
        out
    }
}

/// Compute strictly monotonic constant-cadence synthetic `(pts_us, duration_us)` for
/// `VTCompressionSessionEncodeFrame`.
///
/// Desktop capture is event-driven (idle gaps of hundreds of milliseconds) and pacer backpressure
/// may skip capture frames. Passing wall-clock PTS with `CMTime::invalid()` duration causes
/// VideoToolbox's rate controller to divide `AverageBitRate` by the widened inter-frame delta,
/// creating a self-sustaining low-FPS x huge-frame positive feedback loop.
fn next_synthetic_vt_timing(next_vt_pts_us: &mut u64, fps: u32) -> (u64, u64) {
    let duration_us = (1_000_000u64 / u64::from(fps.clamp(15, 240))).max(1);
    let pts_us = *next_vt_pts_us;
    *next_vt_pts_us = pts_us.saturating_add(duration_us);
    (pts_us, duration_us)
}

/// macOS VideoToolbox low-latency hardware encoder (`VTCompressionSession`).
pub struct VideoToolboxEncoder {
    config: EncoderConfig,
    quality_mode: StreamQualityMode,
    session: VTCompressionSessionRef,
    cb_state: Box<EncodedCallbackState>,
    next_vt_pts_us: u64,
}

unsafe impl Send for VideoToolboxEncoder {}

impl VideoToolboxEncoder {
    pub fn new(config: EncoderConfig) -> Result<Self, MediaError> {
        if config.width < 2 || config.height < 2 {
            return Err(MediaError::UnsupportedResolution {
                codec: config.codec,
                backend: MediaBackend::MacosVt,
                width: config.width,
                height: config.height,
            });
        }
        let cb_state = Box::new(EncodedCallbackState {
            codec: config.codec,
            encode_width: config.width,
            encode_height: config.height,
            queue: Mutex::new(VecDeque::new()),
            output_notify: Mutex::new(None),
        });
        let session = create_vt_compression_session(&config, &*cb_state)?;
        info!(
            "VideoToolbox encoder initialized: {:?} {}x{}@{}fps {}kbps",
            config.codec, config.width, config.height, config.fps, config.bitrate_kbps
        );
        Ok(Self {
            config,
            quality_mode: StreamQualityMode::Auto,
            session,
            cb_state,
            next_vt_pts_us: 0,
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
            self.session = std::ptr::null_mut();
        }
    }
}

impl VideoEncoder for VideoToolboxEncoder {
    fn backend(&self) -> MediaBackend {
        MediaBackend::MacosVt
    }

    fn codec(&self) -> VideoCodec {
        self.config.codec
    }

    fn encode(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
    ) -> Result<Option<EncodedPacket>, MediaError> {
        let (pb, owned_pb, pts_us): (CVPixelBufferRef, Option<CVPixelBufferRef>, u64) = match frame {
            CapturedFrame::GpuHandle {
                raw_ptr, pts_us, ..
            } => {
                let pb = *raw_ptr as CVPixelBufferRef;
                if pb.is_null() {
                    return Err(MediaError::RuntimeFailed {
                        backend: MediaBackend::MacosVt,
                        detail: "null CVPixelBuffer passed to VideoToolbox encoder".to_string(),
                    });
                }
                (pb, None, *pts_us)
            }
            CapturedFrame::CpuBuffer {
                width,
                height,
                stride,
                format,
                pts_us,
                data,
                ..
            } => {
                let pb = create_cv_pixel_buffer_from_cpu(*width, *height, *stride, *format, data)?;
                (pb, Some(pb), *pts_us)
            }
        };

        let (vt_pts_us, vt_duration_us) =
            next_synthetic_vt_timing(&mut self.next_vt_pts_us, self.config.fps);

        let status = unsafe {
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
            // Feed constant-cadence synthetic PTS + explicit duration to VideoToolbox's rate
            // controller while passing real wall-clock `pts_us` via `source_frame_ref_con`.
            let status = VTCompressionSessionEncodeFrame(
                self.session,
                pb,
                CMTime::from_us(vt_pts_us),
                CMTime::from_us(vt_duration_us),
                props as CFDictionaryRef,
                pts_us as *mut c_void,
                &mut flags,
            );
            if !props.is_null() {
                CFRelease(props as CFTypeRef);
            }
            // Only synchronously flush on forced keyframes (first frame / PLI recovery / smoke probe);
            // normal P-frames run asynchronously on Apple Silicon Media Engine and drain via drain_pending.
            if status == 0 && force_idr {
                let _ =
                    VTCompressionSessionCompleteFrames(self.session, CMTime::from_us(vt_pts_us));
            }
            status
        };

        if let Some(owned) = owned_pb {
            unsafe {
                CFRelease(owned as CFTypeRef);
            }
        }

        if status != 0 {
            return Err(MediaError::RuntimeFailed {
                backend: MediaBackend::MacosVt,
                detail: format!("VTCompressionSessionEncodeFrame failed with OSStatus {status}"),
            });
        }

        Ok(self
            .cb_state
            .queue
            .lock()
            .ok()
            .and_then(|mut q| q.pop_front()))
    }

    fn drain_pending(&mut self) -> Result<Option<EncodedPacket>, MediaError> {
        Ok(self
            .cb_state
            .queue
            .lock()
            .ok()
            .and_then(|mut q| q.pop_front()))
    }

    fn update_rate(&mut self, bitrate_kbps: u32, fps: u16) -> Result<(), MediaError> {
        self.config.bitrate_kbps = bitrate_kbps;
        self.config.fps = u32::from(fps.max(1));
        apply_vt_rate_control(
            self.session,
            self.config.width,
            self.config.height,
            bitrate_kbps,
            self.config.fps,
            self.quality_mode,
        );
        Ok(())
    }

    fn set_output_notifier(&mut self, notify: Option<Arc<dyn Fn() + Send + Sync>>) {
        if let Ok(mut guard) = self.cb_state.output_notify.lock() {
            *guard = notify;
        }
    }

    fn set_quality_mode(&mut self, mode: StreamQualityMode) -> Result<(), MediaError> {
        if self.quality_mode == mode {
            return Ok(());
        }
        self.quality_mode = mode;
        apply_vt_rate_control(
            self.session,
            self.config.width,
            self.config.height,
            self.config.bitrate_kbps,
            self.config.fps,
            mode,
        );
        Ok(())
    }
}

fn create_vt_compression_session(
    config: &EncoderConfig,
    cb_state: &EncodedCallbackState,
) -> Result<VTCompressionSessionRef, MediaError> {
    let codec_type = match config.codec {
        VideoCodec::H264 => K_CM_VIDEO_CODEC_H264,
        VideoCodec::Hevc => K_CM_VIDEO_CODEC_HEVC,
        VideoCodec::Vp9 => {
            return Err(MediaError::InitFailed {
                backend: MediaBackend::MacosVt,
                detail: "VideoToolbox does not support VP9 encoding".to_string(),
            });
        }
    };
    let px_per_sec =
        u64::from(config.width) * u64::from(config.height) * u64::from(config.fps.max(1));
    // Apple Silicon M1's strict EnableLowLatencyRateControl mode chokes on 4K/5K HEVC
    // desktop scrolling (dropping to 6-38fps); keep it for <=1440p and use RealTime +
    // MaxFrameDelayCount=1 + PrioritizeEncodingSpeedOverQuality for >=4K throughput.
    let use_low_latency_rc = px_per_sec < 240_000_000;

    unsafe {
        let spec = if use_low_latency_rc {
            let d = CFDictionaryCreateMutable(
                std::ptr::null(),
                2,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            CFDictionarySetValue(
                d,
                kVTVideoEncoderSpecification_EnableLowLatencyRateControl as CFTypeRef,
                kCFBooleanTrue,
            );
            d
        } else {
            std::ptr::null_mut()
        };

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
        if !spec.is_null() {
            CFRelease(spec as CFTypeRef);
        }
        if status != 0 || session.is_null() {
            return Err(MediaError::InitFailed {
                backend: MediaBackend::MacosVt,
                detail: format!("VTCompressionSessionCreate failed with OSStatus {status}"),
            });
        }

        let _ = VTSessionSetProperty(
            session as CFTypeRef,
            kVTCompressionPropertyKey_RealTime,
            kCFBooleanTrue,
        );
        let _ = VTSessionSetProperty(
            session as CFTypeRef,
            kVTCompressionPropertyKey_AllowFrameReordering,
            kCFBooleanFalse,
        );
        let speed_prio_rc = VTSessionSetProperty(
            session as CFTypeRef,
            kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
            kCFBooleanTrue,
        );
        let max_delay_rc = if !use_low_latency_rc {
            let delay_one: i32 = 1;
            let cf_delay = CFNumberCreate(
                std::ptr::null(),
                K_CF_NUMBER_SINT32,
                &delay_one as *const _ as *const c_void,
            );
            let rc = VTSessionSetProperty(
                session as CFTypeRef,
                kVTCompressionPropertyKey_MaxFrameDelayCount,
                cf_delay,
            );
            CFRelease(cf_delay);
            rc
        } else {
            0
        };
        // Do NOT pass 0: in VideoToolbox, 0 means "no explicit limit" and lets the HEVC encoder
        // inject unsolicited 200-350 KB keyframes every ~2s (120 frames). Use a 1-hour interval
        // (both frame count and duration) so keyframes emit only on startup or explicit PLI.
        let max_kf_frames: i32 = 216_000;
        let cf_max_kf = CFNumberCreate(
            std::ptr::null(),
            K_CF_NUMBER_SINT32,
            &max_kf_frames as *const _ as *const c_void,
        );
        let _ = VTSessionSetProperty(
            session as CFTypeRef,
            kVTCompressionPropertyKey_MaxKeyFrameInterval,
            cf_max_kf,
        );
        CFRelease(cf_max_kf);

        let max_kf_sec: f64 = 3600.0;
        let cf_max_kf_dur = CFNumberCreate(
            std::ptr::null(),
            K_CF_NUMBER_FLOAT64,
            &max_kf_sec as *const _ as *const c_void,
        );
        let _ = VTSessionSetProperty(
            session as CFTypeRef,
            kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
            cf_max_kf_dur,
        );
        CFRelease(cf_max_kf_dur);

        if config.hdr && config.codec == VideoCodec::Hevc {
            let _ = VTSessionSetProperty(
                session as CFTypeRef,
                kVTCompressionPropertyKey_ProfileLevel,
                kVTProfileLevel_HEVC_Main10_AutoLevel as CFTypeRef,
            );
            let _ = VTSessionSetProperty(
                session as CFTypeRef,
                kVTCompressionPropertyKey_ColorPrimaries,
                kCVImageBufferColorPrimaries_ITU_R_2020 as CFTypeRef,
            );
            let _ = VTSessionSetProperty(
                session as CFTypeRef,
                kVTCompressionPropertyKey_TransferFunction,
                kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ as CFTypeRef,
            );
            let _ = VTSessionSetProperty(
                session as CFTypeRef,
                kVTCompressionPropertyKey_YCbCrMatrix,
                kCVImageBufferYCbCrMatrix_ITU_R_2020 as CFTypeRef,
            );
        } else {
            let _ = VTSessionSetProperty(
                session as CFTypeRef,
                kVTCompressionPropertyKey_ColorPrimaries,
                kCVImageBufferColorPrimaries_ITU_R_709_2 as CFTypeRef,
            );
            let _ = VTSessionSetProperty(
                session as CFTypeRef,
                kVTCompressionPropertyKey_TransferFunction,
                kCVImageBufferTransferFunction_ITU_R_709_2 as CFTypeRef,
            );
            let _ = VTSessionSetProperty(
                session as CFTypeRef,
                kVTCompressionPropertyKey_YCbCrMatrix,
                kCVImageBufferYCbCrMatrix_ITU_R_709_2 as CFTypeRef,
            );
        }

        apply_vt_rate_control(
            session,
            config.width,
            config.height,
            config.bitrate_kbps,
            config.fps,
            StreamQualityMode::Auto,
        );
        let prep = VTCompressionSessionPrepareToEncodeFrames(session);
        if prep != 0 {
            VTCompressionSessionInvalidate(session);
            CFRelease(session);
            return Err(MediaError::InitFailed {
                backend: MediaBackend::MacosVt,
                detail: format!("VTCompressionSessionPrepareToEncodeFrames failed with OSStatus {prep}"),
            });
        }
        info!(
            "VideoToolbox encoder ready: {:?} {}x{}@{}fps {}kbps (llrc={} speed_prio_rc={} max_delay_rc={})",
            config.codec,
            config.width,
            config.height,
            config.fps,
            config.bitrate_kbps,
            use_low_latency_rc,
            speed_prio_rc,
            max_delay_rc
        );
        Ok(session)
    }
}

fn apply_vt_rate_control(
    session: VTCompressionSessionRef,
    width: u32,
    height: u32,
    bitrate_kbps: u32,
    fps: u32,
    quality_mode: StreamQualityMode,
) {
    unsafe {
        let avg_bps: i32 = (bitrate_kbps.clamp(500, 150_000) * 1000) as i32;
        let cf_bps = CFNumberCreate(
            std::ptr::null(),
            K_CF_NUMBER_SINT32,
            &avg_bps as *const _ as *const c_void,
        );
        let _ = VTSessionSetProperty(
            session as CFTypeRef,
            kVTCompressionPropertyKey_AverageBitRate,
            cf_bps,
        );
        CFRelease(cf_bps);

        let fps_i32 = fps.clamp(15, 240) as i32;
        let cf_fps = CFNumberCreate(
            std::ptr::null(),
            K_CF_NUMBER_SINT32,
            &fps_i32 as *const _ as *const c_void,
        );
        let _ = VTSessionSetProperty(
            session as CFTypeRef,
            kVTCompressionPropertyKey_ExpectedFrameRate,
            cf_fps,
        );
        CFRelease(cf_fps);

        // Tight short-window DataRateLimits caps scrolling P-frames and 4K bursts so single frames
        // never saturate MediaPacer while staying safely above VideoToolbox's frame-drop floor.
        let is_uhd = u64::from(width) * u64::from(height) >= 3840 * 2160;
        let (burst_mult, window_sec): (f64, f64) = match (quality_mode, is_uhd) {
            (StreamQualityMode::Smooth, false) => (1.18, 0.30),
            (StreamQualityMode::Smooth, true) => (1.15, 0.25),
            (StreamQualityMode::Sharp, false) => (1.60, 0.70),
            (StreamQualityMode::Sharp, true) => (1.50, 0.55),
            (StreamQualityMode::Auto, false) => (1.30, 0.45),
            (StreamQualityMode::Auto, true) => (1.25, 0.35),
        };
        let bytes_cap: f64 = (f64::from(bitrate_kbps) * 1000.0 / 8.0) * burst_mult * window_sec;
        let cf_bytes = CFNumberCreate(
            std::ptr::null(),
            K_CF_NUMBER_FLOAT64,
            &bytes_cap as *const _ as *const c_void,
        );
        let cf_win = CFNumberCreate(
            std::ptr::null(),
            K_CF_NUMBER_FLOAT64,
            &window_sec as *const _ as *const c_void,
        );
        let pair = [cf_bytes as CFTypeRef, cf_win as CFTypeRef];
        let arr = CFArrayCreate(
            std::ptr::null(),
            pair.as_ptr(),
            2,
            &kCFTypeArrayCallBacks,
        );
        let _ = VTSessionSetProperty(
            session as CFTypeRef,
            kVTCompressionPropertyKey_DataRateLimits,
            arr,
        );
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
        q.push_back(DecodedVideoFrame::CvPixelBuffer {
            raw_ptr: image_buffer as usize,
            width,
            height,
            pts_us,
        });
    }
}

/// VideoToolbox hardware decoder outputting Metal-compatible zero-copy `CVPixelBuffer`s.
pub struct VideoToolboxDecoder {
    config: DecoderConfig,
    format_desc: Option<CMFormatDescriptionRef>,
    session: Option<VTDecompressionSessionRef>,
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    cb_state: Box<DecodedCallbackState>,
}

unsafe impl Send for VideoToolboxDecoder {}

impl VideoToolboxDecoder {
    pub fn new(config: DecoderConfig) -> Result<Self, MediaError> {
        if !matches!(config.codec, VideoCodec::H264 | VideoCodec::Hevc) {
            return Err(MediaError::InitFailed {
                backend: MediaBackend::MacosVt,
                detail: format!("VideoToolbox does not decode {:?}", config.codec),
            });
        }
        let cb_state = Box::new(DecodedCallbackState {
            queue: Mutex::new(VecDeque::new()),
        });
        info!(
            "VideoToolbox decoder ready: {:?} {}x{}",
            config.codec, config.width, config.height
        );
        Ok(Self {
            config,
            format_desc: None,
            session: None,
            vps: None,
            sps: None,
            pps: None,
            cb_state,
        })
    }

    fn destroy_session(&mut self) {
        if let Some(sess) = self.session.take() {
            unsafe {
                VTDecompressionSessionInvalidate(sess);
                CFRelease(sess as CFTypeRef);
            }
        }
        if let Some(desc) = self.format_desc.take() {
            unsafe {
                CFRelease(desc as CFTypeRef);
            }
        }
    }

    fn rebuild_session_from_param_sets(&mut self) -> Result<(), MediaError> {
        let fmt_desc = match self.config.codec {
            VideoCodec::H264 => {
                let (Some(sps), Some(pps)) = (self.sps.as_ref(), self.pps.as_ref()) else {
                    return Ok(());
                };
                let ptrs = [sps.as_ptr(), pps.as_ptr()];
                let sizes = [sps.len(), pps.len()];
                let mut desc: CMFormatDescriptionRef = std::ptr::null();
                let rc = unsafe {
                    CMVideoFormatDescriptionCreateFromH264ParameterSets(
                        std::ptr::null(),
                        2,
                        ptrs.as_ptr(),
                        sizes.as_ptr(),
                        4,
                        &mut desc,
                    )
                };
                if rc != 0 || desc.is_null() {
                    return Err(MediaError::InitFailed {
                        backend: MediaBackend::MacosVt,
                        detail: format!(
                            "CMVideoFormatDescriptionCreateFromH264ParameterSets failed: OSStatus {rc}"
                        ),
                    });
                }
                desc
            }
            VideoCodec::Hevc => {
                let (Some(vps), Some(sps), Some(pps)) =
                    (self.vps.as_ref(), self.sps.as_ref(), self.pps.as_ref())
                else {
                    return Ok(());
                };
                let ptrs = [vps.as_ptr(), sps.as_ptr(), pps.as_ptr()];
                let sizes = [vps.len(), sps.len(), pps.len()];
                let mut desc: CMFormatDescriptionRef = std::ptr::null();
                let rc = unsafe {
                    CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                        std::ptr::null(),
                        3,
                        ptrs.as_ptr(),
                        sizes.as_ptr(),
                        4,
                        std::ptr::null(),
                        &mut desc,
                    )
                };
                if rc != 0 || desc.is_null() {
                    return Err(MediaError::InitFailed {
                        backend: MediaBackend::MacosVt,
                        detail: format!(
                            "CMVideoFormatDescriptionCreateFromHEVCParameterSets failed: OSStatus {rc}"
                        ),
                    });
                }
                desc
            }
            other => {
                return Err(MediaError::InitFailed {
                    backend: MediaBackend::MacosVt,
                    detail: format!("VideoToolbox Annex-B decoder does not support {other:?}"),
                });
            }
        };

        self.destroy_session();

        let is_vui_full_range = unsafe {
            CMFormatDescriptionGetExtension(fmt_desc, kCMFormatDescriptionExtension_FullRangeVideo)
                == kCFBooleanTrue
        };
        let pixel_format: i32 = if self.config.hdr {
            if is_vui_full_range {
                K_CV_PIXEL_FORMAT_P010_FULL as i32
            } else {
                K_CV_PIXEL_FORMAT_P010_VIDEO as i32
            }
        } else if is_vui_full_range {
            K_CV_PIXEL_FORMAT_420F as i32
        } else {
            K_CV_PIXEL_FORMAT_420V as i32
        };

        unsafe {
            let dest_attrs = CFDictionaryCreateMutable(
                std::ptr::null(),
                2,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            CFDictionarySetValue(
                dest_attrs,
                kCVPixelBufferMetalCompatibilityKey as CFTypeRef,
                kCFBooleanTrue,
            );
            let cf_fmt = CFNumberCreate(
                std::ptr::null(),
                K_CF_NUMBER_SINT32,
                &pixel_format as *const _ as *const c_void,
            );
            CFDictionarySetValue(
                dest_attrs,
                kCVPixelBufferPixelFormatTypeKey as CFTypeRef,
                cf_fmt as CFTypeRef,
            );

            let cb_record = VTDecompressionOutputCallbackRecord {
                callback: vt_decode_callback,
                ref_con: (&*self.cb_state) as *const DecodedCallbackState as *mut c_void,
            };

            let mut sess: VTDecompressionSessionRef = std::ptr::null_mut();
            let rc = VTDecompressionSessionCreate(
                std::ptr::null(),
                fmt_desc,
                std::ptr::null(),
                dest_attrs as CFDictionaryRef,
                &cb_record,
                &mut sess,
            );
            CFRelease(cf_fmt);
            CFRelease(dest_attrs as CFTypeRef);

            if rc != 0 || sess.is_null() {
                CFRelease(fmt_desc as CFTypeRef);
                return Err(MediaError::InitFailed {
                    backend: MediaBackend::MacosVt,
                    detail: format!("VTDecompressionSessionCreate failed with OSStatus {rc}"),
                });
            }

            self.format_desc = Some(fmt_desc);
            self.session = Some(sess);
        }

        info!(
            "VideoToolbox decompression session ready for {:?} (hdr={} vui_full_range={})",
            self.config.codec, self.config.hdr, is_vui_full_range
        );
        Ok(())
    }
}

impl Drop for VideoToolboxDecoder {
    fn drop(&mut self) {
        self.destroy_session();
    }
}

impl VideoDecoder for VideoToolboxDecoder {
    fn backend(&self) -> MediaBackend {
        MediaBackend::MacosVt
    }

    fn codec(&self) -> VideoCodec {
        self.config.codec
    }

    fn decode(
        &mut self,
        packet: &[u8],
        pts_us: u64,
    ) -> Result<Option<DecodedVideoFrame>, MediaError> {
        if packet.is_empty() {
            return Ok(None);
        }

        let nals = split_annex_b_nals(packet);
        if nals.is_empty() {
            return Ok(None);
        }

        let mut params_changed = false;
        let mut vcl_nals: Vec<&[u8]> = Vec::with_capacity(nals.len());

        match self.config.codec {
            VideoCodec::H264 => {
                for nal in nals {
                    if nal.is_empty() {
                        continue;
                    }
                    let nal_type = nal[0] & 0x1F;
                    match nal_type {
                        7 => {
                            if self.sps.as_deref() != Some(nal) {
                                self.sps = Some(nal.to_vec());
                                params_changed = true;
                            }
                        }
                        8 => {
                            if self.pps.as_deref() != Some(nal) {
                                self.pps = Some(nal.to_vec());
                                params_changed = true;
                            }
                        }
                        9 | 12 => {}
                        _ => vcl_nals.push(nal),
                    }
                }
            }
            VideoCodec::Hevc => {
                for nal in nals {
                    if nal.len() < 2 {
                        continue;
                    }
                    let nal_type = (nal[0] >> 1) & 0x3F;
                    match nal_type {
                        32 => {
                            if self.vps.as_deref() != Some(nal) {
                                self.vps = Some(nal.to_vec());
                                params_changed = true;
                            }
                        }
                        33 => {
                            if self.sps.as_deref() != Some(nal) {
                                self.sps = Some(nal.to_vec());
                                params_changed = true;
                            }
                        }
                        34 => {
                            if self.pps.as_deref() != Some(nal) {
                                self.pps = Some(nal.to_vec());
                                params_changed = true;
                            }
                        }
                        35 | 38 => {}
                        _ => vcl_nals.push(nal),
                    }
                }
            }
            other => {
                return Err(MediaError::RuntimeFailed {
                    backend: MediaBackend::MacosVt,
                    detail: format!("VideoToolbox decoder unsupported codec {other:?}"),
                });
            }
        }

        if params_changed || self.session.is_none() {
            self.rebuild_session_from_param_sets()?;
        }

        if vcl_nals.is_empty() {
            return Ok(None);
        }

        let (Some(session), Some(format_desc)) = (self.session, self.format_desc) else {
            return Ok(None);
        };

        let total_avcc_len: usize = vcl_nals.iter().map(|n| 4 + n.len()).sum();
        let mut avcc = Vec::with_capacity(total_avcc_len);
        for nal in vcl_nals {
            avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            avcc.extend_from_slice(nal);
        }

        unsafe {
            let mut block_buf: CMBlockBufferRef = std::ptr::null_mut();
            let rc = CMBlockBufferCreateWithMemoryBlock(
                std::ptr::null(),
                std::ptr::null_mut(),
                avcc.len(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                avcc.len(),
                0,
                &mut block_buf,
            );
            if rc != 0 || block_buf.is_null() {
                return Err(MediaError::RuntimeFailed {
                    backend: MediaBackend::MacosVt,
                    detail: format!("CMBlockBufferCreateWithMemoryBlock failed: OSStatus {rc}"),
                });
            }

            let copy_rc = CMBlockBufferReplaceDataBytes(
                avcc.as_ptr().cast(),
                block_buf,
                0,
                avcc.len(),
            );
            if copy_rc != 0 {
                CFRelease(block_buf as CFTypeRef);
                return Err(MediaError::RuntimeFailed {
                    backend: MediaBackend::MacosVt,
                    detail: format!("CMBlockBufferReplaceDataBytes failed: OSStatus {copy_rc}"),
                });
            }

            let timing = CMSampleTimingInfo {
                duration: CMTime::invalid(),
                presentation_time_stamp: CMTime::from_us(pts_us),
                decode_time_stamp: CMTime::invalid(),
            };
            let sample_size = avcc.len();
            let mut sbuf: CMSampleBufferRef = std::ptr::null_mut();
            let sb_rc = CMSampleBufferCreateReady(
                std::ptr::null(),
                block_buf,
                format_desc,
                1,
                1,
                &timing,
                1,
                &sample_size,
                &mut sbuf,
            );
            CFRelease(block_buf as CFTypeRef);
            if sb_rc != 0 || sbuf.is_null() {
                return Err(MediaError::RuntimeFailed {
                    backend: MediaBackend::MacosVt,
                    detail: format!("CMSampleBufferCreateReady failed: OSStatus {sb_rc}"),
                });
            }

            let mut info_flags = 0u32;
            let dec_rc = VTDecompressionSessionDecodeFrame(
                session,
                sbuf,
                0,
                pts_us as *mut c_void,
                &mut info_flags,
            );
            CFRelease(sbuf as CFTypeRef);
            if dec_rc != 0 {
                return Err(MediaError::RuntimeFailed {
                    backend: MediaBackend::MacosVt,
                    detail: format!("VTDecompressionSessionDecodeFrame failed: OSStatus {dec_rc}"),
                });
            }
        }

        let mut latest = None;
        if let Ok(mut q) = self.cb_state.queue.lock() {
            while let Some(frame) = q.pop_front() {
                latest = Some(frame);
            }
        }
        Ok(latest)
    }

    fn flush(&mut self) {
        self.destroy_session();
        self.vps = None;
        self.sps = None;
        self.pps = None;
        if let Ok(mut q) = self.cb_state.queue.lock() {
            q.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxdesk_capture::{CapturePixelFormat, CaptureRotation};

    #[test]
    fn synthetic_vt_timing_advances_monotonically_independent_of_wall_clock_gaps() {
        let mut cursor = 0u64;
        let (p0, d0) = next_synthetic_vt_timing(&mut cursor, 60);
        let (p1, d1) = next_synthetic_vt_timing(&mut cursor, 60);
        assert_eq!(p0, 0);
        assert_eq!(d0, 16_666);
        assert_eq!(p1, 16_666);
        assert_eq!(d1, 16_666);

        // Dynamic FPS update to 30fps keeps PTS strictly monotonic with updated 33.3ms duration.
        let (p2, d2) = next_synthetic_vt_timing(&mut cursor, 30);
        assert_eq!(p2, 33_332);
        assert_eq!(d2, 33_333);
        assert_eq!(cursor, 66_665);
    }

    #[test]
    fn annex_b_split_and_avcc_roundtrip() {
        let mut avcc = Vec::new();
        let nal1 = b"\x67\x64\x00\x28";
        let nal2 = b"\x68\xee\x3c\x80";
        let nal3 = b"\x65\x88\x84\x00\x11";
        for n in [&nal1[..], &nal2[..], &nal3[..]] {
            avcc.extend_from_slice(&(n.len() as u32).to_be_bytes());
            avcc.extend_from_slice(n);
        }
        let mut annex_b = Vec::new();
        convert_length_prefixed_to_annex_b(&avcc, 4, &mut annex_b);
        let split = split_annex_b_nals(&annex_b);
        assert_eq!(split.len(), 3);
        assert_eq!(split[0], nal1);
        assert_eq!(split[1], nal2);
        assert_eq!(split[2], nal3);
    }

    fn make_synthetic_nv12_frame(w: u32, h: u32, pts_us: u64) -> CapturedFrame {
        let mut pb: CVPixelBufferRef = std::ptr::null_mut();
        let rc = unsafe {
            CVPixelBufferCreate(
                std::ptr::null(),
                w as usize,
                h as usize,
                K_CV_PIXEL_FORMAT_420F,
                std::ptr::null(),
                &mut pb,
            )
        };
        assert_eq!(rc, 0, "CVPixelBufferCreate failed");
        assert!(!pb.is_null());
        CapturedFrame::GpuHandle {
            raw_ptr: pb as usize,
            width: w,
            height: h,
            format: CapturePixelFormat::Nv12,
            rotation: CaptureRotation::Identity,
            pts_us,
            dirty_rect_count: 1,
        }
    }

    #[test]
    fn videotoolbox_h264_and_hevc_encode_decode_roundtrip() {
        for codec in [VideoCodec::H264, VideoCodec::Hevc] {
            let mut enc = VideoToolboxEncoder::new(EncoderConfig {
                codec,
                backend: MediaBackend::MacosVt,
                width: 640,
                height: 360,
                fps: 60,
                bitrate_kbps: 2000,
                hdr: false,
                yuv444: false,
            })
            .expect("create VideoToolboxEncoder");

            let mut dec = VideoToolboxDecoder::new(DecoderConfig {
                codec,
                backend: MediaBackend::MacosVt,
                width: 640,
                height: 360,
                hdr: false,
                yuv444: false,
            })
            .expect("create VideoToolboxDecoder");

            let frame = make_synthetic_nv12_frame(640, 360, 16_666);
            let encoded = enc
                .encode(&frame, true)
                .expect("encode")
                .expect("expected encoded keyframe");
            assert!(encoded.is_keyframe, "{codec:?} first frame should be keyframe");
            assert!(
                crate::bitstream::validate_keyframe_bitstream(codec, &encoded.data),
                "{codec:?} output must satisfy Annex-B keyframe contract"
            );

            let decoded = dec
                .decode(&encoded.data, encoded.pts_us)
                .expect("decode")
                .expect("expected decoded CVPixelBuffer");
            match decoded {
                DecodedVideoFrame::CvPixelBuffer {
                    raw_ptr,
                    width,
                    height,
                    pts_us,
                } => {
                    assert_ne!(raw_ptr, 0);
                    assert_eq!(width, 640);
                    assert_eq!(height, 360);
                    assert_eq!(pts_us, 16_666);
                }
                other => panic!("expected CvPixelBuffer, got {other:?}"),
            }
        }
    }
}
