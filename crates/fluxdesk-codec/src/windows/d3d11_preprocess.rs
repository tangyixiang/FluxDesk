use std::mem::size_of;
use std::sync::OnceLock;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use fluxdesk_capture::{CapturePixelFormat, CaptureRotation, CapturedFrame};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
    D3D_SRV_DIMENSION_TEXTURE2D, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS,
    D3D11_BUFFER_DESC, D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_READ,
    D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT, D3D11_MAP_READ, D3D11_MAP_WRITE_DISCARD,
    D3D11_MAPPED_SUBRESOURCE, D3D11_RESOURCE_MISC_SHARED,
    D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_SUBRESOURCE_DATA,
    D3D11_TEX2D_SRV, D3D11_TEX2D_UAV, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC,
    D3D11_UAV_DIMENSION_TEXTURE2D, D3D11_UNORDERED_ACCESS_VIEW_DESC,
    D3D11_UNORDERED_ACCESS_VIEW_DESC_0, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC,
    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Buffer, ID3D11ComputeShader, ID3D11Device,
    ID3D11DeviceContext, ID3D11Multithread, ID3D11SamplerState, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11UnorderedAccessView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_R8_UNORM,
    DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Foundation::S_OK;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1, IDXGIKeyedMutex, IDXGIResource,
};
use windows::core::{HRESULT, Interface, PCSTR};

const POOL_SIZE: usize = 8;
const WAIT_ABANDONED_HR: HRESULT = HRESULT(0x0000_0080);

/// RAII guard for DXGI cross-device `IDXGIKeyedMutex` synchronization (key 0).
/// Becomes a zero-cost no-op for textures not created with `SHARED_KEYEDMUTEX`.
pub struct KeyedMutexGuard(Option<IDXGIKeyedMutex>);

impl Drop for KeyedMutexGuard {
    fn drop(&mut self) {
        if let Some(km) = self.0.take() {
            unsafe {
                let _ = km.ReleaseSync(0);
            }
        }
    }
}

/// Acquire cross-device GPU fence on `tex` if backed by `IDXGIKeyedMutex`.
pub fn lock_shared_texture(tex: &ID3D11Texture2D, timeout_ms: u32) -> Result<KeyedMutexGuard> {
    let Ok(km) = tex.cast::<IDXGIKeyedMutex>() else {
        return Ok(KeyedMutexGuard(None));
    };
    let hr = unsafe { (Interface::vtable(&km).AcquireSync)(km.as_raw(), 0, timeout_ms) };
    if hr == S_OK || hr == WAIT_ABANDONED_HR {
        Ok(KeyedMutexGuard(Some(km)))
    } else {
        bail!("IDXGIKeyedMutex::AcquireSync failed or timed out (hr=0x{:08x})", hr.0 as u32)
    }
}

/// GPU hardware fingerprint extracted from the primary DXGI adapter.
#[derive(Debug, Clone)]
pub struct GpuAdapterInfo {
    pub description: String,
    pub vendor_id: String,
    pub device_id: String,
    pub driver_version: String,
}

/// Target GPU texture layout produced by the single-pass D3D11 Compute Shader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PreprocessFormat {
    /// 8-bit 4:2:0 BT.709 Limited Range (`16..235`, `DXGI_FORMAT_NV12`).
    #[default]
    Nv12,
    /// 10-bit 4:2:0 HDR ST.2084 PQ (`DXGI_FORMAT_P010`).
    P010,
    /// 8-bit BGRA (`DXGI_FORMAT_B8G8R8A8_UNORM`) for NVENC YUV444 scaling/rotation.
    Bgra8,
}

const HLSL_RGB_TO_NV12: &str = r#"
cbuffer CscParams : register(b0)
{
    uint outWidth;
    uint outHeight;
    uint rotation;
    uint isHdr;
};

Texture2D<float4> SrcTex : register(t0);
SamplerState LinearClamp : register(s0);
RWTexture2D<unorm float> OutY : register(u0);
RWTexture2D<unorm float2> OutUV : register(u1);

float3 ToneMapReinhard(float3 hdr)
{
    float3 x = max(hdr, 0.0);
    float3 mapped = x / (1.0 + x);
    return pow(saturate(mapped), 1.0 / 2.2);
}

float3 SampleRgb(uint2 outCoord)
{
    float2 uv = (float2(outCoord) + 0.5) / float2(max(outWidth, 1), max(outHeight, 1));
    float2 srcUv = uv;
    if (rotation == 1) {
        srcUv = float2(uv.y, 1.0 - uv.x);
    } else if (rotation == 2) {
        srcUv = float2(1.0 - uv.x, 1.0 - uv.y);
    } else if (rotation == 3) {
        srcUv = float2(1.0 - uv.y, uv.x);
    }
    float4 c = SrcTex.SampleLevel(LinearClamp, srcUv, 0.0);
    return (isHdr != 0) ? ToneMapReinhard(c.rgb) : c.rgb;
}

float RgbToYLimited709(float3 rgb)
{
    float y = 0.2126 * rgb.r + 0.7152 * rgb.g + 0.0722 * rgb.b;
    return saturate((16.0 / 255.0) + (219.0 / 255.0) * y);
}

float2 RgbToUvLimited709(float3 rgb)
{
    float u = -0.114572 * rgb.r - 0.385428 * rgb.g + 0.500000 * rgb.b;
    float v =  0.500000 * rgb.r - 0.454153 * rgb.g - 0.045847 * rgb.b;
    return saturate(float2(128.0 / 255.0, 128.0 / 255.0) + (224.0 / 255.0) * float2(u, v));
}

