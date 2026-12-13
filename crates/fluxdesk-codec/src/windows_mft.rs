use std::mem::ManuallyDrop;
use std::sync::{Arc, Once};

use anyhow::{Context, Result, bail};
use fluxdesk_capture::{CaptureRotation, CapturedFrame};
use fluxdesk_proto::{ChromaSubsampling, VideoCodec, VideoCodecCap};
use tracing::{debug, info};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Texture2D,
};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonLowLatency, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMF2DBuffer, IMFActivate, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer,
    IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform, METransformHaveOutput,
    METransformNeedInput, MF_E_NOTACCEPTING, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT,
    MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX,
    MF_SA_D3D11_AWARE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFSampleExtension_CleanPoint, MFStartup, MFSTARTUP_NOSOCKET,
    MFT_CATEGORY_VIDEO_DECODER, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ASYNCMFT,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_DATA_BUFFER_INCOMPLETE, MFT_OUTPUT_STREAM_INFO, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFNominalRange_0_255, MFVideoFormat_AV1, MFVideoFormat_H264,
    MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    MFVideoTransferMatrix_BT709, eAVEncCommonRateControlMode_CBR,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4};
use windows::core::{GUID, Interface};

use crate::windows_csc::D3D11ColorConverter;
use crate::windows_nvenc::probe_nvenc_dll_present;
use crate::{
    D3D11DecodedFrame, DecodedVideoFrame, DecoderConfig, EncodedVideoFrame, EncoderConfig,
    VideoDecoder, VideoEncoder,
};

static MF_INIT_ONCE: Once = Once::new();

pub fn ensure_mf_started() -> Result<()> {
    let mut init_res = Ok(());
    MF_INIT_ONCE.call_once(|| unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) {
            init_res = Err(anyhow::anyhow!("MFStartup failed: {e}"));
        }
    });
    init_res
}

/// Runtime check for NVIDIA NVENC driver DLL (`nvEncodeAPI64.dll`).
pub fn probe_nvenc_available() -> bool {
    probe_nvenc_dll_present()
}

/// Probe hardware video encoders supported via Windows Media Foundation / NVENC on this GPU.
pub fn probe_hardware_codecs() -> Vec<VideoCodecCap> {
    if ensure_mf_started().is_err() {
        return Vec::new();
    }
    let has_nvenc = probe_nvenc_available();
    let mut out = Vec::new();
    for (codec, subtype) in [
        (VideoCodec::Hevc, MFVideoFormat_HEVC),
        (VideoCodec::H264, MFVideoFormat_H264),
        (VideoCodec::Av1, MFVideoFormat_AV1),
    ] {
        if has_hardware_mft(MFT_CATEGORY_VIDEO_ENCODER, None, Some(subtype)) {
            out.push(VideoCodecCap {
                codec,
                bit_depth: 8,
                chroma: ChromaSubsampling::Yuv420,
                hardware: true,
            });
            if has_nvenc && matches!(codec, VideoCodec::Hevc | VideoCodec::H264) {
                out.push(VideoCodecCap {
                    codec,
                    bit_depth: 8,
                    chroma: ChromaSubsampling::Yuv444,
                    hardware: true,
                });
            }
        }
    }
    if out.is_empty() {
        out.push(VideoCodecCap {
            codec: VideoCodec::H264,
            bit_depth: 8,
            chroma: ChromaSubsampling::Yuv420,
            hardware: false,
        });
    }
    out
}

/// Probe hardware video decoders available on this GPU for capability intersection.
pub fn probe_hardware_decoders() -> Vec<VideoCodecCap> {
    if ensure_mf_started().is_err() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (codec, subtype) in [
        (VideoCodec::Hevc, MFVideoFormat_HEVC),
        (VideoCodec::H264, MFVideoFormat_H264),
        (VideoCodec::Av1, MFVideoFormat_AV1),
    ] {
        if has_hardware_mft(MFT_CATEGORY_VIDEO_DECODER, Some(subtype), None) {
            out.push(VideoCodecCap {
                codec,
                bit_depth: 8,
                chroma: ChromaSubsampling::Yuv420,
                hardware: true,
            });
        }
    }
    if out.is_empty() {
        out.push(VideoCodecCap {
            codec: VideoCodec::H264,
            bit_depth: 8,
            chroma: ChromaSubsampling::Yuv420,
            hardware: false,
        });
    }
    out
}

