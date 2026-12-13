#[cfg(target_os = "macos")]
pub mod macos_vt;
#[cfg(target_os = "windows")]
pub mod windows_amf;
#[cfg(target_os = "windows")]
pub mod windows_csc;
#[cfg(target_os = "windows")]
pub mod windows_mft;
#[cfg(target_os = "windows")]
pub mod windows_nvenc;
#[cfg(target_os = "windows")]
pub mod windows_onevpl;

use std::any::Any;
use std::sync::Arc;

use anyhow::Result;
use fluxdesk_capture::CapturedFrame;
use fluxdesk_proto::{ChromaSubsampling, VideoCodec, VideoCodecCap};

/// Configuration for initializing a low-latency video encoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderConfig {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub hdr: bool,
    pub chroma: ChromaSubsampling,
    pub intra_refresh: bool,
    pub slices: u8,
}

/// Encoded bitstream frame ready for packetization and FEC protection.
#[derive(Debug, Clone)]
pub struct EncodedVideoFrame {
    pub codec: VideoCodec,
    pub pts_us: u64,
    pub is_keyframe: bool,
    pub convert_us: u32,
    pub data: Vec<u8>,
}

/// Configuration for initializing a low-latency video decoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecoderConfig {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub hdr: bool,
}

#[cfg(target_os = "windows")]
#[derive(Clone)]
pub struct D3D11DecodedFrame {
    pub device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    pub context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    pub texture: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    pub subresource_index: u32,
    pub width: u32,
    pub height: u32,
    pub pts_us: u64,
    /// Retains the underlying Media Foundation `IMFSample` so the DXVA DPB
    /// surface pool cannot overwrite `texture` before presentation finishes.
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
            .finish()
    }
}

#[cfg(target_os = "windows")]
unsafe impl Send for D3D11DecodedFrame {}
#[cfg(target_os = "windows")]
unsafe impl Sync for D3D11DecodedFrame {}

/// Decoded video frame output (GPU zero-copy handle or CPU fallback).
#[derive(Debug)]
pub enum DecodedVideoFrame {
    #[cfg(target_os = "windows")]
    D3D11(D3D11DecodedFrame),
    GpuTexture {
        raw_ptr: usize,
        width: u32,
        height: u32,
        pts_us: u64,
    },
    CpuNv12 {
        width: u32,
        height: u32,
        pts_us: u64,
        data: Vec<u8>,
    },
}

/// Unified low-latency video encoder interface (NVENC/MFT/AMF/oneVPL/VideoToolbox).
pub trait VideoEncoder: Send {
    fn backend_name(&self) -> &'static str;
    fn encode(&mut self, frame: &CapturedFrame, force_idr: bool) -> Result<Option<EncodedVideoFrame>>;
    /// Drain any additional encoded frames that became ready during `encode` without concatenating
    /// multiple access units into a single packetized frame.
    fn drain_pending_encoded(&mut self) -> Option<EncodedVideoFrame> {
        None
    }
    /// Returns true when asynchronous hardware encoding has submitted frames awaiting output.
    fn has_in_flight(&self) -> bool {
        false
    }
    fn reconfigure(&mut self, bitrate_kbps: u32, fps: u32) -> Result<()>;
    fn reconfigure_resolution(
        &mut self,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<()>;
    /// Invalidate unacknowledged/corrupted reference frames in the DPB (`pts_us`) so the encoder
    /// anchors subsequent P-frames to an earlier good reference (RPSI) without emitting a full IDR.
    /// Returns `Ok(true)` if handled by hardware LTR/RPSI, or `Ok(false)` to trigger IDR fallback.
    fn invalidate_reference_frame(&mut self, _invalid_pts_us: u64) -> Result<bool> {
        Ok(false)
    }
}

/// Unified low-latency video decoder interface (MFT D3D11VA / VideoToolbox).
pub trait VideoDecoder: Send {
    fn backend_name(&self) -> &'static str;
    fn decode(&mut self, packet: &[u8], pts_us: u64) -> Result<Option<DecodedVideoFrame>>;
    fn reset(&mut self) -> Result<()>;
}

pub fn create_default_encoder(config: EncoderConfig) -> Result<Box<dyn VideoEncoder>> {
    create_encoder_with_preference(config, true)
}

/// Create the platform video encoder, optionally preferring direct vendor SDK backends
/// (NVENC -> AMD AMF -> Intel oneVPL) before falling back to Windows Media Foundation.
pub fn create_encoder_with_preference(
    config: EncoderConfig,
    prefer_direct_hw: bool,
) -> Result<Box<dyn VideoEncoder>> {
    #[cfg(target_os = "windows")]
    {
        if prefer_direct_hw {
            if windows_nvenc::probe_nvenc_dll_present() {
                match windows_nvenc::NvencD3D11Encoder::new(config.clone()) {
                    Ok(enc) => return Ok(Box::new(enc)),
                    Err(err) => {
                        tracing::info!(
                            "NVENC native backend unavailable for {:?} ({err:#}); trying next backend",
                            config.codec
                        );
                    }
                }
            }
            if windows_amf::probe_amf_dll_present() {
                match windows_amf::AmfD3D11Encoder::new(config.clone()) {
                    Ok(enc) => return Ok(Box::new(enc)),
                    Err(err) => {
                        tracing::info!(
                            "AMD AMF native backend unavailable for {:?} ({err:#}); trying next backend",
                            config.codec
                        );
                    }
                }
            }
            if windows_onevpl::probe_onevpl_dll_present() {
                match windows_onevpl::OneVplD3D11Encoder::new(config.clone()) {
                    Ok(enc) => return Ok(Box::new(enc)),
                    Err(err) => {
                        tracing::info!(
                            "Intel oneVPL native backend unavailable for {:?} ({err:#}); falling back to MFT D3D11",
                            config.codec
                        );
                    }
                }
            }
        }
        Ok(Box::new(windows_mft::MftVideoEncoder::new(config)?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos_vt::VideoToolboxEncoder::new(config)?))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = config;
        anyhow::bail!("native video encoder not yet implemented on this OS")
    }
}

pub fn create_default_decoder(config: DecoderConfig) -> Result<Box<dyn VideoDecoder>> {
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(windows_mft::MftVideoDecoder::new(config)?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos_vt::VideoToolboxDecoder::new(config)?))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = config;
        anyhow::bail!("native video decoder not yet implemented on this OS")
    }
}