[numthreads(8, 8, 1)]
void main(uint3 tid : SV_DispatchThreadID)
{
    uint2 base = tid.xy * 2;
    if (base.x >= outWidth || base.y >= outHeight)
        return;

    float3 rgb00 = SampleRgb(base);
    float3 rgb10 = SampleRgb(uint2(min(base.x + 1, outWidth - 1), base.y));
    float3 rgb01 = SampleRgb(uint2(base.x, min(base.y + 1, outHeight - 1)));
    float3 rgb11 = SampleRgb(uint2(min(base.x + 1, outWidth - 1), min(base.y + 1, outHeight - 1)));

    OutY[base] = RgbToYLimited709(rgb00);
    if (base.x + 1 < outWidth)
        OutY[uint2(base.x + 1, base.y)] = RgbToYLimited709(rgb10);
    if (base.y + 1 < outHeight)
        OutY[uint2(base.x, base.y + 1)] = RgbToYLimited709(rgb01);
    if (base.x + 1 < outWidth && base.y + 1 < outHeight)
        OutY[uint2(base.x + 1, base.y + 1)] = RgbToYLimited709(rgb11);

    float3 avg = 0.25 * (rgb00 + rgb10 + rgb01 + rgb11);
    OutUV[tid.xy] = RgbToUvLimited709(avg);
}
"#;

const HLSL_RGB_TO_P010: &str = r#"
cbuffer CscParams : register(b0)
{
    uint outWidth;
    uint outHeight;
    uint rotation;
    uint isHdr;
};

Texture2D<float4> SrcTex : register(t0);
SamplerState LinearClamp : register(s0);
RWTexture2D<unorm float> OutY : register(u0);
RWTexture2D<unorm float2> OutUV : register(u1);

float3 LinearToPq(float3 lin)
{
    float3 y = saturate(max(lin, 0.0) * (80.0 / 10000.0));
    float3 ym = pow(y, 0.1593017578125);
    float3 num = 0.8359375 + 18.8515625 * ym;
    float3 den = 1.0 + 18.6875 * ym;
    return pow(saturate(num / den), 78.84375);
}

float3 SampleRgb(uint2 outCoord)
{
    float2 uv = (float2(outCoord) + 0.5) / float2(max(outWidth, 1), max(outHeight, 1));
    float2 srcUv = uv;
    if (rotation == 1) {
        srcUv = float2(uv.y, 1.0 - uv.x);
    } else if (rotation == 2) {
        srcUv = float2(1.0 - uv.x, 1.0 - uv.y);
    } else if (rotation == 3) {
        srcUv = float2(1.0 - uv.y, uv.x);
    }
    float4 c = SrcTex.SampleLevel(LinearClamp, srcUv, 0.0);
    float3 lin = (isHdr != 0) ? c.rgb : pow(saturate(c.rgb), 2.2);
    return LinearToPq(lin);
}

float RgbToY2020(float3 rgb)
{
    return saturate(0.2627 * rgb.r + 0.6780 * rgb.g + 0.0593 * rgb.b);
}

float2 RgbToUv2020(float3 rgb)
{
    float y = RgbToY2020(rgb);
    float u = (rgb.b - y) / 1.8814 + 0.5;
    float v = (rgb.r - y) / 1.4746 + 0.5;
    return saturate(float2(u, v));
}

[numthreads(8, 8, 1)]
void main(uint3 tid : SV_DispatchThreadID)
{
    uint2 base = tid.xy * 2;
    if (base.x >= outWidth || base.y >= outHeight)
        return;

    float3 rgb00 = SampleRgb(base);
    float3 rgb10 = SampleRgb(uint2(min(base.x + 1, outWidth - 1), base.y));
    float3 rgb01 = SampleRgb(uint2(base.x, min(base.y + 1, outHeight - 1)));
    float3 rgb11 = SampleRgb(uint2(min(base.x + 1, outWidth - 1), min(base.y + 1, outHeight - 1)));

    OutY[base] = RgbToY2020(rgb00);
    if (base.x + 1 < outWidth)
        OutY[uint2(base.x + 1, base.y)] = RgbToY2020(rgb10);
    if (base.y + 1 < outHeight)
        OutY[uint2(base.x, base.y + 1)] = RgbToY2020(rgb01);
    if (base.x + 1 < outWidth && base.y + 1 < outHeight)
        OutY[uint2(base.x + 1, base.y + 1)] = RgbToY2020(rgb11);

    float3 avg = 0.25 * (rgb00 + rgb10 + rgb01 + rgb11);
    OutUV[tid.xy] = RgbToUv2020(avg);
}
"#;

const HLSL_RGB_TO_BGRA: &str = r#"
cbuffer CscParams : register(b0)
{
    uint outWidth;
    uint outHeight;
    uint rotation;
    uint isHdr;
};

Texture2D<float4> SrcTex : register(t0);
SamplerState LinearClamp : register(s0);
RWTexture2D<unorm float4> OutBgra : register(u0);

float3 ToneMapReinhard(float3 hdr)
{
    float3 x = max(hdr, 0.0);
    float3 mapped = x / (1.0 + x);
    return pow(saturate(mapped), 1.0 / 2.2);
}

