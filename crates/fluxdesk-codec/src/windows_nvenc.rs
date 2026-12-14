use std::ffi::c_void;
use std::ptr::{null, null_mut};

use anyhow::{Context, Result, bail};
use fluxdesk_capture::{CaptureRotation, CapturedFrame};
use fluxdesk_proto::{ChromaSubsampling, VideoCodec};
use tracing::{debug, info};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIResource,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{GUID, Interface, PCSTR, w};

use crate::windows_csc::{CscOutputFormat, D3D11ColorConverter};
use crate::{EncodedVideoFrame, EncoderConfig, VideoEncoder};

const NV_ENC_SUCCESS: i32 = 0;
const NV_ENC_DEVICE_TYPE_DIRECTX: u32 = 0;
const NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX: u32 = 0;
const NV_ENC_BUFFER_FORMAT_NV12: u32 = 0x0000_0001;
const NV_ENC_BUFFER_FORMAT_YUV420_10BIT: u32 = 0x0000_0010;
const NV_ENC_BUFFER_FORMAT_AYUV: u32 = 0x0000_0200;
const NV_ENC_PIC_STRUCT_FRAME: u32 = 0x01;
const NV_ENC_PIC_TYPE_IDR: u32 = 0x03;
const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x02;
const NV_ENC_PIC_FLAG_OUTPUT_SPSPPS: u32 = 0x04;
const NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY: u32 = 3;
const NVENC_INFINITE_GOPLENGTH: u32 = 0xffff_ffff;
const NVIDIA_PCI_VENDOR_ID: u32 = 0x10DE;

// Standard MIT NVIDIA Video Codec SDK GUIDs (from nv-codec-headers).
const NV_ENC_PARAMS_RC_VBR: u32 = 1;
const NV_ENC_CODEC_H264_GUID: GUID = GUID::from_u128(0x6bc82762_4e63_4ca4_aa85_1e50f321f6bf);
const NV_ENC_CODEC_HEVC_GUID: GUID = GUID::from_u128(0x790cdc88_4522_4d7b_9425_bda9975f7603);
const NV_ENC_CODEC_AV1_GUID: GUID = GUID::from_u128(0x0a352289_0aa7_4759_862d_5d15cd16d254);
#[allow(dead_code)]
const NV_ENC_PRESET_P1_GUID: GUID = GUID::from_u128(0xfc0a8d3e_45f8_4cf8_80c7_298871590ebf);
const NV_ENC_PRESET_P3_GUID: GUID = GUID::from_u128(0x36850110_3a07_441f_94d5_3670631f91f6);
const NVENC_ACTIVE_PRESET_GUID: GUID = NV_ENC_PRESET_P3_GUID;
const NV_ENC_H264_PROFILE_HIGH_444_GUID: GUID = GUID::from_u128(0x7ac663cb_a598_4960_b844_339b261a7d52);
const NV_ENC_HEVC_PROFILE_MAIN10_GUID: GUID = GUID::from_u128(0xfa4d2b6c_3a5b_411a_8018_0a3f5e3c9be5);
const NV_ENC_HEVC_PROFILE_FREXT_GUID: GUID = GUID::from_u128(0x51ec32b5_1b4c_453c_9cbd_b616bd621341);

#[inline]
fn nvenc_api_ver(major: u32, minor: u32) -> u32 {
    major | (minor << 24)
}

#[inline]
fn nvenc_struct_ver(api_ver: u32, ver: u32) -> u32 {
    api_ver | (ver << 16) | (0x7 << 28)
}

#[inline]
fn nvenc_struct_ver_ex(api_ver: u32, ver: u32) -> u32 {
    nvenc_struct_ver(api_ver, ver) | (1u32 << 31)
}

