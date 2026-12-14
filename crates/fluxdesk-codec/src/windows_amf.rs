use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::null_mut;

use anyhow::{Context, Result, bail};
use fluxdesk_capture::{CaptureRotation, CapturedFrame};
use fluxdesk_proto::VideoCodec;
use tracing::{debug, info};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{Interface, PCSTR, w};

use crate::windows_csc::{CscOutputFormat, D3D11ColorConverter};
use crate::{EncodedVideoFrame, EncoderConfig, VideoEncoder};

const AMF_OK: i32 = 0;
const AMF_EOF: i32 = 23;
const AMF_REPEAT: i32 = 24;
const AMF_INPUT_FULL: i32 = 25;
const AMF_VARIANT_BOOL: u32 = 1;
const AMF_VARIANT_INT64: u32 = 2;
const AMF_VARIANT_RATE: u32 = 7;
const AMF_SURFACE_NV12: u32 = 1;
const AMF_SURFACE_P010: u32 = 10;

// Official AMD AMF SDK enum values (VideoEncoderVCE.h / VideoEncoderHEVC.h / VideoEncoderAV1.h).
const AMF_USAGE_ULTRA_LOW_LATENCY: i64 = 1;
const AMF_AVC_QUALITY_PRESET_SPEED: i64 = 1;
const AMF_HEVC_QUALITY_PRESET_BALANCED: i64 = 5;
const AMF_AVC_HEVC_PICTURE_TYPE_IDR: i64 = 2; // 0=NONE, 1=SKIP, 2=IDR
const AMF_AV1_FORCE_FRAME_TYPE_KEY: i64 = 1;  // 0=NONE, 1=KEY
const AMF_HEVC_HEADER_INSERTION_IDR_ALIGNED: i64 = 2;

// Standard MIT AMD AMF C-API vtable indices (`amfrt64.dll`).
// AMFInterface: Acquire=0, Release=1, QueryInterface=2
const VTBL_AMF_RELEASE: usize = 1;
// AMFFactory: CreateContext=0, CreateComponent=1
const VTBL_FACTORY_CREATE_CONTEXT: usize = 0;
const VTBL_FACTORY_CREATE_COMPONENT: usize = 1;
// AMFPropertyStorage: SetProperty=3..RemoveObserver=12
const VTBL_PROP_SET_PROPERTY: usize = 3;
// AMFContext: Terminate=13, DX9(14..17), InitDX11=18..UnlockDX11=21,
// OpenCL(22..29), OpenGL(30..34), XV(35..38), Gralloc(39..42),
// AllocBuffer=43..CreateSurfaceFromDX9Native=48, CreateSurfaceFromDX11Native=49
const VTBL_CONTEXT_TERMINATE: usize = 13;
const VTBL_CONTEXT_INIT_DX11: usize = 18;
const VTBL_CONTEXT_CREATE_SURFACE_FROM_DX11_NATIVE: usize = 49;
// AMFComponent: AMFPropertyStorageEx(13..16), Init=17, ReInit=18, Terminate=19, Drain=20, Flush=21,
// SubmitInput=22, QueryOutput=23
const VTBL_COMPONENT_INIT: usize = 17;
const VTBL_COMPONENT_TERMINATE: usize = 19;
const VTBL_COMPONENT_SUBMIT_INPUT: usize = 22;
const VTBL_COMPONENT_QUERY_OUTPUT: usize = 23;
// AMFBuffer: AMFData(13..22), SetSize=23, GetSize=24, GetNative=25
const VTBL_BUFFER_GET_SIZE: usize = 24;
const VTBL_BUFFER_GET_NATIVE: usize = 25;

// Standard MIT AMD AMF C-API exports (`amfrt64.dll`).
type AmfQueryVersionFn = unsafe extern "C" fn(version: *mut u64) -> i32;
type AmfInitFn = unsafe extern "C" fn(version: u64, factory: *mut *mut c_void) -> i32;

// Exact 24-byte `AMFVariantStruct` layout on x64 Windows (4-byte enum + 4-byte pad + 16-byte union).
#[repr(C)]
#[derive(Clone, Copy)]
struct AmfVariant {
    ty: u32,
    _pad: u32,
    val_i64: i64,
    _union_tail: u64,
}