fn has_hardware_mft(category: GUID, in_sub: Option<GUID>, out_sub: Option<GUID>) -> bool {
    let in_info = in_sub.map(|s| MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: s,
    });
    let out_info = out_sub.map(|s| MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: s,
    });
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
    let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    let ok = unsafe {
        MFTEnumEx(
            category,
            flags,
            in_info.as_ref().map(|r| r as *const _),
            out_info.as_ref().map(|r| r as *const _),
            &mut activates,
            &mut count,
        )
    };
    if ok.is_ok() && !activates.is_null() {
        unsafe {
            let slice = std::slice::from_raw_parts_mut(activates, count as usize);
            for slot in slice {
                drop(slot.take());
            }
            CoTaskMemFree(Some(activates as *const _));
        }
        return count > 0;
    }
    false
}

struct SampleKeepalive(#[allow(dead_code)] IMFSample);
unsafe impl Send for SampleKeepalive {}
unsafe impl Sync for SampleKeepalive {}

struct EncoderRuntime {
    device_raw: usize,
    width: u32,
    height: u32,
    transform: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    codec_api: Option<ICodecAPI>,
    _dxgi_mgr: Option<IMFDXGIDeviceManager>,
    csc: D3D11ColorConverter,
    output_provides_samples: bool,
    output_min_size: u32,
}

impl EncoderRuntime {
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        config: &EncoderConfig,
        target_w: u32,
        target_h: u32,
    ) -> Result<Self> {
        let subtype = codec_to_mf_subtype(config.codec)?;
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: subtype,
        };
        let aligned_w = ((target_w.max(2)) + 1) & !1;
        let aligned_h = ((target_h.max(2)) + 1) & !1;
        let fps = config.fps.max(1);

        let hw_candidates = enumerate_mfts(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&out_info),
        );
        let sw_candidates = enumerate_mfts(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&out_info),
        );

        let mut last_err = anyhow::anyhow!("no matching MFT encoder for {:?}", config.codec);
        for transform in hw_candidates.into_iter().chain(sw_candidates.into_iter()) {
            match Self::configure_transform(
                transform,
                device,
                context,
                config,
                subtype,
                aligned_w,
                aligned_h,
                fps,
            ) {
                Ok(rt) => return Ok(rt),
                Err(err) => {
                    debug!("MFT encoder candidate rejected: {err:#}");
                    last_err = err;
                }
            }
        }
        Err(last_err)
    }

    #[allow(clippy::too_many_arguments)]
    fn configure_transform(
        transform: IMFTransform,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        config: &EncoderConfig,
        subtype: GUID,
        aligned_w: u32,
        aligned_h: u32,
        fps: u32,
    ) -> Result<Self> {
        let event_gen = unlock_async_mft_if_needed(&transform);

        // Bind D3D11 device manager BEFORE SetOutputType / SetInputType / BEGIN_STREAMING per MF spec.
        let dxgi_mgr = bind_d3d11_device_manager_if_aware(&transform, device)?;

        let codec_api = transform.cast::<ICodecAPI>().ok();
        configure_encoder_codec_api(codec_api.as_ref(), config);

        let out_type = build_video_media_type(
            subtype,
            aligned_w,
            aligned_h,
            fps,
            Some(config.bitrate_kbps.saturating_mul(1000)),
        )?;
        unsafe { transform.SetOutputType(0, &out_type, 0) }
            .context("MFT encoder SetOutputType failed")?;

        let in_type = build_video_media_type(MFVideoFormat_NV12, aligned_w, aligned_h, fps, None)?;
        unsafe { transform.SetInputType(0, &in_type, 0) }
            .context("MFT encoder SetInputType(NV12) failed")?;

        let out_stream_info = unsafe { transform.GetOutputStreamInfo(0) }
            .unwrap_or(MFT_OUTPUT_STREAM_INFO::default());
        let output_provides_samples =
            (out_stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        let output_min_size = out_stream_info.cbSize.max(256 * 1024);

        unsafe {
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        let csc = D3D11ColorConverter::new(device.clone(), context.clone(), aligned_w, aligned_h)?;
        info!(
            "MFT encoder configured: codec={:?} {}x{}@{}fps {}kbps async={} d3d11_bound={}",
            config.codec,
            aligned_w,
            aligned_h,
            fps,
            config.bitrate_kbps,
            event_gen.is_some(),
            dxgi_mgr.is_some()
        );

        Ok(Self {
            device_raw: device.as_raw() as usize,
            width: aligned_w,
            height: aligned_h,
            transform,
            event_gen,
            codec_api,
            _dxgi_mgr: dxgi_mgr,
            csc,
            output_provides_samples,
            output_min_size,
        })
    }

    fn poll_async_events(&self) -> (bool, bool) {
        let Some(ev_gen) = self.event_gen.as_ref() else {
            return (true, true);
        };
        let mut need_input = false;
        let mut have_output = false;
        for _ in 0..8 {
            match unsafe { ev_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(ev) => {
                    if let Ok(kind) = unsafe { ev.GetType() } {
                        if kind == METransformNeedInput.0 as u32 {
                            need_input = true;
                        } else if kind == METransformHaveOutput.0 as u32 {
                            have_output = true;
                        }
                    }
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(_) => break,
            }
        }
        (need_input, have_output)
    }
}

/// Zero-copy D3D11 Hardware Video Encoder backed by Windows Media Foundation MFT
/// with pooled single-pass D3D11 Compute Shader BGRA/RGBA16F -> NV12 color conversion.
pub struct MftVideoEncoder {
    config: EncoderConfig,
    runtime: Option<EncoderRuntime>,
    sample_duration_100ns: i64,
    frame_index: u64,
}

unsafe impl Send for MftVideoEncoder {}

impl MftVideoEncoder {
    pub fn new(config: EncoderConfig) -> Result<Self> {
        ensure_mf_started()?;
        let _ = codec_to_mf_subtype(config.codec)?;
        let fps = config.fps.max(1);
        Ok(Self {
            config,
            runtime: None,
            sample_duration_100ns: 10_000_000 / i64::from(fps),
            frame_index: 0,
        })
    }

    fn compute_target_dimensions(&self, src_w: u32, src_h: u32, rot: CaptureRotation) -> (u32, u32) {
        let (rot_w, rot_h) = D3D11ColorConverter::effective_rotated_dimensions(src_w, src_h, rot);
        let cfg_w = self.config.width.max(2);
        let cfg_h = self.config.height.max(2);
        // If monitor rotated 90/270 deg while config still holds unrotated dimensions, swap target dims.
        if matches!(rot, CaptureRotation::Rotate90 | CaptureRotation::Rotate270)
            && cfg_w == src_w
            && cfg_h == src_h
        {
            return (rot_w, rot_h);
        }
        (cfg_w, cfg_h)
    }

    fn ensure_runtime(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        target_w: u32,
        target_h: u32,
    ) -> Result<&mut EncoderRuntime> {
        let aligned_w = ((target_w.max(2)) + 1) & !1;
        let aligned_h = ((target_h.max(2)) + 1) & !1;
        let dev_raw = device.as_raw() as usize;
        let needs_rebuild = match self.runtime.as_ref() {
            None => true,
            Some(rt) => rt.device_raw != dev_raw || rt.width != aligned_w || rt.height != aligned_h,
        };
        if needs_rebuild {
            self.runtime = None;
            let rt = EncoderRuntime::new(device, context, &self.config, aligned_w, aligned_h)?;
            self.runtime = Some(rt);
        }
        Ok(self.runtime.as_mut().unwrap())
    }
}

impl VideoEncoder for MftVideoEncoder {
    fn backend_name(&self) -> &'static str {
        "windows-mft-d3d11"
    }

    fn encode(&mut self, frame: &CapturedFrame, force_idr: bool) -> Result<Option<EncodedVideoFrame>> {
        let (d3d, target_w, target_h) = match frame {
            CapturedFrame::D3D11(d3d) => {
                let (tw, th) = self.compute_target_dimensions(d3d.width, d3d.height, d3d.rotation);
                (d3d, tw, th)
            }
            CapturedFrame::CpuBuffer { .. } | CapturedFrame::GpuHandle { .. } => {
                bail!("MftVideoEncoder requires D3D11 CapturedFrame on Windows");
            }
        };

        let codec = self.config.codec;
        let sample_dur = self.sample_duration_100ns;
        let sample_time = (self.frame_index as i64) * sample_dur;
        self.frame_index += 1;

        let rt = self.ensure_runtime(&d3d.device, &d3d.context, target_w, target_h)?;
        if force_idr {
            if let Some(api) = &rt.codec_api {
                let val = variant_u32(1);
                unsafe {
                    let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &val);
                }
            }
        }

        let (nv12_tex, convert_us) = rt.csc.convert(
            &d3d.texture,
            d3d.format,
            d3d.rotation,
            target_w,
            target_h,
        )?;

        let buffer = unsafe {
            MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &nv12_tex, 0, false)
        }
        .context("MFCreateDXGISurfaceBuffer failed")?;
        if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
            if let Ok(contig_len) = unsafe { buf2d.GetContiguousLength() } {
                unsafe {
                    let _ = buffer.SetCurrentLength(contig_len);
                }
            }
        }

        let sample = unsafe { MFCreateSample() }.context("MFCreateSample failed")?;
        unsafe {
            sample.AddBuffer(&buffer)?;
            let _ = sample.SetSampleTime(sample_time);
            let _ = sample.SetSampleDuration(sample_dur);
        }

        let _ = rt.poll_async_events();
        let mut drained_before: Option<EncodedVideoFrame> = None;
        let input_res = unsafe { rt.transform.ProcessInput(0, &sample, 0) };
        if let Err(err) = input_res {
            if err.code() == MF_E_NOTACCEPTING {
                drained_before = drain_encoder_output(
                    &rt.transform,
                    codec,
                    frame.pts_us(),
                    convert_us,
                    &mut rt.output_provides_samples,
                    &mut rt.output_min_size,
                )?;
                unsafe { rt.transform.ProcessInput(0, &sample, 0) }
                    .context("MFT encoder ProcessInput failed after drain")?;
            } else {
                return Err(anyhow::anyhow!("MFT encoder ProcessInput failed: {err}"));
            }
        }

        let _ = rt.poll_async_events();
        let out = drain_encoder_output(
            &rt.transform,
            codec,
            frame.pts_us(),
            convert_us,
            &mut rt.output_provides_samples,
            &mut rt.output_min_size,
        )?;
        Ok(out.or(drained_before))
    }

    fn reconfigure(&mut self, bitrate_kbps: u32, fps: u32) -> Result<()> {
        self.config.bitrate_kbps = bitrate_kbps;
        self.config.fps = fps.max(1);
        self.sample_duration_100ns = 10_000_000 / i64::from(self.config.fps);
        if let Some(rt) = &self.runtime {
            if let Some(api) = &rt.codec_api {
                let bitrate = variant_u32(bitrate_kbps.saturating_mul(1000));
                unsafe {
                    let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &bitrate);
                }
            }
        }
        Ok(())
    }

    fn reconfigure_resolution(
        &mut self,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<()> {
        let next_w = ((width.max(320)) + 1) & !1;
        let next_h = ((height.max(180)) + 1) & !1;
        let size_changed = self.config.width != next_w || self.config.height != next_h;
        self.config.width = next_w;
        self.config.height = next_h;
        self.reconfigure(bitrate_kbps, fps)?;
        if size_changed {
            // Re-initialized cleanly on the next frame with the live D3D11 device.
            self.runtime = None;
        }
        Ok(())
    }
}