[numthreads(8, 8, 1)]
void main(uint3 tid : SV_DispatchThreadID)
{
    if (tid.x >= outWidth || tid.y >= outHeight)
        return;

    float2 uv = (float2(tid.xy) + 0.5) / float2(max(outWidth, 1), max(outHeight, 1));
    float2 srcUv = uv;
    if (rotation == 1) {
        srcUv = float2(uv.y, 1.0 - uv.x);
    } else if (rotation == 2) {
        srcUv = float2(1.0 - uv.x, 1.0 - uv.y);
    } else if (rotation == 3) {
        srcUv = float2(1.0 - uv.y, uv.x);
    }
    float4 c = SrcTex.SampleLevel(LinearClamp, srcUv, 0.0);
    float3 rgb = (isHdr != 0) ? ToneMapReinhard(c.rgb) : saturate(c.rgb);
    OutBgra[tid.xy] = float4(rgb, 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct CscConstants {
    out_width: u32,
    out_height: u32,
    rotation: u32,
    is_hdr: u32,
}

struct TargetSlot {
    tex: ID3D11Texture2D,
    uav_y: ID3D11UnorderedAccessView,
    uav_uv: Option<ID3D11UnorderedAccessView>,
}

/// Create a multithread-protected D3D11 device with video support on the default hardware adapter.
pub fn create_video_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    create_video_d3d11_device_for_vendor(None)
}

/// Create a multithread-protected D3D11 video device pinned to a specific GPU PCI vendor ID
/// (e.g. `0x10DE` NVIDIA, `0x1002` AMD, `0x8086` Intel) for dual-GPU / Optimus hosts.
/// Falls back to the default hardware adapter when `preferred_vendor_id` is `None`.
pub fn create_video_d3d11_device_for_vendor(
    preferred_vendor_id: Option<u32>,
) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let flags = D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT;
    let levels = [D3D_FEATURE_LEVEL_11_0];

    if let Some(vendor_id) = preferred_vendor_id {
        let factory: IDXGIFactory1 =
            unsafe { CreateDXGIFactory1() }.context("CreateDXGIFactory1 failed")?;
        let mut idx = 0u32;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
            idx += 1;
            let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
                continue;
            };
            if desc.VendorId != vendor_id {
                continue;
            }
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            let hr = unsafe {
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    Default::default(),
                    flags,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            };
            if hr.is_ok() {
                if let (Some(device), Some(context)) = (device, context) {
                    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                        unsafe {
                            let _ = mt.SetMultithreadProtected(true);
                        }
                    }
                    return Ok((device, context));
                }
            }
        }
        bail!("no D3D11 hardware adapter found for vendor 0x{vendor_id:04X}");
    }

    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            flags,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .context("D3D11CreateDevice(HARDWARE | VIDEO_SUPPORT) failed")?;
    }
    let device = device.context("D3D11CreateDevice returned null device")?;
    let context = context.context("D3D11CreateDevice returned null context")?;
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }
    Ok((device, context))
}

/// Enumerate all hardware DXGI GPU adapters (excluding Microsoft Basic Render Driver unless alone).
pub fn enumerate_hardware_gpus() -> Vec<GpuAdapterInfo> {
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return Vec::new();
    };
    let mut all = Vec::new();
    let mut seen_luids = std::collections::HashSet::new();
    let mut idx = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
        idx += 1;
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        let luid_key = (desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart);
        if !seen_luids.insert(luid_key) {
            continue;
        }
        let end = desc
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.Description.len());
        let description = String::from_utf16_lossy(&desc.Description[..end]);
        let driver_ver = unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }.unwrap_or(0);
        let v0 = ((driver_ver >> 48) & 0xFFFF) as u16;
        let v1 = ((driver_ver >> 32) & 0xFFFF) as u16;
        let v2 = ((driver_ver >> 16) & 0xFFFF) as u16;
        let v3 = (driver_ver & 0xFFFF) as u16;
        all.push(GpuAdapterInfo {
            description,
            vendor_id: format!("0x{:04X}", desc.VendorId),
            device_id: format!("0x{:04X}", desc.DeviceId),
            driver_version: format!("{v0}.{v1}.{v2}.{v3}"),
        });
    }
    let hw: Vec<GpuAdapterInfo> = all
        .iter()
        .filter(|g| !g.vendor_id.eq_ignore_ascii_case("0x1414"))
        .cloned()
        .collect();
    if hw.is_empty() { all } else { hw }
}

/// Query primary DXGI GPU vendor/device IDs and UMD driver version for capability cache fingerprinting.
pub fn query_primary_gpu_info() -> Option<GpuAdapterInfo> {
    enumerate_hardware_gpus().into_iter().next()
}

/// Cross-adapter BGRA staging bridge for Optimus/dual-GPU laptops where DXGI capture runs on
/// Intel/AMD iGPU (Adapter 0) while NVENC runs on the discrete NVIDIA GPU (Adapter 1).
pub struct CrossAdapterBridge {
    src_dev_raw: usize,
    width: u32,
    height: u32,
    src_staging: ID3D11Texture2D,
    dst_tex: ID3D11Texture2D,
    cpu_buf: Vec<u8>,
}