impl AmfVariant {
    fn from_bool(v: bool) -> Self {
        Self {
            ty: AMF_VARIANT_BOOL,
            _pad: 0,
            val_i64: i64::from(v),
            _union_tail: 0,
        }
    }

    fn from_i64(v: i64) -> Self {
        Self {
            ty: AMF_VARIANT_INT64,
            _pad: 0,
            val_i64: v,
            _union_tail: 0,
        }
    }

    fn from_rate(num: u32, den: u32) -> Self {
        let packed = u64::from(num) | (u64::from(den) << 32);
        Self {
            ty: AMF_VARIANT_RATE,
            _pad: 0,
            val_i64: packed as i64,
            _union_tail: 0,
        }
    }
}

/// Probe whether the AMD AMF runtime (`amfrt64.dll`) is installed on this Windows host.
pub fn probe_amf_dll_present() -> bool {
    unsafe {
        if let Ok(h) = LoadLibraryW(w!("amfrt64.dll")) {
            let has_init = GetProcAddress(h, PCSTR(b"AMFInit\0".as_ptr())).is_some();
            let _ = FreeLibrary(h);
            return has_init;
        }
    }
    false
}

struct AmfLibrary {
    hmod: HMODULE,
    version: u64,
    factory: *mut c_void,
}

unsafe impl Send for AmfLibrary {}

impl AmfLibrary {
    fn load() -> Result<Self> {
        let hmod = unsafe { LoadLibraryW(w!("amfrt64.dll")) }
            .context("amfrt64.dll not found (AMD GPU driver not installed)")?;
        let query_sym = unsafe { GetProcAddress(hmod, PCSTR(b"AMFQueryVersion\0".as_ptr())) };
        let init_sym = unsafe { GetProcAddress(hmod, PCSTR(b"AMFInit\0".as_ptr())) };
        let (Some(q_ptr), Some(i_ptr)) = (query_sym, init_sym) else {
            unsafe {
                let _ = FreeLibrary(hmod);
            }
            bail!("amfrt64.dll missing AMFQueryVersion / AMFInit exports");
        };
        let query_fn: AmfQueryVersionFn = unsafe { std::mem::transmute(q_ptr) };
        let init_fn: AmfInitFn = unsafe { std::mem::transmute(i_ptr) };

        let mut version: u64 = 0;
        let rc = unsafe { query_fn(&mut version) };
        if rc != AMF_OK || version == 0 {
            unsafe {
                let _ = FreeLibrary(hmod);
            }
            bail!("AMFQueryVersion failed: rc={rc}");
        }

        let mut factory: *mut c_void = null_mut();
        let rc = unsafe { init_fn(version, &mut factory) };
        if rc != AMF_OK || factory.is_null() {
            unsafe {
                let _ = FreeLibrary(hmod);
            }
            bail!("AMFInit failed: rc={rc}");
        }

        Ok(Self {
            hmod,
            version,
            factory,
        })
    }
}

impl Drop for AmfLibrary {
    fn drop(&mut self) {
        unsafe {
            let _ = FreeLibrary(self.hmod);
        }
    }
}

// Helper for calling COM-style C vtable methods on AMF interfaces (pVtbl at offset 0).
#[inline]
unsafe fn vtbl_ptr(obj: *mut c_void) -> *const *const c_void {
    unsafe { *(obj as *const *const *const c_void) }
}

unsafe fn amf_release(obj: *mut c_void) {
    if obj.is_null() {
        return;
    }
    unsafe {
        let f: extern "C" fn(*mut c_void) -> i64 =
            std::mem::transmute(*vtbl_ptr(obj).add(VTBL_AMF_RELEASE));
        let _ = f(obj);
    }
}

unsafe fn amf_set_variant(prop_storage: *mut c_void, name: &str, var: AmfVariant) -> i32 {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let f: extern "C" fn(*mut c_void, *const u16, AmfVariant) -> i32 =
            std::mem::transmute(*vtbl_ptr(prop_storage).add(VTBL_PROP_SET_PROPERTY));
        f(prop_storage, wide.as_ptr(), var)
    }
}