#[repr(C)]
struct NvEncOpenEncodeSessionExParams {
    version: u32,
    device_type: u32,
    device: *mut c_void,
    reserved: *mut c_void,
    api_version: u32,
    reserved1: [u32; 253],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NvEncRcParams {
    version: u32,
    rate_control_mode: u32,
    const_qp: [u32; 3],
    average_bit_rate: u32,
    max_bit_rate: u32,
    vbv_buffer_size: u32,
    vbv_initial_delay: u32,
    flags: u32,
    min_qp: [u32; 3],
    max_qp: [u32; 3],
    initial_rc_qp: [u32; 3],
    temporallayer_idx_mask: u32,
    temporal_layer_qp: [u8; 8],
    target_quality: u8,
    target_quality_lsb: u8,
    lookahead_depth: u16,
    low_delay_key_frame_scale: u8,
    y_dc_qp_offset: i8,
    u_dc_qp_offset: i8,
    v_dc_qp_offset: i8,
    qp_map_mode: u32,
    multi_pass: u32,
    alpha_layer_bitrate_ratio: u32,
    cb_qp_index_offset: i8,
    cr_qp_index_offset: i8,
    reserved2: u16,
    lookahead_level: u32,
    view_bitmask: u32,
    reserved: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NvEncConfig {
    version: u32,
    profile_guid: GUID,
    gop_length: u32,
    frame_interval_p: i32,
    mono_chrome_encoding: u32,
    frame_field_mode: u32,
    mv_precision: u32,
    rc_params: NvEncRcParams,
    encode_codec_config: [u32; 256],
    reserved: [u32; 278],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NvEncPresetConfig {
    version: u32,
    preset_cfg: NvEncConfig,
    reserved1: [u32; 255],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
struct NvEncInitializeParams {
    version: u32,
    encode_guid: GUID,
    preset_guid: GUID,
    encode_width: u32,
    encode_height: u32,
    dar_width: u32,
    dar_height: u32,
    frame_rate_num: u32,
    frame_rate_den: u32,
    enable_encode_async: u32,
    enable_ptd: u32,
    flags: u32,
    priv_data_size: u32,
    reserved: u32,
    priv_data: *mut c_void,
    encode_config: *mut NvEncConfig,
    max_encode_width: u32,
    max_encode_height: u32,
    max_me_hint_counts_per_block: [u32; 2],
    tuning_info: u32,
    buffer_format: u32,
    num_state_buffers: u32,
    output_stats_level: u32,
    reserved1: [u32; 287],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
struct NvEncReconfigureParams {
    version: u32,
    reinit_encode_params: NvEncInitializeParams,
    flags: u32,
}

#[repr(C)]
struct NvEncCreateBitstreamBuffer {
    version: u32,
    size: u32,
    memory_heap: u32,
    reserved: u32,
    bitstream_buffer: *mut c_void,
    bitstream_buffer_ptr: *mut c_void,
    reserved1: [u32; 58],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
struct NvEncRegisterResource {
    version: u32,
    resource_type: u32,
    width: u32,
    height: u32,
    pitch: u32,
    sub_resource_index: u32,
    resource_to_register: *mut c_void,
    registered_resource: *mut c_void,
    buffer_format: u32,
    buffer_usage: u32,
    chroma_offset: [u32; 2],
    chroma_offset_in: [u32; 2],
    reserved1: [u32; 244],
    reserved2: [*mut c_void; 62],
}

#[repr(C)]
struct NvEncMapInputResource {
    version: u32,
    sub_resource_index: u32,
    input_resource: *mut c_void,
    registered_resource: *mut c_void,
    mapped_resource: *mut c_void,
    mapped_buffer_fmt: u32,
    reserved1: [u32; 251],
    reserved2: [*mut c_void; 63],
}

#[repr(C)]
struct NvEncPicParams {
    version: u32,
    input_width: u32,
    input_height: u32,
    input_pitch: u32,
    encode_pic_flags: u32,
    frame_idx: u32,
    input_time_stamp: u64,
    input_duration: u64,
    input_buffer: *mut c_void,
    output_bitstream: *mut c_void,
    completion_event: *mut c_void,
    buffer_fmt: u32,
    picture_struct: u32,
    picture_type: u32,
    codec_pic_params: [u32; 256],
    me_hint_counts_per_block: [u32; 2],
    me_external_hints: *mut c_void,
    reserved1: [u32; 6],
    reserved2: [*mut c_void; 2],
    qp_delta_map: *mut i8,
    qp_delta_map_size: u32,
    reserved_bit_fields: u32,
    me_hint_ref_pic_dist: [u16; 2],
    alpha_buffer: *mut c_void,
    me_external_sb_hints: *mut c_void,
    me_sb_hints_count: u32,
    state_buffer_idx: u32,
    output_recon_buffer: *mut c_void,
    reserved3: [u32; 284],
    reserved4: [*mut c_void; 57],
}

#[repr(C)]
struct NvEncLockBitstream {
    version: u32,
    flags: u32,
    output_bitstream: *mut c_void,
    slice_offsets: *mut u32,
    frame_idx: u32,
    hw_encode_status: u32,
    num_slices: u32,
    bitstream_size_in_bytes: u32,
    output_time_stamp: u64,
    output_duration: u64,
    bitstream_buffer_ptr: *mut c_void,
    picture_type: u32,
    picture_struct: u32,
    frame_avg_qp: u32,
    frame_satd: u32,
    ltr_frame_idx: u32,
    ltr_frame_bitmap: u32,
    temporal_id: u32,
    intra_mb_count: u32,
    inter_mb_count: u32,
    average_mv_x: i32,
    average_mv_y: i32,
    alpha_layer_size_in_bytes: u32,
    reserved: [u32; 218],
    reserved2: [*mut c_void; 64],
}

// Stable append-only NV_ENCODE_API_FUNCTION_LIST v2 function pointer table.
#[repr(C)]
struct NvEncodeApiFunctionList {
    version: u32,
    reserved: u32,
    nv_enc_open_encode_session: Option<unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32>,
    nv_enc_get_encode_guid_count: Option<unsafe extern "system" fn(*mut c_void, *mut u32) -> i32>,
    nv_enc_get_encode_profile_guid_count: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut u32) -> i32>,
    nv_enc_get_encode_profile_guids: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut GUID, u32, *mut u32) -> i32>,
    nv_enc_get_encode_guids: Option<unsafe extern "system" fn(*mut c_void, *mut GUID, u32, *mut u32) -> i32>,
    nv_enc_get_input_format_count: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut u32) -> i32>,
    nv_enc_get_input_formats: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut u32, u32, *mut u32) -> i32>,
    nv_enc_get_encode_caps: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut c_void, *mut i32) -> i32>,
    nv_enc_get_encode_preset_count: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut u32) -> i32>,
    nv_enc_get_encode_preset_guids: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut GUID, u32, *mut u32) -> i32>,
    nv_enc_get_encode_preset_config: Option<unsafe extern "system" fn(*mut c_void, GUID, GUID, *mut NvEncPresetConfig) -> i32>,
    nv_enc_initialize_encoder: Option<unsafe extern "system" fn(*mut c_void, *mut NvEncInitializeParams) -> i32>,
    nv_enc_create_input_buffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>,
    nv_enc_destroy_input_buffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>,
    nv_enc_create_bitstream_buffer: Option<unsafe extern "system" fn(*mut c_void, *mut NvEncCreateBitstreamBuffer) -> i32>,
    nv_enc_destroy_bitstream_buffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>,
    nv_enc_encode_picture: Option<unsafe extern "system" fn(*mut c_void, *mut NvEncPicParams) -> i32>,
    nv_enc_lock_bitstream: Option<unsafe extern "system" fn(*mut c_void, *mut NvEncLockBitstream) -> i32>,
    nv_enc_unlock_bitstream: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>,
    nv_enc_lock_input_buffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>,
    nv_enc_unlock_input_buffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>,
    nv_enc_get_encode_stats: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>,
    nv_enc_get_sequence_params: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>,
    nv_enc_register_async_event: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>,
    nv_enc_unregister_async_event: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>,
    nv_enc_map_input_resource: Option<unsafe extern "system" fn(*mut c_void, *mut NvEncMapInputResource) -> i32>,
    nv_enc_unmap_input_resource: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>,
    nv_enc_destroy_encoder: Option<unsafe extern "system" fn(*mut c_void) -> i32>,
    nv_enc_invalidate_ref_frames: Option<unsafe extern "system" fn(*mut c_void, u64) -> i32>,
    nv_enc_open_encode_session_ex: Option<unsafe extern "system" fn(*mut NvEncOpenEncodeSessionExParams, *mut *mut c_void) -> i32>,
    nv_enc_register_resource: Option<unsafe extern "system" fn(*mut c_void, *mut NvEncRegisterResource) -> i32>,
    nv_enc_unregister_resource: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>,
    nv_enc_reconfigure_encoder: Option<unsafe extern "system" fn(*mut c_void, *mut NvEncReconfigureParams) -> i32>,
    reserved1: *mut c_void,
    nv_enc_create_mv_buffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>,
    nv_enc_destroy_mv_buffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>,
    nv_enc_run_motion_estimation_only: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>,
    nv_enc_get_last_error_string: Option<unsafe extern "system" fn(*mut c_void) -> *const i8>,
    nv_enc_set_io_cuda_streams: Option<unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> i32>,
    nv_enc_get_encode_preset_config_ex: Option<unsafe extern "system" fn(*mut c_void, GUID, GUID, u32, *mut NvEncPresetConfig) -> i32>,
    reserved2: [*mut c_void; 278],
}

