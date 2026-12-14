#[cfg(target_os = "windows")]
use std::collections::VecDeque;
use std::ffi::{c_int, c_void};
#[cfg(target_os = "windows")]
use std::ptr::null_mut;

#[cfg(target_os = "windows")]
use std::sync::Arc;

#[cfg(target_os = "windows")]
use anyhow::{Context, Result, bail};
#[cfg(target_os = "windows")]
use fluxdesk_proto::{ChromaSubsampling, VideoCodec, VideoCodecCap};
#[cfg(target_os = "windows")]
use tracing::info;
#[cfg(target_os = "windows")]
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
#[cfg(target_os = "windows")]
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
#[cfg(target_os = "windows")]
use windows::core::{PCSTR, w};

#[cfg(target_os = "windows")]
use crate::{DecodedVideoFrame, DecoderConfig, VideoDecoder};

// Windows LLP64: `unsigned long` (`tcu_ulong` in cuviddec.h / nvcuvid.h) is 32 bits.
type CuULong = u32;
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
type CuContext = *mut c_void;
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
type CuVideoDecoder = *mut c_void;
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
type CuVideoParser = *mut c_void;
type CuVideoCtxLock = *mut c_void;
type CuStream = *mut c_void;

#[allow(dead_code)]
const CUDA_SUCCESS: i32 = 0;
#[allow(dead_code)]
const CU_CTX_SCHED_BLOCKING_SYNC: u32 = 4;

#[allow(dead_code)]
const CU_MEMORYTYPE_HOST: u32 = 1;
#[allow(dead_code)]
const CU_MEMORYTYPE_DEVICE: u32 = 2;

#[allow(dead_code)]
const CUDA_VIDEO_CODEC_H264: u32 = 4;
#[allow(dead_code)]
const CUDA_VIDEO_CODEC_HEVC: u32 = 8;
#[allow(dead_code)]
const CUDA_VIDEO_CODEC_VP9: u32 = 10;
#[allow(dead_code)]
const CUDA_VIDEO_CODEC_AV1: u32 = 11;

#[allow(dead_code)]
const CUDA_VIDEO_CHROMA_420: u32 = 1;
#[allow(dead_code)]
const CUDA_VIDEO_SURFACE_NV12: u32 = 0;
#[allow(dead_code)]
const CUDA_VIDEO_DEINTERLACE_WEAVE: u32 = 0;
#[allow(dead_code)]
const CUDA_VIDEO_CREATE_PREFER_CUVID: u32 = 4;

#[allow(dead_code)]
const CUVID_PKT_TIMESTAMP: CuULong = 0x02;
#[allow(dead_code)]
const CUVID_PKT_DISCONTINUITY: CuULong = 0x04;
#[allow(dead_code)]
const CUVID_PKT_ENDOFPICTURE: CuULong = 0x08;

