use std::collections::VecDeque;
use std::ffi::{CStr, c_char, c_void};

use fluxdesk_capture::CapturedFrame;
use fluxdesk_proto::{MediaBackend, VideoCodec};
use tracing::info;
use windows::core::Interface;

use crate::windows::d3d11_preprocess::{D3D11EncodeInput, PreprocessFormat};
use crate::windows::ffi::err_buf_to_string;
use crate::{EncodedPacket, EncoderConfig, MediaError, VideoEncoder};

const AMF_BRIDGE_CODEC_H264: i32 = 1;
const AMF_BRIDGE_CODEC_HEVC: i32 = 2;

const AMF_BRIDGE_OK: i32 = 0;
const AMF_BRIDGE_NEED_MORE_INPUT: i32 = 1;
const AMF_BRIDGE_ERR_INIT: i32 = -1;
const AMF_BRIDGE_ERR_UNSUPPORTED_RES: i32 = -2;
const AMF_BRIDGE_ERR_DEVICE_LOST: i32 = -3;

const AMD_PCI_VENDOR_ID: u32 = 0x1002;

#[repr(C)]
struct AmfEncoder {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct AmfEncConfig {
    codec: i32,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    is_p010: i32,
    d3d11_device: *mut c_void,
}

#[repr(C)]
#[derive(Debug)]
struct AmfEncPacket {
    data: *mut u8,
    size: usize,
    pts_us: i64,
    is_keyframe: i32,
    _amf_buf: *mut c_void,
}

impl Default for AmfEncPacket {
    fn default() -> Self {
        Self {
            data: std::ptr::null_mut(),
            size: 0,
            pts_us: 0,
            is_keyframe: 0,
            _amf_buf: std::ptr::null_mut(),
        }
    }
}

unsafe extern "C" {
    fn amf_enc_create(
        cfg: *const AmfEncConfig,
        out_enc: *mut *mut AmfEncoder,
        out_runtime_version: *mut u64,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;

    fn amf_enc_encode_d3d11(
        enc: *mut AmfEncoder,
        d3d11_texture: *mut c_void,
        pts_us: i64,
        force_idr: i32,
        out_pkt: *mut AmfEncPacket,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;

    fn amf_enc_reconfigure_bitrate(
        enc: *mut AmfEncoder,
        bitrate_bps: u32,
        fps: u32,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;

    fn amf_enc_drain(
        enc: *mut AmfEncoder,
        out_pkt: *mut AmfEncPacket,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;

    fn amf_enc_packet_free(pkt: *mut AmfEncPacket);
    fn amf_enc_is_zero_copy(enc: *const AmfEncoder) -> i32;
    fn amf_enc_color_diag(enc: *const AmfEncoder) -> *const c_char;
    fn amf_enc_destroy(enc: *mut AmfEncoder);
}

struct AmfEncPacketGuard(AmfEncPacket);

impl Drop for AmfEncPacketGuard {
    fn drop(&mut self) {
        unsafe {
            amf_enc_packet_free(&mut self.0);
        }
    }
}

fn format_amf_version(ver: u64) -> String {
    let major = (ver >> 48) & 0xFFFF;
    let minor = (ver >> 32) & 0xFFFF;
    let release = (ver >> 16) & 0xFFFF;
    let build = ver & 0xFFFF;
    format!("{major}.{minor}.{release}.{build}")
}

fn map_amf_status(
    status: i32,
    codec: VideoCodec,
    width: u32,
    height: u32,
    err_buf: &[c_char],
) -> MediaError {
    let detail = err_buf_to_string(err_buf);
    match status {
        AMF_BRIDGE_ERR_UNSUPPORTED_RES => MediaError::UnsupportedResolution {
            codec,
            backend: MediaBackend::FfmpegAmf,
            width,
            height,
        },
        AMF_BRIDGE_ERR_DEVICE_LOST => MediaError::DeviceLost,
        AMF_BRIDGE_ERR_INIT => MediaError::InitFailed {
            backend: MediaBackend::FfmpegAmf,
            detail,
        },
        _ => MediaError::RuntimeFailed {
            backend: MediaBackend::FfmpegAmf,
            detail,
        },
    }
}

/// Native Windows AMD AMF encoder directly loading `amfrt64.dll` for true zero-copy D3D11
/// submission and zero-IDR dynamic bitrate updates without encoder recreation.
pub struct NativeAmfEncoder {
    config: EncoderConfig,
    enc_ptr: *mut AmfEncoder,
    hw_input: Option<D3D11EncodeInput>,
    pending: VecDeque<EncodedPacket>,
    logged_surface_mode: bool,
}

unsafe impl Send for NativeAmfEncoder {}

impl NativeAmfEncoder {
    pub fn new(config: EncoderConfig) -> Result<Self, MediaError> {
        let width = (config.width.max(2) + 1) & !1;
        let height = (config.height.max(2) + 1) & !1;
        if config.width < 2 || config.height < 2 {
            return Err(MediaError::UnsupportedResolution {
                codec: config.codec,
                backend: MediaBackend::FfmpegAmf,
                width: config.width,
                height: config.height,
            });
        }
        let bridge_codec = match config.codec {
            VideoCodec::Hevc => AMF_BRIDGE_CODEC_HEVC,
            VideoCodec::H264 => AMF_BRIDGE_CODEC_H264,
            VideoCodec::Vp9 => {
                return Err(MediaError::InitFailed {
                    backend: MediaBackend::FfmpegAmf,
                    detail: "native AMF only supports H.264 and HEVC".to_string(),
                });
            }
        };
        if config.yuv444 {
            return Err(MediaError::InitFailed {
                backend: MediaBackend::FfmpegAmf,
                detail: "native AMF does not support YUV 4:4:4".to_string(),
            });
        }

        let is_p010 = config.hdr && config.codec == VideoCodec::Hevc;
        let fmt = if is_p010 {
            PreprocessFormat::P010
        } else {
            PreprocessFormat::Nv12
        };
        let hw_input = D3D11EncodeInput::new(Some(AMD_PCI_VENDOR_ID), width, height, fmt, false)
            .map_err(|err| MediaError::InitFailed {
                backend: MediaBackend::FfmpegAmf,
                detail: format!("{err:#}"),
            })?;

        let amf_cfg = AmfEncConfig {
            codec: bridge_codec,
            width,
            height,
            fps: config.fps.max(1),
            bitrate_bps: config.bitrate_kbps.saturating_mul(1000).max(250_000),
            is_p010: i32::from(is_p010),
            d3d11_device: hw_input.device().as_raw(),
        };

        let mut enc_ptr: *mut AmfEncoder = std::ptr::null_mut();
        let mut runtime_version: u64 = 0;
        let mut err_buf = [0 as c_char; 512];
        let rc = unsafe {
            amf_enc_create(
                &amf_cfg,
                &mut enc_ptr,
                &mut runtime_version,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc != AMF_BRIDGE_OK || enc_ptr.is_null() {
            return Err(map_amf_status(rc, config.codec, width, height, &err_buf));
        }

        let mut normalized = config;
        normalized.width = width;
        normalized.height = height;

        let color_diag = unsafe {
            let ptr = amf_enc_color_diag(enc_ptr);
            if ptr.is_null() {
                String::new()
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        };

        info!(
            "native AMD AMF encoder ready: {:?} {}x{}@{}fps {}kbps (amfrt {}, p010={}, {})",
            normalized.codec,
            width,
            height,
            normalized.fps,
            normalized.bitrate_kbps,
            format_amf_version(runtime_version),
            is_p010,
            color_diag
        );

        Ok(Self {
            config: normalized,
            enc_ptr,
            hw_input: Some(hw_input),
            pending: VecDeque::new(),
            logged_surface_mode: false,
        })
    }

    fn push_amf_packet(&mut self, pkt: &AmfEncPacket, convert_us: u32) {
        if pkt.data.is_null() || pkt.size == 0 {
            return;
        }
        let bytes = unsafe { std::slice::from_raw_parts(pkt.data, pkt.size) }.to_vec();
        self.pending.push_back(EncodedPacket {
            codec: self.config.codec,
            backend: MediaBackend::FfmpegAmf,
            is_keyframe: pkt.is_keyframe != 0,
            pts_us: pkt.pts_us.max(0) as u64,
            encode_width: self.config.width,
            encode_height: self.config.height,
            convert_us,
            data: bytes,
        });
    }

    fn drain_available(&mut self, convert_us: u32) -> Result<(), MediaError> {
        loop {
            let mut pkt_guard = AmfEncPacketGuard(AmfEncPacket::default());
            let mut err_buf = [0 as c_char; 512];
            let rc = unsafe {
                amf_enc_drain(
                    self.enc_ptr,
                    &mut pkt_guard.0,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if rc == AMF_BRIDGE_NEED_MORE_INPUT {
                break;
            }
            if rc != AMF_BRIDGE_OK {
                return Err(map_amf_status(
                    rc,
                    self.config.codec,
                    self.config.width,
                    self.config.height,
                    &err_buf,
                ));
            }
            self.push_amf_packet(&pkt_guard.0, convert_us);
        }
        Ok(())
    }
}

impl Drop for NativeAmfEncoder {
    fn drop(&mut self) {
        if !self.enc_ptr.is_null() {
            unsafe {
                amf_enc_destroy(self.enc_ptr);
            }
            self.enc_ptr = std::ptr::null_mut();
        }
        self.hw_input = None;
    }
}

impl VideoEncoder for NativeAmfEncoder {
    fn backend(&self) -> MediaBackend {
        MediaBackend::FfmpegAmf
    }

    fn implementation_name(&self) -> &'static str {
        "native_amf"
    }

    fn codec(&self) -> VideoCodec {
        self.config.codec
    }

    fn encode(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
    ) -> Result<Option<EncodedPacket>, MediaError> {
        let hw_input = self.hw_input.as_mut().ok_or_else(|| MediaError::RuntimeFailed {
            backend: MediaBackend::FfmpegAmf,
            detail: "missing D3D11EncodeInput".to_string(),
        })?;
        let (enc_tex, convert_us, _direct_km) =
            hw_input.prepare(frame).map_err(|err| MediaError::RuntimeFailed {
                backend: MediaBackend::FfmpegAmf,
                detail: format!("{err:#}"),
            })?;

        let mut pkt_guard = AmfEncPacketGuard(AmfEncPacket::default());
        let mut err_buf = [0 as c_char; 512];
        let rc = unsafe {
            amf_enc_encode_d3d11(
                self.enc_ptr,
                enc_tex.as_raw(),
                frame.pts_us() as i64,
                i32::from(force_idr),
                &mut pkt_guard.0,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        drop(_direct_km);
        if rc != AMF_BRIDGE_OK && rc != AMF_BRIDGE_NEED_MORE_INPUT {
            return Err(map_amf_status(
                rc,
                self.config.codec,
                self.config.width,
                self.config.height,
                &err_buf,
            ));
        }
        if !self.logged_surface_mode {
            self.logged_surface_mode = true;
            let zc = unsafe { amf_enc_is_zero_copy(self.enc_ptr) } != 0;
            info!(
                "native AMD AMF first-frame surface path: zero_copy={zc} ({:?} {}x{})",
                self.config.codec, self.config.width, self.config.height
            );
        }
        if rc == AMF_BRIDGE_OK {
            self.push_amf_packet(&pkt_guard.0, convert_us);
        }
        Ok(self.pending.pop_front())
    }

    fn drain_pending(&mut self) -> Result<Option<EncodedPacket>, MediaError> {
        if self.pending.is_empty() {
            self.drain_available(0)?;
        }
        Ok(self.pending.pop_front())
    }

    fn supports_dynamic_rate(&self) -> bool {
        true
    }

    fn update_rate(&mut self, bitrate_kbps: u32, fps: u16) -> Result<(), MediaError> {
        let mut err_buf = [0 as c_char; 512];
        let bitrate_bps = bitrate_kbps.saturating_mul(1000).max(250_000);
        let rc = unsafe {
            amf_enc_reconfigure_bitrate(
                self.enc_ptr,
                bitrate_bps,
                u32::from(fps.max(1)),
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc != AMF_BRIDGE_OK {
            return Err(map_amf_status(
                rc,
                self.config.codec,
                self.config.width,
                self.config.height,
                &err_buf,
            ));
        }
        self.config.bitrate_kbps = bitrate_kbps;
        self.config.fps = u32::from(fps.max(1));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_packed_amf_runtime_version() {
        let v = (1u64 << 48) | (4u64 << 32) | (33u64 << 16);
        assert_eq!(format_amf_version(v), "1.4.33.0");
    }

    #[test]
    fn maps_amf_bridge_status_codes_accurately() {
        let msg = [b'e' as c_char, b'r' as c_char, b'r' as c_char, 0];
        assert!(matches!(
            map_amf_status(AMF_BRIDGE_ERR_DEVICE_LOST, VideoCodec::Hevc, 1920, 1080, &msg),
            MediaError::DeviceLost
        ));
        assert!(matches!(
            map_amf_status(AMF_BRIDGE_ERR_UNSUPPORTED_RES, VideoCodec::Hevc, 7680, 4320, &msg),
            MediaError::UnsupportedResolution { width: 7680, height: 4320, .. }
        ));
        assert!(matches!(
            map_amf_status(AMF_BRIDGE_ERR_INIT, VideoCodec::H264, 1920, 1080, &msg),
            MediaError::InitFailed { backend: MediaBackend::FfmpegAmf, .. }
        ));
    }
}