/// Zero-copy D3D11VA Hardware Video Decoder backed by Windows Media Foundation MFT.
pub struct MftVideoDecoder {
    config: DecoderConfig,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    transform: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    _dxgi_mgr: Option<IMFDXGIDeviceManager>,
    output_provides_samples: bool,
    output_min_size: u32,
}

unsafe impl Send for MftVideoDecoder {}

impl MftVideoDecoder {
    pub fn new(config: DecoderConfig) -> Result<Self> {
        ensure_mf_started()?;
        let (device, context) = create_video_d3d11_device()?;
        let subtype = codec_to_mf_subtype(config.codec)?;
        let in_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: subtype,
        };

        let hw_candidates = enumerate_mfts(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&in_info),
            None,
        );
        let sw_candidates = enumerate_mfts(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&in_info),
            None,
        );

        let mut last_err = anyhow::anyhow!("failed to create MFT decoder for {:?}", config.codec);
        for transform in hw_candidates.into_iter().chain(sw_candidates.into_iter()) {
            match Self::configure_decoder(transform, &device, &context, &config, subtype) {
                Ok(dec) => return Ok(dec),
                Err(err) => {
                    debug!("MFT decoder candidate rejected: {err:#}");
                    last_err = err;
                }
            }
        }
        Err(last_err)
    }

    fn configure_decoder(
        transform: IMFTransform,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        config: &DecoderConfig,
        subtype: GUID,
    ) -> Result<Self> {
        let event_gen = unlock_async_mft_if_needed(&transform);
        let dxgi_mgr = bind_d3d11_device_manager_if_aware(&transform, device)?;

        unsafe {
            if let Ok(attrs) = transform.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            if let Ok(api) = transform.cast::<ICodecAPI>() {
                let b_true = variant_bool(true);
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &b_true);
            }
        }

        let in_type = build_video_media_type(subtype, config.width, config.height, 60, None)?;
        unsafe { transform.SetInputType(0, &in_type, 0) }
            .context("MFT decoder SetInputType failed")?;
        let mut cfg = config.clone();
        if let Some((w, h)) = select_nv12_output_type(&transform)? {
            cfg.width = w;
            cfg.height = h;
        }

        let (output_provides_samples, output_min_size) = query_output_stream_info(&transform, 64);

        unsafe {
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        Ok(Self {
            config: cfg,
            device: device.clone(),
            context: context.clone(),
            transform,
            event_gen,
            _dxgi_mgr: dxgi_mgr,
            output_provides_samples,
            output_min_size,
        })
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    fn poll_async_events(&self) {
        let Some(ev_gen) = self.event_gen.as_ref() else {
            return;
        };
        for _ in 0..8 {
            match unsafe { ev_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(_) => {}
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(_) => break,
            }
        }
    }

    fn drain_one_frame(&mut self, pts_us: u64) -> Result<Option<DecodedVideoFrame>> {
        loop {
            let mut out_sample_owned: Option<IMFSample> = None;
            if !self.output_provides_samples {
                let s = unsafe { MFCreateSample() }?;
                let out_buf = unsafe { MFCreateMemoryBuffer(self.output_min_size) }?;
                unsafe { s.AddBuffer(&out_buf)? };
                out_sample_owned = Some(s);
            }

            let mut out_buf_desc = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(out_sample_owned),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0u32;
            let res = unsafe {
                self.transform.ProcessOutput(
                    0,
                    std::slice::from_mut(&mut out_buf_desc),
                    &mut status,
                )
            };
            let _events = ManuallyDrop::into_inner(out_buf_desc.pEvents);
            let sample_out = ManuallyDrop::into_inner(out_buf_desc.pSample);

            match res {
                Ok(()) => {
                    let Some(s) = sample_out else {
                        return Ok(None);
                    };
                    return extract_decoded_frame(s, &self.device, &self.context, &self.config, pts_us);
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    debug!("MFT decoder stream format changed; renegotiating NV12 output");
                    if let Some((w, h)) = select_nv12_output_type(&self.transform)? {
                        self.config.width = w;
                        self.config.height = h;
                    }
                    let (provides, min_sz) = query_output_stream_info(&self.transform, 64);
                    self.output_provides_samples = provides;
                    self.output_min_size = min_sz;
                    continue;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) => return Err(anyhow::anyhow!("MFT decoder ProcessOutput failed: {e}")),
            }
        }
    }
}