#[repr(C)]
#[derive(Clone, Copy)]
struct CuVideoFrameRate {
    numerator: u32,
    denominator: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CuVideoDisplayAreaI32 {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CuVideoDisplayAspectRatio {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CuVideoSignalDescription {
    flags_bitfield: u8,
    color_primaries: u8,
    transfer_characteristics: u8,
    matrix_coefficients: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CuVideoFormat {
    codec: u32,
    frame_rate: CuVideoFrameRate,
    progressive_sequence: u8,
    bit_depth_luma_minus8: u8,
    bit_depth_chroma_minus8: u8,
    min_num_decode_surfaces: u8,
    coded_width: u32,
    coded_height: u32,
    display_area: CuVideoDisplayAreaI32,
    chroma_format: u32,
    bitrate: u32,
    display_aspect_ratio: CuVideoDisplayAspectRatio,
    video_signal_description: CuVideoSignalDescription,
    seqhdr_data_length: u32,
}

#[repr(C)]
struct CuVidDecodeCaps {
    e_codec_type: u32,
    e_chroma_format: u32,
    n_bit_depth_minus8: u32,
    reserved1: [u32; 3],
    b_is_supported: u8,
    n_num_nvdecs: u8,
    n_output_format_mask: u16,
    n_max_width: u32,
    n_max_height: u32,
    n_max_mb_count: u32,
    n_min_width: u16,
    n_min_height: u16,
    b_is_histogram_supported: u8,
    n_counter_bit_depth: u8,
    n_max_histogram_bins: u16,
    b_is_decode_stats_supported: u8,
    reserved4: [u8; 3],
    reserved3: [u32; 9],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CuVidRectI16 {
    left: i16,
    top: i16,
    right: i16,
    bottom: i16,
}

#[repr(C)]
struct CuVidDecodeCreateInfo {
    ul_width: CuULong,
    ul_height: CuULong,
    ul_num_decode_surfaces: CuULong,
    codec_type: u32,
    chroma_format: u32,
    ul_creation_flags: CuULong,
    bit_depth_minus8: CuULong,
    ul_intra_decode_only: CuULong,
    ul_max_width: CuULong,
    ul_max_height: CuULong,
    reserved1: CuULong,
    display_area: CuVidRectI16,
    output_format: u32,
    deinterlace_mode: u32,
    ul_target_width: CuULong,
    ul_target_height: CuULong,
    ul_num_output_surfaces: CuULong,
    vid_lock: CuVideoCtxLock,
    target_rect: CuVidRectI16,
    enable_histogram: CuULong,
    enable_decode_features: CuULong,
    reserved2: [CuULong; 3],
}

#[repr(C)]
struct CuVidProcParams {
    progressive_frame: c_int,
    second_field: c_int,
    top_field_first: c_int,
    unpaired_field: c_int,
    reserved_flags: u32,
    reserved_zero: u32,
    raw_input_dptr: u64,
    raw_input_pitch: u32,
    raw_input_format: u32,
    raw_output_dptr: u64,
    raw_output_pitch: u32,
    reserved1: u32,
    output_stream: CuStream,
    reserved: [u32; 46],
    histogram_dptr: *mut u64,
    p_cuvid_proc_ext: *mut c_void,
}

#[repr(C)]
struct CuVidParserDispInfo {
    picture_index: c_int,
    progressive_frame: c_int,
    top_field_first: c_int,
    repeat_first_field: c_int,
    timestamp: i64,
}

#[repr(C)]
struct CuVidSourceDataPacket {
    flags: CuULong,
    payload_size: CuULong,
    payload: *const u8,
    timestamp: i64,
}

type PfnVidSequenceCallback = Option<unsafe extern "system" fn(*mut c_void, *mut CuVideoFormat) -> c_int>;
type PfnVidDecodeCallback = Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> c_int>;
type PfnVidDisplayCallback =
    Option<unsafe extern "system" fn(*mut c_void, *mut CuVidParserDispInfo) -> c_int>;

#[repr(C)]
struct CuVidParserParams {
    codec_type: u32,
    ul_max_num_decode_surfaces: u32,
    ul_clock_rate: u32,
    ul_error_threshold: u32,
    ul_max_display_delay: u32,
    bitfields: u32,
    u_reserved1: [u32; 4],
    p_user_data: *mut c_void,
    pfn_sequence_callback: PfnVidSequenceCallback,
    pfn_decode_picture: PfnVidDecodeCallback,
    pfn_display_picture: PfnVidDisplayCallback,
    pfn_get_operating_point: *mut c_void,
    pfn_get_sei_msg: *mut c_void,
    pv_reserved2: [*mut c_void; 5],
    p_ext_video_info: *mut c_void,
}

#[repr(C)]
struct CudaMemcpy2D {
    src_x_in_bytes: usize,
    src_y: usize,
    src_memory_type: u32,
    src_host: *const c_void,
    src_device: u64,
    src_array: *mut c_void,
    src_pitch: usize,
    dst_x_in_bytes: usize,
    dst_y: usize,
    dst_memory_type: u32,
    dst_host: *mut c_void,
    dst_device: u64,
    dst_array: *mut c_void,
    dst_pitch: usize,
    width_in_bytes: usize,
    height: usize,
}

#[cfg(target_os = "windows")]
type FnCuInit = unsafe extern "system" fn(u32) -> i32;
#[cfg(target_os = "windows")]
type FnCuDeviceGetCount = unsafe extern "system" fn(*mut i32) -> i32;
#[cfg(target_os = "windows")]
type FnCuDeviceGet = unsafe extern "system" fn(*mut i32, i32) -> i32;
#[cfg(target_os = "windows")]
type FnCuCtxCreate = unsafe extern "system" fn(*mut CuContext, u32, i32) -> i32;
#[cfg(target_os = "windows")]
type FnCuCtxDestroy = unsafe extern "system" fn(CuContext) -> i32;
#[cfg(target_os = "windows")]
type FnCuCtxPushCurrent = unsafe extern "system" fn(CuContext) -> i32;
#[cfg(target_os = "windows")]
type FnCuCtxPopCurrent = unsafe extern "system" fn(*mut CuContext) -> i32;
#[cfg(target_os = "windows")]
type FnCuMemcpy2D = unsafe extern "system" fn(*const CudaMemcpy2D) -> i32;

#[cfg(target_os = "windows")]
type FnCuvidGetDecoderCaps = unsafe extern "system" fn(*mut CuVidDecodeCaps) -> i32;
#[cfg(target_os = "windows")]
type FnCuvidCreateDecoder =
    unsafe extern "system" fn(*mut CuVideoDecoder, *mut CuVidDecodeCreateInfo) -> i32;
#[cfg(target_os = "windows")]
type FnCuvidDestroyDecoder = unsafe extern "system" fn(CuVideoDecoder) -> i32;
#[cfg(target_os = "windows")]
type FnCuvidDecodePicture = unsafe extern "system" fn(CuVideoDecoder, *mut c_void) -> i32;
#[cfg(target_os = "windows")]
type FnCuvidMapVideoFrame64 = unsafe extern "system" fn(
    CuVideoDecoder,
    c_int,
    *mut u64,
    *mut u32,
    *mut CuVidProcParams,
) -> i32;
#[cfg(target_os = "windows")]
type FnCuvidUnmapVideoFrame64 = unsafe extern "system" fn(CuVideoDecoder, u64) -> i32;
#[cfg(target_os = "windows")]
type FnCuvidCreateVideoParser =
    unsafe extern "system" fn(*mut CuVideoParser, *mut CuVidParserParams) -> i32;
#[cfg(target_os = "windows")]
type FnCuvidParseVideoData =
    unsafe extern "system" fn(CuVideoParser, *mut CuVidSourceDataPacket) -> i32;
#[cfg(target_os = "windows")]
type FnCuvidDestroyVideoParser = unsafe extern "system" fn(CuVideoParser) -> i32;
#[cfg(target_os = "windows")]
type FnCuvidCtxLockCreate = unsafe extern "system" fn(*mut CuVideoCtxLock, CuContext) -> i32;
#[cfg(target_os = "windows")]
type FnCuvidCtxLockDestroy = unsafe extern "system" fn(CuVideoCtxLock) -> i32;

/// Probe whether both NVIDIA CUDA (`nvcuda.dll`) and NVDEC (`nvcuvid.dll`) driver libraries exist.
#[cfg(target_os = "windows")]
pub fn probe_nvdec_dll_present() -> bool {
    unsafe {
        let Ok(cuda) = LoadLibraryW(w!("nvcuda.dll")) else {
            return false;
        };
        let cuvid = LoadLibraryW(w!("nvcuvid.dll"));
        let ok = cuvid.is_ok();
        if let Ok(h) = cuvid {
            let _ = FreeLibrary(h);
        }
        let _ = FreeLibrary(cuda);
        ok
    }
}

#[cfg(target_os = "windows")]
unsafe fn load_sym<T>(module: HMODULE, name: &std::ffi::CStr) -> Result<T> {
    let sym = unsafe { GetProcAddress(module, PCSTR(name.as_ptr() as *const _)) }
        .with_context(|| format!("missing NVIDIA symbol {}", name.to_string_lossy()))?;
    Ok(unsafe { std::mem::transmute_copy(&sym) })
}

#[cfg(target_os = "windows")]
struct NvdecLibrary {
    cuda_mod: HMODULE,
    cuvid_mod: HMODULE,
    cu_init: FnCuInit,
    cu_device_get_count: FnCuDeviceGetCount,
    cu_device_get: FnCuDeviceGet,
    cu_ctx_create: FnCuCtxCreate,
    cu_ctx_destroy: FnCuCtxDestroy,
    cu_ctx_push_current: FnCuCtxPushCurrent,
    cu_ctx_pop_current: FnCuCtxPopCurrent,
    cu_memcpy2d: FnCuMemcpy2D,
    cuvid_get_decoder_caps: FnCuvidGetDecoderCaps,
    cuvid_create_decoder: FnCuvidCreateDecoder,
    cuvid_destroy_decoder: FnCuvidDestroyDecoder,
    cuvid_decode_picture: FnCuvidDecodePicture,
    cuvid_map_video_frame64: FnCuvidMapVideoFrame64,
    cuvid_unmap_video_frame64: FnCuvidUnmapVideoFrame64,
    cuvid_create_video_parser: FnCuvidCreateVideoParser,
    cuvid_parse_video_data: FnCuvidParseVideoData,
    cuvid_destroy_video_parser: FnCuvidDestroyVideoParser,
    cuvid_ctx_lock_create: FnCuvidCtxLockCreate,
    cuvid_ctx_lock_destroy: FnCuvidCtxLockDestroy,
}

#[cfg(target_os = "windows")]
unsafe impl Send for NvdecLibrary {}
#[cfg(target_os = "windows")]
unsafe impl Sync for NvdecLibrary {}

#[cfg(target_os = "windows")]
impl Drop for NvdecLibrary {
    fn drop(&mut self) {
        unsafe {
            let _ = FreeLibrary(self.cuvid_mod);
            let _ = FreeLibrary(self.cuda_mod);
        }
    }
}

#[cfg(target_os = "windows")]
impl NvdecLibrary {
    fn load() -> Result<Self> {
        let cuda_mod =
            unsafe { LoadLibraryW(w!("nvcuda.dll")) }.context("nvcuda.dll not available")?;
        let cuvid_mod = match unsafe { LoadLibraryW(w!("nvcuvid.dll")) } {
            Ok(h) => h,
            Err(err) => {
                unsafe {
                    let _ = FreeLibrary(cuda_mod);
                }
                return Err(err).context("nvcuvid.dll not available");
            }
        };

        let load_all = unsafe {
            || -> Result<Self> {
                Ok(Self {
                    cuda_mod,
                    cuvid_mod,
                    cu_init: load_sym(cuda_mod, c"cuInit")?,
                    cu_device_get_count: load_sym(cuda_mod, c"cuDeviceGetCount")?,
                    cu_device_get: load_sym(cuda_mod, c"cuDeviceGet")?,
                    cu_ctx_create: load_sym(cuda_mod, c"cuCtxCreate_v2")?,
                    cu_ctx_destroy: load_sym(cuda_mod, c"cuCtxDestroy_v2")?,
                    cu_ctx_push_current: load_sym(cuda_mod, c"cuCtxPushCurrent_v2")?,
                    cu_ctx_pop_current: load_sym(cuda_mod, c"cuCtxPopCurrent_v2")?,
                    cu_memcpy2d: load_sym(cuda_mod, c"cuMemcpy2D_v2")?,
                    cuvid_get_decoder_caps: load_sym(cuvid_mod, c"cuvidGetDecoderCaps")?,
                    cuvid_create_decoder: load_sym(cuvid_mod, c"cuvidCreateDecoder")?,
                    cuvid_destroy_decoder: load_sym(cuvid_mod, c"cuvidDestroyDecoder")?,
                    cuvid_decode_picture: load_sym(cuvid_mod, c"cuvidDecodePicture")?,
                    cuvid_map_video_frame64: load_sym(cuvid_mod, c"cuvidMapVideoFrame64")?,
                    cuvid_unmap_video_frame64: load_sym(cuvid_mod, c"cuvidUnmapVideoFrame64")?,
                    cuvid_create_video_parser: load_sym(cuvid_mod, c"cuvidCreateVideoParser")?,
                    cuvid_parse_video_data: load_sym(cuvid_mod, c"cuvidParseVideoData")?,
                    cuvid_destroy_video_parser: load_sym(cuvid_mod, c"cuvidDestroyVideoParser")?,
                    cuvid_ctx_lock_create: load_sym(cuvid_mod, c"cuvidCtxLockCreate")?,
                    cuvid_ctx_lock_destroy: load_sym(cuvid_mod, c"cuvidCtxLockDestroy")?,
                })
            }
        };

        match load_all() {
            Ok(lib) => Ok(lib),
            Err(err) => {
                unsafe {
                    let _ = FreeLibrary(cuvid_mod);
                    let _ = FreeLibrary(cuda_mod);
                }
                Err(err)
            }
        }
    }

    fn create_floating_context(&self) -> Result<CuContext> {
        let rc = unsafe { (self.cu_init)(0) };
        if rc != CUDA_SUCCESS {
            bail!("cuInit failed: rc={rc}");
        }
        let mut count = 0i32;
        let rc = unsafe { (self.cu_device_get_count)(&mut count) };
        if rc != CUDA_SUCCESS || count <= 0 {
            bail!("no CUDA device available (rc={rc}, count={count})");
        }
        let mut dev = 0i32;
        let rc = unsafe { (self.cu_device_get)(&mut dev, 0) };
        if rc != CUDA_SUCCESS {
            bail!("cuDeviceGet(0) failed: rc={rc}");
        }
        let mut ctx: CuContext = null_mut();
        let rc = unsafe { (self.cu_ctx_create)(&mut ctx, CU_CTX_SCHED_BLOCKING_SYNC, dev) };
        if rc != CUDA_SUCCESS || ctx.is_null() {
            bail!("cuCtxCreate_v2 failed: rc={rc}");
        }
        let mut popped: CuContext = null_mut();
        let _ = unsafe { (self.cu_ctx_pop_current)(&mut popped) };
        Ok(ctx)
    }

    fn query_decoder_caps(&self, codec: VideoCodec) -> Option<CuVidDecodeCaps> {
        let cuda_codec = video_codec_to_cuda(codec).ok()?;
        let mut caps: CuVidDecodeCaps = unsafe { std::mem::zeroed() };
        caps.e_codec_type = cuda_codec;
        caps.e_chroma_format = CUDA_VIDEO_CHROMA_420;
        caps.n_bit_depth_minus8 = 0;
        let rc = unsafe { (self.cuvid_get_decoder_caps)(&mut caps) };
        if rc != CUDA_SUCCESS || caps.b_is_supported == 0 {
            return None;
        }
        if (caps.n_output_format_mask & (1 << CUDA_VIDEO_SURFACE_NV12)) == 0 {
            return None;
        }
        Some(caps)
    }
}

#[cfg(target_os = "windows")]
struct CudaContextGuard<'a> {
    lib: &'a NvdecLibrary,
    active: bool,
}

#[cfg(target_os = "windows")]
impl<'a> CudaContextGuard<'a> {
    fn push(lib: &'a NvdecLibrary, ctx: CuContext) -> Result<Self> {
        let rc = unsafe { (lib.cu_ctx_push_current)(ctx) };
        if rc != CUDA_SUCCESS {
            bail!("cuCtxPushCurrent_v2 failed: rc={rc}");
        }
        Ok(Self { lib, active: true })
    }
}

#[cfg(target_os = "windows")]
impl Drop for CudaContextGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut popped: CuContext = null_mut();
            let _ = unsafe { (self.lib.cu_ctx_pop_current)(&mut popped) };
        }
    }
}

#[cfg(target_os = "windows")]
fn video_codec_to_cuda(codec: VideoCodec) -> Result<u32> {
    match codec {
        VideoCodec::H264 => Ok(CUDA_VIDEO_CODEC_H264),
        VideoCodec::Hevc => Ok(CUDA_VIDEO_CODEC_HEVC),
        VideoCodec::Vp9 => Ok(CUDA_VIDEO_CODEC_VP9),
        VideoCodec::Av1 => Ok(CUDA_VIDEO_CODEC_AV1),
    }
}

/// Probe hardware video codecs supported by NVIDIA NVDEC (`nvcuvid.dll`) on this machine.
#[cfg(target_os = "windows")]
pub fn probe_nvdec_codecs() -> Vec<VideoCodecCap> {
    if !probe_nvdec_dll_present() {
        return Vec::new();
    }
    let handle = std::thread::Builder::new()
        .name("fluxdesk-nvdec-probe".to_string())
        .spawn(|| {
            let Ok(lib) = NvdecLibrary::load() else {
                return Vec::new();
            };
            let Ok(ctx) = lib.create_floating_context() else {
                return Vec::new();
            };
            let mut out = Vec::new();
            if let Ok(_guard) = CudaContextGuard::push(&lib, ctx) {
                for codec in [
                    VideoCodec::Hevc,
                    VideoCodec::H264,
                    VideoCodec::Av1,
                    VideoCodec::Vp9,
                ] {
                    if lib.query_decoder_caps(codec).is_some() {
                        out.push(VideoCodecCap {
                            codec,
                            bit_depth: 8,
                            chroma: ChromaSubsampling::Yuv420,
                            hardware: true,
                        });
                    }
                }
            }
            unsafe {
                let _ = (lib.cu_ctx_destroy)(ctx);
            }
            out
        });
    handle
        .ok()
        .and_then(|h| h.join().ok())
        .unwrap_or_default()
}

#[cfg(target_os = "windows")]
struct NvdecCallbackState {
    lib: Arc<NvdecLibrary>,
    ctx: CuContext,
    vid_lock: CuVideoCtxLock,
    decoder: CuVideoDecoder,
    coded_w: u32,
    coded_h: u32,
    target_w: u32,
    target_h: u32,
    codec_type: u32,
    chroma_format: u32,
    bit_depth_minus8: u32,
    ready_frames: VecDeque<DecodedVideoFrame>,
    callback_error: Option<String>,
}

#[cfg(target_os = "windows")]
impl NvdecCallbackState {
    fn destroy_decoder(lib: &NvdecLibrary, decoder: &mut CuVideoDecoder) {
        if !decoder.is_null() {
            unsafe {
                let _ = (lib.cuvid_destroy_decoder)(*decoder);
            }
            *decoder = null_mut();
        }
    }