unsafe fn amf_set_property_bool(prop_storage: *mut c_void, name: &str, value: bool) -> i32 {
    unsafe { amf_set_variant(prop_storage, name, AmfVariant::from_bool(value)) }
}

unsafe fn amf_set_property_i64(prop_storage: *mut c_void, name: &str, value: i64) -> i32 {
    unsafe { amf_set_variant(prop_storage, name, AmfVariant::from_i64(value)) }
}

unsafe fn amf_set_property_rate(prop_storage: *mut c_void, name: &str, num: u32, den: u32) -> i32 {
    unsafe { amf_set_variant(prop_storage, name, AmfVariant::from_rate(num, den)) }
}

struct AmfSession {
    device_raw: usize,
    width: u32,
    height: u32,
    context: *mut c_void,
    encoder: *mut c_void,
    csc: D3D11ColorConverter,
}

unsafe impl Send for AmfSession {}

impl Drop for AmfSession {
    fn drop(&mut self) {
        unsafe {
            if !self.encoder.is_null() {
                let term: extern "C" fn(*mut c_void) -> i32 =
                    std::mem::transmute(*vtbl_ptr(self.encoder).add(VTBL_COMPONENT_TERMINATE));
                let _ = term(self.encoder);
                amf_release(self.encoder);
            }
            if !self.context.is_null() {
                let term: extern "C" fn(*mut c_void) -> i32 =
                    std::mem::transmute(*vtbl_ptr(self.context).add(VTBL_CONTEXT_TERMINATE));
                let _ = term(self.context);
                amf_release(self.context);
            }
        }
    }
}

/// Native AMD AMF D3D11 zero-copy low-latency hardware encoder dynamically bound to `amfrt64.dll`.
/// Supports H.264 / HEVC / AV1 with Ultra-Low-Latency usage, B-frames = 0, infinite GOP,
/// periodic Intra Refresh, 4-slice output, and instant online bitrate/FPS reconfiguration.
pub struct AmfD3D11Encoder {
    config: EncoderConfig,
    // Drop `session` (AMF encoder/context COM objects) before `lib` calls `FreeLibrary`.
    session: Option<AmfSession>,
    lib: AmfLibrary,
    pending_pts: VecDeque<u64>,
    pending_encoded: VecDeque<EncodedVideoFrame>,
}

unsafe impl Send for AmfD3D11Encoder {}

impl AmfD3D11Encoder {
    pub fn new(config: EncoderConfig) -> Result<Self> {
        let lib = AmfLibrary::load()?;
        let comp_name = Self::component_name(config.codec)?;
        let comp_w: Vec<u16> = comp_name.encode_utf16().chain(std::iter::once(0)).collect();

        // Probe whether this GPU actually supports the requested codec component
        // up front so `create_encoder_with_preference` can fall back cleanly to MFT.
        unsafe {
            let mut probe_ctx: *mut c_void = null_mut();
            let create_ctx: extern "C" fn(*mut c_void, *mut *mut c_void) -> i32 =
                std::mem::transmute(*vtbl_ptr(lib.factory).add(VTBL_FACTORY_CREATE_CONTEXT));
            let rc_ctx = create_ctx(lib.factory, &mut probe_ctx);
            if rc_ctx != AMF_OK || probe_ctx.is_null() {
                bail!("AMFFactory::CreateContext failed during probe: rc={rc_ctx}");
            }
            let init_dx11: extern "C" fn(*mut c_void, *mut c_void, u32) -> i32 =
                std::mem::transmute(*vtbl_ptr(probe_ctx).add(VTBL_CONTEXT_INIT_DX11));
            let rc_dx11 = init_dx11(probe_ctx, null_mut(), 0);
            let mut probe_comp: *mut c_void = null_mut();
            let rc_comp = if rc_dx11 == AMF_OK {
                let create_comp: extern "C" fn(
                    *mut c_void,
                    *mut c_void,
                    *const u16,
                    *mut *mut c_void,
                ) -> i32 =
                    std::mem::transmute(*vtbl_ptr(lib.factory).add(VTBL_FACTORY_CREATE_COMPONENT));
                create_comp(lib.factory, probe_ctx, comp_w.as_ptr(), &mut probe_comp)
            } else {
                rc_dx11
            };
            if !probe_comp.is_null() {
                let term: extern "C" fn(*mut c_void) -> i32 =
                    std::mem::transmute(*vtbl_ptr(probe_comp).add(VTBL_COMPONENT_TERMINATE));
                let _ = term(probe_comp);
                amf_release(probe_comp);
            }
            let term_ctx: extern "C" fn(*mut c_void) -> i32 =
                std::mem::transmute(*vtbl_ptr(probe_ctx).add(VTBL_CONTEXT_TERMINATE));
            let _ = term_ctx(probe_ctx);
            amf_release(probe_ctx);
            if rc_comp != AMF_OK {
                bail!("AMD AMF component {comp_name} unavailable on GPU: rc={rc_comp}");
            }
        }

        info!(
            "AMD AMF runtime loaded (ver=0x{:x}, component={comp_name}) for {:?} {}x{}@{}fps",
            lib.version, config.codec, config.width, config.height, config.fps
        );
        Ok(Self {
            config,
            lib,
            session: None,
            pending_pts: VecDeque::new(),
            pending_encoded: VecDeque::new(),
        })
    }