impl VideoDecoder for MftVideoDecoder {
    fn backend_name(&self) -> &'static str {
        "windows-mft-d3d11va"
    }

    fn decode(&mut self, packet: &[u8], pts_us: u64) -> Result<Option<DecodedVideoFrame>> {
        if packet.is_empty() {
            return Ok(None);
        }
        let buf = unsafe { MFCreateMemoryBuffer(packet.len() as u32) }
            .context("MFCreateMemoryBuffer failed")?;
        unsafe {
            let mut ptr: *mut u8 = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(packet.as_ptr(), ptr, packet.len());
            buf.Unlock()?;
            buf.SetCurrentLength(packet.len() as u32)?;
        }
        let sample = unsafe { MFCreateSample() }?;
        unsafe {
            sample.AddBuffer(&buf)?;
            let _ = sample.SetSampleTime((pts_us as i64) * 10);
        }

        self.poll_async_events();
        let mut pre_drained: Option<DecodedVideoFrame> = None;
        let res = unsafe { self.transform.ProcessInput(0, &sample, 0) };
        if let Err(err) = res {
            if err.code() == MF_E_NOTACCEPTING {
                pre_drained = self.drain_one_frame(pts_us)?;
                unsafe { self.transform.ProcessInput(0, &sample, 0) }
                    .context("MFT decoder ProcessInput failed after drain")?;
            } else {
                return Err(anyhow::anyhow!("MFT decoder ProcessInput failed: {err}"));
            }
        }

        self.poll_async_events();
        let out = self.drain_one_frame(pts_us)?;
        Ok(out.or(pre_drained))
    }

    fn reset(&mut self) -> Result<()> {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
        Ok(())
    }
}

