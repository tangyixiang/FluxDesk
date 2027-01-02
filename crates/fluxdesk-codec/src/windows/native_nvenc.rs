use std::ffi::{c_char, c_void};

use fluxdesk_capture::CapturedFrame;
use fluxdesk_proto::{MediaBackend, StreamQualityMode, VideoCodec};
use tracing::info;
use windows::core::Interface;

use crate::windows::d3d11_preprocess::{D3D11EncodeInput, PreprocessFormat};
use crate::windows::ffi::err_buf_to_string;
use crate::{EncodedPacket, EncoderConfig, MediaError, VideoEncoder};

const NVENC_BRIDGE_CODEC_H264: i32 = 1;
const NVENC_BRIDGE_CODEC_HEVC: i32 = 2;

const NVENC_RC_PROFILE_AUTO: i32 = 0;
const NVENC_RC_PROFILE_SMOOTH: i32 = 1;
const NVENC_RC_PROFILE_SHARP: i32 = 2;

const NVENC_BRIDGE_OK: i32 = 0;
const NVENC_BRIDGE_NEED_MORE_INPUT: i32 = 1;
const NVENC_BRIDGE_ERR_INIT: i32 = -1;
const NVENC_BRIDGE_ERR_UNSUPPORTED_RES: i32 = -2;
const NVENC_BRIDGE_ERR_DEVICE_LOST: i32 = -3;

const NVIDIA_PCI_VENDOR_ID: u32 = 0x10DE;

