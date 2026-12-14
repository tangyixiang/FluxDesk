#[cfg(target_os = "macos")]
pub mod macos_vt;
#[cfg(target_os = "windows")]
pub mod windows_amf;
#[cfg(target_os = "windows")]
pub mod windows_csc;
#[cfg(target_os = "windows")]
pub mod windows_mft;
#[cfg(any(target_os = "windows", test))]
pub mod windows_nvdec;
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

#[cfg(target_os = "macos")]
impl Drop for DecodedVideoFrame {
    fn drop(&mut self) {
        if let Self::GpuTexture { raw_ptr, .. } = self {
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

#[cfg(target_os = "windows")]
struct FallbackVideoEncoder {
    primary: Option<Box<dyn VideoEncoder>>,
    fallback: Option<Box<dyn VideoEncoder>>,
    fallback_config: EncoderConfig,
    primary_succeeded: bool,
}

#[cfg(target_os = "windows")]
impl FallbackVideoEncoder {
    fn new(primary: Box<dyn VideoEncoder>, fallback_config: EncoderConfig) -> Self {
        Self {
            primary: Some(primary),
            fallback: None,
            fallback_config,
            primary_succeeded: false,
        }
    }

    fn active_mut(&mut self) -> Option<&mut Box<dyn VideoEncoder>> {
        self.fallback.as_mut().or(self.primary.as_mut())
    }

    fn active_ref(&self) -> Option<&Box<dyn VideoEncoder>> {
        self.fallback.as_ref().or(self.primary.as_ref())
    }
}

#[cfg(target_os = "windows")]
impl VideoEncoder for FallbackVideoEncoder {
    fn backend_name(&self) -> &'static str {
        self.active_ref()
            .map(|e| e.backend_name())
            .unwrap_or("windows-mft-d3d11")
    }

    fn encode(&mut self, frame: &CapturedFrame, force_idr: bool) -> Result<Option<EncodedVideoFrame>> {
        if let Some(fb) = self.fallback.as_mut() {
            return fb.encode(frame, force_idr);
        }
        if let Some(pri) = self.primary.as_mut() {
            match pri.encode(frame, force_idr) {
                Ok(out) => {
                    self.primary_succeeded = true;
                    return Ok(out);
                }
                Err(err) if !self.primary_succeeded => {
                    tracing::warn!(
                        "{} failed during first-frame initialization ({err:#}); falling back to windows-mft-d3d11",
                        pri.backend_name()
                    );
                    self.primary = None;
                    let mut fb = Box::new(windows_mft::MftVideoEncoder::new(
                        self.fallback_config.clone(),
                    )?);
                    let res = fb.encode(frame, true);
                    self.fallback = Some(fb);
                    return res;
                }
                Err(err) => return Err(err),
            }
        }
        anyhow::bail!("no active video encoder available")
    }

    fn drain_pending_encoded(&mut self) -> Option<EncodedVideoFrame> {
        self.active_mut().and_then(|e| e.drain_pending_encoded())
    }

    fn has_in_flight(&self) -> bool {
        self.active_ref().is_some_and(|e| e.has_in_flight())
    }

    fn reconfigure(&mut self, bitrate_kbps: u32, fps: u32) -> Result<()> {
        self.fallback_config.bitrate_kbps = bitrate_kbps;
        self.fallback_config.fps = fps;
        if let Some(enc) = self.active_mut() {
            enc.reconfigure(bitrate_kbps, fps)
        } else {
            Ok(())
        }
    }

    fn reconfigure_resolution(
        &mut self,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<()> {
        self.fallback_config.width = width;
        self.fallback_config.height = height;
        self.fallback_config.fps = fps;
        self.fallback_config.bitrate_kbps = bitrate_kbps;
        if let Some(enc) = self.active_mut() {
            enc.reconfigure_resolution(width, height, fps, bitrate_kbps)
        } else {
            Ok(())
        }
    }

    fn invalidate_reference_frame(&mut self, invalid_pts_us: u64) -> Result<bool> {
        if let Some(enc) = self.active_mut() {
            enc.invalidate_reference_frame(invalid_pts_us)
        } else {
            Ok(false)
        }
    }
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
                    Ok(enc) => {
                        return Ok(Box::new(FallbackVideoEncoder::new(
                            Box::new(enc),
                            config,
                        )));
                    }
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
                    Ok(enc) => {
                        return Ok(Box::new(FallbackVideoEncoder::new(
                            Box::new(enc),
                            config,
                        )));
                    }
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
                    Ok(enc) => {
                        return Ok(Box::new(FallbackVideoEncoder::new(
                            Box::new(enc),
                            config,
                        )));
                    }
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

#[cfg(target_os = "windows")]
struct FallbackVideoDecoder {
    primary: Option<Box<dyn VideoDecoder>>,
    fallback: Option<Box<dyn VideoDecoder>>,
    fallback_config: DecoderConfig,
    primary_succeeded: bool,
}

#[cfg(target_os = "windows")]
impl FallbackVideoDecoder {
    fn new(primary: Box<dyn VideoDecoder>, fallback_config: DecoderConfig) -> Self {
        Self {
            primary: Some(primary),
            fallback: None,
            fallback_config,
            primary_succeeded: false,
        }
    }
}

#[cfg(target_os = "windows")]
impl VideoDecoder for FallbackVideoDecoder {
    fn backend_name(&self) -> &'static str {
        if let Some(fb) = self.fallback.as_ref() {
            fb.backend_name()
        } else if let Some(pri) = self.primary.as_ref() {
            pri.backend_name()
        } else {
            "windows-mft-d3d11va"
        }
    }

    fn decode(&mut self, packet: &[u8], pts_us: u64) -> Result<Option<DecodedVideoFrame>> {
        if let Some(fb) = self.fallback.as_mut() {
            return fb.decode(packet, pts_us);
        }
        if let Some(pri) = self.primary.as_mut() {
            match pri.decode(packet, pts_us) {
                Ok(out) => {
                    if out.is_some() {
                        self.primary_succeeded = true;
                    }
                    return Ok(out);
                }
                Err(err) if !self.primary_succeeded => {
                    tracing::warn!(
                        "{} failed during initial decode ({err:#}); falling back to windows-mft-d3d11va",
                        pri.backend_name()
                    );
                    self.primary = None;
                    let mut fb = Box::new(windows_mft::MftVideoDecoder::new(
                        self.fallback_config.clone(),
                    )?);
                    let res = fb.decode(packet, pts_us);
                    self.fallback = Some(fb);
                    return res;
                }
                Err(err) => return Err(err),
            }
        }
        anyhow::bail!("no active video decoder available")
    }

    fn reset(&mut self) -> Result<()> {
        if let Some(dec) = self.fallback.as_mut().or(self.primary.as_mut()) {
            dec.reset()
        } else {
            Ok(())
        }
    }
}

pub fn create_default_decoder(config: DecoderConfig) -> Result<Box<dyn VideoDecoder>> {
    #[cfg(target_os = "windows")]
    {
        if windows_nvdec::probe_nvdec_dll_present() {
            match windows_nvdec::NvdecDecoder::new(config.clone()) {
                Ok(dec) => {
                    return Ok(Box::new(FallbackVideoDecoder::new(
                        Box::new(dec),
                        config,
                    )));
                }
                Err(err) => {
                    tracing::info!(
                        "NVDEC native backend unavailable for {:?} ({err:#}); falling back to MFT D3D11VA",
                        config.codec
                    );
                }
            }
        }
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
        let mut caps = windows_nvdec::probe_nvdec_codecs();
        for cap in windows_mft::probe_hardware_decoders() {
            if !caps
                .iter()
                .any(|c| c.codec == cap.codec && c.bit_depth == cap.bit_depth && c.chroma == cap.chroma)
            {
                caps.push(cap);
            }
        }
        caps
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

/// Inspect an Annex-B H.264/HEVC access unit for a true IDR/IRAP NAL unit.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn annex_b_contains_idr(codec: VideoCodec, data: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 4 <= data.len() {
        let sc_len = if data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            4
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else {
            i += 1;
            continue;
        };
        let nal_idx = i + sc_len;
        if nal_idx >= data.len() {
            break;
        }
        let header = data[nal_idx];
        match codec {
            VideoCodec::H264 if (header & 0x1F) == 5 => return true,
            VideoCodec::Hevc if (16..=21).contains(&((header >> 1) & 0x3F)) => return true,
            _ => {}
        }
        i = nal_idx + 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annex_b_idr_detection_distinguishes_idr_and_non_idr() {
        let h264_idr = [0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x65, 0x88];
        let h264_p = [0, 0, 0, 1, 0x41, 0x9A];
        assert!(annex_b_contains_idr(VideoCodec::H264, &h264_idr));
        assert!(!annex_b_contains_idr(VideoCodec::H264, &h264_p));

        // HEVC NAL type 19 (IDR_W_RADL) -> (19 << 1) = 0x26
        let hevc_idr = [0, 0, 0, 1, 0x40, 0x01, 0, 0, 0, 1, 0x26, 0x01];
        // HEVC NAL type 1 (TRAIL_R) -> (1 << 1) = 0x02
        let hevc_p = [0, 0, 0, 1, 0x02, 0x01];
        assert!(annex_b_contains_idr(VideoCodec::Hevc, &hevc_idr));
        assert!(!annex_b_contains_idr(VideoCodec::Hevc, &hevc_p));
    }
}