fn codec_to_mf_subtype(codec: VideoCodec) -> Result<GUID> {
    match codec {
        VideoCodec::H264 => Ok(MFVideoFormat_H264),
        VideoCodec::Hevc => Ok(MFVideoFormat_HEVC),
        VideoCodec::Av1 => Ok(MFVideoFormat_AV1),
        VideoCodec::Vp9 => bail!("VP9 is not supported by MFT hardware encoder/decoder"),
    }
}

fn enumerate_mfts(
    category: GUID,
    flags: MFT_ENUM_FLAG,
    in_info: Option<&MFT_REGISTER_TYPE_INFO>,
    out_info: Option<&MFT_REGISTER_TYPE_INFO>,
) -> Vec<IMFTransform> {
    let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    let ok = unsafe {
        MFTEnumEx(
            category,
            flags,
            in_info.map(|r| r as *const _),
            out_info.map(|r| r as *const _),
            &mut activates,
            &mut count,
        )
    };
    if ok.is_err() || activates.is_null() || count == 0 {
        return Vec::new();
    }

    let mut out = Vec::new();
    let slice = unsafe { std::slice::from_raw_parts_mut(activates, count as usize) };
    for slot in slice.iter_mut() {
        if let Some(act) = slot.as_ref() {
            if let Ok(mft) = unsafe { act.ActivateObject::<IMFTransform>() } {
                out.push(mft);
            }
        }
        drop(slot.take());
    }
    unsafe { CoTaskMemFree(Some(activates as *const _)) };
    out
}