/// Probe locally available hardware video codecs for capability negotiation.
/// Includes NVENC/QSV hardware 4:4:4 Office Sharp Mode & 10-bit HDR capabilities when detected.
pub fn probe_hardware_codecs() -> Vec<VideoCodecCap> {
    #[cfg(target_os = "windows")]
    {
        let mut caps = windows_mft::probe_hardware_codecs();
        let has_444_hw = windows_nvenc::probe_nvenc_dll_present()
            || windows_onevpl::probe_onevpl_dll_present();
        if has_444_hw {
            for codec in [VideoCodec::Hevc, VideoCodec::H264] {
                if !caps
                    .iter()
                    .any(|c| c.codec == codec && c.chroma == ChromaSubsampling::Yuv444)
                {
                    caps.push(VideoCodecCap {
                        codec,
                        bit_depth: if codec == VideoCodec::Hevc { 10 } else { 8 },
                        chroma: ChromaSubsampling::Yuv444,
                        hardware: true,
                    });
                }
            }
        }
        caps
    }
    #[cfg(target_os = "macos")]
    {
        macos_vt::probe_hardware_codecs()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        vec![VideoCodecCap {
            codec: VideoCodec::H264,
            bit_depth: 8,
            chroma: ChromaSubsampling::Yuv420,
            hardware: false,
        }]
    }
}

/// Probe locally available direct hardware encoder runtimes on this machine (for diagnostics).
pub fn probe_available_encoder_backends() -> Vec<&'static str> {
    #[cfg(target_os = "windows")]
    {
        let mut out = Vec::new();
        if windows_nvenc::probe_nvenc_dll_present() {
            out.push("windows-nvenc-d3d11");
        }
        if windows_amf::probe_amf_dll_present() {
            out.push("windows-amf-d3d11");
        }
        if windows_onevpl::probe_onevpl_dll_present() {
            out.push("windows-onevpl-d3d11");
        }
        out.push("windows-mft-d3d11");
        out
    }
    #[cfg(target_os = "macos")]
    {
        vec!["macos-videotoolbox-hw"]
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Vec::new()
    }
}

/// Backward-compatible alias for `probe_hardware_codecs`.
pub fn probe_supported_codecs() -> Vec<VideoCodecCap> {
    probe_hardware_codecs()
}

/// Probe locally available hardware video decoders for client-side intersection.
pub fn probe_hardware_decoders() -> Vec<VideoCodecCap> {
    #[cfg(target_os = "windows")]
    {
        windows_mft::probe_hardware_decoders()
    }
    #[cfg(target_os = "macos")]
    {
        macos_vt::probe_hardware_decoders()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        probe_hardware_codecs()
    }
}
