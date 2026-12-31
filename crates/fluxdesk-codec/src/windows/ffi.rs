#![allow(dead_code)]

use std::ffi::{CStr, c_char, c_void};

use fluxdesk_proto::{MediaBackend, VideoCodec};

use crate::MediaError;

pub const FF_CODEC_H264: i32 = 1;
pub const FF_CODEC_HEVC: i32 = 2;
pub const FF_CODEC_VP9: i32 = 3;

pub const FF_BACKEND_NVENC: i32 = 1;
pub const FF_BACKEND_AMF: i32 = 2;
pub const FF_BACKEND_QSV: i32 = 3;
pub const FF_BACKEND_OPENH264: i32 = 4;
pub const FF_BACKEND_VPX: i32 = 5;
pub const FF_BACKEND_D3D11VA: i32 = 6;
pub const FF_BACKEND_SW: i32 = 7;
pub const FF_BACKEND_MF: i32 = 8;

pub const FF_STATUS_OK: i32 = 0;
pub const FF_STATUS_NEED_MORE_INPUT: i32 = 1;
pub const FF_STATUS_ERR_INIT: i32 = -1;
pub const FF_STATUS_ERR_UNSUPPORTED_RES: i32 = -2;
pub const FF_STATUS_ERR_DEVICE_LOST: i32 = -3;
pub const FF_STATUS_ERR_RUNTIME: i32 = -4;

#[repr(C)]
pub struct FfEncoder {
    _private: [u8; 0],
}