fn unlock_async_mft_if_needed(transform: &IMFTransform) -> Option<IMFMediaEventGenerator> {
    let attrs = unsafe { transform.GetAttributes() }.ok()?;
    let is_async = unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0);
    if is_async != 0 {
        unsafe {
            let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
        }
        return transform.cast::<IMFMediaEventGenerator>().ok();
    }
    None
}

fn bind_d3d11_device_manager_if_aware(
    transform: &IMFTransform,
    device: &ID3D11Device,
) -> Result<Option<IMFDXGIDeviceManager>> {
    let aware = unsafe {
        transform
            .GetAttributes()
            .ok()
            .and_then(|a| a.GetUINT32(&MF_SA_D3D11_AWARE).ok())
            .unwrap_or(0)
    };
    if aware == 0 {
        return Ok(None);
    }
    let mut reset_token = 0u32;
    let mut mgr: Option<IMFDXGIDeviceManager> = None;
    unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr) }
        .context("MFCreateDXGIDeviceManager failed")?;
    let mgr = mgr.context("missing IMFDXGIDeviceManager")?;
    unsafe { mgr.ResetDevice(device, reset_token) }
        .context("IMFDXGIDeviceManager::ResetDevice failed")?;
    unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize) }
        .context("MFT_MESSAGE_SET_D3D_MANAGER failed")?;
    Ok(Some(mgr))
}

fn query_output_stream_info(transform: &IMFTransform, min_floor: u32) -> (bool, u32) {
    let info = unsafe { transform.GetOutputStreamInfo(0) }
        .unwrap_or(MFT_OUTPUT_STREAM_INFO::default());
    let provides = (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
    (provides, info.cbSize.max(min_floor))
}

fn configure_encoder_codec_api(api: Option<&ICodecAPI>, config: &EncoderConfig) {
    let Some(api) = api else {
        return;
    };
    let b_true = variant_bool(true);
    let cbr = variant_u32(eAVEncCommonRateControlMode_CBR.0 as u32);
    let bitrate = variant_u32(config.bitrate_kbps.saturating_mul(1000));
    let zero_b = variant_u32(0);
    let gop = variant_u32(u32::MAX);

    unsafe {
        let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &b_true);
        let _ = api.SetValue(&CODECAPI_AVEncCommonLowLatency, &b_true);
        let _ = api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &cbr);
        let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &bitrate);
        let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &zero_b);
        let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &gop);
    }
}

