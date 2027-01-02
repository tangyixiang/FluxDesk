pub mod bitstream;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod probe;
#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "windows")]
use std::any::Any;
use std::sync::Arc;

use fluxdesk_capture::CapturedFrame;
use fluxdesk_proto::{CodecCapability, MediaBackend, StreamQualityMode, VideoCodec};

pub use probe::{
    CodecCapabilityCache, backend_cli_name, default_cache_path, load_cached_capabilities_only,
    load_or_probe_capabilities, parse_backend_name, run_probe_cli, run_probe_in_process_no_cache,
};

#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("backend init failed ({backend:?}): {detail}")]
    InitFailed {
        backend: MediaBackend,
        detail: String,
    },
    #[error("unsupported resolution {width}x{height} for {codec:?} on {backend:?}")]
    UnsupportedResolution {
        codec: VideoCodec,
        backend: MediaBackend,
        width: u32,
        height: u32,
    },
    #[error("gpu device lost (DXGI_ERROR_DEVICE_REMOVED)")]
    DeviceLost,
    #[error("media runtime error ({backend:?}): {detail}")]
    RuntimeFailed {
        backend: MediaBackend,
        detail: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderConfig {
    pub codec: VideoCodec,
    pub backend: MediaBackend,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub hdr: bool,
    pub yuv444: bool,
}

#[derive(Debug, Clone)]
pub struct EncodedPacket {
    pub codec: VideoCodec,
    pub backend: MediaBackend,
    pub is_keyframe: bool,
    pub pts_us: u64,
    pub encode_width: u32,
    pub encode_height: u32,
    pub convert_us: u32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecoderConfig {
    pub codec: VideoCodec,
    pub backend: MediaBackend,
    pub width: u32,
    pub height: u32,
    pub hdr: bool,
    pub yuv444: bool,
}

#[cfg(target_os = "windows")]
#[derive(Clone)]
pub struct D3D11DecodedFrame {
    pub device: ::windows::Win32::Graphics::Direct3D11::ID3D11Device,
    pub context: ::windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    pub texture: ::windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    pub subresource_index: u32,
    pub width: u32,
    pub height: u32,
    pub pts_us: u64,
    pub is_full_range: bool,
    /// RAII keepalive holding FFmpeg's `AVFrame` refcount until presentation finishes.
    pub _keepalive: Option<Arc<dyn Any + Send + Sync>>,
}

#[cfg(target_os = "windows")]
impl std::fmt::Debug for D3D11DecodedFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("D3D11DecodedFrame")
            .field("subresource_index", &self.subresource_index)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("pts_us", &self.pts_us)
            .field("is_full_range", &self.is_full_range)
            .finish()
    }
}

#[cfg(target_os = "windows")]
unsafe impl Send for D3D11DecodedFrame {}
#[cfg(target_os = "windows")]
unsafe impl Sync for D3D11DecodedFrame {}

/// Decoded video frame output (GPU zero-copy handle or CPU NV12 planes).
#[derive(Debug)]
pub enum DecodedVideoFrame {
    #[cfg(target_os = "windows")]
    D3D11(D3D11DecodedFrame),
    #[cfg(target_os = "macos")]
    CvPixelBuffer {
        raw_ptr: usize,
        width: u32,
        height: u32,
        pts_us: u64,
    },
    CpuNv12 {
        y_plane: Vec<u8>,
        uv_plane: Vec<u8>,
        y_stride: usize,
        uv_stride: usize,
        width: u32,
        height: u32,
        pts_us: u64,
        is_full_range: bool,
    },
    CpuYuv444 {
        y_plane: Vec<u8>,
        u_plane: Vec<u8>,
        v_plane: Vec<u8>,
        y_stride: usize,
        u_stride: usize,
        v_stride: usize,
        width: u32,
        height: u32,
        pts_us: u64,
        is_full_range: bool,
    },
}

#[cfg(target_os = "macos")]
impl Drop for DecodedVideoFrame {
    fn drop(&mut self) {
        if let Self::CvPixelBuffer { raw_ptr, .. } = self {
            let ptr = std::mem::replace(raw_ptr, 0);
            if ptr != 0 {
                #[link(name = "CoreFoundation", kind = "framework")]
                unsafe extern "C" {
                    fn CFRelease(cf: *const std::ffi::c_void);
                }
                unsafe {
                    CFRelease(ptr as *const std::ffi::c_void);
                }
            }
        }
    }
}