type FnGetMaxSupportedVersion = unsafe extern "system" fn(*mut u32) -> i32;
type FnCreateInstance = unsafe extern "system" fn(*mut NvEncodeApiFunctionList) -> i32;

/// Probe whether NVIDIA's `nvEncodeAPI64.dll` runtime driver library is present.
pub fn probe_nvenc_dll_present() -> bool {
    unsafe {
        if let Ok(h) = LoadLibraryW(w!("nvEncodeAPI64.dll")) {
            let _ = FreeLibrary(h);
            true
        } else {
            false
        }
    }
}

struct NvencLibrary {
    module: HMODULE,
    api_ver: u32,
    fns: Box<NvEncodeApiFunctionList>,
}

impl NvencLibrary {
    fn load() -> Result<Self> {
        let module = unsafe { LoadLibraryW(w!("nvEncodeAPI64.dll")) }
            .context("nvEncodeAPI64.dll not available")?;
        let get_ver_sym = unsafe {
            GetProcAddress(module, PCSTR(c"NvEncodeAPIGetMaxSupportedVersion".as_ptr() as *const _))
        };
        let create_sym = unsafe {
            GetProcAddress(module, PCSTR(c"NvEncodeAPICreateInstance".as_ptr() as *const _))
        };
        let (Some(get_ver_fn), Some(create_fn)) = (get_ver_sym, create_sym) else {
            unsafe {
                let _ = FreeLibrary(module);
            }
            bail!("nvEncodeAPI64.dll missing required exports");
        };
        let get_ver: FnGetMaxSupportedVersion = unsafe { std::mem::transmute(get_ver_fn) };
        let create_inst: FnCreateInstance = unsafe { std::mem::transmute(create_fn) };

        let mut max_ver = 0u32;
        let st = unsafe { get_ver(&mut max_ver) };
        if st != NV_ENC_SUCCESS {
            unsafe {
                let _ = FreeLibrary(module);
            }
            bail!("NvEncodeAPIGetMaxSupportedVersion failed: status={st}");
        }
        let drv_major = max_ver >> 4;
        let drv_minor = max_ver & 0xF;
        // Target NVENC 11.1 (or 11.0 on 11.0 drivers) so all SDK 11.1 struct layouts/versions match
        // identically across R470-R570+ drivers without 12.x/13.x ABI drift.
        let api_ver = if drv_major > 11 || (drv_major == 11 && drv_minor >= 1) {
            nvenc_api_ver(11, 1)
        } else if drv_major == 11 {
            nvenc_api_ver(11, 0)
        } else {
            unsafe {
                let _ = FreeLibrary(module);
            }
            bail!("NVENC driver API {drv_major}.{drv_minor} is older than 11.0");
        };

        let mut fns: Box<NvEncodeApiFunctionList> = unsafe { Box::new(std::mem::zeroed()) };
        fns.version = nvenc_struct_ver(api_ver, 2);
        let st = unsafe { create_inst(&mut *fns) };
        if st != NV_ENC_SUCCESS {
            unsafe {
                let _ = FreeLibrary(module);
            }
            bail!("NvEncodeAPICreateInstance failed: status={st}");
        }
        Ok(Self {
            module,
            api_ver,
            fns,
        })
    }
}

impl Drop for NvencLibrary {
    fn drop(&mut self) {
        unsafe {
            let _ = FreeLibrary(self.module);
        }
    }
}

struct NvencSession {
    device_raw: usize,
    enc_device: ID3D11Device,
    uses_shared_surface: bool,
    cached_shared_src: Option<(usize, ID3D11Texture2D)>,
    width: u32,
    height: u32,
    encoder: *mut c_void,
    bitstream_buf: *mut c_void,
    encode_cfg: NvEncConfig,
    encode_guid: GUID,
    csc: D3D11ColorConverter,
}

/// Native NVIDIA NVENC D3D11 zero-copy encoder dynamically bound to `nvEncodeAPI64.dll`.
pub struct NvencD3D11Encoder {
    config: EncoderConfig,
    lib: NvencLibrary,
    session: Option<NvencSession>,
    frame_idx: u32,
}

unsafe impl Send for NvencD3D11Encoder {}