fn build_video_media_type(
    subtype: GUID,
    width: u32,
    height: u32,
    fps: u32,
    avg_bitrate: Option<u32>,
) -> Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType() }.context("MFCreateMediaType failed")?;
    let frame_size = (u64::from(width) << 32) | u64::from(height);
    let frame_rate = (u64::from(fps) << 32) | 1u64;
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        let _ = mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_0_255.0 as u32);
        if let Some(br) = avg_bitrate {
            mt.SetUINT32(&MF_MT_AVG_BITRATE, br)?;
        }
    }
    Ok(mt)
}

fn select_nv12_output_type(transform: &IMFTransform) -> Result<Option<(u32, u32)>> {
    let mut idx = 0u32;
    while let Ok(mt) = unsafe { transform.GetOutputAvailableType(0, idx) } {
        idx += 1;
        if let Ok(sub) = unsafe { mt.GetGUID(&MF_MT_SUBTYPE) } {
            if sub == MFVideoFormat_NV12 {
                unsafe { transform.SetOutputType(0, &mt, 0) }
                    .context("SetOutputType(NV12) failed")?;
                let dims = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) }.ok().map(|packed| {
                    let w = ((packed >> 32) as u32).max(1);
                    let h = ((packed & 0xffff_ffff) as u32).max(1);
                    (w, h)
                });
                return Ok(dims);
            }
        }
    }
    bail!("MFT decoder did not offer NV12 output type")
}

fn drain_encoder_output(
    transform: &IMFTransform,
    codec: VideoCodec,
    pts_us: u64,
    convert_us: u32,
    provides_samples: &mut bool,
    min_size: &mut u32,
) -> Result<Option<EncodedVideoFrame>> {
    let mut combined: Vec<u8> = Vec::new();
    let mut any_keyframe = false;

    for _ in 0..8 {
        let mut out_sample_owned: Option<IMFSample> = None;
        if !*provides_samples {
            let s = unsafe { MFCreateSample() }?;
            let b = unsafe { MFCreateMemoryBuffer(*min_size) }?;
            unsafe { s.AddBuffer(&b)? };
            out_sample_owned = Some(s);
        }
        let mut out_desc = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(out_sample_owned),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        };
        let mut status = 0u32;
        let res = unsafe {
            transform.ProcessOutput(0, std::slice::from_mut(&mut out_desc), &mut status)
        };
        let _events = ManuallyDrop::into_inner(out_desc.pEvents);
        let sample_out = ManuallyDrop::into_inner(out_desc.pSample);
        let incomplete = (out_desc.dwStatus & MFT_OUTPUT_DATA_BUFFER_INCOMPLETE.0 as u32) != 0;

        match res {
            Ok(()) => {
                if let Some(sample) = sample_out {
                    let is_kf = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }
                        .map(|v| v != 0)
                        .unwrap_or(false);
                    any_keyframe |= is_kf;
                    let buf: IMFMediaBuffer = unsafe { sample.ConvertToContiguousBuffer() }
                        .context("ConvertToContiguousBuffer failed")?;
                    let mut ptr: *mut u8 = std::ptr::null_mut();
                    let mut cur_len = 0u32;
                    unsafe {
                        buf.Lock(&mut ptr, None, Some(&mut cur_len))?;
                    }
                    let slice = unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) };
                    combined.extend_from_slice(slice);
                    unsafe {
                        let _ = buf.Unlock();
                    }
                }
                if !incomplete {
                    break;
                }
            }
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                let (p, sz) = query_output_stream_info(transform, 256 * 1024);
                *provides_samples = p;
                *min_size = sz;
                continue;
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
            Err(e) => return Err(anyhow::anyhow!("MFT encoder ProcessOutput failed: {e}")),
        }
    }

    if combined.is_empty() {
        return Ok(None);
    }
    Ok(Some(EncodedVideoFrame {
        codec,
        pts_us,
        is_keyframe: any_keyframe,
        convert_us,
        data: combined,
    }))
}

