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
const AMF_REPEAT: i32 = 1;
const AMF_VARIANT_INT64: u32 = 2;
const AMF_SURFACE_NV12: u32 = 1;
const AMF_SURFACE_P010: u32 = 10;

// Standard MIT AMD AMF C-API vtable entrypoints (`amfrt64.dll`).
type AmfQueryVersionFn = unsafe extern "C" fn(version: *mut u64) -> i32;
type AmfInitFn = unsafe extern "C" fn(version: u64, factory: *mut *mut c_void) -> i32;

#[repr(C)]
#[derive(Clone, Copy)]
struct AmfVariant {
    ty: u32,
    _pad: u32,
    val_i64: i64,
    _extra: [u64; 2],
}

impl AmfVariant {
    fn from_i64(v: i64) -> Self {
        Self {
            ty: AMF_VARIANT_INT64,
            _pad: 0,
            val_i64: v,
            _extra: [0; 2],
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
        let f: extern "C" fn(*mut c_void) -> i64 = std::mem::transmute(*vtbl_ptr(obj).add(1));
        let _ = f(obj);
    }
}

unsafe fn amf_set_property_i64(prop_storage: *mut c_void, name: &str, value: i64) -> i32 {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let var = AmfVariant::from_i64(value);
    unsafe {
        // AMFPropertyStorage::SetProperty is at vtable index 3 (Acquire=0, Release=1, QueryInterface=2, SetProperty=3)
        let f: extern "C" fn(*mut c_void, *const u16, AmfVariant) -> i32 =
            std::mem::transmute(*vtbl_ptr(prop_storage).add(3));
        f(prop_storage, wide.as_ptr(), var)
    }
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
                amf_release(self.encoder);
            }
            if !self.context.is_null() {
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
    lib: AmfLibrary,
    session: Option<AmfSession>,
}

unsafe impl Send for AmfD3D11Encoder {}

impl AmfD3D11Encoder {
    pub fn new(config: EncoderConfig) -> Result<Self> {
        let lib = AmfLibrary::load()?;
        info!(
            "AMD AMF runtime loaded (ver=0x{:x}) for {:?} {}x{}@{}fps",
            lib.version, config.codec, config.width, config.height, config.fps
        );
        Ok(Self {
            config,
            lib,
            session: None,
        })
    }

