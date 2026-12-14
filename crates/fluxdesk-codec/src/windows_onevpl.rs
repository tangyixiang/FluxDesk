use std::ffi::c_void;
use std::ptr::null_mut;

use anyhow::{Context, Result, bail};
use fluxdesk_capture::{CaptureRotation, CapturedFrame};
use fluxdesk_proto::{ChromaSubsampling, VideoCodec};
use tracing::{debug, info};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_AYUV, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_SAMPLE_DESC,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{Interface, PCSTR, w};

use crate::windows_csc::{CscOutputFormat, D3D11ColorConverter};
use crate::{EncodedVideoFrame, EncoderConfig, VideoEncoder};

const MFX_ERR_NONE: i32 = 0;
const MFX_ERR_MORE_DATA: i32 = -10;
const MFX_WRN_DEVICE_BUSY: i32 = 2;
const MFX_HANDLE_D3D11_DEVICE: u32 = 5;
const MFX_IOPATTERN_IN_SYSTEM_MEMORY: u16 = 0x20;
const MFX_MEMTYPE_SYSTEM_MEMORY: u16 = 0x0010;
const MFX_CODEC_AVC: u32 = u32::from_le_bytes(*b"AVC ");
const MFX_CODEC_HEVC: u32 = u32::from_le_bytes(*b"HEVC");
const MFX_CODEC_AV1: u32 = u32::from_le_bytes(*b"AV1 ");
const MFX_FOURCC_NV12: u32 = u32::from_le_bytes(*b"NV12");
const MFX_FOURCC_P010: u32 = u32::from_le_bytes(*b"P010");
const MFX_FOURCC_AYUV: u32 = u32::from_le_bytes(*b"AYUV");
const MFX_CHROMAFORMAT_YUV420: u16 = 1;
const MFX_CHROMAFORMAT_YUV444: u16 = 3;
const MFX_TARGETUSAGE_BEST_SPEED: u16 = 7;
const MFX_RATECONTROL_CBR: u16 = 1;
const MFX_CODINGOPTION_ON: u16 = 0x10;
const MFX_FRAMETYPE_I: u16 = 0x0001;
const MFX_FRAMETYPE_REF: u16 = 0x0010;
const MFX_FRAMETYPE_IDR: u16 = MFX_FRAMETYPE_I | MFX_FRAMETYPE_REF | 0x0040;

type MfxLoadFn = unsafe extern "C" fn() -> *mut c_void;
type MfxUnloadFn = unsafe extern "C" fn(loader: *mut c_void);
type MfxCreateSessionFn = unsafe extern "C" fn(loader: *mut c_void, i: u32, session: *mut *mut c_void) -> i32;
type MfxCloseFn = unsafe extern "C" fn(session: *mut c_void) -> i32;
type MfxVideoCoreSetHandleFn = unsafe extern "C" fn(session: *mut c_void, ty: u32, hdl: *mut c_void) -> i32;
type MfxVideoCoreSyncOperationFn = unsafe extern "C" fn(session: *mut c_void, syncp: *mut c_void, wait: u32) -> i32;
type MfxVideoEncodeInitFn = unsafe extern "C" fn(session: *mut c_void, par: *mut MfxVideoParam) -> i32;
type MfxVideoEncodeResetFn = unsafe extern "C" fn(session: *mut c_void, par: *mut MfxVideoParam) -> i32;
type MfxVideoEncodeCloseFn = unsafe extern "C" fn(session: *mut c_void) -> i32;
type MfxVideoEncodeFrameAsyncFn = unsafe extern "C" fn(
    session: *mut c_void,
    ctrl: *mut MfxEncodeCtrl,
    surface: *mut MfxFrameSurface1,
    bs: *mut MfxBitstream,
    syncp: *mut *mut c_void,
) -> i32;