fn extract_decoded_frame(
    sample: IMFSample,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    config: &DecoderConfig,
    pts_us: u64,
) -> Result<Option<DecodedVideoFrame>> {
    let buf: IMFMediaBuffer = unsafe { sample.GetBufferByIndex(0) }
        .context("decoded sample missing buffer 0")?;

    if let Ok(dxgi_buf) = buf.cast::<IMFDXGIBuffer>() {
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe { dxgi_buf.GetResource(&ID3D11Texture2D::IID, &mut tex as *mut _ as *mut _) }
            .context("IMFDXGIBuffer::GetResource failed")?;
        let subresource_index = unsafe { dxgi_buf.GetSubresourceIndex() }.unwrap_or(0);
        if let Some(texture) = tex {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { texture.GetDesc(&mut desc) };
            let keepalive: Arc<dyn std::any::Any + Send + Sync> = Arc::new(SampleKeepalive(sample));
            return Ok(Some(DecodedVideoFrame::D3D11(D3D11DecodedFrame {
                device: device.clone(),
                context: context.clone(),
                texture,
                subresource_index,
                width: desc.Width.min(config.width.max(1)),
                height: desc.Height.min(config.height.max(1)),
                pts_us,
                _keepalive: Some(keepalive),
            })));
        }
    }

    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut cur_len = 0u32;
    unsafe { buf.Lock(&mut ptr, None, Some(&mut cur_len)) }?;
    let data = unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) }.to_vec();
    unsafe {
        let _ = buf.Unlock();
    }
    Ok(Some(DecodedVideoFrame::CpuNv12 {
        width: config.width,
        height: config.height,
        pts_us,
        data,
    }))
}

fn create_video_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    let levels = [D3D_FEATURE_LEVEL_11_0];
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .context("D3D11CreateDevice(video) failed")?;
    }
    let device = device.context("missing ID3D11Device")?;
    let context = context.context("missing ID3D11DeviceContext")?;
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }
    Ok((device, context))
}

fn variant_u32(val: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: val },
            }),
        },
    }
}

fn variant_bool(val: bool) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BOOL,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 {
                    boolVal: val.into(),
                },
            }),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxdesk_capture::{CaptureConfig, ScreenCapturer, windows_dxgi::DxgiDesktopCapturer};

    #[test]
    fn windows_capture_csc_mft_encode_and_decode_roundtrip() {
        let Ok(mut cap) = DxgiDesktopCapturer::new(CaptureConfig::default()) else {
            return;
        };
        let mut captured = None;
        for _ in 0..8 {
            if let Ok(tick) = cap.acquire_next(100) {
                if let Some(frame) = tick.frame {
                    captured = Some(frame);
                    break;
                }
            }
        }
        let Some(frame) = captured else {
            return;
        };
        let (w, h) = frame.dimensions();
        let enc_cfg = EncoderConfig {
            codec: VideoCodec::H264,
            width: w,
            height: h,
            fps: 60,
            bitrate_kbps: 15_000,
            hdr: false,
            chroma: ChromaSubsampling::Yuv420,
            intra_refresh: false,
            slices: 1,
        };
        let mut encoder = MftVideoEncoder::new(enc_cfg).expect("MftVideoEncoder init");
        let mut encoded = None;
        for i in 0..5 {
            if let Some(pkt) = encoder.encode(&frame, i == 0).expect("MftVideoEncoder encode") {
                if !pkt.data.is_empty() {
                    encoded = Some(pkt);
                    break;
                }
            }
        }
        let Some(pkt) = encoded else {
            return;
        };
        assert!(!pkt.data.is_empty());

        let mut decoder = MftVideoDecoder::new(DecoderConfig {
            codec: VideoCodec::H264,
            width: w,
            height: h,
            hdr: false,
        })
        .expect("MftVideoDecoder init");
        for _ in 0..4 {
            if let Ok(Some(decoded)) = decoder.decode(&pkt.data, pkt.pts_us) {
                match decoded {
                    DecodedVideoFrame::D3D11(f) => {
                        assert!(f.width > 0 && f.height > 0);
                        assert!(f._keepalive.is_some());
                        break;
                    }
                    DecodedVideoFrame::CpuNv12 { width, height, .. } => {
                        assert!(width > 0 && height > 0);
                        break;
                    }
                    _ => {}
                }
            }
        }
    }
}
