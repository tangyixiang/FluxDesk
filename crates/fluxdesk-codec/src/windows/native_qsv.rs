use std::ffi::{c_char, c_void};

use fluxdesk_capture::CapturedFrame;
use fluxdesk_proto::{MediaBackend, VideoCodec};
use tracing::info;
use windows::core::Interface;

use crate::windows::d3d11_preprocess::{D3D11EncodeInput, PreprocessFormat};
use crate::windows::ffi::err_buf_to_string;
use crate::{EncodedPacket, EncoderConfig, MediaError, VideoEncoder};

const QSV_BRIDGE_CODEC_H264: i32 = 1;
const QSV_BRIDGE_CODEC_HEVC: i32 = 2;

const QSV_BRIDGE_OK: i32 = 0;
const QSV_BRIDGE_NEED_MORE_INPUT: i32 = 1;
const QSV_BRIDGE_ERR_INIT: i32 = -1;
const QSV_BRIDGE_ERR_UNSUPPORTED_RES: i32 = -2;
const QSV_BRIDGE_ERR_DEVICE_LOST: i32 = -3;

const INTEL_PCI_VENDOR_ID: u32 = 0x8086;

#[repr(C)]
struct QsvEncoder {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct QsvEncConfig {
    codec: i32,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    is_p010: i32,
    d3d11_device: *mut c_void,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct QsvEncInfo {
    api_major: u16,
    api_minor: u16,
    low_power: i32,
    used_vpl_dispatcher: i32,
    dyn_rate_supported: i32,
}

#[repr(C)]
#[derive(Debug, Default)]
struct QsvEncPacket {
    data: *mut u8,
    size: usize,
    pts_us: i64,
    is_keyframe: i32,
}

unsafe extern "C" {
    fn qsv_enc_create(
        cfg: *const QsvEncConfig,
        out_enc: *mut *mut QsvEncoder,
        out_info: *mut QsvEncInfo,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;

    fn qsv_enc_encode_d3d11(
        enc: *mut QsvEncoder,
        d3d11_texture: *mut c_void,
        pts_us: i64,
        force_idr: i32,
        out_pkt: *mut QsvEncPacket,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;

    fn qsv_enc_reconfigure_bitrate(
        enc: *mut QsvEncoder,
        bitrate_bps: u32,
        fps: u32,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;

    fn qsv_enc_packet_free(pkt: *mut QsvEncPacket);
    fn qsv_enc_is_zero_copy(enc: *const QsvEncoder) -> i32;
    fn qsv_enc_supports_dynamic_rate(enc: *const QsvEncoder) -> i32;
    fn qsv_enc_destroy(enc: *mut QsvEncoder);
}

struct QsvEncPacketGuard(QsvEncPacket);

impl Drop for QsvEncPacketGuard {
    fn drop(&mut self) {
        unsafe {
            qsv_enc_packet_free(&mut self.0);
        }
    }
}

fn format_qsv_api_version(major: u16, minor: u16) -> String {
    format!("{major}.{minor}")
}

fn resolve_input_surface_mode(codec: VideoCodec, hdr: bool) -> (PreprocessFormat, bool) {
    if hdr && codec == VideoCodec::Hevc {
        (PreprocessFormat::P010, true)
    } else {
        (PreprocessFormat::Nv12, false)
    }
}

fn map_qsv_status(
    status: i32,
    codec: VideoCodec,
    width: u32,
    height: u32,
    err_buf: &[c_char],
) -> MediaError {
    let detail = err_buf_to_string(err_buf);
    match status {
        QSV_BRIDGE_ERR_UNSUPPORTED_RES => MediaError::UnsupportedResolution {
            codec,
            backend: MediaBackend::FfmpegQsv,
            width,
            height,
        },
        QSV_BRIDGE_ERR_DEVICE_LOST => MediaError::DeviceLost,
        QSV_BRIDGE_ERR_INIT => MediaError::InitFailed {
            backend: MediaBackend::FfmpegQsv,
            detail,
        },
        _ => MediaError::RuntimeFailed {
            backend: MediaBackend::FfmpegQsv,
            detail,
        },
    }
}

/// Native Windows Intel oneVPL / QuickSync encoder dynamically loading `libvpl.dll` / `vpl.dll`
/// (with direct `libmfx-gen.dll` / `libmfxhw64.dll` fallback) for GPU-only D3D11 video-memory
/// submission and in-place dynamic bitrate updates via `MFXVideoENCODE_Reset`.
pub struct NativeQsvEncoder {
    config: EncoderConfig,
    enc_ptr: *mut QsvEncoder,
    hw_input: Option<D3D11EncodeInput>,
    dyn_rate_supported: bool,
    logged_surface_mode: bool,
}

unsafe impl Send for NativeQsvEncoder {}

impl NativeQsvEncoder {
    pub fn new(config: EncoderConfig) -> Result<Self, MediaError> {
        let width = (config.width.max(2) + 1) & !1;
        let height = (config.height.max(2) + 1) & !1;
        if config.width < 16 || config.height < 16 {
            return Err(MediaError::UnsupportedResolution {
                codec: config.codec,
                backend: MediaBackend::FfmpegQsv,
                width: config.width,
                height: config.height,
            });
        }
        let bridge_codec = match config.codec {
            VideoCodec::Hevc => QSV_BRIDGE_CODEC_HEVC,
            VideoCodec::H264 => QSV_BRIDGE_CODEC_H264,
            VideoCodec::Vp9 => {
                return Err(MediaError::InitFailed {
                    backend: MediaBackend::FfmpegQsv,
                    detail: "native QSV only supports H.264 and HEVC".to_string(),
                });
            }
        };
        if config.yuv444 {
            return Err(MediaError::InitFailed {
                backend: MediaBackend::FfmpegQsv,
                detail: "native QSV does not support YUV 4:4:4".to_string(),
            });
        }

        let (fmt, is_p010) = resolve_input_surface_mode(config.codec, config.hdr);
        let hw_input = D3D11EncodeInput::new(Some(INTEL_PCI_VENDOR_ID), width, height, fmt, false)
            .map_err(|err| MediaError::InitFailed {
                backend: MediaBackend::FfmpegQsv,
                detail: format!("{err:#}"),
            })?;

        let qsv_cfg = QsvEncConfig {
            codec: bridge_codec,
            width,
            height,
            fps: config.fps.max(1),
            bitrate_bps: config.bitrate_kbps.saturating_mul(1000).max(250_000),
            is_p010: i32::from(is_p010),
            d3d11_device: hw_input.device().as_raw(),
        };

        let mut enc_ptr: *mut QsvEncoder = std::ptr::null_mut();
        let mut info_out = QsvEncInfo::default();
        let mut err_buf = [0 as c_char; 512];
        let rc = unsafe {
            qsv_enc_create(
                &qsv_cfg,
                &mut enc_ptr,
                &mut info_out,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc != QSV_BRIDGE_OK || enc_ptr.is_null() {
            return Err(map_qsv_status(rc, config.codec, width, height, &err_buf));
        }

        let dyn_rate_supported = unsafe { qsv_enc_supports_dynamic_rate(enc_ptr) } != 0;

        let mut normalized = config;
        normalized.width = width;
        normalized.height = height;

        info!(
            "native Intel QSV encoder ready: {:?} {}x{}@{}fps {}kbps (qsv_api {}, low_power={}, dispatcher={}, p010={}, dyn_rate={})",
            normalized.codec,
            width,
            height,
            normalized.fps,
            normalized.bitrate_kbps,
            format_qsv_api_version(info_out.api_major, info_out.api_minor),
            info_out.low_power != 0,
            info_out.used_vpl_dispatcher != 0,
            is_p010,
            dyn_rate_supported
        );

        Ok(Self {
            config: normalized,
            enc_ptr,
            hw_input: Some(hw_input),
            dyn_rate_supported,
            logged_surface_mode: false,
        })
    }
}

impl Drop for NativeQsvEncoder {
    fn drop(&mut self) {
        if !self.enc_ptr.is_null() {
            unsafe {
                qsv_enc_destroy(self.enc_ptr);
            }
            self.enc_ptr = std::ptr::null_mut();
        }
        self.hw_input = None;
    }
}

impl VideoEncoder for NativeQsvEncoder {
    fn backend(&self) -> MediaBackend {
        MediaBackend::FfmpegQsv
    }

    fn implementation_name(&self) -> &'static str {
        "native_qsv"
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
            backend: MediaBackend::FfmpegQsv,
            detail: "missing D3D11EncodeInput".to_string(),
        })?;
        let (enc_tex, convert_us, _direct_km) =
            hw_input.prepare(frame).map_err(|err| MediaError::RuntimeFailed {
                backend: MediaBackend::FfmpegQsv,
                detail: format!("{err:#}"),
            })?;

        let mut pkt_guard = QsvEncPacketGuard(QsvEncPacket::default());
        let mut err_buf = [0 as c_char; 512];
        let rc = unsafe {
            qsv_enc_encode_d3d11(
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
        if rc != QSV_BRIDGE_OK && rc != QSV_BRIDGE_NEED_MORE_INPUT {
            return Err(map_qsv_status(
                rc,
                self.config.codec,
                self.config.width,
                self.config.height,
                &err_buf,
            ));
        }
        if !self.logged_surface_mode {
            self.logged_surface_mode = true;
            let zc = unsafe { qsv_enc_is_zero_copy(self.enc_ptr) } != 0;
            info!(
                "native Intel QSV first-frame surface path: zero_copy={zc} ({:?} {}x{})",
                self.config.codec, self.config.width, self.config.height
            );
        }
        if rc == QSV_BRIDGE_OK && !pkt_guard.0.data.is_null() && pkt_guard.0.size > 0 {
            let bytes = unsafe {
                std::slice::from_raw_parts(pkt_guard.0.data, pkt_guard.0.size)
            }
            .to_vec();
            return Ok(Some(EncodedPacket {
                codec: self.config.codec,
                backend: MediaBackend::FfmpegQsv,
                is_keyframe: pkt_guard.0.is_keyframe != 0,
                pts_us: pkt_guard.0.pts_us.max(0) as u64,
                encode_width: self.config.width,
                encode_height: self.config.height,
                convert_us,
                data: bytes,
            }));
        }
        Ok(None)
    }

    fn supports_dynamic_rate(&self) -> bool {
        self.dyn_rate_supported
    }

    fn update_rate(&mut self, bitrate_kbps: u32, fps: u16) -> Result<(), MediaError> {
        let mut err_buf = [0 as c_char; 512];
        let bitrate_bps = bitrate_kbps.saturating_mul(1000).max(250_000);
        let rc = unsafe {
            qsv_enc_reconfigure_bitrate(
                self.enc_ptr,
                bitrate_bps,
                u32::from(fps.max(1)),
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc != QSV_BRIDGE_OK {
            self.dyn_rate_supported = unsafe { qsv_enc_supports_dynamic_rate(self.enc_ptr) } != 0;
            return Err(map_qsv_status(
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
    fn formats_qsv_api_version() {
        assert_eq!(format_qsv_api_version(2, 13), "2.13");
        assert_eq!(format_qsv_api_version(1, 35), "1.35");
    }

    #[test]
    fn selects_expected_input_surface_mode_for_sdr_and_hdr() {
        assert_eq!(
            resolve_input_surface_mode(VideoCodec::Hevc, false),
            (PreprocessFormat::Nv12, false)
        );
        assert_eq!(
            resolve_input_surface_mode(VideoCodec::Hevc, true),
            (PreprocessFormat::P010, true)
        );
        assert_eq!(
            resolve_input_surface_mode(VideoCodec::H264, true),
            (PreprocessFormat::Nv12, false)
        );
    }

    #[test]
    fn maps_qsv_bridge_status_codes_accurately() {
        let msg = [b'e' as c_char, b'r' as c_char, b'r' as c_char, 0];
        assert!(matches!(
            map_qsv_status(QSV_BRIDGE_ERR_DEVICE_LOST, VideoCodec::Hevc, 1920, 1080, &msg),
            MediaError::DeviceLost
        ));
        assert!(matches!(
            map_qsv_status(QSV_BRIDGE_ERR_UNSUPPORTED_RES, VideoCodec::Hevc, 8, 8, &msg),
            MediaError::UnsupportedResolution {
                backend: MediaBackend::FfmpegQsv,
                width: 8,
                height: 8,
                ..
            }
        ));
        assert!(matches!(
            map_qsv_status(QSV_BRIDGE_ERR_INIT, VideoCodec::H264, 1920, 1080, &msg),
            MediaError::InitFailed {
                backend: MediaBackend::FfmpegQsv,
                ..
            }
        ));
    }
}
