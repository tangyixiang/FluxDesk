use std::mem::size_of;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use fluxdesk_capture::{CapturePixelFormat, CaptureRotation};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_SRV_DIMENSION_TEXTURE2D, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS,
    D3D11_BIND_VIDEO_ENCODER, D3D11_BUFFER_DESC, D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_WRITE,
    D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT, D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SAMPLER_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0,
    D3D11_TEX2D_SRV, D3D11_TEX2D_UAV, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC,
    D3D11_UAV_DIMENSION_TEXTURE2D, D3D11_UNORDERED_ACCESS_VIEW_DESC,
    D3D11_UNORDERED_ACCESS_VIEW_DESC_0, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, ID3D11Buffer,
    ID3D11ComputeShader, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11SamplerState,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11UnorderedAccessView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_AYUV, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_P010,
    DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_SAMPLE_DESC,
};
use windows::core::{Interface, PCSTR};

const POOL_SIZE: usize = 12;

/// Target GPU texture layout produced by the single-pass D3D11 Compute Shader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CscOutputFormat {
    /// 8-bit 4:2:0 BT.709 Full Range (`DXGI_FORMAT_NV12`).
    #[default]
    Nv12,
    /// 10-bit 4:2:0 HDR ST.2084 PQ (`DXGI_FORMAT_P010`).
    P010,
    /// 8-bit 4:4:4 BT.709 Full Range (`DXGI_FORMAT_AYUV`, Office Sharp Mode for NVENC/QSV).
    Ayuv444,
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

float RgbToYFull709(float3 rgb)
{
    return saturate(0.2126 * rgb.r + 0.7152 * rgb.g + 0.0722 * rgb.b);
}

float2 RgbToUvFull709(float3 rgb)
{
    float u = -0.114572 * rgb.r - 0.385428 * rgb.g + 0.500000 * rgb.b + 0.5;
    float v =  0.500000 * rgb.r - 0.454153 * rgb.g - 0.045847 * rgb.b + 0.5;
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

    OutY[base] = RgbToYFull709(rgb00);
    if (base.x + 1 < outWidth)
        OutY[uint2(base.x + 1, base.y)] = RgbToYFull709(rgb10);
    if (base.y + 1 < outHeight)
        OutY[uint2(base.x, base.y + 1)] = RgbToYFull709(rgb01);
    if (base.x + 1 < outWidth && base.y + 1 < outHeight)
        OutY[uint2(base.x + 1, base.y + 1)] = RgbToYFull709(rgb11);

    float3 avg = 0.25 * (rgb00 + rgb10 + rgb01 + rgb11);
    OutUV[tid.xy] = RgbToUvFull709(avg);
}
"#;

/// 10-bit P010 HDR Compute Shader (scRGB linear -> ST.2084 PQ BT.2020 -> P010 Y/UV).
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
    // Windows scRGB 1.0 == 80 nits; normalize to 10,000 nits ST.2084 domain.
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
    return (isHdr != 0) ? LinearToPq(c.rgb) : saturate(c.rgb);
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

/// 8-bit 4:4:4 AYUV Compute Shader (BT.709 Full Range, zero chroma subsampling for crisp text).
const HLSL_RGB_TO_AYUV: &str = r#"
cbuffer CscParams : register(b0)
{
    uint outWidth;
    uint outHeight;
    uint rotation;
    uint isHdr;
};

Texture2D<float4> SrcTex : register(t0);
SamplerState LinearClamp : register(s0);
RWTexture2D<unorm float4> OutAyuv : register(u0);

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
    float3 rgb = (isHdr != 0) ? ToneMapReinhard(c.rgb) : c.rgb;

    float y = saturate(0.2126 * rgb.r + 0.7152 * rgb.g + 0.0722 * rgb.b);
    float u = saturate(-0.114572 * rgb.r - 0.385428 * rgb.g + 0.500000 * rgb.b + 0.5);
    float v = saturate( 0.500000 * rgb.r - 0.454153 * rgb.g - 0.045847 * rgb.b + 0.5);

    // DXGI_FORMAT_AYUV memory order is V, U, Y, A (mapped onto R8G8B8A8_UNORM UAV).
    OutAyuv[tid.xy] = float4(v, u, y, 1.0);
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
    uav_primary: ID3D11UnorderedAccessView,
    uav_chroma: Option<ID3D11UnorderedAccessView>,
}