    fn handle_sequence(&mut self, fmt: &CuVideoFormat) -> Result<c_int> {
        let disp_w = (fmt.display_area.right - fmt.display_area.left).max(0) as u32;
        let disp_h = (fmt.display_area.bottom - fmt.display_area.top).max(0) as u32;
        let raw_w = if disp_w > 0 && disp_w <= fmt.coded_width {
            disp_w
        } else {
            fmt.coded_width
        };
        let raw_h = if disp_h > 0 && disp_h <= fmt.coded_height {
            disp_h
        } else {
            fmt.coded_height
        };
        let target_w = (raw_w & !1).max(2);
        let target_h = (raw_h & !1).max(2);
        let num_surfaces = CuULong::from(fmt.min_num_decode_surfaces).clamp(6, 32);
        let bit_depth_minus8 = CuULong::from(fmt.bit_depth_luma_minus8);

        let unchanged = !self.decoder.is_null()
            && self.coded_w == fmt.coded_width
            && self.coded_h == fmt.coded_height
            && self.target_w == target_w
            && self.target_h == target_h
            && self.codec_type == fmt.codec
            && self.chroma_format == fmt.chroma_format
            && self.bit_depth_minus8 == bit_depth_minus8;
        if unchanged {
            return Ok(num_surfaces as c_int);
        }

        let _ctx_guard = CudaContextGuard::push(&self.lib, self.ctx)?;
        Self::destroy_decoder(&self.lib, &mut self.decoder);

        let disp_left = fmt.display_area.left.clamp(0, i16::MAX as i32) as i16;
        let disp_top = fmt.display_area.top.clamp(0, i16::MAX as i32) as i16;
        let disp_right = (i32::from(disp_left) + raw_w as i32).min(i16::MAX as i32) as i16;
        let disp_bottom = (i32::from(disp_top) + raw_h as i32).min(i16::MAX as i32) as i16;

        let mut dci: CuVidDecodeCreateInfo = unsafe { std::mem::zeroed() };
        dci.ul_width = fmt.coded_width;
        dci.ul_height = fmt.coded_height;
        dci.ul_num_decode_surfaces = num_surfaces;
        dci.codec_type = fmt.codec;
        dci.chroma_format = fmt.chroma_format;
        dci.ul_creation_flags = CUDA_VIDEO_CREATE_PREFER_CUVID;
        dci.bit_depth_minus8 = bit_depth_minus8;
        dci.ul_max_width = fmt.coded_width.max(3840);
        dci.ul_max_height = fmt.coded_height.max(2160);
        dci.display_area = CuVidRectI16 {
            left: disp_left,
            top: disp_top,
            right: disp_right,
            bottom: disp_bottom,
        };
        dci.output_format = CUDA_VIDEO_SURFACE_NV12;
        dci.deinterlace_mode = CUDA_VIDEO_DEINTERLACE_WEAVE;
        dci.ul_target_width = target_w;
        dci.ul_target_height = target_h;
        dci.ul_num_output_surfaces = 2;
        dci.vid_lock = self.vid_lock;
        dci.target_rect = CuVidRectI16 {
            left: 0,
            top: 0,
            right: target_w.min(i16::MAX as u32) as i16,
            bottom: target_h.min(i16::MAX as u32) as i16,
        };

        let mut dec: CuVideoDecoder = null_mut();
        let rc = unsafe { (self.lib.cuvid_create_decoder)(&mut dec, &mut dci) };
        if rc != CUDA_SUCCESS || dec.is_null() {
            bail!(
                "cuvidCreateDecoder failed: rc={rc} ({}x{}, codec={})",
                fmt.coded_width,
                fmt.coded_height,
                fmt.codec
            );
        }

        self.decoder = dec;
        self.coded_w = fmt.coded_width;
        self.coded_h = fmt.coded_height;
        self.target_w = target_w;
        self.target_h = target_h;
        self.codec_type = fmt.codec;
        self.chroma_format = fmt.chroma_format;
        self.bit_depth_minus8 = bit_depth_minus8;
        info!(
            coded_w = self.coded_w,
            coded_h = self.coded_h,
            target_w = self.target_w,
            target_h = self.target_h,
            disp_left,
            disp_top,
            disp_right,
            disp_bottom,
            surfaces = num_surfaces,
            "NVDEC hardware decoder configured"
        );
        Ok(num_surfaces as c_int)
    }