#[repr(C)]
pub struct FfDecoder {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FfEncConfig {
    pub codec: i32,
    pub backend: i32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub is_p010: i32,
    pub is_yuv444: i32,
    pub d3d11_device: *mut c_void,
}

#[repr(C)]
#[derive(Debug)]
pub struct FfEncPacket {
    pub data: *mut u8,
    pub size: usize,
    pub pts_us: i64,
    pub is_keyframe: i32,
    pub _avpkt: *mut c_void,
}

impl Default for FfEncPacket {
    fn default() -> Self {
        Self {
            data: std::ptr::null_mut(),
            size: 0,
            pts_us: 0,
            is_keyframe: 0,
            _avpkt: std::ptr::null_mut(),
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FfDecConfig {
    pub codec: i32,
    pub backend: i32,
    pub width: u32,
    pub height: u32,
    pub d3d11_device: *mut c_void,
}

#[repr(C)]
#[derive(Debug)]
pub struct FfDecFrame {
    pub is_d3d11: i32,
    pub is_yuv444: i32,
    pub d3d11_texture: *mut c_void,
    pub array_slice: u32,
    pub keepalive_avframe: *mut c_void,
    pub y_plane: *const u8,
    pub uv_plane: *const u8,
    pub u_plane: *const u8,
    pub v_plane: *const u8,
    pub y_stride: u32,
    pub uv_stride: u32,
    pub u_stride: u32,
    pub v_stride: u32,
    pub width: u32,
    pub height: u32,
    pub pts_us: i64,
    pub is_full_range: i32,
    pub color_range: i32,
    pub ctx_color_range: i32,
    pub colorspace: i32,
    pub color_primaries: i32,
    pub color_trc: i32,
    pub av_pix_fmt: i32,
}

impl Default for FfDecFrame {
    fn default() -> Self {
        Self {
            is_d3d11: 0,
            is_yuv444: 0,
            d3d11_texture: std::ptr::null_mut(),
            array_slice: 0,
            keepalive_avframe: std::ptr::null_mut(),
            y_plane: std::ptr::null(),
            uv_plane: std::ptr::null(),
            u_plane: std::ptr::null(),
            v_plane: std::ptr::null(),
            y_stride: 0,
            uv_stride: 0,
            u_stride: 0,
            v_stride: 0,
            width: 0,
            height: 0,
            pts_us: 0,
            is_full_range: 0,
            color_range: 0,
            ctx_color_range: 0,
            colorspace: 0,
            color_primaries: 0,
            color_trc: 0,
            av_pix_fmt: -1,
        }
    }
}

unsafe extern "C" {
    pub fn ff_enc_create(
        cfg: *const FfEncConfig,
        out_enc: *mut *mut FfEncoder,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;

    pub fn ff_enc_encode_d3d11(
        enc: *mut FfEncoder,
        d3d11_texture: *mut c_void,
        subresource: u32,
        pts_us: i64,
        force_idr: i32,
        out_pkt: *mut FfEncPacket,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;

    pub fn ff_enc_encode_nv12(
        enc: *mut FfEncoder,
        y_ptr: *const u8,
        y_stride: u32,
        uv_ptr: *const u8,
        uv_stride: u32,
        pts_us: i64,
        force_idr: i32,
        out_pkt: *mut FfEncPacket,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;

    pub fn ff_enc_reconfigure_bitrate(
        enc: *mut FfEncoder,
        bitrate_bps: u32,
        fps: u32,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;

    pub fn ff_enc_drain(
        enc: *mut FfEncoder,
        out_pkt: *mut FfEncPacket,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;

    pub fn ff_enc_packet_free(pkt: *mut FfEncPacket);
    pub fn ff_enc_destroy(enc: *mut FfEncoder);

    pub fn ff_dec_create(
        cfg: *const FfDecConfig,
        out_dec: *mut *mut FfDecoder,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;

    pub fn ff_dec_decode(
        dec: *mut FfDecoder,
        data: *const u8,
        size: usize,
        pts_us: i64,
        out_frame: *mut FfDecFrame,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;

    pub fn ff_dec_flush(dec: *mut FfDecoder);
    pub fn ff_dec_destroy(dec: *mut FfDecoder);
    pub fn ff_frame_unref(avframe_ptr: *mut c_void);
    pub fn ff_strerror(errnum: i32, buf: *mut c_char, cap: usize);
}

/// RAII pin holding a refcounted FFmpeg `AVFrame*` for zero-copy D3D11VA textures.
pub struct AvFrameKeepalive(*mut c_void);

unsafe impl Send for AvFrameKeepalive {}
unsafe impl Sync for AvFrameKeepalive {}

impl AvFrameKeepalive {
    pub unsafe fn from_raw(ptr: *mut c_void) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            Some(Self(ptr))
        }
    }
}

impl Drop for AvFrameKeepalive {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                ff_frame_unref(self.0);
            }
            self.0 = std::ptr::null_mut();
        }
    }
}

/// RAII guard for `FfEncPacket` ensuring `ff_enc_packet_free` runs on every exit path.
pub struct FfEncPacketGuard(pub FfEncPacket);

impl Drop for FfEncPacketGuard {
    fn drop(&mut self) {
        unsafe {
            ff_enc_packet_free(&mut self.0);
        }
    }
}

pub fn err_buf_to_string(buf: &[c_char]) -> String {
    unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

pub fn codec_to_ff(codec: VideoCodec) -> i32 {
    match codec {
        VideoCodec::H264 => FF_CODEC_H264,
        VideoCodec::Hevc => FF_CODEC_HEVC,
        VideoCodec::Vp9 => FF_CODEC_VP9,
    }
}

pub fn backend_to_ff(backend: MediaBackend) -> Result<i32, MediaError> {
    match backend {
        MediaBackend::FfmpegNvenc => Ok(FF_BACKEND_NVENC),
        MediaBackend::FfmpegAmf => Ok(FF_BACKEND_AMF),
        MediaBackend::FfmpegQsv => Ok(FF_BACKEND_QSV),
        MediaBackend::FfmpegMf => Ok(FF_BACKEND_MF),
        MediaBackend::FfmpegOpenH264 => Ok(FF_BACKEND_OPENH264),
        MediaBackend::FfmpegVpx => Ok(FF_BACKEND_VPX),
        MediaBackend::FfmpegD3d11va => Ok(FF_BACKEND_D3D11VA),
        MediaBackend::FfmpegSw => Ok(FF_BACKEND_SW),
        MediaBackend::MacosVt | MediaBackend::AndroidMediacodec | MediaBackend::IosVt => {
            Err(MediaError::InitFailed {
                backend,
                detail: format!("{backend:?} backend is unavailable on Windows"),
            })
        }
    }
}

pub fn map_ff_status(
    status: i32,
    backend: MediaBackend,
    codec: VideoCodec,
    width: u32,
    height: u32,
    err_buf: &[c_char],
) -> MediaError {
    let detail = err_buf_to_string(err_buf);
    match status {
        FF_STATUS_ERR_UNSUPPORTED_RES => MediaError::UnsupportedResolution {
            codec,
            backend,
            width,
            height,
        },
        FF_STATUS_ERR_DEVICE_LOST => MediaError::DeviceLost,
        FF_STATUS_ERR_INIT => MediaError::InitFailed { backend, detail },
        _ => MediaError::RuntimeFailed { backend, detail },
    }
}