impl NvencD3D11Encoder {
    pub fn new(config: EncoderConfig) -> Result<Self> {
        let _ = codec_to_nvenc_guid(config.codec)?;
        let lib = NvencLibrary::load()?;
        info!(
            "NVENC native library loaded (api_ver=0x{:08x}) for {:?}",
            lib.api_ver, config.codec
        );
        Ok(Self {
            config,
            lib,
            session: None,
            frame_idx: 0,
        })
    }

    fn destroy_session(&mut self) {
        if let Some(sess) = self.session.take() {
            unsafe {
                if !sess.bitstream_buf.is_null() {
                    if let Some(f) = self.lib.fns.nv_enc_destroy_bitstream_buffer {
                        let _ = f(sess.encoder, sess.bitstream_buf);
                    }
                }
                if !sess.encoder.is_null() {
                    if let Some(f) = self.lib.fns.nv_enc_destroy_encoder {
                        let _ = f(sess.encoder);
                    }
                }
            }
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
        let rebuild = match self.session.as_ref() {
            None => true,
            Some(s) => s.device_raw != dev_raw || s.width != aligned_w || s.height != aligned_h,
        };
        if !rebuild {
            return Ok(());
        }
        self.destroy_session();

        let encode_guid = codec_to_nvenc_guid(self.config.codec)?;
        let api_ver = self.lib.api_ver;

        // If desktop capture runs on a non-NVIDIA adapter (e.g. virtual display IddCx or hybrid
        // iGPU), create the NVENC session on the NVIDIA adapter and share textures across adapters.
        let (enc_device, enc_context, uses_shared_surface) =
            resolve_nvidia_encoder_device(device, context)?;

        let open_fn = self
            .lib
            .fns
            .nv_enc_open_encode_session_ex
            .context("nvEncOpenEncodeSessionEx missing")?;
        let mut open_params: NvEncOpenEncodeSessionExParams = unsafe { std::mem::zeroed() };
        open_params.version = nvenc_struct_ver(api_ver, 1);
        open_params.device_type = NV_ENC_DEVICE_TYPE_DIRECTX;
        open_params.device = enc_device.as_raw();
        open_params.api_version = api_ver;

        let mut encoder: *mut c_void = null_mut();
        let st = unsafe { open_fn(&mut open_params, &mut encoder) };
        if st != NV_ENC_SUCCESS || encoder.is_null() {
            bail!("nvEncOpenEncodeSessionEx failed: status={st}");
        }

        let mut preset_cfg: NvEncPresetConfig = unsafe { std::mem::zeroed() };
        preset_cfg.version = nvenc_struct_ver_ex(api_ver, 4);
        preset_cfg.preset_cfg.version = nvenc_struct_ver_ex(api_ver, 7);

        let preset_ok = if let Some(f_ex) = self.lib.fns.nv_enc_get_encode_preset_config_ex {
            unsafe {
                f_ex(
                    encoder,
                    encode_guid,
                    NVENC_ACTIVE_PRESET_GUID,
                    NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                    &mut preset_cfg,
                )
            }
        } else if let Some(f_legacy) = self.lib.fns.nv_enc_get_encode_preset_config {
            unsafe {
                f_legacy(
                    encoder,
                    encode_guid,
                    NVENC_ACTIVE_PRESET_GUID,
                    &mut preset_cfg,
                )
            }
        } else {
            -1
        };
        if preset_ok != NV_ENC_SUCCESS {
            if let Some(destroy) = self.lib.fns.nv_enc_destroy_encoder {
                unsafe {
                    let _ = destroy(encoder);
                }
            }
            bail!("nvEncGetEncodePresetConfigEx failed: status={preset_ok}");
        }

        let mut encode_cfg = preset_cfg.preset_cfg;
        encode_cfg.version = nvenc_struct_ver_ex(api_ver, 7);
        encode_cfg.gop_length = NVENC_INFINITE_GOPLENGTH;
        encode_cfg.frame_interval_p = 1; // Disable B-frames
        apply_nvenc_rate_control(&mut encode_cfg.rc_params, self.config.bitrate_kbps, self.config.fps);

        let (csc_fmt, nv_buf_fmt) = configure_codec_specifics(&mut encode_cfg, &self.config);

        let mut init_params: NvEncInitializeParams = unsafe { std::mem::zeroed() };
        init_params.version = nvenc_struct_ver_ex(api_ver, 5);
        init_params.encode_guid = encode_guid;
        init_params.preset_guid = NVENC_ACTIVE_PRESET_GUID;
        init_params.encode_width = aligned_w;
        init_params.encode_height = aligned_h;
        init_params.dar_width = aligned_w;
        init_params.dar_height = aligned_h;
        init_params.frame_rate_num = self.config.fps.max(1);
        init_params.frame_rate_den = 1;
        init_params.enable_ptd = 1;
        init_params.encode_config = &mut encode_cfg;
        init_params.max_encode_width = aligned_w;
        init_params.max_encode_height = aligned_h;
        init_params.tuning_info = NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
        init_params.buffer_format = nv_buf_fmt;

        let init_fn = self
            .lib
            .fns
            .nv_enc_initialize_encoder
            .context("nvEncInitializeEncoder missing")?;
        let st = unsafe { init_fn(encoder, &mut init_params) };
        if st != NV_ENC_SUCCESS {
            if let Some(destroy) = self.lib.fns.nv_enc_destroy_encoder {
                unsafe {
                    let _ = destroy(encoder);
                }
            }
            bail!("nvEncInitializeEncoder failed: status={st}");
        }

        let create_bs = self
            .lib
            .fns
            .nv_enc_create_bitstream_buffer
            .context("nvEncCreateBitstreamBuffer missing")?;
        let mut bs_params: NvEncCreateBitstreamBuffer = unsafe { std::mem::zeroed() };
        bs_params.version = nvenc_struct_ver(api_ver, 1);
        let st = unsafe { create_bs(encoder, &mut bs_params) };
        if st != NV_ENC_SUCCESS || bs_params.bitstream_buffer.is_null() {
            if let Some(destroy) = self.lib.fns.nv_enc_destroy_encoder {
                unsafe {
                    let _ = destroy(encoder);
                }
            }
            bail!("nvEncCreateBitstreamBuffer failed: status={st}");
        }

        let csc = D3D11ColorConverter::new_with_format(
            enc_device.clone(),
            enc_context,
            aligned_w,
            aligned_h,
            csc_fmt,
        )?;
        debug!(
            "NVENC D3D11 session ready: {:?} {:?} {}x{}@{}fps {}kbps shared_surface={}",
            self.config.codec,
            csc_fmt,
            aligned_w,
            aligned_h,
            self.config.fps,
            self.config.bitrate_kbps,
            uses_shared_surface
        );
        self.session = Some(NvencSession {
            device_raw: dev_raw,
            enc_device,
            uses_shared_surface,
            cached_shared_src: None,
            width: aligned_w,
            height: aligned_h,
            encoder,
            bitstream_buf: bs_params.bitstream_buffer,
            encode_cfg,
            encode_guid,
            csc,
        });
        Ok(())
    }
}

impl Drop for NvencD3D11Encoder {
    fn drop(&mut self) {
        self.destroy_session();
    }
}

impl VideoEncoder for NvencD3D11Encoder {
    fn backend_name(&self) -> &'static str {
        "windows-nvenc-d3d11"
    }