    fn handle_decode(&mut self, pic_params: *mut c_void) -> Result<()> {
        if self.decoder.is_null() {
            bail!("cuvidDecodePicture called before decoder creation");
        }
        let _ctx_guard = CudaContextGuard::push(&self.lib, self.ctx)?;
        let rc = unsafe { (self.lib.cuvid_decode_picture)(self.decoder, pic_params) };
        if rc != CUDA_SUCCESS {
            bail!("cuvidDecodePicture failed: rc={rc}");
        }
        Ok(())
    }

    fn handle_display(&mut self, disp: &CuVidParserDispInfo) -> Result<()> {
        if self.decoder.is_null() {
            bail!("cuvidMapVideoFrame64 called before decoder creation");
        }
        let _ctx_guard = CudaContextGuard::push(&self.lib, self.ctx)?;

        let mut proc_params: CuVidProcParams = unsafe { std::mem::zeroed() };
        proc_params.progressive_frame = if disp.progressive_frame != 0 { 1 } else { 0 };
        proc_params.top_field_first = disp.top_field_first;

        let mut dev_ptr = 0u64;
        let mut pitch = 0u32;
        let map_rc = unsafe {
            (self.lib.cuvid_map_video_frame64)(
                self.decoder,
                disp.picture_index,
                &mut dev_ptr,
                &mut pitch,
                &mut proc_params,
            )
        };
        if map_rc != CUDA_SUCCESS || dev_ptr == 0 {
            bail!("cuvidMapVideoFrame64 failed: rc={map_rc}");
        }

        let copy_res = (|| -> Result<Vec<u8>> {
            let w = self.target_w as usize;
            let h = self.target_h as usize;
            let mut nv12 = vec![0u8; w * h * 3 / 2];

            let y_copy = CudaMemcpy2D {
                src_x_in_bytes: 0,
                src_y: 0,
                src_memory_type: CU_MEMORYTYPE_DEVICE,
                src_host: std::ptr::null(),
                src_device: dev_ptr,
                src_array: null_mut(),
                src_pitch: pitch as usize,
                dst_x_in_bytes: 0,
                dst_y: 0,
                dst_memory_type: CU_MEMORYTYPE_HOST,
                dst_host: nv12.as_mut_ptr().cast(),
                dst_device: 0,
                dst_array: null_mut(),
                dst_pitch: w,
                width_in_bytes: w,
                height: h,
            };
            let rc_y = unsafe { (self.lib.cu_memcpy2d)(&y_copy) };
            if rc_y != CUDA_SUCCESS {
                bail!("cuMemcpy2D_v2 (Y plane) failed: rc={rc_y}");
            }

            let uv_offset = (pitch as u64) * (h as u64);
            let uv_copy = CudaMemcpy2D {
                src_x_in_bytes: 0,
                src_y: 0,
                src_memory_type: CU_MEMORYTYPE_DEVICE,
                src_host: std::ptr::null(),
                src_device: dev_ptr + uv_offset,
                src_array: null_mut(),
                src_pitch: pitch as usize,
                dst_x_in_bytes: 0,
                dst_y: 0,
                dst_memory_type: CU_MEMORYTYPE_HOST,
                dst_host: unsafe { nv12.as_mut_ptr().add(w * h) }.cast(),
                dst_device: 0,
                dst_array: null_mut(),
                dst_pitch: w,
                width_in_bytes: w,
                height: h / 2,
            };
            let rc_uv = unsafe { (self.lib.cu_memcpy2d)(&uv_copy) };
            if rc_uv != CUDA_SUCCESS {
                bail!("cuMemcpy2D_v2 (UV plane) failed: rc={rc_uv}");
            }
            Ok(nv12)
        })();

        let _ = unsafe { (self.lib.cuvid_unmap_video_frame64)(self.decoder, dev_ptr) };

        let nv12 = copy_res?;
        let pts_us = disp.timestamp.max(0) as u64;
        self.ready_frames.push_back(DecodedVideoFrame::CpuNv12 {
            width: self.target_w,
            height: self.target_h,
            pts_us,
            data: nv12,
        });
        Ok(())
    }
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn cb_sequence(user_data: *mut c_void, fmt: *mut CuVideoFormat) -> c_int {
    if user_data.is_null() || fmt.is_null() {
        return 0;
    }
    let state = unsafe { &mut *(user_data as *mut NvdecCallbackState) };
    let fmt = unsafe { &*fmt };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| state.handle_sequence(fmt))) {
        Ok(Ok(n)) => n,
        Ok(Err(err)) => {
            state.callback_error = Some(format!("{err:#}"));
            0
        }
        Err(_) => {
            state.callback_error = Some("NVDEC sequence callback panicked".to_string());
            0
        }
    }
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn cb_decode(user_data: *mut c_void, pic: *mut c_void) -> c_int {
    if user_data.is_null() || pic.is_null() {
        return 0;
    }
    let state = unsafe { &mut *(user_data as *mut NvdecCallbackState) };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| state.handle_decode(pic))) {
        Ok(Ok(())) => 1,
        Ok(Err(err)) => {
            state.callback_error = Some(format!("{err:#}"));
            0
        }
        Err(_) => {
            state.callback_error = Some("NVDEC decode callback panicked".to_string());
            0
        }
    }
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn cb_display(
    user_data: *mut c_void,
    disp: *mut CuVidParserDispInfo,
) -> c_int {
    if user_data.is_null() {
        return 0;
    }
    if disp.is_null() {
        return 1;
    }
    let state = unsafe { &mut *(user_data as *mut NvdecCallbackState) };
    let disp = unsafe { &*disp };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| state.handle_display(disp))) {
        Ok(Ok(())) => 1,
        Ok(Err(err)) => {
            state.callback_error = Some(format!("{err:#}"));
            0
        }
        Err(_) => {
            state.callback_error = Some("NVDEC display callback panicked".to_string());
            0
        }
    }
}