#[repr(C)]
struct NvencEncoder {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NvencEncConfig {
    codec: i32,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    is_p010: i32,
    is_yuv444: i32,
    d3d11_device: *mut c_void,
}

#[repr(C)]
#[derive(Debug, Default)]
struct NvencEncPacket {
    data: *mut u8,
    size: usize,
    pts_us: i64,
    is_keyframe: i32,
}

unsafe extern "C" {
    fn nvenc_enc_create(
        cfg: *const NvencEncConfig,
        out_enc: *mut *mut NvencEncoder,
        out_driver_api_version: *mut u32,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;

    fn nvenc_enc_encode_d3d11(
        enc: *mut NvencEncoder,
        d3d11_texture: *mut c_void,
        pts_us: i64,
        force_idr: i32,
        out_pkt: *mut NvencEncPacket,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;

    fn nvenc_enc_reconfigure_bitrate(
        enc: *mut NvencEncoder,
        bitrate_bps: u32,
        fps: u32,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;

    fn nvenc_enc_set_rc_profile(
        enc: *mut NvencEncoder,
        rc_profile: i32,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;

    fn nvenc_enc_packet_free(pkt: *mut NvencEncPacket);
    fn nvenc_enc_is_zero_copy(enc: *const NvencEncoder) -> i32;
    fn nvenc_enc_supports_dynamic_rate(enc: *const NvencEncoder) -> i32;
    fn nvenc_enc_destroy(enc: *mut NvencEncoder);
}

struct NvencEncPacketGuard(NvencEncPacket);

impl Drop for NvencEncPacketGuard {
    fn drop(&mut self) {
        unsafe {
            nvenc_enc_packet_free(&mut self.0);
        }
    }
}

fn format_nvenc_api_version(ver: u32) -> String {
    let major = (ver >> 16) & 0xFFFF;
    let minor = ver & 0xFFFF;
    format!("{major}.{minor}")
}

fn resolve_input_surface_mode(
    codec: VideoCodec,
    hdr: bool,
    yuv444: bool,
) -> (PreprocessFormat, bool, bool, bool) {
    if yuv444 {
        (PreprocessFormat::Bgra8, true, false, true)
    } else if hdr && codec == VideoCodec::Hevc {
        (PreprocessFormat::P010, false, true, false)
    } else {
        (PreprocessFormat::Nv12, false, false, false)
    }
}

fn map_nvenc_status(
    status: i32,
    codec: VideoCodec,
    width: u32,
    height: u32,
    err_buf: &[c_char],
) -> MediaError {
    let detail = err_buf_to_string(err_buf);
    match status {
        NVENC_BRIDGE_ERR_UNSUPPORTED_RES => MediaError::UnsupportedResolution {
            codec,
            backend: MediaBackend::FfmpegNvenc,
            width,
            height,
        },
        NVENC_BRIDGE_ERR_DEVICE_LOST => MediaError::DeviceLost,
        NVENC_BRIDGE_ERR_INIT => MediaError::InitFailed {
            backend: MediaBackend::FfmpegNvenc,
            detail,
        },
        _ => MediaError::RuntimeFailed {
            backend: MediaBackend::FfmpegNvenc,
            detail,
        },
    }
}

/// Native Windows NVIDIA NVENC encoder directly loading `nvEncodeAPI64.dll` for true zero-copy
/// D3D11 submission and zero-IDR dynamic bitrate reconfiguration via `nvEncReconfigureEncoder`.
pub struct NativeNvencEncoder {
    config: EncoderConfig,
    enc_ptr: *mut NvencEncoder,
    hw_input: Option<D3D11EncodeInput>,
    dyn_rate_supported: bool,
    logged_surface_mode: bool,
}

unsafe impl Send for NativeNvencEncoder {}

impl NativeNvencEncoder {
    pub fn new(config: EncoderConfig) -> Result<Self, MediaError> {
        let width = (config.width.max(2) + 1) & !1;
        let height = (config.height.max(2) + 1) & !1;
        if config.width < 2 || config.height < 2 {
            return Err(MediaError::UnsupportedResolution {
                codec: config.codec,
                backend: MediaBackend::FfmpegNvenc,
                width: config.width,
                height: config.height,
            });
        }
        let bridge_codec = match config.codec {
            VideoCodec::Hevc => NVENC_BRIDGE_CODEC_HEVC,
            VideoCodec::H264 => NVENC_BRIDGE_CODEC_H264,
            VideoCodec::Vp9 => {
                return Err(MediaError::InitFailed {
                    backend: MediaBackend::FfmpegNvenc,
                    detail: "native NVENC only supports H.264 and HEVC".to_string(),
                });
            }
        };

        let (fmt, allow_direct_bgra, is_p010, is_yuv444) =
            resolve_input_surface_mode(config.codec, config.hdr, config.yuv444);
        let hw_input = D3D11EncodeInput::new(
            Some(NVIDIA_PCI_VENDOR_ID),
            width,
            height,
            fmt,
            allow_direct_bgra,
        )
        .map_err(|err| MediaError::InitFailed {
            backend: MediaBackend::FfmpegNvenc,
            detail: format!("{err:#}"),
        })?;

        let nv_cfg = NvencEncConfig {
            codec: bridge_codec,
            width,
            height,
            fps: config.fps.max(1),
            bitrate_bps: config.bitrate_kbps.saturating_mul(1000).max(250_000),
            is_p010: i32::from(is_p010),
            is_yuv444: i32::from(is_yuv444),
            d3d11_device: hw_input.device().as_raw(),
        };

        let mut enc_ptr: *mut NvencEncoder = std::ptr::null_mut();
        let mut driver_api_version: u32 = 0;
        let mut err_buf = [0 as c_char; 512];
        let rc = unsafe {
            nvenc_enc_create(
                &nv_cfg,
                &mut enc_ptr,
                &mut driver_api_version,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc != NVENC_BRIDGE_OK || enc_ptr.is_null() {
            return Err(map_nvenc_status(rc, config.codec, width, height, &err_buf));
        }

        let dyn_rate_supported = unsafe { nvenc_enc_supports_dynamic_rate(enc_ptr) } != 0;

        let mut normalized = config;
        normalized.width = width;
        normalized.height = height;

        info!(
            "native NVIDIA NVENC encoder ready: {:?} {}x{}@{}fps {}kbps (nvenc_api {}, p010={}, yuv444={}, dyn_rate={})",
            normalized.codec,
            width,
            height,
            normalized.fps,
            normalized.bitrate_kbps,
            format_nvenc_api_version(driver_api_version),
            is_p010,
            is_yuv444,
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

impl Drop for NativeNvencEncoder {
    fn drop(&mut self) {
        if !self.enc_ptr.is_null() {
            unsafe {
                nvenc_enc_destroy(self.enc_ptr);
            }
            self.enc_ptr = std::ptr::null_mut();
        }
        self.hw_input = None;
    }
}

impl VideoEncoder for NativeNvencEncoder {
    fn backend(&self) -> MediaBackend {
        MediaBackend::FfmpegNvenc
    }

    fn implementation_name(&self) -> &'static str {
        "native_nvenc"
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
            backend: MediaBackend::FfmpegNvenc,
            detail: "missing D3D11EncodeInput".to_string(),
        })?;
        let (enc_tex, convert_us, _direct_km) =
            hw_input.prepare(frame).map_err(|err| MediaError::RuntimeFailed {
                backend: MediaBackend::FfmpegNvenc,
                detail: format!("{err:#}"),
            })?;

        let mut pkt_guard = NvencEncPacketGuard(NvencEncPacket::default());
        let mut err_buf = [0 as c_char; 512];
        let rc = unsafe {
            nvenc_enc_encode_d3d11(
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
        if rc != NVENC_BRIDGE_OK && rc != NVENC_BRIDGE_NEED_MORE_INPUT {
            return Err(map_nvenc_status(
                rc,
                self.config.codec,
                self.config.width,
                self.config.height,
                &err_buf,
            ));
        }
        if !self.logged_surface_mode {
            self.logged_surface_mode = true;
            let zc = unsafe { nvenc_enc_is_zero_copy(self.enc_ptr) } != 0;
            info!(
                "native NVIDIA NVENC first-frame surface path: zero_copy={zc} ({:?} {}x{})",
                self.config.codec, self.config.width, self.config.height
            );
        }
        if rc == NVENC_BRIDGE_OK && !pkt_guard.0.data.is_null() && pkt_guard.0.size > 0 {
            let bytes = unsafe {
                std::slice::from_raw_parts(pkt_guard.0.data, pkt_guard.0.size)
            }
            .to_vec();
            return Ok(Some(EncodedPacket {
                codec: self.config.codec,
                backend: MediaBackend::FfmpegNvenc,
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
            nvenc_enc_reconfigure_bitrate(
                self.enc_ptr,
                bitrate_bps,
                u32::from(fps.max(1)),
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc != NVENC_BRIDGE_OK {
            return Err(map_nvenc_status(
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

    fn set_quality_mode(&mut self, mode: StreamQualityMode) -> Result<(), MediaError> {
        let rc_profile = match mode {
            StreamQualityMode::Auto => NVENC_RC_PROFILE_AUTO,
            StreamQualityMode::Smooth => NVENC_RC_PROFILE_SMOOTH,
            StreamQualityMode::Sharp => NVENC_RC_PROFILE_SHARP,
        };
        let mut err_buf = [0 as c_char; 512];
        let rc = unsafe {
            nvenc_enc_set_rc_profile(
                self.enc_ptr,
                rc_profile,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc != NVENC_BRIDGE_OK {
            return Err(map_nvenc_status(
                rc,
                self.config.codec,
                self.config.width,
                self.config.height,
                &err_buf,
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_packed_nvenc_api_version() {
        let v = (12u32 << 16) | 2u32;
        assert_eq!(format_nvenc_api_version(v), "12.2");
        let v11 = (11u32 << 16) | 1u32;
        assert_eq!(format_nvenc_api_version(v11), "11.1");
    }

    #[test]
    fn selects_expected_input_surface_mode_for_sdr_hdr_and_yuv444() {
        assert_eq!(
            resolve_input_surface_mode(VideoCodec::Hevc, false, false),
            (PreprocessFormat::Nv12, false, false, false)
        );
        assert_eq!(
            resolve_input_surface_mode(VideoCodec::Hevc, true, false),
            (PreprocessFormat::P010, false, true, false)
        );
        assert_eq!(
            resolve_input_surface_mode(VideoCodec::H264, true, false),
            (PreprocessFormat::Nv12, false, false, false)
        );
        assert_eq!(
            resolve_input_surface_mode(VideoCodec::Hevc, false, true),
            (PreprocessFormat::Bgra8, true, false, true)
        );
        assert_eq!(
            resolve_input_surface_mode(VideoCodec::H264, true, true),
            (PreprocessFormat::Bgra8, true, false, true)
        );
    }

    #[test]
    fn maps_nvenc_bridge_status_codes_accurately() {
        let msg = [b'e' as c_char, b'r' as c_char, b'r' as c_char, 0];
        assert!(matches!(
            map_nvenc_status(NVENC_BRIDGE_ERR_DEVICE_LOST, VideoCodec::Hevc, 1920, 1080, &msg),
            MediaError::DeviceLost
        ));
        assert!(matches!(
            map_nvenc_status(NVENC_BRIDGE_ERR_UNSUPPORTED_RES, VideoCodec::Hevc, 7680, 4320, &msg),
            MediaError::UnsupportedResolution {
                backend: MediaBackend::FfmpegNvenc,
                width: 7680,
                height: 4320,
                ..
            }
        ));
        assert!(matches!(
            map_nvenc_status(NVENC_BRIDGE_ERR_INIT, VideoCodec::H264, 1920, 1080, &msg),
            MediaError::InitFailed {
                backend: MediaBackend::FfmpegNvenc,
                ..
            }
        ));
    }
}