impl CrossAdapterBridge {
    pub fn transfer(
        slot: &mut Option<Self>,
        src_dev: &ID3D11Device,
        src_ctx: &ID3D11DeviceContext,
        src_tex: &ID3D11Texture2D,
        dst_dev: &ID3D11Device,
        dst_ctx: &ID3D11DeviceContext,
    ) -> Result<ID3D11Texture2D> {
        let mut sdesc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src_tex.GetDesc(&mut sdesc) };
        let src_dev_raw = src_dev.as_raw() as usize;
        let needs_init = slot.as_ref().is_none_or(|b| {
            b.src_dev_raw != src_dev_raw || b.width != sdesc.Width || b.height != sdesc.Height
        });
        if needs_init {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: sdesc.Width,
                Height: sdesc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: sdesc.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            };
            let mut src_staging = None;
            unsafe { src_dev.CreateTexture2D(&staging_desc, None, Some(&mut src_staging)) }
                .context("CreateTexture2D(cross-adapter src staging) failed")?;
            let dst_desc = D3D11_TEXTURE2D_DESC {
                Width: sdesc.Width,
                Height: sdesc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: sdesc.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let mut dst_tex = None;
            unsafe { dst_dev.CreateTexture2D(&dst_desc, None, Some(&mut dst_tex)) }
                .context("CreateTexture2D(cross-adapter dst) failed")?;
            *slot = Some(Self {
                src_dev_raw,
                width: sdesc.Width,
                height: sdesc.Height,
                src_staging: src_staging.context("missing src_staging")?,
                dst_tex: dst_tex.context("missing dst_tex")?,
                cpu_buf: Vec::new(),
            });
        }
        let bridge = slot.as_mut().unwrap();
        let bpp = if sdesc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
            8usize
        } else {
            4usize
        };
        let row_bytes = (bridge.width as usize) * bpp;
        let total_bytes = row_bytes * (bridge.height as usize);
        bridge.cpu_buf.resize(total_bytes, 0);

        let _km_guard = lock_shared_texture(src_tex, 100)?;
        let src_mt = src_dev.cast::<ID3D11Multithread>().ok();
        unsafe {
            if let Some(mt) = &src_mt {
                mt.Enter();
            }
            src_ctx.CopyResource(&bridge.src_staging, src_tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            let map_res = src_ctx
                .Map(&bridge.src_staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .context("Map(cross-adapter staging) failed");
            if map_res.is_ok() {
                let pitch = mapped.RowPitch as usize;
                let base = mapped.pData as *const u8;
                for row in 0..(bridge.height as usize) {
                    std::ptr::copy_nonoverlapping(
                        base.add(row * pitch),
                        bridge.cpu_buf.as_mut_ptr().add(row * row_bytes),
                        row_bytes,
                    );
                }
                src_ctx.Unmap(&bridge.src_staging, 0);
            }
            if let Some(mt) = &src_mt {
                mt.Leave();
            }
            drop(_km_guard);
            map_res?;
        }

        let dst_mt = dst_dev.cast::<ID3D11Multithread>().ok();
        unsafe {
            if let Some(mt) = &dst_mt {
                mt.Enter();
            }
            dst_ctx.UpdateSubresource(
                &bridge.dst_tex,
                0,
                None,
                bridge.cpu_buf.as_ptr().cast(),
                row_bytes as u32,
                0,
            );
            if let Some(mt) = &dst_mt {
                mt.Leave();
            }
        }
        Ok(bridge.dst_tex.clone())
    }
}

/// Single-pass D3D11 Compute Shader preprocessor performing GPU scaling, rotation,
/// HDR tone mapping/PQ, and RGB -> NV12/P010 conversion with staging CPU readback support.
pub struct D3D11Preprocessor {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    multithread: Option<ID3D11Multithread>,
    shader: ID3D11ComputeShader,
    sampler: ID3D11SamplerState,
    cbuffer: ID3D11Buffer,
    output_format: PreprocessFormat,
    width: u32,
    height: u32,
    uav_slots: Vec<TargetSlot>,
    pool_idx: usize,
    staging_nv12: Option<ID3D11Texture2D>,
    cached_srvs: [Option<(usize, ID3D11ShaderResourceView)>; 3],
    cached_srv_next: usize,
}