/// Hardware video decoder powered directly by NVIDIA CUVID / NVDEC (`nvcuvid.dll` + `nvcuda.dll`),
/// bypassing Microsoft Store codec extension requirements on Windows.
#[cfg(target_os = "windows")]
pub struct NvdecDecoder {
    parser: CuVideoParser,
    state: Box<NvdecCallbackState>,
    pending_discontinuity: bool,
}

#[cfg(target_os = "windows")]
unsafe impl Send for NvdecDecoder {}

#[cfg(target_os = "windows")]
impl NvdecDecoder {
    pub fn new(config: DecoderConfig) -> Result<Self> {
        let cuda_codec = video_codec_to_cuda(config.codec)?;
        let lib = Arc::new(NvdecLibrary::load()?);
        let ctx = lib.create_floating_context()?;

        let init_res = (|| -> Result<(CuVideoCtxLock, Option<CuVidDecodeCaps>)> {
            let _ctx_guard = CudaContextGuard::push(&lib, ctx)?;
            let caps = lib.query_decoder_caps(config.codec);
            if caps.is_none() {
                bail!("NVDEC does not support {:?} 8-bit 4:2:0 NV12", config.codec);
            }
            let mut vid_lock: CuVideoCtxLock = null_mut();
            let rc = unsafe { (lib.cuvid_ctx_lock_create)(&mut vid_lock, ctx) };
            if rc != CUDA_SUCCESS || vid_lock.is_null() {
                bail!("cuvidCtxLockCreate failed: rc={rc}");
            }
            Ok((vid_lock, caps))
        })();

        let (vid_lock, _caps) = match init_res {
            Ok(v) => v,
            Err(err) => {
                unsafe {
                    let _ = (lib.cu_ctx_destroy)(ctx);
                }
                return Err(err);
            }
        };

        let mut state = Box::new(NvdecCallbackState {
            lib: Arc::clone(&lib),
            ctx,
            vid_lock,
            decoder: null_mut(),
            coded_w: 0,
            coded_h: 0,
            target_w: config.width,
            target_h: config.height,
            codec_type: cuda_codec,
            chroma_format: CUDA_VIDEO_CHROMA_420,
            bit_depth_minus8: 0,
            ready_frames: VecDeque::new(),
            callback_error: None,
        });

        let mut parser_params: CuVidParserParams = unsafe { std::mem::zeroed() };
        parser_params.codec_type = cuda_codec;
        parser_params.ul_max_num_decode_surfaces = 20;
        parser_params.ul_clock_rate = 1_000_000;
        // Reject corrupted frames instead of rendering green/garbled blocks.
        parser_params.ul_error_threshold = 0;
        parser_params.ul_max_display_delay = 0;
        if config.codec == VideoCodec::Av1 {
            parser_params.bitfields = 1; // bAnnexb = 1
        }
        parser_params.p_user_data = (&mut *state as *mut NvdecCallbackState).cast();
        parser_params.pfn_sequence_callback = Some(cb_sequence);
        parser_params.pfn_decode_picture = Some(cb_decode);
        parser_params.pfn_display_picture = Some(cb_display);

        let mut parser: CuVideoParser = null_mut();
        let rc = unsafe { (lib.cuvid_create_video_parser)(&mut parser, &mut parser_params) };
        if rc != CUDA_SUCCESS || parser.is_null() {
            unsafe {
                let _ = (lib.cuvid_ctx_lock_destroy)(vid_lock);
                let _ = (lib.cu_ctx_destroy)(ctx);
            }
            bail!("cuvidCreateVideoParser failed: rc={rc}");
        }

        info!(
            "NVIDIA NVDEC/CUVID hardware decoder ready: {:?} {}x{}",
            config.codec, config.width, config.height
        );

        Ok(Self {
            parser,
            state,
            pending_discontinuity: false,
        })
    }
}