    fn component_name(codec: VideoCodec) -> Result<&'static str> {
        match codec {
            VideoCodec::H264 => Ok("AMFVideoEncoderVCE_AVC"),
            VideoCodec::Hevc => Ok("AMFVideoEncoder_HEVC"),
            VideoCodec::Av1 => Ok("AMFVideoEncoder_AV1"),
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

        let comp_name = Self::component_name(self.config.codec)?;
        let comp_w: Vec<u16> = comp_name.encode_utf16().chain(std::iter::once(0)).collect();

        // AMFFactory::CreateContext (vtbl idx 0) & CreateComponent (vtbl idx 1)
        let mut amf_ctx: *mut c_void = null_mut();
        let rc = unsafe {
            let create_ctx: extern "C" fn(*mut c_void, *mut *mut c_void) -> i32 =
                std::mem::transmute(*vtbl_ptr(self.lib.factory).add(0));
            create_ctx(self.lib.factory, &mut amf_ctx)
        };
        if rc != AMF_OK || amf_ctx.is_null() {
            bail!("AMFFactory::CreateContext failed: rc={rc}");
        }

        // AMFContext::InitDX11 (vtbl idx 17 in AMF 1.4.x)
        let rc_dx11 = unsafe {
            let init_dx11: extern "C" fn(*mut c_void, *mut c_void, u32) -> i32 =
                std::mem::transmute(*vtbl_ptr(amf_ctx).add(17));
            init_dx11(amf_ctx, device.as_raw(), 0)
        };
        if rc_dx11 != AMF_OK {
            unsafe { amf_release(amf_ctx) };
            bail!("AMFContext::InitDX11 failed: rc={rc_dx11}");
        }

        let mut encoder: *mut c_void = null_mut();
        let rc_comp = unsafe {
            let create_comp: extern "C" fn(*mut c_void, *mut c_void, *const u16, *mut *mut c_void) -> i32 =
                std::mem::transmute(*vtbl_ptr(self.lib.factory).add(1));
            create_comp(self.lib.factory, amf_ctx, comp_w.as_ptr(), &mut encoder)
        };
        if rc_comp != AMF_OK || encoder.is_null() {
            unsafe { amf_release(amf_ctx) };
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
            // Ultra Low Latency usage, B-frames = 0, infinite GOP, Intra Refresh, 4 slices
            let _ = amf_set_property_i64(encoder, &format!("{prefix}Usage"), 2); // ULTRA_LOW_LATENCY
            let _ = amf_set_property_i64(encoder, &format!("{prefix}QualityPreset"), 1); // SPEED
            let _ = amf_set_property_i64(
                encoder,
                &format!("{prefix}TargetBitrate"),
                i64::from(self.config.bitrate_kbps) * 1000,
            );
            let _ = amf_set_property_i64(encoder, &format!("{prefix}BPicturesPattern"), 0);
            let _ = amf_set_property_i64(encoder, &format!("{prefix}GOPSize"), 0);
            let _ = amf_set_property_i64(encoder, &format!("{prefix}FullRangeColor"), 1);
            if self.config.intra_refresh {
                let _ = amf_set_property_i64(encoder, &format!("{prefix}IntraRefreshMBsNumberPerSlot"), 45);
            }
            if self.config.slices > 1 {
                let _ = amf_set_property_i64(
                    encoder,
                    &format!("{prefix}SlicesPerFrame"),
                    i64::from(self.config.slices),
                );
            }

            // AMFComponent::Init(format, width, height) at vtbl idx 16
            let init_fn: extern "C" fn(*mut c_void, u32, i32, i32) -> i32 =
                std::mem::transmute(*vtbl_ptr(encoder).add(16));
            let rc_init = init_fn(encoder, amf_fmt, aligned_w as i32, aligned_h as i32);
            if rc_init != AMF_OK {
                amf_release(encoder);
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

        // Wrap D3D11 texture zero-copy into AMFSurface via AMFContext::CreateSurfaceFromDX11Native (vtbl idx 22)
        let mut surface: *mut c_void = null_mut();
        let rc_wrap = unsafe {
            let wrap_fn: extern "C" fn(*mut c_void, *mut c_void, *mut *mut c_void, *mut c_void) -> i32 =
                std::mem::transmute(*vtbl_ptr(sess.context).add(22));
            wrap_fn(sess.context, yuv_tex.as_raw(), &mut surface, null_mut())
        };
        if rc_wrap != AMF_OK || surface.is_null() {
            bail!("AMFContext::CreateSurfaceFromDX11Native failed: rc={rc_wrap}");
        }

        if force_idr {
            let prop = match self.config.codec {
                VideoCodec::Hevc => "HevcForcePictureType",
                VideoCodec::Av1 => "Av1ForceFrameType",
                _ => "ForcePictureType",
            };
            unsafe {
                let _ = amf_set_property_i64(surface, prop, 1); // IDR
            }
        }

        // AMFComponent::SubmitInput (vtbl idx 23) & QueryOutput (vtbl idx 24)
        let rc_sub = unsafe {
            let submit: extern "C" fn(*mut c_void, *mut c_void) -> i32 =
                std::mem::transmute(*vtbl_ptr(sess.encoder).add(23));
            submit(sess.encoder, surface)
        };
        unsafe { amf_release(surface) };
        if rc_sub != AMF_OK && rc_sub != AMF_REPEAT {
            bail!("AMFComponent::SubmitInput failed: rc={rc_sub}");
        }

        let mut out_data: *mut c_void = null_mut();
        let rc_out = unsafe {
            let query: extern "C" fn(*mut c_void, *mut *mut c_void) -> i32 =
                std::mem::transmute(*vtbl_ptr(sess.encoder).add(24));
            query(sess.encoder, &mut out_data)
        };
        if rc_out != AMF_OK || out_data.is_null() {
            return Ok(None);
        }

        // AMFBuffer::GetNative (vtbl idx 19) & GetSize (vtbl idx 20)
        let bytes = unsafe {
            let get_native: extern "C" fn(*mut c_void) -> *const u8 =
                std::mem::transmute(*vtbl_ptr(out_data).add(19));
            let get_size: extern "C" fn(*mut c_void) -> usize =
                std::mem::transmute(*vtbl_ptr(out_data).add(20));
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

        if bytes.is_empty() {
            return Ok(None);
        }
        Ok(Some(EncodedVideoFrame {
            codec: self.config.codec,
            pts_us: d3d.pts_us,
            is_keyframe: force_idr,
            convert_us,
            data: bytes,
        }))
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
        Ok(())
    }
}