impl D3D11Preprocessor {
    pub fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        width: u32,
        height: u32,
        output_format: PreprocessFormat,
    ) -> Result<Self> {
        let multithread = device.cast::<ID3D11Multithread>().ok();
        if let Some(mt) = &multithread {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        let aligned_w = ((width.max(2)) + 1) & !1;
        let aligned_h = ((height.max(2)) + 1) & !1;
        let shader = compile_compute_shader(&device, output_format)?;
        let sampler = create_linear_sampler(&device)?;
        let cbuffer = create_constant_buffer(&device)?;
        let mut uav_slots = Vec::with_capacity(POOL_SIZE);
        for _ in 0..POOL_SIZE {
            uav_slots.push(create_target_slot(
                &device,
                aligned_w,
                aligned_h,
                output_format,
            )?);
        }

        Ok(Self {
            device,
            context,
            multithread,
            shader,
            sampler,
            cbuffer,
            output_format,
            width: aligned_w,
            height: aligned_h,
            uav_slots,
            pool_idx: 0,
            staging_nv12: None,
            cached_srvs: [None, None, None],
            cached_srv_next: 0,
        })
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    pub fn output_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn output_format(&self) -> PreprocessFormat {
        self.output_format
    }

    /// Convert, rotate, and scale `src_tex` directly into a pooled `NV12` / `P010` / `BGRA8`
    /// UAV GPU texture without an intermediate `CopyResource` or redundant pipeline `Flush`.
    pub fn process(
        &mut self,
        src_tex: &ID3D11Texture2D,
        src_format: CapturePixelFormat,
        rotation: CaptureRotation,
    ) -> Result<(ID3D11Texture2D, u32)> {
        let t0 = Instant::now();
        let slot_idx = self.pool_idx % self.uav_slots.len();
        self.pool_idx = self.pool_idx.wrapping_add(1);
        let out_tex = self.uav_slots[slot_idx].tex.clone();
        let uav_y = self.uav_slots[slot_idx].uav_y.clone();
        let uav_uv = self.uav_slots[slot_idx].uav_uv.clone();

        let src_raw = src_tex.as_raw() as usize;
        let cached = self
            .cached_srvs
            .iter()
            .flatten()
            .find(|(k, _)| *k == src_raw)
            .map(|(_, srv)| srv.clone());
        let srv = if let Some(s) = cached {
            s
        } else {
            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { src_tex.GetDesc(&mut src_desc) };
            let srv_fmt = match src_desc.Format {
                DXGI_FORMAT_R16G16B16A16_FLOAT => DXGI_FORMAT_R16G16B16A16_FLOAT,
                _ => DXGI_FORMAT_B8G8R8A8_UNORM,
            };
            let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: srv_fmt,
                ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                    },
                },
            };
            let mut srv: Option<ID3D11ShaderResourceView> = None;
            unsafe {
                self.device
                    .CreateShaderResourceView(src_tex, Some(&srv_desc), Some(&mut srv))
            }
            .context("CreateShaderResourceView on capture texture failed")?;
            let srv = srv.context("missing capture SRV")?;
            let slot = self.cached_srv_next % self.cached_srvs.len();
            self.cached_srv_next = self.cached_srv_next.wrapping_add(1);
            self.cached_srvs[slot] = Some((src_raw, srv.clone()));
            srv
        };

        let _km_guard = lock_shared_texture(src_tex, 100)?;

        let rot_u32 = match rotation {
            CaptureRotation::Identity => 0,
            CaptureRotation::Rotate90 => 1,
            CaptureRotation::Rotate180 => 2,
            CaptureRotation::Rotate270 => 3,
        };
        let is_hdr = u32::from(src_format == CapturePixelFormat::Rgba16Float);
        let constants = CscConstants {
            out_width: self.width,
            out_height: self.height,
            rotation: rot_u32,
            is_hdr,
        };

        unsafe {
            if let Some(mt) = &self.multithread {
                mt.Enter();
            }
            let dispatch_res = (|| -> Result<()> {
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(
                        &self.cbuffer,
                        0,
                        D3D11_MAP_WRITE_DISCARD,
                        0,
                        Some(&mut mapped),
                    )
                    .context("Map CSC constant buffer failed")?;
                std::ptr::copy_nonoverlapping(
                    &constants as *const CscConstants as *const u8,
                    mapped.pData.cast(),
                    size_of::<CscConstants>(),
                );
                self.context.Unmap(&self.cbuffer, 0);

                self.context.CSSetShader(&self.shader, None);
                let cbufs = [Some(self.cbuffer.clone())];
                self.context.CSSetConstantBuffers(0, Some(&cbufs));
                let samplers = [Some(self.sampler.clone())];
                self.context.CSSetSamplers(0, Some(&samplers));
                let srvs = [Some(srv)];
                self.context.CSSetShaderResources(0, Some(&srvs));

                let uav_count = if uav_uv.is_some() { 2 } else { 1 };
                let uavs = [Some(uav_y), uav_uv];
                self.context
                    .CSSetUnorderedAccessViews(0, uav_count, Some(uavs.as_ptr()), None);

                let (gx, gy) = match self.output_format {
                    PreprocessFormat::Bgra8 => (
                        self.width.div_ceil(8).max(1),
                        self.height.div_ceil(8).max(1),
                    ),
                    PreprocessFormat::Nv12 | PreprocessFormat::P010 => (
                        (self.width / 2).div_ceil(8).max(1),
                        (self.height / 2).div_ceil(8).max(1),
                    ),
                };
                self.context.Dispatch(gx, gy, 1);

                let null_uavs: [Option<ID3D11UnorderedAccessView>; 2] = [None, None];
                self.context
                    .CSSetUnorderedAccessViews(0, uav_count, Some(null_uavs.as_ptr()), None);
                let null_srvs = [None];
                self.context.CSSetShaderResources(0, Some(&null_srvs));
                Ok(())
            })();
            if let Some(mt) = &self.multithread {
                mt.Leave();
            }
            dispatch_res?;
        }

        let convert_us = t0.elapsed().as_micros() as u32;
        Ok((out_tex, convert_us))
    }

    /// Read back a processed `DXGI_FORMAT_NV12` GPU texture to tight CPU `Y` and `UV` planes.
    pub fn readback_nv12(
        &mut self,
        src_tex: &ID3D11Texture2D,
        y_out: &mut Vec<u8>,
        uv_out: &mut Vec<u8>,
    ) -> Result<()> {
        if self.staging_nv12.is_none() {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: self.width,
                Height: self.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            };
            let mut staging = None;
            unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut staging)) }
                .context("CreateTexture2D(NV12 staging) failed")?;
            self.staging_nv12 = staging;
        }
        let staging = self.staging_nv12.as_ref().unwrap().clone();
        readback_d3d11_nv12_with_staging(
            &self.context,
            &self.multithread,
            &staging,
            src_tex,
            0,
            self.width,
            self.height,
            y_out,
            uv_out,
        )
    }
}

/// Upload a CPU BGRA8 image into a GPU `ID3D11Texture2D` suitable for `D3D11Preprocessor`.
pub fn upload_bgra_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    stride: u32,
    bgra: &[u8],
) -> Result<ID3D11Texture2D> {
    let row_bytes = (width as usize) * 4;
    if bgra.len() < (stride as usize) * (height as usize) || (stride as usize) < row_bytes {
        bail!(
            "invalid BGRA buffer size {} for {}x{} stride={}",
            bgra.len(),
            width,
            height,
            stride
        );
    }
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
        ..Default::default()
    };
    let sub = D3D11_SUBRESOURCE_DATA {
        pSysMem: bgra.as_ptr().cast(),
        SysMemPitch: stride,
        SysMemSlicePitch: 0,
    };
    let mut tex = None;
    unsafe { device.CreateTexture2D(&desc, Some(&sub), Some(&mut tex)) }
        .context("CreateTexture2D(BGRA upload) failed")?;
    tex.context("CreateTexture2D(BGRA upload) returned None")
}