#[cfg(target_os = "windows")]
impl Drop for NvdecDecoder {
    fn drop(&mut self) {
        if !self.parser.is_null() {
            unsafe {
                let _ = (self.state.lib.cuvid_destroy_video_parser)(self.parser);
            }
            self.parser = null_mut();
        }
        {
            let _ctx_guard = CudaContextGuard::push(&self.state.lib, self.state.ctx).ok();
            NvdecCallbackState::destroy_decoder(&self.state.lib, &mut self.state.decoder);
        }
        if !self.state.vid_lock.is_null() {
            unsafe {
                let _ = (self.state.lib.cuvid_ctx_lock_destroy)(self.state.vid_lock);
            }
            self.state.vid_lock = null_mut();
        }
        if !self.state.ctx.is_null() {
            unsafe {
                let _ = (self.state.lib.cu_ctx_destroy)(self.state.ctx);
            }
            self.state.ctx = null_mut();
        }
    }
}

#[cfg(target_os = "windows")]
impl VideoDecoder for NvdecDecoder {
    fn backend_name(&self) -> &'static str {
        "windows-nvdec-cuvid"
    }

    fn decode(&mut self, packet: &[u8], pts_us: u64) -> Result<Option<DecodedVideoFrame>> {
        if packet.is_empty() {
            return Ok(None);
        }
        self.state.callback_error = None;
        let _ctx_guard = CudaContextGuard::push(&self.state.lib, self.state.ctx)?;

        if self.pending_discontinuity {
            self.pending_discontinuity = false;
            let mut flush_pkt = CuVidSourceDataPacket {
                flags: CUVID_PKT_DISCONTINUITY,
                payload_size: 0,
                payload: std::ptr::null(),
                timestamp: 0,
            };
            let _ = unsafe { (self.state.lib.cuvid_parse_video_data)(self.parser, &mut flush_pkt) };
            self.state.ready_frames.clear();
            self.state.callback_error = None;
        }
        let mut pkt = CuVidSourceDataPacket {
            flags: CUVID_PKT_TIMESTAMP | CUVID_PKT_ENDOFPICTURE,
            payload_size: packet.len().min(u32::MAX as usize) as CuULong,
            payload: packet.as_ptr(),
            timestamp: pts_us.min(i64::MAX as u64) as i64,
        };

        let rc = unsafe { (self.state.lib.cuvid_parse_video_data)(self.parser, &mut pkt) };
        if let Some(err_msg) = self.state.callback_error.take() {
            bail!("{err_msg}");
        }
        if rc != CUDA_SUCCESS {
            bail!("cuvidParseVideoData failed: rc={rc}");
        }
        let frame = self.state.ready_frames.pop_back();
        self.state.ready_frames.clear();
        Ok(frame)
    }

    fn reset(&mut self) -> Result<()> {
        self.pending_discontinuity = true;
        self.state.ready_frames.clear();
        self.state.callback_error = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn nvdec_ffi_struct_layouts_match_win64_headers() {
        assert_eq!(size_of::<CuVideoFormat>(), 64);
        assert_eq!(size_of::<CuVidDecodeCaps>(), 88);
        assert_eq!(size_of::<CuVidDecodeCreateInfo>(), 112);
        assert_eq!(offset_of!(CuVidDecodeCreateInfo, vid_lock), 72);
        assert_eq!(size_of::<CuVidProcParams>(), 264);
        assert_eq!(offset_of!(CuVidProcParams, output_stream), 56);
        assert_eq!(offset_of!(CuVidProcParams, histogram_dptr), 248);
        assert_eq!(size_of::<CuVidParserDispInfo>(), 24);
        assert_eq!(size_of::<CuVidSourceDataPacket>(), 24);
        assert_eq!(offset_of!(CuVidSourceDataPacket, payload), 8);
        assert_eq!(offset_of!(CuVidSourceDataPacket, timestamp), 16);
        assert_eq!(size_of::<CuVidParserParams>(), 136);
        assert_eq!(offset_of!(CuVidParserParams, p_user_data), 40);
        assert_eq!(offset_of!(CuVidParserParams, p_ext_video_info), 128);
        assert_eq!(size_of::<CudaMemcpy2D>(), 128);
        assert_eq!(offset_of!(CudaMemcpy2D, src_host), 24);
        assert_eq!(offset_of!(CudaMemcpy2D, dst_host), 80);
        assert_eq!(offset_of!(CudaMemcpy2D, width_in_bytes), 112);
    }
}