/// Single-pass D3D11 Compute Shader converter producing pooled GPU-resident NV12, P010 (10-bit HDR),
/// or AYUV (4:4:4 Office Sharp Mode) textures with inline bilinear scaling and rotation.
pub struct D3D11ColorConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    multithread: Option<ID3D11Multithread>,
    output_format: CscOutputFormat,
    shader: ID3D11ComputeShader,
    sampler: ID3D11SamplerState,
    const_buf: ID3D11Buffer,
    cached_src_srv: Option<(usize, CapturePixelFormat, ID3D11ShaderResourceView)>,
    uav_slot: TargetSlot,
    output_pool: Vec<ID3D11Texture2D>,
    next_slot: usize,
    width: u32,
    height: u32,
}

unsafe impl Send for D3D11ColorConverter {}

impl D3D11ColorConverter {
    pub fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        Self::new_with_format(device, context, width, height, CscOutputFormat::Nv12)
    }

    pub fn new_with_format(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        width: u32,
        height: u32,
        output_format: CscOutputFormat,
    ) -> Result<Self> {
        let aligned_w = ((width.max(2)) + 1) & !1;
        let aligned_h = ((height.max(2)) + 1) & !1;

        let shader = compile_compute_shader(&device, output_format)?;
        let sampler = create_linear_sampler(&device)?;
        let const_buf = create_constant_buffer(&device)?;
        let uav_slot = create_target_slot(&device, aligned_w, aligned_h, output_format)?;
        let output_pool = create_output_pool(&device, aligned_w, aligned_h, output_format)?;
        let multithread = device.cast::<ID3D11Multithread>().ok();
        if let Some(mt) = &multithread {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        Ok(Self {
            device,
            context,
            multithread,
            output_format,
            shader,
            sampler,
            const_buf,
            cached_src_srv: None,
            uav_slot,
            output_pool,
            next_slot: 0,
            width: aligned_w,
            height: aligned_h,
        })
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn output_format(&self) -> CscOutputFormat {
        self.output_format
    }

    /// Compute effective output dimensions accounting for 90/270-degree display rotation.
    pub fn effective_rotated_dimensions(
        src_w: u32,
        src_h: u32,
        rotation: CaptureRotation,
    ) -> (u32, u32) {
        match rotation {
            CaptureRotation::Rotate90 | CaptureRotation::Rotate270 => (src_h, src_w),
            CaptureRotation::Identity | CaptureRotation::Rotate180 => (src_w, src_h),
        }
    }

    pub fn convert(
        &mut self,
        src_tex: &ID3D11Texture2D,
        src_fmt: CapturePixelFormat,
        rotation: CaptureRotation,
        out_w: u32,
        out_h: u32,
    ) -> Result<(ID3D11Texture2D, u32)> {
        let t0 = Instant::now();
        let aligned_w = ((out_w.max(2)) + 1) & !1;
        let aligned_h = ((out_h.max(2)) + 1) & !1;
        if aligned_w != self.width || aligned_h != self.height {
            self.uav_slot = create_target_slot(&self.device, aligned_w, aligned_h, self.output_format)?;
            self.output_pool = create_output_pool(&self.device, aligned_w, aligned_h, self.output_format)?;
            self.next_slot = 0;
            self.width = aligned_w;
            self.height = aligned_h;
        }

        let src_key = src_tex.as_raw() as usize;
        let need_srv = self
            .cached_src_srv
            .as_ref()
            .map(|(k, f, _)| *k != src_key || *f != src_fmt)
            .unwrap_or(true);
        if need_srv {
            let srv_fmt = match src_fmt {
                CapturePixelFormat::Rgba16Float => DXGI_FORMAT_R16G16B16A16_FLOAT,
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
            let mut created: Option<ID3D11ShaderResourceView> = None;
            unsafe {
                self.device
                    .CreateShaderResourceView(src_tex, Some(&srv_desc), Some(&mut created))
            }
            .context("CreateShaderResourceView for CSC source failed")?;
            let view = created.context("CreateShaderResourceView returned None")?;
            self.cached_src_srv = Some((src_key, src_fmt, view));
        }
        let srv = self.cached_src_srv.as_ref().map(|(_, _, v)| v.clone());

        let rot_id = match rotation {
            CaptureRotation::Identity => 0,
            CaptureRotation::Rotate90 => 1,
            CaptureRotation::Rotate180 => 2,
            CaptureRotation::Rotate270 => 3,
        };
        let params = CscConstants {
            out_width: self.width,
            out_height: self.height,
            rotation: rot_id,
            is_hdr: u32::from(src_fmt == CapturePixelFormat::Rgba16Float),
        };

        let out_tex = self.output_pool[self.next_slot].clone();
        self.next_slot = (self.next_slot + 1) % self.output_pool.len();

        unsafe {
            // Serialize the entire stateful immediate-context sequence against background async MFT threads.
            if let Some(mt) = &self.multithread {
                mt.Enter();
            }
            let dispatch_res = (|| -> Result<()> {
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&self.const_buf, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                    .context("Map CSC constant buffer failed")?;
                std::ptr::copy_nonoverlapping(&params as *const CscConstants, mapped.pData.cast(), 1);
                self.context.Unmap(&self.const_buf, 0);

                self.context.CSSetShader(&self.shader, None);
                let cbs = [Some(self.const_buf.clone())];
                self.context.CSSetConstantBuffers(0, Some(&cbs));
                let samplers = [Some(self.sampler.clone())];
                self.context.CSSetSamplers(0, Some(&samplers));
                let srvs = [srv];
                self.context.CSSetShaderResources(0, Some(&srvs));

                if let Some(ref chroma_uav) = self.uav_slot.uav_chroma {
                    let uavs = [Some(self.uav_slot.uav_primary.clone()), Some(chroma_uav.clone())];
                    self.context
                        .CSSetUnorderedAccessViews(0, 2, Some(uavs.as_ptr()), None);
                    let gx = (self.width / 2).div_ceil(8);
                    let gy = (self.height / 2).div_ceil(8);
                    self.context.Dispatch(gx, gy, 1);
                    let null_uavs = [None, None];
                    self.context
                        .CSSetUnorderedAccessViews(0, 2, Some(null_uavs.as_ptr()), None);
                } else {
                    let uavs = [Some(self.uav_slot.uav_primary.clone())];
                    self.context
                        .CSSetUnorderedAccessViews(0, 1, Some(uavs.as_ptr()), None);
                    let gx = self.width.div_ceil(8);
                    let gy = self.height.div_ceil(8);
                    self.context.Dispatch(gx, gy, 1);
                    let null_uavs = [None];
                    self.context
                        .CSSetUnorderedAccessViews(0, 1, Some(null_uavs.as_ptr()), None);
                }

                let null_srvs = [None];
                self.context.CSSetShaderResources(0, Some(&null_srvs));
                // Resolve UAV surface into a clean non-UAV texture so fixed-function video encoders
                // never read compressed/un-resolved UAV memory (e.g. Gen12+ render/compute compression).
                // The encoder runs on the same D3D11 device so GPU command order is preserved without
                // stalling the CPU on a D3D11_QUERY_EVENT wait.
                self.context.CopyResource(&out_tex, &self.uav_slot.tex);
                self.context.Flush();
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
}

pub(crate) fn compile_csc_bytecode(output_format: CscOutputFormat) -> Result<ID3DBlob> {
    let (source, label) = match output_format {
        CscOutputFormat::Nv12 => (HLSL_RGB_TO_NV12, c"rgb_to_nv12.hlsl"),
        CscOutputFormat::P010 => (HLSL_RGB_TO_P010, c"rgb_to_p010.hlsl"),
        CscOutputFormat::Ayuv444 => (HLSL_RGB_TO_AYUV, c"rgb_to_ayuv.hlsl"),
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

fn compile_compute_shader(
    device: &ID3D11Device,
    output_format: CscOutputFormat,
) -> Result<ID3D11ComputeShader> {
    let blob = compile_csc_bytecode(output_format)?;
    let bytes = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
    };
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

fn create_output_pool(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    output_format: CscOutputFormat,
) -> Result<Vec<ID3D11Texture2D>> {
    let tex_fmt = match output_format {
        CscOutputFormat::Nv12 => DXGI_FORMAT_NV12,
        CscOutputFormat::P010 => DXGI_FORMAT_P010,
        CscOutputFormat::Ayuv444 => DXGI_FORMAT_AYUV,
    };
    let mut pool = Vec::with_capacity(POOL_SIZE);
    let preferred_flags = (D3D11_BIND_VIDEO_ENCODER.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
    let fallback_flags = D3D11_BIND_SHADER_RESOURCE.0 as u32;
    let mut active_flags = preferred_flags;
    for idx in 0..POOL_SIZE {
        let mut desc = D3D11_TEXTURE2D_DESC {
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
            BindFlags: active_flags,
            ..Default::default()
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        let res = unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) };
        if res.is_err() && idx == 0 && active_flags != fallback_flags {
            active_flags = fallback_flags;
            desc.BindFlags = active_flags;
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }
                .with_context(|| format!("CreateTexture2D({output_format:?} encoder pool) failed"))?;
        } else {
            res.with_context(|| format!("CreateTexture2D({output_format:?} encoder pool) failed"))?;
        }
        pool.push(tex.context("CreateTexture2D returned None")?);
    }
    Ok(pool)
}

fn create_target_slot(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    output_format: CscOutputFormat,
) -> Result<TargetSlot> {
    let tex_fmt = match output_format {
        CscOutputFormat::Nv12 => DXGI_FORMAT_NV12,
        CscOutputFormat::P010 => DXGI_FORMAT_P010,
        CscOutputFormat::Ayuv444 => DXGI_FORMAT_AYUV,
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

    match output_format {
        CscOutputFormat::Nv12 | CscOutputFormat::P010 => {
            let (y_fmt, uv_fmt) = if output_format == CscOutputFormat::P010 {
                (DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM)
            } else {
                (DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM)
            };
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

            let uv_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
                Format: uv_fmt,
                ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_UAV { MipSlice: 0 },
                },
            };
            let mut uav_uv: Option<ID3D11UnorderedAccessView> = None;
            unsafe { device.CreateUnorderedAccessView(&tex, Some(&uv_desc), Some(&mut uav_uv)) }
                .context("CreateUnorderedAccessView(UV) failed")?;

            Ok(TargetSlot {
                tex,
                uav_primary: uav_y.context("missing Y UAV")?,
                uav_chroma: Some(uav_uv.context("missing UV UAV")?),
            })
        }
        CscOutputFormat::Ayuv444 => {
            let ayuv_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_UAV { MipSlice: 0 },
                },
            };
            let mut uav: Option<ID3D11UnorderedAccessView> = None;
            unsafe { device.CreateUnorderedAccessView(&tex, Some(&ayuv_desc), Some(&mut uav)) }
                .context("CreateUnorderedAccessView(AYUV) failed")?;
            Ok(TargetSlot {
                tex,
                uav_primary: uav.context("missing AYUV UAV")?,
                uav_chroma: None,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotated_dimensions_swap_on_90_and_270() {
        assert_eq!(
            D3D11ColorConverter::effective_rotated_dimensions(1920, 1080, CaptureRotation::Rotate90),
            (1080, 1920)
        );
        assert_eq!(
            D3D11ColorConverter::effective_rotated_dimensions(1920, 1080, CaptureRotation::Rotate270),
            (1080, 1920)
        );
        assert_eq!(
            D3D11ColorConverter::effective_rotated_dimensions(1920, 1080, CaptureRotation::Rotate180),
            (1920, 1080)
        );
    }

    #[test]
    fn all_three_csc_compute_shaders_compile() {
        for fmt in [
            CscOutputFormat::Nv12,
            CscOutputFormat::P010,
            CscOutputFormat::Ayuv444,
        ] {
            let blob = compile_csc_bytecode(fmt).expect("compile HLSL CSC shader");
            unsafe {
                assert!(blob.GetBufferSize() > 0);
            }
        }
    }
}