/// Read back any `DXGI_FORMAT_NV12` GPU texture (e.g. D3D11VA output) into tight `Y` and `UV` buffers.
pub fn readback_d3d11_nv12_to_cpu(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    src_tex: &ID3D11Texture2D,
    subresource: u32,
    width: u32,
    height: u32,
) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { src_tex.GetDesc(&mut src_desc) };
    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: src_desc.Width,
        Height: src_desc.Height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        ..Default::default()
    };
    let mut staging = None;
    unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
        .context("CreateTexture2D(readback NV12 staging) failed")?;
    let staging = staging.context("CreateTexture2D(staging) returned None")?;
    let mt = device.cast::<ID3D11Multithread>().ok();
    let mut y_out = Vec::new();
    let mut uv_out = Vec::new();
    readback_d3d11_nv12_with_staging(
        context,
        &mt,
        &staging,
        src_tex,
        subresource,
        width,
        height,
        &mut y_out,
        &mut uv_out,
    )?;
    Ok((y_out, uv_out))
}

#[allow(clippy::too_many_arguments)]
fn readback_d3d11_nv12_with_staging(
    context: &ID3D11DeviceContext,
    multithread: &Option<ID3D11Multithread>,
    staging: &ID3D11Texture2D,
    src_tex: &ID3D11Texture2D,
    subresource: u32,
    width: u32,
    height: u32,
    y_out: &mut Vec<u8>,
    uv_out: &mut Vec<u8>,
) -> Result<()> {
    let w = (width & !1) as usize;
    let h = (height & !1) as usize;
    let mut st_desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { staging.GetDesc(&mut st_desc) };
    let total_h = st_desc.Height as usize;

    unsafe {
        if let Some(mt) = multithread {
            mt.Enter();
        }
        let res = (|| -> Result<()> {
            context.CopySubresourceRegion(staging, 0, 0, 0, 0, src_tex, subresource, None);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .context("Map(NV12 staging) failed")?;
            let pitch = mapped.RowPitch as usize;
            let base = mapped.pData as *const u8;
            y_out.resize(w * h, 0);
            for row in 0..h {
                std::ptr::copy_nonoverlapping(
                    base.add(row * pitch),
                    y_out.as_mut_ptr().add(row * w),
                    w,
                );
            }
            let uv_base = base.add(total_h * pitch);
            let ch = h / 2;
            uv_out.resize(w * ch, 0);
            for row in 0..ch {
                std::ptr::copy_nonoverlapping(
                    uv_base.add(row * pitch),
                    uv_out.as_mut_ptr().add(row * w),
                    w,
                );
            }
            context.Unmap(staging, 0);
            Ok(())
        })();
        if let Some(mt) = multithread {
            mt.Leave();
        }
        res
    }
}

/// CPU BT.709 Limited-Range (16..235) BGRA8 -> tight NV12 converter for software encoders (`OpenH264`/`VP9`).
pub fn bgra_to_nv12_cpu(
    width: u32,
    height: u32,
    stride: u32,
    bgra: &[u8],
    y_out: &mut Vec<u8>,
    uv_out: &mut Vec<u8>,
) -> Result<()> {
    let w = (width & !1) as usize;
    let h = (height & !1) as usize;
    let s = stride as usize;
    if w == 0 || h == 0 || s < w * 4 || bgra.len() < s * h {
        bail!("invalid BGRA input for CPU NV12 conversion");
    }
    y_out.resize(w * h, 0);
    uv_out.resize(w * (h / 2), 0);

    for row in 0..h {
        let src_row = &bgra[row * s..row * s + w * 4];
        let dst_y = &mut y_out[row * w..(row + 1) * w];
        for col in 0..w {
            let p = &src_row[col * 4..col * 4 + 4];
            let b = p[0] as f32;
            let g = p[1] as f32;
            let r = p[2] as f32;
            let y_full = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            let y = (16.0 + (219.0 / 255.0) * y_full).clamp(16.0, 235.0);
            dst_y[col] = y.round() as u8;
        }
    }

    for crow in 0..(h / 2) {
        let r0 = &bgra[(crow * 2) * s..(crow * 2) * s + w * 4];
        let r1 = &bgra[(crow * 2 + 1) * s..(crow * 2 + 1) * s + w * 4];
        let dst_uv = &mut uv_out[crow * w..(crow + 1) * w];
        for ccol in 0..(w / 2) {
            let i0 = ccol * 8;
            let i1 = i0 + 4;
            let b = 0.25 * (r0[i0] as f32 + r0[i1] as f32 + r1[i0] as f32 + r1[i1] as f32);
            let g = 0.25
                * (r0[i0 + 1] as f32 + r0[i1 + 1] as f32 + r1[i0 + 1] as f32 + r1[i1 + 1] as f32);
            let r = 0.25
                * (r0[i0 + 2] as f32 + r0[i1 + 2] as f32 + r1[i0 + 2] as f32 + r1[i1 + 2] as f32);
            let u_full = -0.114572 * r - 0.385428 * g + 0.5 * b;
            let v_full = 0.5 * r - 0.454153 * g - 0.045847 * b;
            let u = (128.0 + (224.0 / 255.0) * u_full).clamp(16.0, 240.0);
            let v = (128.0 + (224.0 / 255.0) * v_full).clamp(16.0, 240.0);
            dst_uv[ccol * 2] = u.round() as u8;
            dst_uv[ccol * 2 + 1] = v.round() as u8;
        }
    }
    Ok(())
}