    fn component_name(codec: VideoCodec) -> Result<&'static str> {
        match codec {
            VideoCodec::H264 => Ok("AMFVideoEncoderVCE_AVC"),
            VideoCodec::Hevc => Ok("AMFVideoEncoderHW_HEVC"),
            VideoCodec::Av1 => Ok("AMFVideoEncoderHW_AV1"),
            other => bail!("AMD AMF does not support hardware encoding for {other:?}"),
        }
    }

    fn ensure_session(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        target_w: u32,
        target_h: u32,
    ) -> Result<()> {
        let aligned_w = ((target_w.max(2)) + 1) & !1;
        let aligned_h = ((target_h.max(2)) + 1) & !1;
        let dev_raw = device.as_raw() as usize;
        if let Some(sess) = self.session.as_ref() {
            if sess.device_raw == dev_raw && sess.width == aligned_w && sess.height == aligned_h {
                return Ok(());
            }
        }
        self.session = None;
        self.pending_pts.clear();
        self.pending_encoded.clear();

        let comp_name = Self::component_name(self.config.codec)?;
        let comp_w: Vec<u16> = comp_name.encode_utf16().chain(std::iter::once(0)).collect();

        // AMFFactory::CreateContext (vtbl idx 0) & CreateComponent (vtbl idx 1)
        let mut amf_ctx: *mut c_void = null_mut();
        let rc = unsafe {
            let create_ctx: extern "C" fn(*mut c_void, *mut *mut c_void) -> i32 =
                std::mem::transmute(*vtbl_ptr(self.lib.factory).add(VTBL_FACTORY_CREATE_CONTEXT));
            create_ctx(self.lib.factory, &mut amf_ctx)
        };
        if rc != AMF_OK || amf_ctx.is_null() {
            bail!("AMFFactory::CreateContext failed: rc={rc}");
        }

        let rc_dx11 = unsafe {
            let init_dx11: extern "C" fn(*mut c_void, *mut c_void, u32) -> i32 =
                std::mem::transmute(*vtbl_ptr(amf_ctx).add(VTBL_CONTEXT_INIT_DX11));
            init_dx11(amf_ctx, device.as_raw(), 0)
        };
        if rc_dx11 != AMF_OK {
            unsafe {
                let term: extern "C" fn(*mut c_void) -> i32 =
                    std::mem::transmute(*vtbl_ptr(amf_ctx).add(VTBL_CONTEXT_TERMINATE));
                let _ = term(amf_ctx);
                amf_release(amf_ctx);
            }
            bail!("AMFContext::InitDX11 failed: rc={rc_dx11}");
        }

        let mut encoder: *mut c_void = null_mut();
        let rc_comp = unsafe {
            let create_comp: extern "C" fn(*mut c_void, *mut c_void, *const u16, *mut *mut c_void) -> i32 =
                std::mem::transmute(*vtbl_ptr(self.lib.factory).add(VTBL_FACTORY_CREATE_COMPONENT));
            create_comp(self.lib.factory, amf_ctx, comp_w.as_ptr(), &mut encoder)
        };
        if rc_comp != AMF_OK || encoder.is_null() {
            unsafe {
                let term: extern "C" fn(*mut c_void) -> i32 =
                    std::mem::transmute(*vtbl_ptr(amf_ctx).add(VTBL_CONTEXT_TERMINATE));
                let _ = term(amf_ctx);
                amf_release(amf_ctx);
            }
            bail!("AMFFactory::CreateComponent({comp_name}) failed: rc={rc_comp}");
        }

        let (prefix, csc_fmt, amf_fmt) = match self.config.codec {
            VideoCodec::H264 => ("", CscOutputFormat::Nv12, AMF_SURFACE_NV12),
            VideoCodec::Hevc => {
                if self.config.hdr {
                    ("Hevc", CscOutputFormat::P010, AMF_SURFACE_P010)
                } else {
                    ("Hevc", CscOutputFormat::Nv12, AMF_SURFACE_NV12)
                }
            }
            VideoCodec::Av1 => ("Av1", CscOutputFormat::Nv12, AMF_SURFACE_NV12),
            _ => unreachable!(),
        };

        unsafe {
            // Ultra-Low-Latency usage (=1), infinite GOP, header repetition on IDR, 4 slices.
            let _ = amf_set_property_i64(
                encoder,
                &format!("{prefix}Usage"),
                AMF_USAGE_ULTRA_LOW_LATENCY,
            );
            let target_bps = i64::from(self.config.bitrate_kbps) * 1000;
            let _ = amf_set_property_i64(encoder, &format!("{prefix}TargetBitrate"), target_bps);
            let _ = amf_set_property_i64(
                encoder,
                &format!("{prefix}PeakBitrate"),
                target_bps.saturating_add(target_bps / 2),
            );
            let _ = amf_set_property_rate(
                encoder,
                &format!("{prefix}FrameRate"),
                self.config.fps.max(1),
                1,
            );
            let _ = amf_set_property_bool(
                encoder,
                &format!("{prefix}RateControlSkipFrameEnable"),
                false,
            );
            let _ = amf_set_property_bool(encoder, "LowLatencyInternal", true);
            let _ = amf_set_property_i64(encoder, &format!("{prefix}GOPSize"), 0);

            match self.config.codec {
                VideoCodec::Hevc => {
                    let _ = amf_set_property_i64(encoder, "HevcMaxNumRefFrames", 1);
                    let _ = amf_set_property_i64(encoder, "HevcOutputMode", 0);
                    let _ = amf_set_property_i64(
                        encoder,
                        "HevcQualityPreset",
                        AMF_HEVC_QUALITY_PRESET_BALANCED,
                    );
                    let _ = amf_set_property_i64(
                        encoder,
                        "HevcHeaderInsertionMode",
                        AMF_HEVC_HEADER_INSERTION_IDR_ALIGNED,
                    );
                    let _ = amf_set_property_i64(encoder, "HevcGOPSPerIDR", 0);
                    let _ = amf_set_property_bool(encoder, "HevcInputFullRangeColor", true);
                    let _ = amf_set_property_i64(encoder, "HevcNominalRange", 1);
                }
                VideoCodec::H264 => {
                    let _ = amf_set_property_i64(encoder, "MaxNumRefFrames", 1);
                    let _ = amf_set_property_i64(encoder, "OutputMode", 0);
                    let _ = amf_set_property_i64(
                        encoder,
                        "QualityPreset",
                        AMF_AVC_QUALITY_PRESET_SPEED,
                    );
                    let _ = amf_set_property_i64(encoder, "BPicturesPattern", 0);
                    let _ = amf_set_property_bool(encoder, "InputFullRangeColor", true);
                    let _ = amf_set_property_bool(encoder, "FullRangeColor", true);
                }
                _ => {}
            }

            // Temporarily disabled for AMD HEVC/H264: intra-refresh CTB slots and multi-slice
            // on Polaris/RDNA AMF cause reference-block corruption (moving green blocks) on NVDEC.
            // if self.config.intra_refresh {
            //     let ir_prop = match self.config.codec {
            //         VideoCodec::Hevc => "HevcIntraRefreshCTBsNumberPerSlot",
            //         _ => "IntraRefreshMBsNumberPerSlot",
            //     };
            //     let _ = amf_set_property_i64(encoder, ir_prop, 45);
            // }
            // if self.config.slices > 1 {
            //     let _ = amf_set_property_i64(
            //         encoder,
            //         &format!("{prefix}SlicesPerFrame"),
            //         i64::from(self.config.slices),
            //     );
            // }
            let _ = amf_set_property_i64(encoder, &format!("{prefix}SlicesPerFrame"), 1);

            let init_fn: extern "C" fn(*mut c_void, u32, i32, i32) -> i32 =
                std::mem::transmute(*vtbl_ptr(encoder).add(VTBL_COMPONENT_INIT));
            let rc_init = init_fn(encoder, amf_fmt, aligned_w as i32, aligned_h as i32);
            if rc_init != AMF_OK {
                amf_release(encoder);
                let term: extern "C" fn(*mut c_void) -> i32 =
                    std::mem::transmute(*vtbl_ptr(amf_ctx).add(VTBL_CONTEXT_TERMINATE));
                let _ = term(amf_ctx);
                amf_release(amf_ctx);
                bail!("AMFComponent::Init failed: rc={rc_init}");
            }
        }

        let csc = D3D11ColorConverter::new_with_format(
            device.clone(),
            context.clone(),
            aligned_w,
            aligned_h,
            csc_fmt,
        )?;
        debug!(
            "AMD AMF D3D11 session ready: {:?} {}x{}@{}fps {}kbps",
            self.config.codec, aligned_w, aligned_h, self.config.fps, self.config.bitrate_kbps
        );
        self.session = Some(AmfSession {
            device_raw: dev_raw,
            width: aligned_w,
            height: aligned_h,
            context: amf_ctx,
            encoder,
            csc,
        });
        Ok(())
    }
}