    fn encode(&mut self, frame: &CapturedFrame, force_idr: bool) -> Result<Option<EncodedVideoFrame>> {
        let CapturedFrame::D3D11(d3d) = frame else {
            bail!("NvencD3D11Encoder requires D3D11 CapturedFrame");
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
        let api_ver = self.lib.api_ver;
        let sess = self.session.as_mut().unwrap();

        let src_tex = if sess.uses_shared_surface {
            let raw_key = d3d.texture.as_raw() as usize;
            let need_open = sess
                .cached_shared_src
                .as_ref()
                .map(|(k, _)| *k != raw_key)
                .unwrap_or(true);
            if need_open {
                let dxgi_res: IDXGIResource = d3d
                    .texture
                    .cast()
                    .context("capture texture missing IDXGIResource for cross-adapter NVENC")?;
                let shared_handle = unsafe { dxgi_res.GetSharedHandle() }
                    .context("IDXGIResource::GetSharedHandle failed for cross-adapter NVENC")?;
                let mut opened: Option<ID3D11Texture2D> = None;
                unsafe {
                    sess.enc_device
                        .OpenSharedResource(shared_handle, &mut opened)
                }
                .context("OpenSharedResource on NVIDIA NVENC adapter failed")?;
                let tex = opened.context("OpenSharedResource returned None")?;
                sess.cached_shared_src = Some((raw_key, tex));
            }
            sess.cached_shared_src.as_ref().unwrap().1.clone()
        } else {
            d3d.texture.clone()
        };

        let (nv12_tex, convert_us) = sess.csc.convert(
            &src_tex,
            d3d.format,
            d3d.rotation,
            target_w,
            target_h,
        )?;

        let reg_fn = self
            .lib
            .fns
            .nv_enc_register_resource
            .context("nvEncRegisterResource missing")?;
        let unreg_fn = self
            .lib
            .fns
            .nv_enc_unregister_resource
            .context("nvEncUnregisterResource missing")?;
        let map_fn = self
            .lib
            .fns
            .nv_enc_map_input_resource
            .context("nvEncMapInputResource missing")?;
        let unmap_fn = self
            .lib
            .fns
            .nv_enc_unmap_input_resource
            .context("nvEncUnmapInputResource missing")?;
        let enc_fn = self
            .lib
            .fns
            .nv_enc_encode_picture
            .context("nvEncEncodePicture missing")?;
        let lock_fn = self
            .lib
            .fns
            .nv_enc_lock_bitstream
            .context("nvEncLockBitstream missing")?;
        let unlock_fn = self
            .lib
            .fns
            .nv_enc_unlock_bitstream
            .context("nvEncUnlockBitstream missing")?;

        let nv_buf_fmt = match sess.csc.output_format() {
            CscOutputFormat::Nv12 => NV_ENC_BUFFER_FORMAT_NV12,
            CscOutputFormat::P010 => NV_ENC_BUFFER_FORMAT_YUV420_10BIT,
            CscOutputFormat::Ayuv444 => NV_ENC_BUFFER_FORMAT_AYUV,
        };
        let mut reg: NvEncRegisterResource = unsafe { std::mem::zeroed() };
        reg.version = nvenc_struct_ver(api_ver, 3);
        reg.resource_type = NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
        reg.width = sess.width;
        reg.height = sess.height;
        reg.resource_to_register = nv12_tex.as_raw();
        reg.buffer_format = nv_buf_fmt;
        let st = unsafe { reg_fn(sess.encoder, &mut reg) };
        if st != NV_ENC_SUCCESS {
            bail!("nvEncRegisterResource failed: status={st}");
        }

        let mut map_p: NvEncMapInputResource = unsafe { std::mem::zeroed() };
        map_p.version = nvenc_struct_ver(api_ver, 4);
        map_p.registered_resource = reg.registered_resource;
        let st = unsafe { map_fn(sess.encoder, &mut map_p) };
        if st != NV_ENC_SUCCESS {
            unsafe {
                let _ = unreg_fn(sess.encoder, reg.registered_resource);
            }
            bail!("nvEncMapInputResource failed: status={st}");
        }

        let mut pic: NvEncPicParams = unsafe { std::mem::zeroed() };
        pic.version = nvenc_struct_ver_ex(api_ver, 4);
        pic.input_width = sess.width;
        pic.input_height = sess.height;
        pic.input_buffer = map_p.mapped_resource;
        pic.output_bitstream = sess.bitstream_buf;
        pic.buffer_fmt = map_p.mapped_buffer_fmt;
        pic.picture_struct = NV_ENC_PIC_STRUCT_FRAME;
        pic.frame_idx = self.frame_idx;
        pic.input_time_stamp = d3d.pts_us;
        if force_idr || self.frame_idx == 0 {
            pic.encode_pic_flags = NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
        }
        self.frame_idx = self.frame_idx.wrapping_add(1);

        let enc_st = unsafe { enc_fn(sess.encoder, &mut pic) };
        let result = if enc_st == NV_ENC_SUCCESS {
            let mut lock: NvEncLockBitstream = unsafe { std::mem::zeroed() };
            lock.version = nvenc_struct_ver(api_ver, 1);
            lock.output_bitstream = sess.bitstream_buf;
            let lock_st = unsafe { lock_fn(sess.encoder, &mut lock) };
            if lock_st == NV_ENC_SUCCESS && !lock.bitstream_buffer_ptr.is_null() {
                let bytes = unsafe {
                    std::slice::from_raw_parts(
                        lock.bitstream_buffer_ptr as *const u8,
                        lock.bitstream_size_in_bytes as usize,
                    )
                }
                .to_vec();
                let is_keyframe = lock.picture_type == NV_ENC_PIC_TYPE_IDR;
                unsafe {
                    let _ = unlock_fn(sess.encoder, sess.bitstream_buf);
                }
                Ok(Some(EncodedVideoFrame {
                    codec: self.config.codec,
                    pts_us: d3d.pts_us,
                    is_keyframe,
                    convert_us,
                    data: bytes,
                }))
            } else {
                Err(anyhow::anyhow!("nvEncLockBitstream failed: status={lock_st}"))
            }
        } else {
            Err(anyhow::anyhow!("nvEncEncodePicture failed: status={enc_st}"))
        };

        unsafe {
            let _ = unmap_fn(sess.encoder, map_p.mapped_resource);
            let _ = unreg_fn(sess.encoder, reg.registered_resource);
        }
        let _ = null::<ID3D11Texture2D>();
        result
    }

    fn reconfigure(&mut self, bitrate_kbps: u32, fps: u32) -> Result<()> {
        self.config.bitrate_kbps = bitrate_kbps;
        self.config.fps = fps.max(1);
        let Some(sess) = self.session.as_mut() else {
            return Ok(());
        };
        let Some(reconf_fn) = self.lib.fns.nv_enc_reconfigure_encoder else {
            return Ok(());
        };
        let api_ver = self.lib.api_ver;
        apply_nvenc_rate_control(&mut sess.encode_cfg.rc_params, bitrate_kbps, self.config.fps);

        let mut rp: NvEncReconfigureParams = unsafe { std::mem::zeroed() };
        rp.version = nvenc_struct_ver_ex(api_ver, 1);
        rp.reinit_encode_params.version = nvenc_struct_ver_ex(api_ver, 5);
        rp.reinit_encode_params.encode_guid = sess.encode_guid;
        rp.reinit_encode_params.preset_guid = NVENC_ACTIVE_PRESET_GUID;
        rp.reinit_encode_params.encode_width = sess.width;
        rp.reinit_encode_params.encode_height = sess.height;
        rp.reinit_encode_params.dar_width = sess.width;
        rp.reinit_encode_params.dar_height = sess.height;
        rp.reinit_encode_params.frame_rate_num = self.config.fps;
        rp.reinit_encode_params.frame_rate_den = 1;
        rp.reinit_encode_params.enable_ptd = 1;
        rp.reinit_encode_params.encode_config = &mut sess.encode_cfg;
        rp.reinit_encode_params.max_encode_width = sess.width;
        rp.reinit_encode_params.max_encode_height = sess.height;
        rp.reinit_encode_params.tuning_info = NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
        rp.reinit_encode_params.buffer_format = match sess.csc.output_format() {
            CscOutputFormat::Nv12 => NV_ENC_BUFFER_FORMAT_NV12,
            CscOutputFormat::P010 => NV_ENC_BUFFER_FORMAT_YUV420_10BIT,
            CscOutputFormat::Ayuv444 => NV_ENC_BUFFER_FORMAT_AYUV,
        };

        let st = unsafe { reconf_fn(sess.encoder, &mut rp) };
        if st != NV_ENC_SUCCESS {
            debug!("nvEncReconfigureEncoder returned status={st}");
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
        let changed = self.config.width != next_w || self.config.height != next_h;
        self.config.width = next_w;
        self.config.height = next_h;
        if changed {
            self.destroy_session();
        }
        self.reconfigure(bitrate_kbps, fps)
    }

    fn invalidate_reference_frame(&mut self, invalid_pts_us: u64) -> Result<bool> {
        let Some(sess) = self.session.as_ref() else {
            return Ok(false);
        };
        let Some(inv_fn) = self.lib.fns.nv_enc_invalidate_ref_frames else {
            return Ok(false);
        };
        let st = unsafe { inv_fn(sess.encoder, invalid_pts_us) };
        Ok(st == NV_ENC_SUCCESS)
    }
}

fn apply_nvenc_rate_control(rc_params: &mut NvEncRcParams, bitrate_kbps: u32, fps: u32) {
    let avg_bps = bitrate_kbps.saturating_mul(1000);
    let single_frame_bits = (avg_bps / fps.max(1)).max(64 * 1024);
    rc_params.rate_control_mode = NV_ENC_PARAMS_RC_VBR;
    rc_params.average_bit_rate = avg_bps;
    // Allow 1.5x peak burst + 3-frame VBV so complex desktop updates do not spike QP.
    rc_params.max_bit_rate = avg_bps.saturating_add(avg_bps / 2);
    rc_params.vbv_buffer_size = single_frame_bits.saturating_mul(3);
    rc_params.vbv_initial_delay = rc_params.vbv_buffer_size;
    // enableAQ (bit 3) + zeroReorderDelay (bit 9) + aqStrength=8 (bits 12..15).
    rc_params.flags = (rc_params.flags & !(0xF << 12)) | (1 << 3) | (1 << 9) | (8 << 12);
}

fn write_vui_parameters(vui: &mut [u32], hdr: bool) {
    // Shared NV_ENC_CONFIG_H264_VUI_PARAMETERS / NV_ENC_CONFIG_HEVC_VUI_PARAMETERS layout:
    // [2]=videoSignalTypePresentFlag, [3]=videoFormat, [4]=videoFullRangeFlag,
    // [5]=colourDescriptionPresentFlag, [6]=colourPrimaries,
    // [7]=transferCharacteristics, [8]=colourMatrix.
    vui[2] = 1;
    vui[3] = 5; // Unspecified video format
    vui[4] = 1; // Full range (0..255), matching D3D11ColorConverter output
    vui[5] = 1;
    if hdr {
        vui[6] = 9;  // BT.2020 primaries
        vui[7] = 16; // SMPTE ST 2084 PQ
        vui[8] = 9;  // BT.2020 NCL matrix
    } else {
        vui[6] = 1; // BT.709 primaries
        vui[7] = 1; // BT.709 transfer
        vui[8] = 1; // BT.709 matrix
    }
}

fn configure_codec_specifics(
    encode_cfg: &mut NvEncConfig,
    cfg: &EncoderConfig,
) -> (CscOutputFormat, u32) {
    let slices = u32::from(cfg.slices.max(1));
    let ir_period = cfg.fps.clamp(30, 120);
    let ir_cnt = 5u32;

    match cfg.codec {
        VideoCodec::H264 => {
            // NV_ENC_CONFIG_H264 layout (SDK 11.1):
            // [0] bitfields: enableIntraRefresh(bit10), repeatSPSPPS(bit12), enableLTR(bit14)
            // [2] idrPeriod, [13] intraRefreshPeriod, [14] intraRefreshCnt,
            // [16] sliceMode, [17] sliceModeData,
            // [18..46] h264VUIParameters (28 u32s),
            // [46] ltrNumFrames, [47] ltrTrustMode, [48] chromaFormatIDC.
            let mut flags = encode_cfg.encode_codec_config[0];
            flags |= (1 << 12) | (1 << 14); // repeatSPSPPS + enableLTR
            if cfg.intra_refresh {
                flags |= 1 << 10;
                encode_cfg.encode_codec_config[13] = ir_period;
                encode_cfg.encode_codec_config[14] = ir_cnt;
            }
            encode_cfg.encode_codec_config[0] = flags;
            encode_cfg.encode_codec_config[2] = NVENC_INFINITE_GOPLENGTH;
            encode_cfg.encode_codec_config[16] = 3; // sliceMode = fixed slice count
            encode_cfg.encode_codec_config[17] = slices;
            write_vui_parameters(&mut encode_cfg.encode_codec_config[18..46], cfg.hdr);
            encode_cfg.encode_codec_config[46] = 2; // ltrNumFrames
            encode_cfg.encode_codec_config[47] = 0; // ltrTrustMode = per-picture

            if cfg.chroma == ChromaSubsampling::Yuv444 {
                encode_cfg.profile_guid = NV_ENC_H264_PROFILE_HIGH_444_GUID;
                encode_cfg.encode_codec_config[48] = 3; // chromaFormatIDC = 4:4:4
                (CscOutputFormat::Ayuv444, NV_ENC_BUFFER_FORMAT_AYUV)
            } else {
                encode_cfg.encode_codec_config[48] = 1; // chromaFormatIDC = 4:2:0
                (CscOutputFormat::Nv12, NV_ENC_BUFFER_FORMAT_NV12)
            }
        }
        VideoCodec::Hevc => {
            // NV_ENC_CONFIG_HEVC layout (SDK 11.1):
            // [4] bitfields: enableLTR(bit5), repeatSPSPPS(bit7), enableIntraRefresh(bit8),
            //     chromaFormatIDC(bits 9..10), pixelBitDepthMinus8(bits 11..13)
            // [5] idrPeriod, [6] intraRefreshPeriod, [7] intraRefreshCnt,
            // [9] ltrNumFrames, [13] sliceMode, [14] sliceModeData,
            // [16..44] hevcVUIParameters (28 u32s), [44] ltrTrustMode.
            let mut flags = encode_cfg.encode_codec_config[4];
            flags |= (1 << 5) | (1 << 7); // enableLTR + repeatSPSPPS
            if cfg.intra_refresh {
                flags |= 1 << 8;
                encode_cfg.encode_codec_config[6] = ir_period;
                encode_cfg.encode_codec_config[7] = ir_cnt;
            }
            let (csc_fmt, nv_fmt, chroma_idc, bit_depth_minus8) =
                if cfg.chroma == ChromaSubsampling::Yuv444 {
                    encode_cfg.profile_guid = NV_ENC_HEVC_PROFILE_FREXT_GUID;
                    (CscOutputFormat::Ayuv444, NV_ENC_BUFFER_FORMAT_AYUV, 3u32, 0u32)
                } else if cfg.hdr {
                    encode_cfg.profile_guid = NV_ENC_HEVC_PROFILE_MAIN10_GUID;
                    (CscOutputFormat::P010, NV_ENC_BUFFER_FORMAT_YUV420_10BIT, 1u32, 2u32)
                } else {
                    (CscOutputFormat::Nv12, NV_ENC_BUFFER_FORMAT_NV12, 1u32, 0u32)
                };
            flags = (flags & !(0x3 << 9)) | (chroma_idc << 9);
            flags = (flags & !(0x7 << 11)) | (bit_depth_minus8 << 11);
            encode_cfg.encode_codec_config[4] = flags;
            encode_cfg.encode_codec_config[5] = NVENC_INFINITE_GOPLENGTH;
            encode_cfg.encode_codec_config[9] = 2; // ltrNumFrames
            encode_cfg.encode_codec_config[13] = 3; // sliceMode = fixed slice count
            encode_cfg.encode_codec_config[14] = slices;
            write_vui_parameters(&mut encode_cfg.encode_codec_config[16..44], cfg.hdr);
            encode_cfg.encode_codec_config[44] = 0; // ltrTrustMode = per-picture
            (csc_fmt, nv_fmt)
        }
        _ => (CscOutputFormat::Nv12, NV_ENC_BUFFER_FORMAT_NV12),
    }
}

fn resolve_nvidia_encoder_device(
    capture_device: &ID3D11Device,
    capture_context: &ID3D11DeviceContext,
) -> Result<(ID3D11Device, ID3D11DeviceContext, bool)> {
    let dxgi_dev: IDXGIDevice = capture_device.cast()?;
    let adapter: IDXGIAdapter1 = unsafe { dxgi_dev.GetAdapter() }?.cast()?;
    let desc = unsafe { adapter.GetDesc1() }?;
    if desc.VendorId == NVIDIA_PCI_VENDOR_ID {
        return Ok((capture_device.clone(), capture_context.clone(), false));
    }

    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.context("CreateDXGIFactory1 for NVENC adapter failed")?;
    let mut idx = 0u32;
    while let Ok(nv_adapter) = unsafe { factory.EnumAdapters1(idx) } {
        idx += 1;
        let Ok(nv_desc) = (unsafe { nv_adapter.GetDesc1() }) else {
            continue;
        };
        if nv_desc.VendorId != NVIDIA_PCI_VENDOR_ID {
            continue;
        }
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let levels = [D3D_FEATURE_LEVEL_11_0];
        unsafe {
            D3D11CreateDevice(
                &nv_adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("D3D11CreateDevice on NVIDIA adapter for NVENC failed")?;
        }
        let dev = device.context("missing NVIDIA ID3D11Device")?;
        let ctx = context.context("missing NVIDIA ID3D11DeviceContext")?;
        if let Ok(mt) = dev.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        info!(
            "resolved dedicated NVIDIA adapter (capture VendorId=0x{:04x}) for NVENC",
            desc.VendorId
        );
        return Ok((dev, ctx, true));
    }

    bail!(
        "no NVIDIA DXGI adapter found for NVENC (capture VendorId=0x{:04x})",
        desc.VendorId
    );
}

fn codec_to_nvenc_guid(codec: VideoCodec) -> Result<GUID> {
    match codec {
        VideoCodec::H264 => Ok(NV_ENC_CODEC_H264_GUID),
        VideoCodec::Hevc => Ok(NV_ENC_CODEC_HEVC_GUID),
        VideoCodec::Av1 => Ok(NV_ENC_CODEC_AV1_GUID),
        VideoCodec::Vp9 => bail!("NVENC does not support VP9 encoding"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvenc_codec_specifics_set_intra_refresh_slices_ltr_and_chroma() {
        let mut cfg: NvEncConfig = unsafe { std::mem::zeroed() };
        let enc_cfg = EncoderConfig {
            codec: VideoCodec::Hevc,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 20_000,
            hdr: true,
            chroma: ChromaSubsampling::Yuv420,
            intra_refresh: true,
            slices: 4,
        };
        let (csc, fmt) = configure_codec_specifics(&mut cfg, &enc_cfg);
        assert_eq!(csc, CscOutputFormat::P010);
        assert_eq!(fmt, NV_ENC_BUFFER_FORMAT_YUV420_10BIT);
        assert_eq!(cfg.encode_codec_config[4] & (1 << 5), 1 << 5);
        assert_eq!(cfg.encode_codec_config[4] & (1 << 8), 1 << 8);
        assert_eq!((cfg.encode_codec_config[4] >> 9) & 0x3, 1);
        assert_eq!((cfg.encode_codec_config[4] >> 11) & 0x7, 2);
        assert_eq!(cfg.encode_codec_config[13], 3);
        assert_eq!(cfg.encode_codec_config[14], 4);
        assert_eq!(cfg.encode_codec_config[18], 1); // videoSignalTypePresentFlag
        assert_eq!(cfg.encode_codec_config[20], 1); // videoFullRangeFlag
        assert_eq!(cfg.encode_codec_config[22], 9); // BT.2020 primaries
        assert_eq!(cfg.encode_codec_config[23], 16); // ST.2084 PQ

        let mut hevc_sdr: NvEncConfig = unsafe { std::mem::zeroed() };
        configure_codec_specifics(
            &mut hevc_sdr,
            &EncoderConfig {
                hdr: false,
                ..enc_cfg
            },
        );
        assert_eq!(hevc_sdr.encode_codec_config[18], 1); // videoSignalTypePresentFlag
        assert_eq!(hevc_sdr.encode_codec_config[20], 1); // videoFullRangeFlag
        assert_eq!(hevc_sdr.encode_codec_config[22], 1); // BT.709 primaries
        assert_eq!(hevc_sdr.encode_codec_config[23], 1); // BT.709 transfer
        assert_eq!(hevc_sdr.encode_codec_config[24], 1); // BT.709 matrix

        let mut h264_cfg: NvEncConfig = unsafe { std::mem::zeroed() };
        let h264_enc = EncoderConfig {
            codec: VideoCodec::H264,
            chroma: ChromaSubsampling::Yuv444,
            hdr: false,
            ..enc_cfg
        };
        let (csc444, fmt444) = configure_codec_specifics(&mut h264_cfg, &h264_enc);
        assert_eq!(csc444, CscOutputFormat::Ayuv444);
        assert_eq!(fmt444, NV_ENC_BUFFER_FORMAT_AYUV);
        assert_eq!(h264_cfg.encode_codec_config[2], NVENC_INFINITE_GOPLENGTH);
        assert_eq!(h264_cfg.encode_codec_config[48], 3);
        assert_eq!(h264_cfg.encode_codec_config[17], 4);
        assert_eq!(h264_cfg.encode_codec_config[20], 1);
        assert_eq!(h264_cfg.encode_codec_config[22], 1);
    }
}