pub(crate) fn compile_csc_bytecode(output_format: PreprocessFormat) -> Result<ID3DBlob> {
    let (source, label) = match output_format {
        PreprocessFormat::Nv12 => (HLSL_RGB_TO_NV12, c"rgb_to_nv12.hlsl"),
        PreprocessFormat::P010 => (HLSL_RGB_TO_P010, c"rgb_to_p010.hlsl"),
        PreprocessFormat::Bgra8 => (HLSL_RGB_TO_BGRA, c"rgb_to_bgra.hlsl"),
    };
    let mut code: Option<ID3DBlob> = None;
    let mut err: Option<ID3DBlob> = None;
    let hr = unsafe {
        D3DCompile(
            source.as_ptr() as *const _,
            source.len(),
            PCSTR(label.as_ptr() as *const _),
            None,
            None,
            PCSTR(c"main".as_ptr() as *const _),
            PCSTR(c"cs_5_0".as_ptr() as *const _),
            0,
            0,
            &mut code,
            Some(&mut err),
        )
    };
    if let Err(e) = hr {
        let detail = err
            .map(|b| unsafe {
                let ptr = b.GetBufferPointer() as *const u8;
                let len = b.GetBufferSize();
                String::from_utf8_lossy(std::slice::from_raw_parts(ptr, len)).to_string()
            })
            .unwrap_or_default();
        bail!("HLSL CSC compile failed ({e}): {detail}");
    }
    code.context("D3DCompile returned empty bytecode")
}

fn cached_csc_bytecode(output_format: PreprocessFormat) -> Result<&'static [u8]> {
    static NV12_BC: OnceLock<Vec<u8>> = OnceLock::new();
    static P010_BC: OnceLock<Vec<u8>> = OnceLock::new();
    static BGRA_BC: OnceLock<Vec<u8>> = OnceLock::new();

    let cell = match output_format {
        PreprocessFormat::Nv12 => &NV12_BC,
        PreprocessFormat::P010 => &P010_BC,
        PreprocessFormat::Bgra8 => &BGRA_BC,
    };
    if let Some(bytes) = cell.get() {
        return Ok(bytes.as_slice());
    }
    let blob = compile_csc_bytecode(output_format)?;
    let bytes = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
            .to_vec()
    };
    let _ = cell.set(bytes);
    Ok(cell.get().map(Vec::as_slice).unwrap_or(&[]))
}

fn compile_compute_shader(
    device: &ID3D11Device,
    output_format: PreprocessFormat,
) -> Result<ID3D11ComputeShader> {
    let bytes = cached_csc_bytecode(output_format)?;
    let mut shader: Option<ID3D11ComputeShader> = None;
    unsafe { device.CreateComputeShader(bytes, None, Some(&mut shader)) }
        .context("CreateComputeShader failed")?;
    shader.context("CreateComputeShader returned None")
}

fn create_linear_sampler(device: &ID3D11Device) -> Result<ID3D11SamplerState> {
    let desc = D3D11_SAMPLER_DESC {
        Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        ComparisonFunc: D3D11_COMPARISON_NEVER,
        MaxLOD: f32::MAX,
        ..Default::default()
    };
    let mut out = None;
    unsafe { device.CreateSamplerState(&desc, Some(&mut out)) }
        .context("CreateSamplerState failed")?;
    out.context("CreateSamplerState returned None")
}

fn create_constant_buffer(device: &ID3D11Device) -> Result<ID3D11Buffer> {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: size_of::<CscConstants>() as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        ..Default::default()
    };
    let mut buf: Option<ID3D11Buffer> = None;
    unsafe { device.CreateBuffer(&desc, None, Some(&mut buf)) }
        .context("CreateBuffer for CSC constants failed")?;
    buf.context("CreateBuffer returned None")
}

fn create_target_slot(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    output_format: PreprocessFormat,
) -> Result<TargetSlot> {
    let (tex_fmt, y_fmt, uv_fmt) = match output_format {
        PreprocessFormat::Nv12 => (
            DXGI_FORMAT_NV12,
            DXGI_FORMAT_R8_UNORM,
            Some(DXGI_FORMAT_R8G8_UNORM),
        ),
        PreprocessFormat::P010 => (
            DXGI_FORMAT_P010,
            DXGI_FORMAT_R16_UNORM,
            Some(DXGI_FORMAT_R16G16_UNORM),
        ),
        PreprocessFormat::Bgra8 => (
            DXGI_FORMAT_B8G8R8A8_UNORM,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            None,
        ),
    };
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: tex_fmt,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_UNORDERED_ACCESS.0) as u32,
        ..Default::default()
    };
    let mut tex: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }
        .with_context(|| format!("CreateTexture2D({output_format:?}) failed"))?;
    let tex = tex.context("CreateTexture2D returned None")?;

    let y_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
        Format: y_fmt,
        ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_UAV { MipSlice: 0 },
        },
    };
    let mut uav_y: Option<ID3D11UnorderedAccessView> = None;
    unsafe { device.CreateUnorderedAccessView(&tex, Some(&y_desc), Some(&mut uav_y)) }
        .context("CreateUnorderedAccessView(Y) failed")?;

    let uav_uv = if let Some(uv_fmt) = uv_fmt {
        let uv_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
            Format: uv_fmt,
            ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_UAV { MipSlice: 0 },
            },
        };
        let mut uav: Option<ID3D11UnorderedAccessView> = None;
        unsafe { device.CreateUnorderedAccessView(&tex, Some(&uv_desc), Some(&mut uav)) }
            .context("CreateUnorderedAccessView(UV) failed")?;
        Some(uav.context("missing UV UAV")?)
    } else {
        None
    };

    Ok(TargetSlot {
        tex,
        uav_y: uav_y.context("missing Y UAV")?,
        uav_uv,
    })
}

/// Shared GPU capture-to-encoder input pipeline reused by Native AMF, Native NVENC, and FFmpeg
/// hardware encoders. Owns the vendor-pinned `ID3D11Device`, 8-slot `D3D11Preprocessor` ring,
/// opened DXGI shared-texture cache, and hybrid-GPU `CrossAdapterBridge`.
pub struct D3D11EncodeInput {
    device: ID3D11Device,
    context: Option<ID3D11DeviceContext>,
    preprocess: Option<D3D11Preprocessor>,
    cached_shared_src: [Option<(usize, ID3D11Texture2D)>; 3],
    cached_shared_next: usize,
    cross_adapter_bridge: Option<CrossAdapterBridge>,
    width: u32,
    height: u32,
    allow_direct_bgra: bool,
}