impl VideoEncoder for AmfD3D11Encoder {
    fn backend_name(&self) -> &'static str {
        "windows-amf-d3d11"
    }

    fn encode(&mut self, frame: &CapturedFrame, force_idr: bool) -> Result<Option<EncodedVideoFrame>> {
        let CapturedFrame::D3D11(d3d) = frame else {
            bail!("AmfD3D11Encoder requires D3D11 CapturedFrame");
        };
        let (target_w, target_h) = if matches!(
            d3d.rotation,
            CaptureRotation::Rotate90 | CaptureRotation::Rotate270
        ) && self.config.width == d3d.width
            && self.config.height == d3d.height
        {
            (d3d.height, d3d.width)
        } else {
            (self.config.width, self.config.height)
        };

        self.ensure_session(&d3d.device, &d3d.context, target_w, target_h)?;
        let sess = self.session.as_mut().unwrap();
        let (yuv_tex, convert_us) =
            sess.csc
                .convert(&d3d.texture, d3d.format, d3d.rotation, target_w, target_h)?;

        // Wrap D3D11 texture zero-copy into AMFSurface via AMFContext::CreateSurfaceFromDX11Native
        let mut surface: *mut c_void = null_mut();
        let rc_wrap = unsafe {
            let wrap_fn: extern "C" fn(*mut c_void, *mut c_void, *mut *mut c_void, *mut c_void) -> i32 =
                std::mem::transmute(
                    *vtbl_ptr(sess.context).add(VTBL_CONTEXT_CREATE_SURFACE_FROM_DX11_NATIVE),
                );
            wrap_fn(sess.context, yuv_tex.as_raw(), &mut surface, null_mut())
        };
        if rc_wrap != AMF_OK || surface.is_null() {
            bail!("AMFContext::CreateSurfaceFromDX11Native failed: rc={rc_wrap}");
        }

        if force_idr {
            unsafe {
                match self.config.codec {
                    VideoCodec::Hevc => {
                        let _ = amf_set_property_i64(
                            surface,
                            "HevcForcePictureType",
                            AMF_AVC_HEVC_PICTURE_TYPE_IDR,
                        );
                        let _ = amf_set_property_bool(surface, "HevcInsertHeader", true);
                    }
                    VideoCodec::Av1 => {
                        let _ = amf_set_property_i64(
                            surface,
                            "Av1ForceFrameType",
                            AMF_AV1_FORCE_FRAME_TYPE_KEY,
                        );
                    }
                    _ => {
                        let _ = amf_set_property_i64(
                            surface,
                            "ForcePictureType",
                            AMF_AVC_HEVC_PICTURE_TYPE_IDR,
                        );
                        let _ = amf_set_property_bool(surface, "InsertSPS", true);
                        let _ = amf_set_property_bool(surface, "InsertPPS", true);
                    }
                }
            }
        }

        let encoder_ptr = self.session.as_ref().unwrap().encoder;
        let codec = self.config.codec;
        drain_amf_outputs(
            encoder_ptr,
            codec,
            &mut self.pending_pts,
            &mut self.pending_encoded,
            d3d.pts_us,
            0,
            false,
            0,
        )?;

        let mut rc_sub = unsafe {
            let submit: extern "C" fn(*mut c_void, *mut c_void) -> i32 =
                std::mem::transmute(*vtbl_ptr(encoder_ptr).add(VTBL_COMPONENT_SUBMIT_INPUT));
            submit(encoder_ptr, surface)
        };
        if rc_sub == AMF_INPUT_FULL {
            // Drain pending completed outputs without dropping frames before retrying submission.
            drain_amf_outputs(
                encoder_ptr,
                codec,
                &mut self.pending_pts,
                &mut self.pending_encoded,
                d3d.pts_us,
                0,
                false,
                4,
            )?;
            rc_sub = unsafe {
                let submit: extern "C" fn(*mut c_void, *mut c_void) -> i32 =
                    std::mem::transmute(*vtbl_ptr(encoder_ptr).add(VTBL_COMPONENT_SUBMIT_INPUT));
                submit(encoder_ptr, surface)
            };
        }
        unsafe { amf_release(surface) };
        if rc_sub != AMF_OK && rc_sub != AMF_REPEAT {
            bail!("AMFComponent::SubmitInput failed: rc={rc_sub}");
        }
        self.pending_pts.push_back(d3d.pts_us);

        let poll_attempts = if force_idr { 30 } else { 4 };
        drain_amf_outputs(
            encoder_ptr,
            codec,
            &mut self.pending_pts,
            &mut self.pending_encoded,
            d3d.pts_us,
            convert_us,
            force_idr,
            poll_attempts,
        )?;
        Ok(self.pending_encoded.pop_front())
    }

    fn drain_pending_encoded(&mut self) -> Option<EncodedVideoFrame> {
        if self.pending_encoded.is_empty() {
            if let Some(sess) = self.session.as_ref() {
                let _ = drain_amf_outputs(
                    sess.encoder,
                    self.config.codec,
                    &mut self.pending_pts,
                    &mut self.pending_encoded,
                    0,
                    0,
                    false,
                    0,
                );
            }
        }
        self.pending_encoded.pop_front()
    }

    fn has_in_flight(&self) -> bool {
        !self.pending_pts.is_empty() || !self.pending_encoded.is_empty()
    }

    fn reconfigure(&mut self, bitrate_kbps: u32, fps: u32) -> Result<()> {
        self.config.bitrate_kbps = bitrate_kbps;
        self.config.fps = fps.max(1);
        if let Some(sess) = self.session.as_ref() {
            let prefix = match self.config.codec {
                VideoCodec::Hevc => "Hevc",
                VideoCodec::Av1 => "Av1",
                _ => "",
            };
            unsafe {
                let _ = amf_set_property_i64(
                    sess.encoder,
                    &format!("{prefix}TargetBitrate"),
                    i64::from(bitrate_kbps) * 1000,
                );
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
        self.config.width = width;
        self.config.height = height;
        self.config.fps = fps.max(1);
        self.config.bitrate_kbps = bitrate_kbps;
        self.session = None;
        self.pending_pts.clear();
        self.pending_encoded.clear();
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn drain_amf_outputs(
    encoder: *mut c_void,
    codec: VideoCodec,
    pending_pts: &mut VecDeque<u64>,
    pending_encoded: &mut VecDeque<EncodedVideoFrame>,
    fallback_pts_us: u64,
    convert_us: u32,
    force_idr: bool,
    wait_attempts: u32,
) -> Result<()> {
    let mut waits = 0u32;
    loop {
        let mut out_data: *mut c_void = null_mut();
        let rc_out = unsafe {
            let query: extern "C" fn(*mut c_void, *mut *mut c_void) -> i32 =
                std::mem::transmute(*vtbl_ptr(encoder).add(VTBL_COMPONENT_QUERY_OUTPUT));
            query(encoder, &mut out_data)
        };
        if rc_out == AMF_OK && !out_data.is_null() {
            let bytes = unsafe {
                let get_native: extern "C" fn(*mut c_void) -> *const u8 =
                    std::mem::transmute(*vtbl_ptr(out_data).add(VTBL_BUFFER_GET_NATIVE));
                let get_size: extern "C" fn(*mut c_void) -> usize =
                    std::mem::transmute(*vtbl_ptr(out_data).add(VTBL_BUFFER_GET_SIZE));
                let ptr = get_native(out_data);
                let len = get_size(out_data);
                let v = if !ptr.is_null() && len > 0 {
                    std::slice::from_raw_parts(ptr, len).to_vec()
                } else {
                    Vec::new()
                };
                amf_release(out_data);
                v
            };
            let pts_us = pending_pts.pop_front().unwrap_or(fallback_pts_us);
            if !bytes.is_empty() {
                let is_keyframe = match codec {
                    VideoCodec::H264 | VideoCodec::Hevc => {
                        crate::annex_b_contains_idr(codec, &bytes)
                    }
                    _ => force_idr,
                };
                pending_encoded.push_back(EncodedVideoFrame {
                    codec,
                    pts_us,
                    is_keyframe,
                    convert_us,
                    data: bytes,
                });
            }
            continue;
        }
        if rc_out == AMF_REPEAT {
            if pending_encoded.is_empty() && waits < wait_attempts {
                waits += 1;
                std::thread::sleep(std::time::Duration::from_millis(1));
                continue;
            }
            break;
        }
        if rc_out == AMF_EOF {
            break;
        }
        bail!("AMFComponent::QueryOutput failed: rc={rc_out}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxdesk_capture::{CapturePixelFormat, D3D11CapturedFrame};
    use fluxdesk_proto::ChromaSubsampling;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
        D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice,
        ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

    #[test]
    fn amf_d3d11_encodes_live_rgba_frame_when_runtime_present() {
        if !probe_amf_dll_present() {
            return;
        }
        let width = 320u32;
        let height = 240u32;
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .expect("create hardware D3D11 device for AMF test");
        }
        let device = device.expect("D3D11 device");
        let context = context.expect("D3D11 context");

        let pixels = vec![0x7fu8; (width * height * 4) as usize];
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init_data = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr() as *const _,
            SysMemPitch: width * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe {
            device
                .CreateTexture2D(&desc, Some(&init_data), Some(&mut tex))
                .expect("create BGRA test texture");
        }
        let tex = tex.expect("BGRA texture");

        for codec in [VideoCodec::H264, VideoCodec::Hevc] {
            let mut enc = AmfD3D11Encoder::new(EncoderConfig {
                codec,
                width,
                height,
                fps: 60,
                bitrate_kbps: 2000,
                hdr: false,
                chroma: ChromaSubsampling::Yuv420,
                intra_refresh: true,
                slices: 4,
            })
            .expect("create AmfD3D11Encoder");

            let mut encoded = None;
            for i in 0..5 {
                let frame = CapturedFrame::D3D11(D3D11CapturedFrame {
                    device: device.clone(),
                    context: context.clone(),
                    texture: tex.clone(),
                    width,
                    height,
                    format: CapturePixelFormat::Bgra8Unorm,
                    rotation: CaptureRotation::Identity,
                    pts_us: (i as u64) * 16_666,
                    dirty_rect_count: 1,
                });
                if let Some(pkt) = enc.encode(&frame, i == 0).expect("AMF encode frame") {
                    encoded = Some(pkt);
                    break;
                }
            }
            let pkt = encoded.expect("AMF must output an encoded bitstream packet");
            assert!(pkt.is_keyframe, "AMF initial frame must be an IDR keyframe");
            assert!(
                pkt.data.starts_with(&[0, 0, 0, 1]) || pkt.data.starts_with(&[0, 0, 1]),
                "unexpected {:?} Annex-B start code: {:02x?}",
                codec,
                &pkt.data[..pkt.data.len().min(16)]
            );
        }
    }
}