pub trait VideoEncoder: Send {
    fn backend(&self) -> MediaBackend;
    fn implementation_name(&self) -> &'static str {
        backend_cli_name(self.backend())
    }
    fn codec(&self) -> VideoCodec;
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
    ) -> Result<Option<EncodedPacket>, MediaError>;
    fn drain_pending(&mut self) -> Result<Option<EncodedPacket>, MediaError> {
        Ok(None)
    }
    fn supports_dynamic_rate(&self) -> bool {
        true
    }
    fn update_rate(&mut self, bitrate_kbps: u32, fps: u16) -> Result<(), MediaError>;
    /// Optional wake callback invoked immediately when an async encoder finishes a frame
    /// and enqueues it for `drain_pending()`.
    fn set_output_notifier(&mut self, _notify: Option<Arc<dyn Fn() + Send + Sync>>) {}
    /// Tune rate-control tightness for the active quality mode (`Auto` / `Smooth` / `Sharp`)
    /// in-place when supported by the backend.
    fn set_quality_mode(&mut self, _mode: StreamQualityMode) -> Result<(), MediaError> {
        Ok(())
    }
}

pub trait VideoDecoder: Send {
    fn backend(&self) -> MediaBackend;
    fn codec(&self) -> VideoCodec;
    fn decode(
        &mut self,
        data: &[u8],
        pts_us: u64,
    ) -> Result<Option<DecodedVideoFrame>, MediaError>;
    fn flush(&mut self);
}

pub fn create_encoder(config: EncoderConfig) -> Result<Box<dyn VideoEncoder>, MediaError> {
    #[cfg(target_os = "windows")]
    {
        if config.backend == MediaBackend::FfmpegNvenc
            && matches!(config.codec, VideoCodec::Hevc | VideoCodec::H264)
        {
            match windows::NativeNvencEncoder::new(config.clone()) {
                Ok(native) => return Ok(Box::new(native)),
                Err(err) => {
                    tracing::warn!(
                        "native NVENC encoder unavailable for {:?} {}x{} ({err}); falling back to FFmpeg NVENC",
                        config.codec,
                        config.width,
                        config.height
                    );
                }
            }
        }
        if config.backend == MediaBackend::FfmpegAmf
            && matches!(config.codec, VideoCodec::Hevc | VideoCodec::H264)
            && !config.yuv444
        {
            match windows::NativeAmfEncoder::new(config.clone()) {
                Ok(native) => return Ok(Box::new(native)),
                Err(err) => {
                    tracing::warn!(
                        "native AMF encoder unavailable for {:?} {}x{} ({err}); falling back to FFmpeg AMF",
                        config.codec,
                        config.width,
                        config.height
                    );
                }
            }
        }
        if config.backend == MediaBackend::FfmpegQsv
            && matches!(config.codec, VideoCodec::Hevc | VideoCodec::H264)
            && !config.yuv444
        {
            match windows::NativeQsvEncoder::new(config.clone()) {
                Ok(native) => return Ok(Box::new(native)),
                Err(err) => {
                    tracing::warn!(
                        "native QSV encoder unavailable for {:?} {}x{} ({err}); falling back to FFmpeg QSV",
                        config.codec,
                        config.width,
                        config.height
                    );
                }
            }
        }
        Ok(Box::new(windows::FfmpegEncoder::new(config)?))
    }
    #[cfg(target_os = "macos")]
    {
        if config.backend != MediaBackend::MacosVt {
            return Err(MediaError::InitFailed {
                backend: config.backend,
                detail: "only MacosVt encoder backend is supported on macOS".to_string(),
            });
        }
        Ok(Box::new(macos::VideoToolboxEncoder::new(config)?))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Err(MediaError::InitFailed {
            backend: config.backend,
            detail: "native video encoder not implemented on this OS".to_string(),
        })
    }
}

pub fn create_decoder(config: DecoderConfig) -> Result<Box<dyn VideoDecoder>, MediaError> {
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(windows::FfmpegDecoder::new(config)?))
    }
    #[cfg(target_os = "macos")]
    {
        if config.backend != MediaBackend::MacosVt {
            return Err(MediaError::InitFailed {
                backend: config.backend,
                detail: "only MacosVt decoder backend is supported on macOS".to_string(),
            });
        }
        Ok(Box::new(macos::VideoToolboxDecoder::new(config)?))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Err(MediaError::InitFailed {
            backend: config.backend,
            detail: "native video decoder not implemented on this OS".to_string(),
        })
    }
}

/// Probe verified local encoder capabilities (reading fingerprint cache when valid).
pub fn probe_supported_codecs() -> Vec<CodecCapability> {
    load_or_probe_capabilities(None).encoders
}

/// Probe verified local decoder capabilities (reading fingerprint cache when valid).
pub fn probe_hardware_decoders() -> Vec<CodecCapability> {
    load_or_probe_capabilities(None).decoders
}

/// Return human-readable names of verified available local encoder backends.
pub fn probe_available_encoder_backends() -> Vec<&'static str> {
    let mut out = Vec::new();
    for cap in probe_supported_codecs() {
        let name = backend_cli_name(cap.backend);
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}