impl D3D11EncodeInput {
    pub fn new(
        preferred_vendor: Option<u32>,
        width: u32,
        height: u32,
        format: PreprocessFormat,
        allow_direct_bgra: bool,
    ) -> Result<Self> {
        let aligned_w = (width.max(2) + 1) & !1;
        let aligned_h = (height.max(2) + 1) & !1;
        let (device, context) = create_video_d3d11_device_for_vendor(preferred_vendor)?;
        let preprocess = D3D11Preprocessor::new(
            device.clone(),
            context.clone(),
            aligned_w,
            aligned_h,
            format,
        )
        .context("D3D11Preprocessor init failed")?;
        Ok(Self {
            device,
            context: Some(context),
            preprocess: Some(preprocess),
            cached_shared_src: [None, None, None],
            cached_shared_next: 0,
            cross_adapter_bridge: None,
            width: aligned_w,
            height: aligned_h,
            allow_direct_bgra,
        })
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    /// Convert a captured frame into an encoder-ready D3D11 texture on this device, returning
    /// `(texture, convert_us, optional_keyed_mutex_guard)`.
    pub fn prepare(
        &mut self,
        frame: &CapturedFrame,
    ) -> Result<(ID3D11Texture2D, u32, Option<KeyedMutexGuard>)> {
        let (gpu_tex, format, rotation) = match frame {
            CapturedFrame::D3D11(d3d) => {
                let shared_tex =
                    self.open_or_reuse_shared_texture(&d3d.texture, &d3d.device, &d3d.context)?;
                (shared_tex, d3d.format, d3d.rotation)
            }
            CapturedFrame::CpuBuffer {
                width,
                height,
                stride,
                format: CapturePixelFormat::Bgra8Unorm,
                rotation,
                data,
                ..
            } => {
                let tex = upload_bgra_texture(&self.device, *width, *height, *stride, data)?;
                (tex, CapturePixelFormat::Bgra8Unorm, *rotation)
            }
            CapturedFrame::CpuBuffer { .. } | CapturedFrame::GpuHandle { .. } => {
                bail!("hardware encoder expects D3D11 or BGRA8 CpuBuffer frame");
            }
        };

        if self.allow_direct_bgra
            && format == CapturePixelFormat::Bgra8Unorm
            && rotation == CaptureRotation::Identity
        {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { gpu_tex.GetDesc(&mut desc) };
            if desc.Width == self.width && desc.Height == self.height {
                let km = lock_shared_texture(&gpu_tex, 100)
                    .context("shared texture sync failed")?;
                return Ok((gpu_tex, 0, Some(km)));
            }
        }

        let pre = self
            .preprocess
            .as_mut()
            .context("missing D3D11Preprocessor")?;
        let (enc_tex, convert_us) = pre
            .process(&gpu_tex, format, rotation)
            .context("D3D11 preprocess failed")?;
        Ok((enc_tex, convert_us, None))
    }

    fn open_or_reuse_shared_texture(
        &mut self,
        src_tex: &ID3D11Texture2D,
        src_dev: &ID3D11Device,
        src_ctx: &ID3D11DeviceContext,
    ) -> Result<ID3D11Texture2D> {
        let enc_ctx = self
            .context
            .as_ref()
            .context("missing encoder D3D11DeviceContext")?;
        if src_dev.as_raw() == self.device.as_raw() {
            return Ok(src_tex.clone());
        }

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src_tex.GetDesc(&mut desc) };
        let share_mask =
            (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0) as u32;
        if (desc.MiscFlags & share_mask) != 0 {
            let raw_key = src_tex.as_raw() as usize;
            for entry in self.cached_shared_src.iter().flatten() {
                if entry.0 == raw_key {
                    return Ok(entry.1.clone());
                }
            }

            if let Ok(dxgi_res) = src_tex.cast::<IDXGIResource>() {
                if let Ok(shared_handle) = unsafe { dxgi_res.GetSharedHandle() } {
                    let mut opened: Option<ID3D11Texture2D> = None;
                    if unsafe { self.device.OpenSharedResource(shared_handle, &mut opened) }.is_ok()
                    {
                        if let Some(tex) = opened {
                            let slot = self.cached_shared_next % self.cached_shared_src.len();
                            self.cached_shared_next = self.cached_shared_next.wrapping_add(1);
                            self.cached_shared_src[slot] = Some((raw_key, tex.clone()));
                            return Ok(tex);
                        }
                    }
                }
            }
        }

        CrossAdapterBridge::transfer(
            &mut self.cross_adapter_bridge,
            src_dev,
            src_ctx,
            src_tex,
            &self.device,
            enc_ctx,
        )
        .context("cross-adapter texture transfer failed")
    }
}

impl Drop for D3D11EncodeInput {
    fn drop(&mut self) {
        self.cached_shared_src = [None, None, None];
        self.cached_shared_next = 0;
        self.cross_adapter_bridge = None;
        self.preprocess = None;
        if let Some(ctx) = self.context.take() {
            unsafe {
                ctx.Flush();
            }
            drop(ctx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preprocess_compute_shaders_compile() {
        for fmt in [
            PreprocessFormat::Nv12,
            PreprocessFormat::P010,
            PreprocessFormat::Bgra8,
        ] {
            let blob = compile_csc_bytecode(fmt).expect("compile HLSL CSC shader");
            unsafe {
                assert!(blob.GetBufferSize() > 0);
            }
        }
    }
}