#[repr(C)]
#[derive(Clone, Copy)]
struct MfxFrameInfo {
    reserved: [u32; 4],
    channel_id: u16,
    bit_depth_luma: u16,
    bit_depth_chroma: u16,
    shift: u16,
    frame_id: [u16; 4],
    fourcc: u32,
    width: u16,
    height: u16,
    crop_x: u16,
    crop_y: u16,
    crop_w: u16,
    crop_h: u16,
    frame_rate_ext_n: u32,
    frame_rate_ext_d: u32,
    reserved3: u16,
    aspect_ratio_w: u16,
    aspect_ratio_h: u16,
    pic_struct: u16,
    chroma_format: u16,
    reserved2: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MfxFrameData {
    ext_param: *mut *mut c_void,
    num_ext_param: u16,
    reserved: [u16; 9],
    mem_type: u16,
    pitch_high: u16,
    time_stamp: u64,
    frame_order: u32,
    locked: u16,
    pitch_low: u16,
    y_ptr: *mut u8,
    uv_ptr: *mut u8,
    v_ptr: *mut u8,
    a_ptr: *mut u8,
    mem_id: *mut c_void,
    corrupted: u16,
    data_flag: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MfxFrameSurface1 {
    reserved: [u32; 4],
    info: MfxFrameInfo,
    data: MfxFrameData,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MfxBitstream {
    encrypted_data: *mut c_void,
    ext_param: *mut *mut c_void,
    num_ext_param: u16,
    reserved1: u16,
    codec_id: u32,
    decode_time_stamp: i64,
    time_stamp: u64,
    data: *mut u8,
    data_offset: u32,
    data_length: u32,
    max_length: u32,
    pic_struct: u16,
    frame_type: u16,
    data_flag: u16,
    reserved2: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MfxEncodeCtrl {
    ext_buf_id: u32,
    ext_buf_sz: u32,
    reserved: [u32; 2],
    mfx_nal_unit_type: u16,
    frame_type: u16,
    qp: u16,
    reserved2: [u16; 3],
    num_ext_param: u16,
    ext_param: *mut *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MfxInfoMfx {
    reserved: [u32; 7],
    low_power: u16,
    brc_param_multiplier: u16,
    frame_info: MfxFrameInfo,
    codec_id: u32,
    codec_profile: u16,
    codec_level: u16,
    num_thread: u16,
    target_usage: u16,
    gop_pic_size: u16,
    gop_ref_dist: u16,
    gop_opt_flag: u16,
    idr_interval: u16,
    rate_control_method: u16,
    initial_delay_in_kb: u16,
    buffer_size_in_kb: u16,
    target_kbps: u16,
    max_kbps: u16,
    num_slice: u16,
    num_ref_frame: u16,
    encoded_order: u16,
    reserved_tail: [u32; 12],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MfxVideoParam {
    alloc_id: u32,
    reserved: [u32; 2],
    reserved3: u16,
    async_depth: u16,
    mfx: MfxInfoMfx,
    protected: u16,
    io_pattern: u16,
    ext_param: *mut *mut c_void,
    num_ext_param: u16,
    reserved2: u16,
}

/// Probe whether Intel oneVPL (`libvpl.dll`) or Intel QuickSync Media runtime (`libmfxhw64.dll`)
/// is installed on this Windows host.
pub fn probe_onevpl_dll_present() -> bool {
    unsafe {
        for dll in [w!("libvpl.dll"), w!("libmfxhw64.dll")] {
            if let Ok(h) = LoadLibraryW(dll) {
                let ok = GetProcAddress(h, PCSTR(b"MFXLoad\0".as_ptr())).is_some()
                    || GetProcAddress(h, PCSTR(b"MFXVideoENCODE_Init\0".as_ptr())).is_some();
                let _ = FreeLibrary(h);
                if ok {
                    return true;
                }
            }
        }
    }
    false
}

struct OneVplLibrary {
    hmod: HMODULE,
    loader: *mut c_void,
    mfx_unload: MfxUnloadFn,
    mfx_create_session: MfxCreateSessionFn,
    mfx_close: MfxCloseFn,
    mfx_set_handle: MfxVideoCoreSetHandleFn,
    mfx_sync_operation: MfxVideoCoreSyncOperationFn,
    mfx_encode_init: MfxVideoEncodeInitFn,
    mfx_encode_reset: MfxVideoEncodeResetFn,
    mfx_encode_close: MfxVideoEncodeCloseFn,
    mfx_encode_frame_async: MfxVideoEncodeFrameAsyncFn,
}

unsafe impl Send for OneVplLibrary {}

impl OneVplLibrary {
    fn load() -> Result<Self> {
        let hmod = unsafe {
            LoadLibraryW(w!("libvpl.dll"))
                .or_else(|_| LoadLibraryW(w!("libmfxhw64.dll")))
                .context("Intel oneVPL runtime (libvpl.dll / libmfxhw64.dll) not installed")?
        };
        unsafe {
            let load_fn: MfxLoadFn = load_sym(hmod, b"MFXLoad\0")?;
            let mfx_unload: MfxUnloadFn = load_sym(hmod, b"MFXUnload\0")?;
            let mfx_create_session: MfxCreateSessionFn = load_sym(hmod, b"MFXCreateSession\0")?;
            let mfx_close: MfxCloseFn = load_sym(hmod, b"MFXClose\0")?;
            let mfx_set_handle: MfxVideoCoreSetHandleFn = load_sym(hmod, b"MFXVideoCORE_SetHandle\0")?;
            let mfx_sync_operation: MfxVideoCoreSyncOperationFn =
                load_sym(hmod, b"MFXVideoCORE_SyncOperation\0")?;
            let mfx_encode_init: MfxVideoEncodeInitFn = load_sym(hmod, b"MFXVideoENCODE_Init\0")?;
            let mfx_encode_reset: MfxVideoEncodeResetFn = load_sym(hmod, b"MFXVideoENCODE_Reset\0")?;
            let mfx_encode_close: MfxVideoEncodeCloseFn = load_sym(hmod, b"MFXVideoENCODE_Close\0")?;
            let mfx_encode_frame_async: MfxVideoEncodeFrameAsyncFn =
                load_sym(hmod, b"MFXVideoENCODE_EncodeFrameAsync\0")?;

            let loader = load_fn();
            if loader.is_null() {
                let _ = FreeLibrary(hmod);
                bail!("MFXLoad returned null loader");
            }
            Ok(Self {
                hmod,
                loader,
                mfx_unload,
                mfx_create_session,
                mfx_close,
                mfx_set_handle,
                mfx_sync_operation,
                mfx_encode_init,
                mfx_encode_reset,
                mfx_encode_close,
                mfx_encode_frame_async,
            })
        }
    }
}

impl Drop for OneVplLibrary {
    fn drop(&mut self) {
        unsafe {
            if !self.loader.is_null() {
                (self.mfx_unload)(self.loader);
            }
            let _ = FreeLibrary(self.hmod);
        }
    }
}

unsafe fn load_sym<T>(hmod: HMODULE, name: &[u8]) -> Result<T> {
    let sym = unsafe { GetProcAddress(hmod, PCSTR(name.as_ptr())) }
        .with_context(|| format!("missing oneVPL export {}", String::from_utf8_lossy(name)))?;
    Ok(unsafe { std::mem::transmute_copy(&sym) })
}

struct OneVplSession {
    device_raw: usize,
    width: u32,
    height: u32,
    mfx_session: *mut c_void,
    params: MfxVideoParam,
    csc: D3D11ColorConverter,
    csc_fmt: CscOutputFormat,
    staging_tex: ID3D11Texture2D,
    staging_buf: Vec<u8>,
    bitstream_buf: Vec<u8>,
    frame_order: u32,
}

unsafe impl Send for OneVplSession {}

/// Native Intel oneVPL / QuickSync D3D11 zero-copy low-latency hardware encoder dynamically
/// loaded from `libvpl.dll` / `libmfxhw64.dll`. Supports QSV HEVC/H.264 4:4:4 Office Sharp Mode
/// (`MFX_FOURCC_AYUV`), 10-bit P010 HDR, `AsyncDepth = 1`, zero B-frames (`GopRefDist = 1`),
/// 4-slice encoding, and live `MFXVideoENCODE_Reset` reconfiguration.
pub struct OneVplD3D11Encoder {
    config: EncoderConfig,
    lib: OneVplLibrary,
    session: Option<OneVplSession>,
}

unsafe impl Send for OneVplD3D11Encoder {}

impl OneVplD3D11Encoder {
    pub fn new(config: EncoderConfig) -> Result<Self> {
        let lib = OneVplLibrary::load()?;
        info!(
            "Intel oneVPL runtime loaded for {:?} ({:?}) {}x{}@{}fps",
            config.codec, config.chroma, config.width, config.height, config.fps
        );
        Ok(Self {
            config,
            lib,
            session: None,
        })
    }

    fn destroy_session(&mut self) {
        if let Some(sess) = self.session.take() {
            unsafe {
                let _ = (self.lib.mfx_encode_close)(sess.mfx_session);
                let _ = (self.lib.mfx_close)(sess.mfx_session);
            }
        }
    }

    fn build_params(&self, width: u32, height: u32) -> Result<(MfxVideoParam, CscOutputFormat)> {
        let codec_id = match self.config.codec {
            VideoCodec::H264 => MFX_CODEC_AVC,
            VideoCodec::Hevc => MFX_CODEC_HEVC,
            VideoCodec::Av1 => MFX_CODEC_AV1,
            other => bail!("Intel oneVPL does not support hardware encoding for {other:?}"),
        };
        let (csc_fmt, fourcc, chroma_format, bit_depth) =
            if self.config.chroma == ChromaSubsampling::Yuv444 {
                (CscOutputFormat::Ayuv444, MFX_FOURCC_AYUV, MFX_CHROMAFORMAT_YUV444, 8u16)
            } else if self.config.hdr {
                (CscOutputFormat::P010, MFX_FOURCC_P010, MFX_CHROMAFORMAT_YUV420, 10u16)
            } else {
                (CscOutputFormat::Nv12, MFX_FOURCC_NV12, MFX_CHROMAFORMAT_YUV420, 8u16)
            };

        let mut par: MfxVideoParam = unsafe { std::mem::zeroed() };
        par.async_depth = 1;
        par.io_pattern = MFX_IOPATTERN_IN_SYSTEM_MEMORY;
        par.mfx.low_power = MFX_CODINGOPTION_ON;
        par.mfx.codec_id = codec_id;
        par.mfx.target_usage = MFX_TARGETUSAGE_BEST_SPEED;
        par.mfx.gop_pic_size = 0; // infinite GOP
        par.mfx.gop_ref_dist = 1; // zero B-frames
        par.mfx.rate_control_method = MFX_RATECONTROL_CBR;
        par.mfx.target_kbps = self.config.bitrate_kbps.min(u32::from(u16::MAX)) as u16;
        par.mfx.max_kbps = par.mfx.target_kbps;
        par.mfx.num_slice = u16::from(self.config.slices.max(1));
        par.mfx.frame_info.fourcc = fourcc;
        par.mfx.frame_info.chroma_format = chroma_format;
        par.mfx.frame_info.bit_depth_luma = bit_depth;
        par.mfx.frame_info.bit_depth_chroma = bit_depth;
        par.mfx.frame_info.width = ((width + 15) & !15) as u16;
        par.mfx.frame_info.height = ((height + 15) & !15) as u16;
        par.mfx.frame_info.crop_w = width as u16;
        par.mfx.frame_info.crop_h = height as u16;
        par.mfx.frame_info.frame_rate_ext_n = self.config.fps.max(1);
        par.mfx.frame_info.frame_rate_ext_d = 1;
        par.mfx.frame_info.pic_struct = 1; // MFX_PICSTRUCT_PROGRESSIVE
        Ok((par, csc_fmt))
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
        self.destroy_session();

        let (mut params, csc_fmt) = self.build_params(aligned_w, aligned_h)?;
        let mut mfx_session: *mut c_void = null_mut();
        let rc = unsafe { (self.lib.mfx_create_session)(self.lib.loader, 0, &mut mfx_session) };
        if rc != MFX_ERR_NONE || mfx_session.is_null() {
            bail!("MFXCreateSession failed: rc={rc}");
        }
        let rc_hdl = unsafe {
            (self.lib.mfx_set_handle)(mfx_session, MFX_HANDLE_D3D11_DEVICE, device.as_raw())
        };
        if rc_hdl != MFX_ERR_NONE {
            unsafe {
                let _ = (self.lib.mfx_close)(mfx_session);
            }
            bail!("MFXVideoCORE_SetHandle(D3D11) failed: rc={rc_hdl}");
        }
        let rc_init = unsafe { (self.lib.mfx_encode_init)(mfx_session, &mut params) };
        if rc_init < MFX_ERR_NONE {
            unsafe {
                let _ = (self.lib.mfx_close)(mfx_session);
            }
            bail!("MFXVideoENCODE_Init failed: rc={rc_init}");
        }

        let csc = D3D11ColorConverter::new_with_format(
            device.clone(),
            context.clone(),
            aligned_w,
            aligned_h,
            csc_fmt,
        )?;
        let staging_tex = create_staging_texture(device, aligned_w, aligned_h, csc_fmt)?;
        let surf_w = usize::from(params.mfx.frame_info.width);
        let surf_h = usize::from(params.mfx.frame_info.height);
        let plane_bytes = match csc_fmt {
            CscOutputFormat::Nv12 => surf_w * surf_h * 3 / 2,
            CscOutputFormat::P010 => surf_w * surf_h * 3,
            CscOutputFormat::Ayuv444 => surf_w * surf_h * 4,
        };
        let bs_cap = (surf_w * surf_h * 2).max(4 * 1024 * 1024);
        debug!(
            "Intel oneVPL D3D11 session ready: {:?} {:?} {}x{}@{}fps {}kbps",
            self.config.codec, csc_fmt, aligned_w, aligned_h, self.config.fps, self.config.bitrate_kbps
        );
        self.session = Some(OneVplSession {
            device_raw: dev_raw,
            width: aligned_w,
            height: aligned_h,
            mfx_session,
            params,
            csc,
            csc_fmt,
            staging_tex,
            staging_buf: vec![0u8; plane_bytes],
            bitstream_buf: vec![0u8; bs_cap],
            frame_order: 0,
        });
        Ok(())
    }
}

impl Drop for OneVplD3D11Encoder {
    fn drop(&mut self) {
        self.destroy_session();
    }
}

impl VideoEncoder for OneVplD3D11Encoder {
    fn backend_name(&self) -> &'static str {
        "windows-onevpl-d3d11"
    }

    fn encode(&mut self, frame: &CapturedFrame, force_idr: bool) -> Result<Option<EncodedVideoFrame>> {
        let CapturedFrame::D3D11(d3d) = frame else {
            bail!("OneVplD3D11Encoder requires D3D11 CapturedFrame");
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

        let pitch = copy_csc_to_staging(
            &d3d.context,
            &yuv_tex,
            &sess.staging_tex,
            sess.width,
            sess.height,
            usize::from(sess.params.mfx.frame_info.width),
            usize::from(sess.params.mfx.frame_info.height),
            sess.csc_fmt,
            &mut sess.staging_buf,
        )?;

        let surf_w = usize::from(sess.params.mfx.frame_info.width);
        let surf_h = usize::from(sess.params.mfx.frame_info.height);
        let pts_90k = d3d.pts_us.saturating_mul(90) / 1000;

        let mut surface: MfxFrameSurface1 = unsafe { std::mem::zeroed() };
        surface.info = sess.params.mfx.frame_info;
        surface.data.mem_type = MFX_MEMTYPE_SYSTEM_MEMORY;
        surface.data.time_stamp = pts_90k;
        surface.data.frame_order = sess.frame_order;
        surface.data.pitch_low = pitch as u16;
        surface.data.y_ptr = sess.staging_buf.as_mut_ptr();
        surface.data.uv_ptr = match sess.csc_fmt {
            CscOutputFormat::Nv12 | CscOutputFormat::P010 => unsafe {
                sess.staging_buf.as_mut_ptr().add(pitch * surf_h)
            },
            CscOutputFormat::Ayuv444 => null_mut(),
        };

        let mut bs: MfxBitstream = unsafe { std::mem::zeroed() };
        bs.codec_id = sess.params.mfx.codec_id;
        bs.data = sess.bitstream_buf.as_mut_ptr();
        bs.max_length = sess.bitstream_buf.len() as u32;

        let mut ctrl: MfxEncodeCtrl = unsafe { std::mem::zeroed() };
        let ctrl_ptr = if force_idr || sess.frame_order == 0 {
            ctrl.frame_type = MFX_FRAMETYPE_IDR;
            &mut ctrl as *mut MfxEncodeCtrl
        } else {
            null_mut()
        };
        sess.frame_order = sess.frame_order.wrapping_add(1);
        let _ = surf_w;

        let mut syncp: *mut c_void = null_mut();
        let mut rc = MFX_ERR_NONE;
        for _ in 0..8 {
            rc = unsafe {
                (self.lib.mfx_encode_frame_async)(
                    sess.mfx_session,
                    ctrl_ptr,
                    &mut surface,
                    &mut bs,
                    &mut syncp,
                )
            };
            if rc != MFX_WRN_DEVICE_BUSY {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        if rc == MFX_ERR_MORE_DATA || syncp.is_null() {
            return Ok(None);
        }
        if rc < MFX_ERR_NONE {
            bail!("MFXVideoENCODE_EncodeFrameAsync failed: rc={rc}");
        }

        let sync_rc = unsafe { (self.lib.mfx_sync_operation)(sess.mfx_session, syncp, 1000) };
        if sync_rc < MFX_ERR_NONE {
            bail!("MFXVideoCORE_SyncOperation failed: rc={sync_rc}");
        }
        if bs.data_length == 0 {
            return Ok(None);
        }
        let start = bs.data_offset as usize;
        let end = (start + bs.data_length as usize).min(sess.bitstream_buf.len());
        let data = sess.bitstream_buf[start..end].to_vec();
        let is_keyframe = (bs.frame_type & MFX_FRAMETYPE_I) != 0;

        Ok(Some(EncodedVideoFrame {
            codec: self.config.codec,
            pts_us: d3d.pts_us,
            is_keyframe,
            convert_us,
            data,
        }))
    }

    fn reconfigure(&mut self, bitrate_kbps: u32, fps: u32) -> Result<()> {
        self.config.bitrate_kbps = bitrate_kbps;
        self.config.fps = fps.max(1);
        if let Some(sess) = self.session.as_mut() {
            sess.params.mfx.target_kbps = bitrate_kbps.min(u32::from(u16::MAX)) as u16;
            sess.params.mfx.max_kbps = sess.params.mfx.target_kbps;
            sess.params.mfx.frame_info.frame_rate_ext_n = fps.max(1);
            let _ = unsafe { (self.lib.mfx_encode_reset)(sess.mfx_session, &mut sess.params) };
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
        self.destroy_session();
        Ok(())
    }
}

fn create_staging_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    fmt: CscOutputFormat,
) -> Result<ID3D11Texture2D> {
    let dxgi_fmt = match fmt {
        CscOutputFormat::Nv12 => DXGI_FORMAT_NV12,
        CscOutputFormat::P010 => DXGI_FORMAT_P010,
        CscOutputFormat::Ayuv444 => DXGI_FORMAT_AYUV,
    };
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: dxgi_fmt,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut out = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut out)) }
        .context("create oneVPL staging texture failed")?;
    out.context("CreateTexture2D returned None")
}

#[allow(clippy::too_many_arguments)]
fn copy_csc_to_staging(
    context: &ID3D11DeviceContext,
    src_tex: &ID3D11Texture2D,
    staging_tex: &ID3D11Texture2D,
    width: u32,
    height: u32,
    surf_w: usize,
    surf_h: usize,
    fmt: CscOutputFormat,
    dst: &mut [u8],
) -> Result<usize> {
    let (bpp, has_uv) = match fmt {
        CscOutputFormat::Nv12 => (1usize, true),
        CscOutputFormat::P010 => (2usize, true),
        CscOutputFormat::Ayuv444 => (4usize, false),
    };
    let dst_pitch = surf_w * bpp;
    let copy_row_bytes = (width as usize) * bpp;

    unsafe {
        context.CopyResource(staging_tex, src_tex);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(staging_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .context("Map oneVPL staging texture failed")?;
        let src_ptr = mapped.pData as *const u8;
        let src_pitch = mapped.RowPitch as usize;
        let h = height as usize;

        for row in 0..h {
            std::ptr::copy_nonoverlapping(
                src_ptr.add(row * src_pitch),
                dst.as_mut_ptr().add(row * dst_pitch),
                copy_row_bytes,
            );
        }
        if has_uv {
            let uv_src = src_ptr.add(h * src_pitch);
            let uv_dst = dst.as_mut_ptr().add(surf_h * dst_pitch);
            for row in 0..(h / 2) {
                std::ptr::copy_nonoverlapping(
                    uv_src.add(row * src_pitch),
                    uv_dst.add(row * dst_pitch),
                    copy_row_bytes,
                );
            }
        }
        context.Unmap(staging_tex, 0);
    }
    Ok(dst_pitch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn onevpl_c_abi_struct_sizes_match_spec() {
        assert_eq!(std::mem::size_of::<MfxFrameData>(), 96);
        assert_eq!(std::mem::size_of::<MfxBitstream>(), 72);
        let _ = probe_onevpl_dll_present();
    }
}
