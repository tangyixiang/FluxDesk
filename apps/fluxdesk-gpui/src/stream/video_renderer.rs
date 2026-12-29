use anyhow::Result;
use fluxdesk_core::{DecodedVideoFrame, VideoScaleMode};

/// Compute destination rectangle `[x, y, w, h]` inside a viewport according to the chosen scale mode.
pub fn compute_video_rect(
    view_w: u32,
    view_h: u32,
    video_w: u32,
    video_h: u32,
    mode: VideoScaleMode,
) -> (f32, f32, f32, f32) {
    let vw = view_w.max(1) as f32;
    let vh = view_h.max(1) as f32;
    if video_w == 0 || video_h == 0 || mode == VideoScaleMode::Stretch {
        return (0.0, 0.0, vw, vh);
    }
    let fw = video_w as f32;
    let fh = video_h as f32;
    let scale = match mode {
        VideoScaleMode::Contain => (vw / fw).min(vh / fh),
        VideoScaleMode::Cover => (vw / fw).max(vh / fh),
        VideoScaleMode::Stretch => return (0.0, 0.0, vw, vh),
        VideoScaleMode::Original => (vw / fw).min(vh / fh).min(1.0),
    };
    let draw_w = (fw * scale).max(1.0);
    let draw_h = (fh * scale).max(1.0);
    let draw_x = (vw - draw_w) * 0.5;
    let draw_y = (vh - draw_h) * 0.5;
    (draw_x, draw_y, draw_w, draw_h)
}

#[cfg(target_os = "windows")]
mod win32_impl {
    use std::mem::size_of;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    use anyhow::{Context, Result};
    use fluxdesk_core::{D3D11DecodedFrame, DecodedVideoFrame, VideoScaleMode};
    use tracing::{debug, info, warn};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
        D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D, ID3DBlob,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC,
        D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT, D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE,
        D3D11_SAMPLER_DESC, D3D11_SDK_VERSION, D3D11_SHADER_RESOURCE_VIEW_DESC,
        D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV, D3D11_TEXTURE_ADDRESS_CLAMP,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT,
        D3D11CreateDevice, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
        ID3D11PixelShader, ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView,
        ID3D11Texture2D, ID3D11VertexShader,
    };
    use windows::Win32::Graphics::DirectComposition::{
        DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_P010,
        DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R16_UNORM,
        DXGI_FORMAT_R16G16_UNORM, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
        DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_DISCARD,
        DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2, IDXGISwapChain2,
    };
    use windows::Win32::System::Threading::WaitForSingleObjectEx;
    use windows::core::{Interface, PCSTR};

    use super::compute_video_rect;

    const MATTE_BG_RGBA: [f32; 4] = [0.0667, 0.0745, 0.0902, 1.0];

    const HLSL_VIDEO_VS: &str = r#"
cbuffer VideoParams : register(b0) {
    float2 uv_scale;
    float2 uv_max;
    uint is_full_range;
    uint sharpen;
    float2 _pad;
};
struct VSOut {
    float4 pos : SV_POSITION;
    float2 uv : TEXCOORD0;
};
VSOut main(uint id : SV_VertexID) {
    VSOut o;
    float2 grid = float2((id << 1) & 2, id & 2);
    o.pos = float4(grid * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    o.uv = grid * uv_scale;
    return o;
}
"#;

    const HLSL_NV12_TO_RGBA_PS: &str = r#"
cbuffer VideoParams : register(b0) {
    float2 uv_scale;
    float2 uv_max;
    uint is_full_range;
    uint sharpen;
    float2 _pad;
};
Texture2D<float> YTex : register(t0);
Texture2D<float2> UVTex : register(t1);
SamplerState LinearClamp : register(s0);

struct VSOut {
    float4 pos : SV_POSITION;
    float2 uv : TEXCOORD0;
};

// 5-tap Catmull-Rom Bicubic filter on luma plane for crisp desktop text scaling.
float sample_bicubic_y(float2 uv, float2 tex_size) {
    float2 inv_size = 1.0 / max(tex_size, float2(1.0, 1.0));
    float2 sample_pos = uv * tex_size;
    float2 tc1 = floor(sample_pos - 0.5) + 0.5;
    float2 f = sample_pos - tc1;
    float2 f2 = f * f;
    float2 f3 = f2 * f;

    float2 w0 = f2 - 0.5 * (f3 + f);
    float2 w1 = 1.5 * f3 - 2.5 * f2 + 1.0;
    float2 w3 = 0.5 * (f3 - f2);
    float2 w2 = 1.0 - w0 - w1 - w3;

    float2 w12 = w1 + w2;
    float2 offset12 = w2 / max(w12, float2(1e-4, 1e-4));

    float2 tc0 = clamp((tc1 - 1.0) * inv_size, float2(0.0, 0.0), uv_max);
    float2 tc3 = clamp((tc1 + 2.0) * inv_size, float2(0.0, 0.0), uv_max);
    float2 tc12 = clamp((tc1 + offset12) * inv_size, float2(0.0, 0.0), uv_max);

    float s0 = YTex.Sample(LinearClamp, float2(tc12.x, tc0.y)) * (w12.x * w0.y);
    float s1 = YTex.Sample(LinearClamp, float2(tc0.x, tc12.y)) * (w0.x * w12.y);
    float s2 = YTex.Sample(LinearClamp, float2(tc12.x, tc12.y)) * (w12.x * w12.y);
    float s3 = YTex.Sample(LinearClamp, float2(tc3.x, tc12.y)) * (w3.x * w12.y);
    float s4 = YTex.Sample(LinearClamp, float2(tc12.x, tc3.y)) * (w12.x * w3.y);
    float wsum = (w12.x * w0.y) + (w0.x * w12.y) + (w12.x * w12.y) + (w3.x * w12.y) + (w12.x * w3.y);
    return saturate((s0 + s1 + s2 + s3 + s4) / max(wsum, 1e-4));
}

float4 main(VSOut input) : SV_TARGET {
    float2 uv_clamped = clamp(input.uv, float2(0.0, 0.0), uv_max);
    uint tw = 1;
    uint th = 1;
    YTex.GetDimensions(tw, th);
    float2 tex_size = float2((float)tw, (float)th);
    float y_raw = sample_bicubic_y(uv_clamped, tex_size);
    if (sharpen != 0) {
        float2 step_uv = 1.0 / max(tex_size, float2(1.0, 1.0));
        float yn = YTex.Sample(LinearClamp, clamp(uv_clamped + float2(0.0, -step_uv.y), float2(0.0, 0.0), uv_max));
        float ys = YTex.Sample(LinearClamp, clamp(uv_clamped + float2(0.0, step_uv.y), float2(0.0, 0.0), uv_max));
        float yw = YTex.Sample(LinearClamp, clamp(uv_clamped + float2(-step_uv.x, 0.0), float2(0.0, 0.0), uv_max));
        float ye = YTex.Sample(LinearClamp, clamp(uv_clamped + float2(step_uv.x, 0.0), float2(0.0, 0.0), uv_max));
        float ymin = min(y_raw, min(min(yn, ys), min(yw, ye)));
        float ymax = max(y_raw, max(max(yn, ys), max(yw, ye)));
        float amp = sqrt(saturate(min(ymin, 1.0 - ymax) / max(ymax, 1e-3)));
        float w = -0.12 * amp;
        y_raw = saturate((y_raw + w * (yn + ys + yw + ye)) / max(1.0 + 4.0 * w, 1e-3));
    }
    float2 uv_raw = UVTex.Sample(LinearClamp, uv_clamped);
    float y = (is_full_range != 0)
        ? y_raw
        : saturate((y_raw - (16.0 / 255.0)) * (255.0 / 219.0));
    float2 uv = (is_full_range != 0)
        ? (uv_raw - float2(0.5, 0.5))
        : ((uv_raw - float2(128.0 / 255.0, 128.0 / 255.0)) * (255.0 / 224.0));
    float r = y + 1.5748 * uv.y;
    float g = y - 0.187324 * uv.x - 0.468124 * uv.y;
    float b = y + 1.8556 * uv.x;
    return float4(saturate(float3(r, g, b)), 1.0);
}
"#;

    const HLSL_YUV444_TO_RGBA_PS: &str = r#"
cbuffer VideoParams : register(b0) {
    float2 uv_scale;
    float2 uv_max;
    uint is_full_range;
    uint sharpen;
    float2 _pad;
};
Texture2D<float> YTex : register(t0);
Texture2D<float> UTex : register(t1);
Texture2D<float> VTex : register(t2);
SamplerState LinearClamp : register(s0);

struct VSOut {
    float4 pos : SV_POSITION;
    float2 uv : TEXCOORD0;
};

float sample_bicubic_plane(Texture2D<float> tex, float2 uv, float2 tex_size) {
    float2 inv_size = 1.0 / max(tex_size, float2(1.0, 1.0));
    float2 sample_pos = uv * tex_size;
    float2 tc1 = floor(sample_pos - 0.5) + 0.5;
    float2 f = sample_pos - tc1;
    float2 f2 = f * f;
    float2 f3 = f2 * f;

    float2 w0 = f2 - 0.5 * (f3 + f);
    float2 w1 = 1.5 * f3 - 2.5 * f2 + 1.0;
    float2 w3 = 0.5 * (f3 - f2);
    float2 w2 = 1.0 - w0 - w1 - w3;

    float2 w12 = w1 + w2;
    float2 offset12 = w2 / max(w12, float2(1e-4, 1e-4));

    float2 tc0 = clamp((tc1 - 1.0) * inv_size, float2(0.0, 0.0), uv_max);
    float2 tc3 = clamp((tc1 + 2.0) * inv_size, float2(0.0, 0.0), uv_max);
    float2 tc12 = clamp((tc1 + offset12) * inv_size, float2(0.0, 0.0), uv_max);

    float s0 = tex.Sample(LinearClamp, float2(tc12.x, tc0.y)) * (w12.x * w0.y);
    float s1 = tex.Sample(LinearClamp, float2(tc0.x, tc12.y)) * (w0.x * w12.y);
    float s2 = tex.Sample(LinearClamp, float2(tc12.x, tc12.y)) * (w12.x * w12.y);
    float s3 = tex.Sample(LinearClamp, float2(tc3.x, tc12.y)) * (w3.x * w12.y);
    float s4 = tex.Sample(LinearClamp, float2(tc12.x, tc3.y)) * (w12.x * w3.y);
    float wsum = (w12.x * w0.y) + (w0.x * w12.y) + (w12.x * w12.y) + (w3.x * w12.y) + (w12.x * w3.y);
    return saturate((s0 + s1 + s2 + s3 + s4) / max(wsum, 1e-4));
}

float4 main(VSOut input) : SV_TARGET {
    float2 uv_clamped = clamp(input.uv, float2(0.0, 0.0), uv_max);
    uint tw = 1;
    uint th = 1;
    YTex.GetDimensions(tw, th);
    float2 tex_size = float2((float)tw, (float)th);
    float y_raw = sample_bicubic_plane(YTex, uv_clamped, tex_size);
    if (sharpen != 0) {
        float2 step_uv = 1.0 / max(tex_size, float2(1.0, 1.0));
        float yn = YTex.Sample(LinearClamp, clamp(uv_clamped + float2(0.0, -step_uv.y), float2(0.0, 0.0), uv_max));
        float ys = YTex.Sample(LinearClamp, clamp(uv_clamped + float2(0.0, step_uv.y), float2(0.0, 0.0), uv_max));
        float yw = YTex.Sample(LinearClamp, clamp(uv_clamped + float2(-step_uv.x, 0.0), float2(0.0, 0.0), uv_max));
        float ye = YTex.Sample(LinearClamp, clamp(uv_clamped + float2(step_uv.x, 0.0), float2(0.0, 0.0), uv_max));
        float ymin = min(y_raw, min(min(yn, ys), min(yw, ye)));
        float ymax = max(y_raw, max(max(yn, ys), max(yw, ye)));
        float amp = sqrt(saturate(min(ymin, 1.0 - ymax) / max(ymax, 1e-3)));
        float w = -0.15 * amp;
        y_raw = saturate((y_raw + w * (yn + ys + yw + ye)) / max(1.0 + 4.0 * w, 1e-3));
    }
    float u_raw = UTex.Sample(LinearClamp, uv_clamped);
    float v_raw = VTex.Sample(LinearClamp, uv_clamped);
    float y = (is_full_range != 0)
        ? y_raw
        : saturate((y_raw - (16.0 / 255.0)) * (255.0 / 219.0));
    float2 uv = (is_full_range != 0)
        ? (float2(u_raw, v_raw) - float2(0.5, 0.5))
        : ((float2(u_raw, v_raw) - float2(128.0 / 255.0, 128.0 / 255.0)) * (255.0 / 224.0));
    float r = y + 1.5748 * uv.y;
    float g = y - 0.187324 * uv.x - 0.468124 * uv.y;
    float b = y + 1.8556 * uv.x;
    return float4(saturate(float3(r, g, b)), 1.0);
}
"#;

    const HLSL_P010_TO_RGBA_PS: &str = r#"
cbuffer VideoParams : register(b0) {
    float2 uv_scale;
    float2 uv_max;
    uint is_full_range;
    uint sharpen;
    float2 _pad;
};
Texture2D<float> YTex : register(t0);
Texture2D<float2> UVTex : register(t1);
SamplerState LinearClamp : register(s0);

struct VSOut {
    float4 pos : SV_POSITION;
    float2 uv : TEXCOORD0;
};

float3 pq_to_linear(float3 pq) {
    const float m1 = 0.1593017578125;
    const float m2 = 78.84375;
    const float c1 = 0.8359375;
    const float c2 = 18.8515625;
    const float c3 = 18.6875;
    float3 p = pow(max(pq, float3(0.0, 0.0, 0.0)), 1.0 / m2);
    float3 num = max(p - c1, float3(0.0, 0.0, 0.0));
    float3 den = max(c2 - c3 * p, float3(1e-6, 1e-6, 1e-6));
    return pow(num / den, 1.0 / m1);
}

float4 main(VSOut input) : SV_TARGET {
    float2 uv_clamped = clamp(input.uv, float2(0.0, 0.0), uv_max);
    float y_raw = YTex.Sample(LinearClamp, uv_clamped);
    if (sharpen != 0) {
        uint tw = 1;
        uint th = 1;
        YTex.GetDimensions(tw, th);
        float2 step_uv = 1.0 / max(float2((float)tw, (float)th), float2(1.0, 1.0));
        float yn = YTex.Sample(LinearClamp, clamp(uv_clamped + float2(0.0, -step_uv.y), float2(0.0, 0.0), uv_max));
        float ys = YTex.Sample(LinearClamp, clamp(uv_clamped + float2(0.0, step_uv.y), float2(0.0, 0.0), uv_max));
        float yw = YTex.Sample(LinearClamp, clamp(uv_clamped + float2(-step_uv.x, 0.0), float2(0.0, 0.0), uv_max));
        float ye = YTex.Sample(LinearClamp, clamp(uv_clamped + float2(step_uv.x, 0.0), float2(0.0, 0.0), uv_max));
        float ymin = min(y_raw, min(min(yn, ys), min(yw, ye)));
        float ymax = max(y_raw, max(max(yn, ys), max(yw, ye)));
        float amp = sqrt(saturate(min(ymin, 1.0 - ymax) / max(ymax, 1e-3)));
        float w = -0.12 * amp;
        y_raw = saturate((y_raw + w * (yn + ys + yw + ye)) / max(1.0 + 4.0 * w, 1e-3));
    }
    float2 uv_raw = UVTex.Sample(LinearClamp, uv_clamped);
    float y = (is_full_range != 0)
        ? y_raw
        : saturate((y_raw - (64.0 / 1023.0)) * (1023.0 / 876.0));
    float2 uv = (is_full_range != 0)
        ? (uv_raw - float2(0.5, 0.5))
        : ((uv_raw - float2(0.5, 0.5)) * (1023.0 / 896.0));
    float r = y + 1.4746 * uv.y;
    float g = y - 0.164553 * uv.x - 0.571353 * uv.y;
    float b = y + 1.8814 * uv.x;
    float3 lin = pq_to_linear(saturate(float3(r, g, b))) * 12.0;
    float3 mapped = lin / (1.0 + lin);
    float3 srgb = pow(saturate(mapped), 1.0 / 2.2);
    return float4(srgb, 1.0);
}
"#;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct VideoParamsCbuf {
        uv_scale: [f32; 2],
        uv_max: [f32; 2],
        is_full_range: u32,
        sharpen: u32,
        _pad: [f32; 2],
    }

    pub(crate) fn compile_video_shaders() -> Result<(ID3DBlob, ID3DBlob, ID3DBlob, ID3DBlob)> {
        let vs_blob = compile_hlsl(HLSL_VIDEO_VS, b"main\0", b"vs_5_0\0")?;
        let ps_blob = compile_hlsl(HLSL_NV12_TO_RGBA_PS, b"main\0", b"ps_5_0\0")?;
        let ps444_blob = compile_hlsl(HLSL_YUV444_TO_RGBA_PS, b"main\0", b"ps_5_0\0")?;
        let psp010_blob = compile_hlsl(HLSL_P010_TO_RGBA_PS, b"main\0", b"ps_5_0\0")?;
        Ok((vs_blob, ps_blob, ps444_blob, psp010_blob))
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum RenderSourceMode {
        GpuNv12,
        GpuP010,
        CpuNv12,
        CpuYuv444,
    }

    struct PipelineState {
        device_raw: usize,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        multithread: Option<ID3D11Multithread>,
        comp_device: IDCompositionDevice,
        comp_target: IDCompositionTarget,
        _comp_visual: IDCompositionVisual,
        swap_chain: IDXGISwapChain2,
        waitable_object: HANDLE,
        rtv: Option<ID3D11RenderTargetView>,
        vs: ID3D11VertexShader,
        ps: ID3D11PixelShader,
        ps_yuv444: ID3D11PixelShader,
        ps_p010: ID3D11PixelShader,
        sampler: ID3D11SamplerState,
        cbuffer: ID3D11Buffer,
        nv12_tex: Option<ID3D11Texture2D>,
        y_srv: Option<ID3D11ShaderResourceView>,
        uv_srv: Option<ID3D11ShaderResourceView>,
        nv12_tex_size: (u32, u32),
        nv12_tex_is_p010: bool,
        cpu_y_tex: Option<ID3D11Texture2D>,
        cpu_uv_tex: Option<ID3D11Texture2D>,
        cpu_y_srv: Option<ID3D11ShaderResourceView>,
        cpu_uv_srv: Option<ID3D11ShaderResourceView>,
        cpu_tex_size: (u32, u32),
        cpu_u_tex: Option<ID3D11Texture2D>,
        cpu_v_tex: Option<ID3D11Texture2D>,
        cpu_u_srv: Option<ID3D11ShaderResourceView>,
        cpu_v_srv: Option<ID3D11ShaderResourceView>,
        cpu_444_size: (u32, u32),
        source_mode: RenderSourceMode,
    }

    impl Drop for PipelineState {
        fn drop(&mut self) {
            unsafe {
                let _ = self.comp_target.SetRoot(None);
                let _ = self.comp_device.Commit();
                if !self.waitable_object.is_invalid() {
                    let _ = CloseHandle(self.waitable_object);
                }
            }
        }
    }

    /// DirectComposition bottom-layer video renderer bound below GPUI's topmost visual.
    pub struct DirectCompositionVideoLayer {
        hwnd: HWND,
        client_w: u32,
        client_h: u32,
        video_w: u32,
        video_h: u32,
        scale_mode: VideoScaleMode,
        sharpen: bool,
        last_uv_scale: (f32, f32),
        last_uv_max: (f32, f32),
        last_is_full_range: bool,
        pipeline: Option<PipelineState>,
        render_us_ema: AtomicU32,
        last_diag_at: Instant,
        diag_ok: u32,
        diag_last_sub: u32,
        diag_last_hr: i32,
    }

    unsafe impl Send for DirectCompositionVideoLayer {}

    impl DirectCompositionVideoLayer {
        pub fn new(hwnd: HWND, client_w: u32, client_h: u32) -> Result<Self> {
            let (device, context) = create_fallback_d3d11_device()?;
            let w = client_w.max(1);
            let h = client_h.max(1);
            let pipeline = Some(PipelineState::new(hwnd, device, context, w, h)?);
            let mut layer = Self {
                hwnd,
                client_w: w,
                client_h: h,
                video_w: 0,
                video_h: 0,
                scale_mode: VideoScaleMode::Contain,
                sharpen: true,
                last_uv_scale: (1.0, 1.0),
                last_uv_max: (1.0, 1.0),
                last_is_full_range: true,
                pipeline,
                render_us_ema: AtomicU32::new(0),
                last_diag_at: Instant::now(),
                diag_ok: 0,
                diag_last_sub: 0,
                diag_last_hr: 0,
            };
            layer.clear_matte()?;
            Ok(layer)
        }

        pub fn resize(&mut self, width: u32, height: u32) {
            let w = width.max(1);
            let h = height.max(1);
            if self.client_w == w && self.client_h == h {
                return;
            }
            self.client_w = w;
            self.client_h = h;
            if let Some(p) = self.pipeline.as_mut() {
                if let Err(err) = p.resize(w, h) {
                    warn!("video swapchain resize failed: {err:#}");
                    return;
                }
            }
            if self.video_w == 0 || self.video_h == 0 {
                let _ = self.clear_matte();
            } else {
                let (ux, uy) = self.last_uv_scale;
                let (mx, my) = self.last_uv_max;
                let _ = self.draw_current_nv12(ux, uy, mx, my, self.last_is_full_range);
            }
        }

        pub fn render_frame(&mut self, frame: &DecodedVideoFrame) -> Result<()> {
            let t0 = Instant::now();
            match frame {
                DecodedVideoFrame::D3D11(d3d) => self.render_d3d11(d3d)?,
                DecodedVideoFrame::CpuNv12 {
                    y_plane,
                    uv_plane,
                    y_stride,
                    uv_stride,
                    width,
                    height,
                    is_full_range,
                    ..
                } => self.render_cpu_nv12(
                    *width,
                    *height,
                    y_plane,
                    *y_stride,
                    uv_plane,
                    *uv_stride,
                    *is_full_range,
                )?,
                DecodedVideoFrame::CpuYuv444 {
                    y_plane,
                    u_plane,
                    v_plane,
                    y_stride,
                    u_stride,
                    v_stride,
                    width,
                    height,
                    is_full_range,
                    ..
                } => self.render_cpu_yuv444(
                    *width,
                    *height,
                    y_plane,
                    *y_stride,
                    u_plane,
                    *u_stride,
                    v_plane,
                    *v_stride,
                    *is_full_range,
                )?,
            }
            let us = t0.elapsed().as_micros() as u32;
            let prev = self.render_us_ema.load(Ordering::Relaxed);
            let next = if prev == 0 {
                us
            } else {
                ((prev as u64 * 3 + us as u64) / 4) as u32
            };
            self.render_us_ema.store(next, Ordering::Relaxed);
            Ok(())
        }

        pub fn set_scale_mode(&mut self, mode: VideoScaleMode) {
            if self.scale_mode == mode {
                return;
            }
            self.scale_mode = mode;
            if self.video_w > 0 && self.video_h > 0 {
                let (ux, uy) = self.last_uv_scale;
                let (mx, my) = self.last_uv_max;
                let _ = self.draw_current_nv12(ux, uy, mx, my, self.last_is_full_range);
            }
        }

        pub fn set_sharpen(&mut self, enabled: bool) {
            if self.sharpen == enabled {
                return;
            }
            self.sharpen = enabled;
            if self.video_w > 0 && self.video_h > 0 {
                let (ux, uy) = self.last_uv_scale;
                let (mx, my) = self.last_uv_max;
                let _ = self.draw_current_nv12(ux, uy, mx, my, self.last_is_full_range);
            }
        }

        #[allow(dead_code)]
        pub fn render_p50_us(&self) -> u32 {
            self.render_us_ema.load(Ordering::Relaxed)
        }

        fn clear_matte(&mut self) -> Result<()> {
            let Some(p) = self.pipeline.as_ref() else {
                return Ok(());
            };
            let Some(rtv) = p.rtv.as_ref() else {
                return Ok(());
            };
            unsafe {
                p.context.ClearRenderTargetView(rtv, &MATTE_BG_RGBA);
                p.swap_chain.Present(0, DXGI_PRESENT(0)).ok()?;
                p.comp_device.Commit()?;
            }
            Ok(())
        }

        fn render_d3d11(&mut self, frame: &D3D11DecodedFrame) -> Result<()> {
            let incoming_raw = frame.device.as_raw() as usize;
            let same_device = self
                .pipeline
                .as_ref()
                .is_some_and(|p| p.device_raw == incoming_raw);
            if !same_device {
                let old_raw = self.pipeline.as_ref().map(|p| p.device_raw).unwrap_or(0);
                debug!(
                    old = old_raw,
                    new = incoming_raw,
                    "adopting MFT decoder D3D11 device for zero-copy DirectComposition swapchain"
                );
                self.pipeline = None;
                match PipelineState::new(
                    self.hwnd,
                    frame.device.clone(),
                    frame.context.clone(),
                    self.client_w,
                    self.client_h,
                ) {
                    Ok(p) => self.pipeline = Some(p),
                    Err(err) => {
                        if let Ok((fb_dev, fb_ctx)) = create_fallback_d3d11_device() {
                            self.pipeline =
                                PipelineState::new(self.hwnd, fb_dev, fb_ctx, self.client_w, self.client_h)
                                    .ok();
                        }
                        return Err(err);
                    }
                }
            }

            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { frame.texture.GetDesc(&mut src_desc) };
            let is_p010 = match src_desc.Format {
                DXGI_FORMAT_NV12 => false,
                DXGI_FORMAT_P010 => true,
                other => {
                    anyhow::bail!("unexpected D3D11 decoded texture format: {:?}", other);
                }
            };
            let tex_w = src_desc.Width.max(2);
            let tex_h = src_desc.Height.max(2);

            let p = self.pipeline.as_mut().context("video pipeline missing")?;
            p.ensure_gpu_yuv_texture(tex_w, tex_h, is_p010)?;
            let dst_tex = p
                .nv12_tex
                .as_ref()
                .context("gpu yuv staging srv texture missing")?;

            unsafe {
                if let Some(mt) = &p.multithread {
                    mt.Enter();
                }
                p.context.CopySubresourceRegion(
                    dst_tex,
                    0,
                    0,
                    0,
                    0,
                    &frame.texture,
                    frame.subresource_index,
                    None,
                );
                if let Some(mt) = &p.multithread {
                    mt.Leave();
                }
            }
            if let Some(p) = self.pipeline.as_mut() {
                p.source_mode = if is_p010 {
                    RenderSourceMode::GpuP010
                } else {
                    RenderSourceMode::GpuNv12
                };
            }
            self.diag_last_sub = frame.subresource_index;
            self.diag_ok = self.diag_ok.saturating_add(1);

            self.video_w = frame.width.max(1);
            self.video_h = frame.height.max(1);
            let uv_x = (self.video_w as f32 / tex_w as f32).clamp(0.01, 1.0);
            let uv_y = (self.video_h as f32 / tex_h as f32).clamp(0.01, 1.0);
            let uv_max_x = (uv_x - 0.5 / tex_w as f32).max(0.0);
            let uv_max_y = (uv_y - 0.5 / tex_h as f32).max(0.0);
            self.last_uv_scale = (uv_x, uv_y);
            self.last_uv_max = (uv_max_x, uv_max_y);
            self.last_is_full_range = frame.is_full_range;
            let res = self.draw_current_nv12(uv_x, uv_y, uv_max_x, uv_max_y, frame.is_full_range);
            if self.last_diag_at.elapsed() >= std::time::Duration::from_secs(2) {
                self.last_diag_at = Instant::now();
                info!(
                    "client render stats (2s): ok={} sub={} present_hr=0x{:08x} ren={:.1}ms video={}x{} client={}x{}",
                    self.diag_ok,
                    self.diag_last_sub,
                    self.diag_last_hr as u32,
                    self.render_us_ema.load(Ordering::Relaxed) as f32 / 1000.0,
                    self.video_w,
                    self.video_h,
                    self.client_w,
                    self.client_h
                );
                self.diag_ok = 0;
            }
            res
        }

        fn render_cpu_nv12(
            &mut self,
            width: u32,
            height: u32,
            y_plane: &[u8],
            y_stride: usize,
            uv_plane: &[u8],
            uv_stride: usize,
            is_full_range: bool,
        ) -> Result<()> {
            let w = (width & !1).max(2);
            let h = (height & !1).max(2);
            if y_stride < (w as usize)
                || uv_stride < (w as usize)
                || y_plane.len() < y_stride * (h as usize)
                || uv_plane.len() < uv_stride * ((h / 2) as usize)
            {
                anyhow::bail!("invalid CpuNv12 plane stride/length");
            }
            let p = self.pipeline.as_mut().context("video pipeline missing")?;
            p.ensure_cpu_nv12_textures(w, h)?;
            let y_tex = p
                .cpu_y_tex
                .as_ref()
                .context("cpu nv12 y texture missing")?;
            let uv_tex = p
                .cpu_uv_tex
                .as_ref()
                .context("cpu nv12 uv texture missing")?;

            unsafe {
                if let Some(mt) = &p.multithread {
                    mt.Enter();
                }
                let upload_res = (|| -> Result<()> {
                    upload_dynamic_plane(
                        &p.context,
                        y_tex,
                        y_plane,
                        y_stride,
                        w as usize,
                        h as usize,
                    )?;
                    upload_dynamic_plane(
                        &p.context,
                        uv_tex,
                        uv_plane,
                        uv_stride,
                        w as usize,
                        (h / 2) as usize,
                    )?;
                    Ok(())
                })();
                if let Some(mt) = &p.multithread {
                    mt.Leave();
                }
                upload_res?;
            }
            p.source_mode = RenderSourceMode::CpuNv12;
            self.video_w = width.max(1);
            self.video_h = height.max(1);
            let uv_max_x = (1.0 - 0.5 / w as f32).max(0.0);
            let uv_max_y = (1.0 - 0.5 / h as f32).max(0.0);
            self.last_uv_scale = (1.0, 1.0);
            self.last_uv_max = (uv_max_x, uv_max_y);
            self.last_is_full_range = is_full_range;
            self.draw_current_nv12(1.0, 1.0, uv_max_x, uv_max_y, is_full_range)
        }

        #[allow(clippy::too_many_arguments)]
        fn render_cpu_yuv444(
            &mut self,
            width: u32,
            height: u32,
            y_plane: &[u8],
            y_stride: usize,
            u_plane: &[u8],
            u_stride: usize,
            v_plane: &[u8],
            v_stride: usize,
            is_full_range: bool,
        ) -> Result<()> {
            let w = width.max(2);
            let h = height.max(2);
            if y_stride < (w as usize)
                || u_stride < (w as usize)
                || v_stride < (w as usize)
                || y_plane.len() < y_stride * (h as usize)
                || u_plane.len() < u_stride * (h as usize)
                || v_plane.len() < v_stride * (h as usize)
            {
                anyhow::bail!("invalid CpuYuv444 plane stride/length");
            }
            let p = self.pipeline.as_mut().context("video pipeline missing")?;
            p.ensure_cpu_yuv444_textures(w, h)?;
            let y_tex = p.cpu_y_tex.as_ref().context("cpu 444 y texture missing")?;
            let u_tex = p.cpu_u_tex.as_ref().context("cpu 444 u texture missing")?;
            let v_tex = p.cpu_v_tex.as_ref().context("cpu 444 v texture missing")?;

            unsafe {
                if let Some(mt) = &p.multithread {
                    mt.Enter();
                }
                let upload_res = (|| -> Result<()> {
                    upload_dynamic_plane(&p.context, y_tex, y_plane, y_stride, w as usize, h as usize)?;
                    upload_dynamic_plane(&p.context, u_tex, u_plane, u_stride, w as usize, h as usize)?;
                    upload_dynamic_plane(&p.context, v_tex, v_plane, v_stride, w as usize, h as usize)?;
                    Ok(())
                })();
                if let Some(mt) = &p.multithread {
                    mt.Leave();
                }
                upload_res?;
            }
            p.source_mode = RenderSourceMode::CpuYuv444;
            self.video_w = w;
            self.video_h = h;
            let uv_max_x = (1.0 - 0.5 / w as f32).max(0.0);
            let uv_max_y = (1.0 - 0.5 / h as f32).max(0.0);
            self.last_uv_scale = (1.0, 1.0);
            self.last_uv_max = (uv_max_x, uv_max_y);
            self.last_is_full_range = is_full_range;
            self.draw_current_nv12(1.0, 1.0, uv_max_x, uv_max_y, is_full_range)
        }

        fn draw_current_nv12(
            &mut self,
            uv_x: f32,
            uv_y: f32,
            uv_max_x: f32,
            uv_max_y: f32,
            is_full_range: bool,
        ) -> Result<()> {
            let p = self.pipeline.as_ref().context("video pipeline missing")?;
            let Some(rtv) = p.rtv.as_ref() else {
                anyhow::bail!("D3D11 render target missing");
            };
            let source_mode = p.source_mode;
            let srvs_to_bind: [Option<ID3D11ShaderResourceView>; 3] = match source_mode {
                RenderSourceMode::GpuNv12 | RenderSourceMode::GpuP010 => {
                    let (Some(y), Some(uv)) = (p.y_srv.as_ref(), p.uv_srv.as_ref()) else {
                        anyhow::bail!("D3D11 GPU YUV shader resources missing");
                    };
                    [Some(y.clone()), Some(uv.clone()), None]
                }
                RenderSourceMode::CpuNv12 => {
                    let (Some(y), Some(uv)) = (p.cpu_y_srv.as_ref(), p.cpu_uv_srv.as_ref()) else {
                        anyhow::bail!("D3D11 CPU NV12 shader resources missing");
                    };
                    [Some(y.clone()), Some(uv.clone()), None]
                }
                RenderSourceMode::CpuYuv444 => {
                    let (Some(y), Some(u), Some(v)) = (
                        p.cpu_y_srv.as_ref(),
                        p.cpu_u_srv.as_ref(),
                        p.cpu_v_srv.as_ref(),
                    ) else {
                        anyhow::bail!("D3D11 CPU YUV444 shader resources missing");
                    };
                    [Some(y.clone()), Some(u.clone()), Some(v.clone())]
                }
            };

            if !p.waitable_object.is_invalid() {
                unsafe {
                    let _ = WaitForSingleObjectEx(p.waitable_object, 16, false);
                }
            }

            let (vx, vy, vw, vh) = compute_video_rect(
                self.client_w,
                self.client_h,
                self.video_w,
                self.video_h,
                self.scale_mode,
            );
            let viewport = [D3D11_VIEWPORT {
                TopLeftX: vx,
                TopLeftY: vy,
                Width: vw,
                Height: vh,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }];

            unsafe {
                if let Some(mt) = &p.multithread {
                    mt.Enter();
                }
                let draw_res = (|| -> Result<()> {
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    p.context
                        .Map(&p.cbuffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                        .context("map video constant buffer")?;
                    let params = VideoParamsCbuf {
                        uv_scale: [uv_x, uv_y],
                        uv_max: [uv_max_x, uv_max_y],
                        is_full_range: u32::from(is_full_range),
                        sharpen: u32::from(self.sharpen),
                        _pad: [0.0; 2],
                    };
                    std::ptr::copy_nonoverlapping(
                        &params as *const VideoParamsCbuf as *const u8,
                        mapped.pData.cast(),
                        size_of::<VideoParamsCbuf>(),
                    );
                    p.context.Unmap(&p.cbuffer, 0);

                    let ctx = &p.context;
                    ctx.ClearRenderTargetView(rtv, &MATTE_BG_RGBA);
                    let rtvs = [Some(rtv.clone())];
                    ctx.OMSetRenderTargets(Some(&rtvs), None);
                    ctx.RSSetViewports(Some(&viewport));
                    ctx.IASetInputLayout(None);
                    ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                    ctx.VSSetShader(&p.vs, None);
                    let cbufs = [Some(p.cbuffer.clone())];
                    ctx.VSSetConstantBuffers(0, Some(&cbufs));
                    match source_mode {
                        RenderSourceMode::CpuYuv444 => ctx.PSSetShader(&p.ps_yuv444, None),
                        RenderSourceMode::GpuP010 => ctx.PSSetShader(&p.ps_p010, None),
                        RenderSourceMode::GpuNv12 | RenderSourceMode::CpuNv12 => {
                            ctx.PSSetShader(&p.ps, None)
                        }
                    }
                    ctx.PSSetConstantBuffers(0, Some(&cbufs));
                    ctx.PSSetShaderResources(0, Some(&srvs_to_bind));
                    let samplers = [Some(p.sampler.clone())];
                    ctx.PSSetSamplers(0, Some(&samplers));
                    ctx.Draw(3, 0);

                    let empty_srvs: [Option<ID3D11ShaderResourceView>; 3] = [None, None, None];
                    ctx.PSSetShaderResources(0, Some(&empty_srvs));
                    Ok(())
                })();
                if let Some(mt) = &p.multithread {
                    mt.Leave();
                }
                draw_res?;

                // VSync-aligned flip presentation eliminates micro-judder / frame-collapse when
                // frames arrive unevenly across network bursts, keeping 60/120/144Hz motion silky.
                let present_hr = p.swap_chain.Present(1, DXGI_PRESENT(0));
                self.diag_last_hr = present_hr.0;
                present_hr.ok()?;
                let _ = p.comp_device.Commit();
            }
            Ok(())
        }
    }

    impl PipelineState {
        fn new(
            hwnd: HWND,
            device: ID3D11Device,
            context: ID3D11DeviceContext,
            width: u32,
            height: u32,
        ) -> Result<Self> {
            let device_raw = device.as_raw() as usize;
            let dxgi_device: IDXGIDevice = device.cast()?;
            let adapter = unsafe { dxgi_device.GetAdapter() }?;
            let factory: IDXGIFactory2 = unsafe { adapter.GetParent() }?;

            let comp_device: IDCompositionDevice = unsafe { DCompositionCreateDevice(&dxgi_device) }
                .context("DCompositionCreateDevice failed")?;
            let comp_target = unsafe { comp_device.CreateTargetForHwnd(hwnd, false) }
                .context("CreateTargetForHwnd(topmost=false) failed")?;
            let _comp_visual = unsafe { comp_device.CreateVisual() }?;

            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width.max(1),
                Height: height.max(1),
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 3,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
            };
            let sc1 = unsafe { factory.CreateSwapChainForComposition(&device, &desc, None) }
                .context("CreateSwapChainForComposition failed")?;
            let swap_chain: IDXGISwapChain2 = sc1.cast()?;
            let waitable_object = unsafe {
                swap_chain
                    .SetMaximumFrameLatency(2)
                    .context("SetMaximumFrameLatency(2) failed")?;
                let h = swap_chain.GetFrameLatencyWaitableObject();
                _comp_visual.SetContent(&swap_chain)?;
                comp_target.SetRoot(&_comp_visual)?;
                comp_device.Commit()?;
                h
            };

            let rtv = create_backbuffer_rtv(&device, &swap_chain)?;
            let (vs_blob, ps_blob, ps444_blob, psp010_blob) = compile_video_shaders()?;
            let vs = unsafe {
                let slice = std::slice::from_raw_parts(
                    vs_blob.GetBufferPointer() as *const u8,
                    vs_blob.GetBufferSize(),
                );
                let mut out = None;
                device.CreateVertexShader(slice, None, Some(&mut out))?;
                out.context("CreateVertexShader returned None")?
            };
            let ps = unsafe {
                let slice = std::slice::from_raw_parts(
                    ps_blob.GetBufferPointer() as *const u8,
                    ps_blob.GetBufferSize(),
                );
                let mut out = None;
                device.CreatePixelShader(slice, None, Some(&mut out))?;
                out.context("CreatePixelShader returned None")?
            };
            let ps_yuv444 = unsafe {
                let slice = std::slice::from_raw_parts(
                    ps444_blob.GetBufferPointer() as *const u8,
                    ps444_blob.GetBufferSize(),
                );
                let mut out = None;
                device.CreatePixelShader(slice, None, Some(&mut out))?;
                out.context("CreatePixelShader(YUV444) returned None")?
            };
            let ps_p010 = unsafe {
                let slice = std::slice::from_raw_parts(
                    psp010_blob.GetBufferPointer() as *const u8,
                    psp010_blob.GetBufferSize(),
                );
                let mut out = None;
                device.CreatePixelShader(slice, None, Some(&mut out))?;
                out.context("CreatePixelShader(P010) returned None")?
            };

            let sampler = unsafe {
                let mut out = None;
                let sdesc = D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    ComparisonFunc: D3D11_COMPARISON_NEVER,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                };
                device.CreateSamplerState(&sdesc, Some(&mut out))?;
                out.context("CreateSamplerState returned None")?
            };

            let cbuffer = unsafe {
                let mut out = None;
                let bdesc = D3D11_BUFFER_DESC {
                    ByteWidth: size_of::<VideoParamsCbuf>() as u32,
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                };
                device.CreateBuffer(&bdesc, None, Some(&mut out))?;
                out.context("CreateBuffer returned None")?
            };

            let multithread = device.cast::<ID3D11Multithread>().ok();
            if let Some(mt) = &multithread {
                unsafe {
                    let _ = mt.SetMultithreadProtected(true);
                }
            }
            Ok(Self {
                device_raw,
                device,
                context,
                multithread,
                comp_device,
                comp_target,
                _comp_visual,
                swap_chain,
                waitable_object,
                rtv: Some(rtv),
                vs,
                ps,
                ps_yuv444,
                ps_p010,
                sampler,
                cbuffer,
                nv12_tex: None,
                y_srv: None,
                uv_srv: None,
                nv12_tex_size: (0, 0),
                nv12_tex_is_p010: false,
                cpu_y_tex: None,
                cpu_uv_tex: None,
                cpu_y_srv: None,
                cpu_uv_srv: None,
                cpu_tex_size: (0, 0),
                cpu_u_tex: None,
                cpu_v_tex: None,
                cpu_u_srv: None,
                cpu_v_srv: None,
                cpu_444_size: (0, 0),
                source_mode: RenderSourceMode::GpuNv12,
            })
        }

        fn resize(&mut self, width: u32, height: u32) -> Result<()> {
            unsafe {
                self.context.OMSetRenderTargets(None, None);
            }
            self.rtv = None;
            unsafe {
                self.context.Flush();
                self.swap_chain.ResizeBuffers(
                    0,
                    width.max(1),
                    height.max(1),
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                )?;
            }
            self.rtv = Some(create_backbuffer_rtv(&self.device, &self.swap_chain)?);
            unsafe {
                self.comp_device.Commit()?;
            }
            Ok(())
        }

        fn ensure_gpu_yuv_texture(&mut self, width: u32, height: u32, is_p010: bool) -> Result<()> {
            if self.nv12_tex.is_some()
                && self.nv12_tex_size == (width, height)
                && self.nv12_tex_is_p010 == is_p010
            {
                return Ok(());
            }
            let (tex_fmt, y_fmt, uv_fmt) = if is_p010 {
                (
                    DXGI_FORMAT_P010,
                    DXGI_FORMAT_R16_UNORM,
                    DXGI_FORMAT_R16G16_UNORM,
                )
            } else {
                (
                    DXGI_FORMAT_NV12,
                    DXGI_FORMAT_R8_UNORM,
                    DXGI_FORMAT_R8G8_UNORM,
                )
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
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let tex = unsafe {
                let mut out = None;
                self.device.CreateTexture2D(&desc, None, Some(&mut out))?;
                out.context("CreateTexture2D(GPU YUV) returned None")?
            };

            let y_srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: y_fmt,
                ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                    },
                },
            };
            let uv_srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: uv_fmt,
                ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                    },
                },
            };

            let y_srv = unsafe {
                let mut out = None;
                self.device
                    .CreateShaderResourceView(&tex, Some(&y_srv_desc), Some(&mut out))?;
                out.context("CreateShaderResourceView(Y) returned None")?
            };
            let uv_srv = unsafe {
                let mut out = None;
                self.device
                    .CreateShaderResourceView(&tex, Some(&uv_srv_desc), Some(&mut out))?;
                out.context("CreateShaderResourceView(UV) returned None")?
            };

            self.nv12_tex = Some(tex);
            self.y_srv = Some(y_srv);
            self.uv_srv = Some(uv_srv);
            self.nv12_tex_size = (width, height);
            self.nv12_tex_is_p010 = is_p010;
            Ok(())
        }

        fn ensure_cpu_nv12_textures(&mut self, width: u32, height: u32) -> Result<()> {
            if self.cpu_y_tex.is_some()
                && self.cpu_uv_tex.is_some()
                && self.cpu_tex_size == (width, height)
            {
                return Ok(());
            }
            let make_plane = |pw: u32,
                              ph: u32,
                              fmt: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT|
             -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView)> {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: pw,
                    Height: ph,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: fmt,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                };
                let tex = unsafe {
                    let mut out = None;
                    self.device.CreateTexture2D(&desc, None, Some(&mut out))?;
                    out.context("CreateTexture2D(dynamic NV12 plane) returned None")?
                };
                let srv = unsafe {
                    let mut out = None;
                    self.device
                        .CreateShaderResourceView(&tex, None, Some(&mut out))?;
                    out.context("CreateShaderResourceView(dynamic NV12 plane) returned None")?
                };
                Ok((tex, srv))
            };

            let (y_tex, y_srv) = make_plane(width, height, DXGI_FORMAT_R8_UNORM)?;
            let (uv_tex, uv_srv) = make_plane(width / 2, height / 2, DXGI_FORMAT_R8G8_UNORM)?;
            self.cpu_y_tex = Some(y_tex);
            self.cpu_uv_tex = Some(uv_tex);
            self.cpu_y_srv = Some(y_srv);
            self.cpu_uv_srv = Some(uv_srv);
            self.cpu_tex_size = (width, height);
            Ok(())
        }

        fn ensure_cpu_yuv444_textures(&mut self, width: u32, height: u32) -> Result<()> {
            if self.cpu_y_tex.is_some()
                && self.cpu_u_tex.is_some()
                && self.cpu_v_tex.is_some()
                && self.cpu_444_size == (width, height)
                && self.cpu_tex_size == (width, height)
            {
                return Ok(());
            }
            let make_r8 = |pw: u32, ph: u32| -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView)> {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: pw,
                    Height: ph,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_R8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                };
                let tex = unsafe {
                    let mut out = None;
                    self.device.CreateTexture2D(&desc, None, Some(&mut out))?;
                    out.context("CreateTexture2D(dynamic YUV444 plane) returned None")?
                };
                let srv = unsafe {
                    let mut out = None;
                    self.device
                        .CreateShaderResourceView(&tex, None, Some(&mut out))?;
                    out.context("CreateShaderResourceView(dynamic YUV444 plane) returned None")?
                };
                Ok((tex, srv))
            };
            let (y_tex, y_srv) = make_r8(width, height)?;
            let (u_tex, u_srv) = make_r8(width, height)?;
            let (v_tex, v_srv) = make_r8(width, height)?;
            self.cpu_y_tex = Some(y_tex);
            self.cpu_y_srv = Some(y_srv);
            self.cpu_u_tex = Some(u_tex);
            self.cpu_u_srv = Some(u_srv);
            self.cpu_v_tex = Some(v_tex);
            self.cpu_v_srv = Some(v_srv);
            self.cpu_tex_size = (width, height);
            self.cpu_444_size = (width, height);
            Ok(())
        }
    }

    unsafe fn upload_dynamic_plane(
        ctx: &ID3D11DeviceContext,
        tex: &ID3D11Texture2D,
        src: &[u8],
        src_stride: usize,
        row_bytes: usize,
        rows: usize,
    ) -> Result<()> {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            ctx.Map(tex, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .context("Map dynamic NV12 plane failed")?;
        }
        let dst_pitch = mapped.RowPitch as usize;
        let dst_base = mapped.pData as *mut u8;
        if dst_pitch >= row_bytes && !dst_base.is_null() {
            for r in 0..rows {
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        src.as_ptr().add(r * src_stride),
                        dst_base.add(r * dst_pitch),
                        row_bytes,
                    );
                }
            }
        }
        unsafe {
            ctx.Unmap(tex, 0);
        }
        Ok(())
    }

    fn create_fallback_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }
        Ok((
            device.context("D3D11CreateDevice returned no device")?,
            context.context("D3D11CreateDevice returned no context")?,
        ))
    }

    fn create_backbuffer_rtv(
        device: &ID3D11Device,
        swap_chain: &IDXGISwapChain2,
    ) -> Result<ID3D11RenderTargetView> {
        let backbuffer: ID3D11Texture2D = unsafe { swap_chain.GetBuffer(0) }?;
        let mut rtv = None;
        unsafe { device.CreateRenderTargetView(&backbuffer, None, Some(&mut rtv)) }?;
        rtv.context("CreateRenderTargetView returned None")
    }

    fn compile_hlsl(source: &str, entry: &[u8], target: &[u8]) -> Result<ID3DBlob> {
        let mut code = None;
        let mut err_blob = None;
        let hr = unsafe {
            D3DCompile(
                source.as_ptr().cast(),
                source.len(),
                None,
                None,
                None,
                PCSTR(entry.as_ptr()),
                PCSTR(target.as_ptr()),
                0,
                0,
                &mut code,
                Some(&mut err_blob),
            )
        };
        if let Err(err) = hr {
            let msg = err_blob
                .map(|b| unsafe {
                    std::str::from_utf8(std::slice::from_raw_parts(
                        b.GetBufferPointer() as *const u8,
                        b.GetBufferSize(),
                    ))
                    .unwrap_or("unknown hlsl error")
                    .to_string()
                })
                .unwrap_or_default();
            anyhow::bail!("D3DCompile failed ({err}): {msg}");
        }
        code.context("D3DCompile produced no bytecode")
    }
}

#[cfg(target_os = "macos")]
mod metal_impl {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use anyhow::{Result, bail};
    use block2::RcBlock;
    use fluxdesk_core::{DecodedVideoFrame, VideoScaleMode};
    use objc2::encode::{Encode, Encoding};
    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2::msg_send;
    use objc2_foundation::{NSError, NSString};
    use tracing::{info, warn};

    use super::compute_video_rect;

    type CVMetalTextureCacheRef = *mut c_void;
    type CVMetalTextureRef = *mut c_void;
    type CVPixelBufferRef = *mut c_void;
    type CVDisplayLinkRef = *mut c_void;
    type CVDisplayLinkOutputCallback = unsafe extern "C" fn(
        display_link: CVDisplayLinkRef,
        in_now: *const c_void,
        in_output_time: *const c_void,
        flags_in: u64,
        flags_out: *mut u64,
        display_link_context: *mut c_void,
    ) -> i32;

    // MTLPixelFormat constants
    const MTL_PIXEL_FORMAT_R8_UNORM: usize = 10;
    const MTL_PIXEL_FORMAT_R16_UNORM: usize = 20;
    const MTL_PIXEL_FORMAT_RG8_UNORM: usize = 30;
    const MTL_PIXEL_FORMAT_RG16_UNORM: usize = 60;
    const MTL_PIXEL_FORMAT_BGRA8_UNORM: usize = 80;
    // MTLPrimitiveTypeTriangle = 3, MTLLoadActionClear = 2, MTLStoreActionStore = 1
    const MTL_PRIMITIVE_TYPE_TRIANGLE: usize = 3;
    const MTL_LOAD_ACTION_CLEAR: usize = 2;
    const MTL_STORE_ACTION_STORE: usize = 1;
    // kCALayerWidthSizable (1 << 1) | kCALayerHeightSizable (1 << 4)
    const CA_LAYER_FLEXIBLE_SIZE_MASK: u32 = (1 << 1) | (1 << 4);
    // NSViewWidthSizable (2) | NSViewHeightSizable (16)
    const NS_VIEW_FLEXIBLE_SIZE_MASK: usize = 2 | 16;
    // NSWindowOrderingMode::NSWindowBelow (-1)
    const NS_WINDOW_BELOW: isize = -1;
    // NV12 & P010 pixel format FourCCs ('420f' full, '420v' video, 'xf20' p010 full, 'x420' p010 video)
    const K_CV_PIXEL_FORMAT_420F: u32 = 0x3432_3066;
    const K_CV_PIXEL_FORMAT_P010_FULL: u32 = 0x7866_3230;
    const K_CV_PIXEL_FORMAT_P010_VIDEO: u32 = 0x7834_3230;

    const MSL_VIDEO_SHADERS: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct VSOut {
    float4 position [[position]];
    float2 uv;
};

vertex VSOut video_vs(uint vid [[vertex_id]]) {
    VSOut out;
    float2 grid = float2((vid << 1) & 2, vid & 2);
    out.position = float4(grid * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    out.uv = grid;
    return out;
}

struct MetalVideoParams {
    uint is_full_range;
    uint sharpen;
};

static inline float cas_luma(texture2d<float> y_tex, sampler s, float2 uv, float y_raw, uint sharpen) {
    if (sharpen == 0u) {
        return y_raw;
    }
    float2 step_uv = float2(1.0 / max((float)y_tex.get_width(), 1.0), 1.0 / max((float)y_tex.get_height(), 1.0));
    float yn = y_tex.sample(s, saturate(uv + float2(0.0, -step_uv.y))).r;
    float ys = y_tex.sample(s, saturate(uv + float2(0.0, step_uv.y))).r;
    float yw = y_tex.sample(s, saturate(uv + float2(-step_uv.x, 0.0))).r;
    float ye = y_tex.sample(s, saturate(uv + float2(step_uv.x, 0.0))).r;
    float ymin = min(y_raw, min(min(yn, ys), min(yw, ye)));
    float ymax = max(y_raw, max(max(yn, ys), max(yw, ye)));
    float contrast = saturate(min(ymin, 1.0 - ymax) / max(ymax, 1e-3));
    float lap = y_raw - 0.25 * (yn + ys + yw + ye);
    return saturate(y_raw + lap * (0.45 * contrast));
}

fragment float4 nv12_fs(
    VSOut in [[stage_in]],
    texture2d<float> y_tex [[texture(0)]],
    texture2d<float> uv_tex [[texture(1)]],
    constant MetalVideoParams &params [[buffer(0)]]
) {
    constexpr sampler s(filter::linear, address::clamp_to_edge);
    float y_raw = cas_luma(y_tex, s, in.uv, y_tex.sample(s, in.uv).r, params.sharpen);
    float2 uv_raw = uv_tex.sample(s, in.uv).rg;
    float y = (params.is_full_range != 0u)
        ? y_raw
        : saturate((y_raw - (16.0 / 255.0)) * (255.0 / 219.0));
    float2 uv = (params.is_full_range != 0u)
        ? (uv_raw - float2(0.5, 0.5))
        : ((uv_raw - float2(128.0 / 255.0, 128.0 / 255.0)) * (255.0 / 224.0));
    // BT.709 -> RGB
    float r = y + 1.5748 * uv.y;
    float g = y - 0.187324 * uv.x - 0.468124 * uv.y;
    float b = y + 1.8556 * uv.x;
    return float4(saturate(float3(r, g, b)), 1.0);
}

static inline float3 pq_to_linear(float3 pq) {
    const float m1 = 0.1593017578125;
    const float m2 = 78.84375;
    const float c1 = 0.8359375;
    const float c2 = 18.8515625;
    const float c3 = 18.6875;
    float3 p = pow(max(pq, float3(0.0)), float3(1.0 / m2));
    float3 num = max(p - c1, float3(0.0));
    float3 den = max(c2 - c3 * p, float3(1e-6));
    return pow(num / den, float3(1.0 / m1));
}

fragment float4 p010_fs(
    VSOut in [[stage_in]],
    texture2d<float> y_tex [[texture(0)]],
    texture2d<float> uv_tex [[texture(1)]],
    constant MetalVideoParams &params [[buffer(0)]]
) {
    constexpr sampler s(filter::linear, address::clamp_to_edge);
    float y_raw = cas_luma(y_tex, s, in.uv, y_tex.sample(s, in.uv).r, params.sharpen);
    float2 uv_raw = uv_tex.sample(s, in.uv).rg;
    float y = (params.is_full_range != 0u)
        ? y_raw
        : saturate((y_raw - (64.0 / 1023.0)) * (1023.0 / 876.0));
    float2 uv = (params.is_full_range != 0u)
        ? (uv_raw - float2(0.5, 0.5))
        : ((uv_raw - float2(0.5, 0.5)) * (1023.0 / 896.0));
    // BT.2020 YCbCr -> PQ RGB -> lightweight Reinhard tone-map to SDR sRGB
    float r = y + 1.4746 * uv.y;
    float g = y - 0.164553 * uv.x - 0.571353 * uv.y;
    float b = y + 1.8814 * uv.x;
    float3 lin = pq_to_linear(saturate(float3(r, g, b))) * 12.0;
    float3 mapped = lin / (1.0 + lin);
    float3 srgb = pow(saturate(mapped), float3(1.0 / 2.2));
    return float4(srgb, 1.0);
}

fragment float4 yuv444_fs(
    VSOut in [[stage_in]],
    texture2d<float> y_tex [[texture(0)]],
    texture2d<float> u_tex [[texture(1)]],
    texture2d<float> v_tex [[texture(2)]],
    constant MetalVideoParams &params [[buffer(0)]]
) {
    constexpr sampler s(filter::linear, address::clamp_to_edge);
    float y_raw = cas_luma(y_tex, s, in.uv, y_tex.sample(s, in.uv).r, params.sharpen);
    float u_raw = u_tex.sample(s, in.uv).r;
    float v_raw = v_tex.sample(s, in.uv).r;
    float y = (params.is_full_range != 0u)
        ? y_raw
        : saturate((y_raw - (16.0 / 255.0)) * (255.0 / 219.0));
    float2 uv = (params.is_full_range != 0u)
        ? (float2(u_raw, v_raw) - float2(0.5, 0.5))
        : ((float2(u_raw, v_raw) - float2(128.0 / 255.0, 128.0 / 255.0)) * (255.0 / 224.0));
    float r = y + 1.5748 * uv.y;
    float g = y - 0.187324 * uv.x - 0.468124 * uv.y;
    float b = y + 1.8556 * uv.x;
    return float4(saturate(float3(r, g, b)), 1.0);
}
"#;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CgPoint {
        x: f64,
        y: f64,
    }

    unsafe impl Encode for CgPoint {
        const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CgSize {
        width: f64,
        height: f64,
    }

    unsafe impl Encode for CgSize {
        const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CgRect {
        origin: CgPoint,
        size: CgSize,
    }

    unsafe impl Encode for CgRect {
        const ENCODING: Encoding =
            Encoding::Struct("CGRect", &[CgPoint::ENCODING, CgSize::ENCODING]);
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MtlClearColor {
        red: f64,
        green: f64,
        blue: f64,
        alpha: f64,
    }

    unsafe impl Encode for MtlClearColor {
        const ENCODING: Encoding = Encoding::Struct(
            "?",
            &[f64::ENCODING, f64::ENCODING, f64::ENCODING, f64::ENCODING],
        );
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MtlViewport {
        origin_x: f64,
        origin_y: f64,
        width: f64,
        height: f64,
        znear: f64,
        zfar: f64,
    }

    unsafe impl Encode for MtlViewport {
        const ENCODING: Encoding = Encoding::Struct(
            "?",
            &[
                f64::ENCODING,
                f64::ENCODING,
                f64::ENCODING,
                f64::ENCODING,
                f64::ENCODING,
                f64::ENCODING,
            ],
        );
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MtlOrigin {
        x: usize,
        y: usize,
        z: usize,
    }

    unsafe impl Encode for MtlOrigin {
        const ENCODING: Encoding =
            Encoding::Struct("?", &[usize::ENCODING, usize::ENCODING, usize::ENCODING]);
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MtlSize {
        width: usize,
        height: usize,
        depth: usize,
    }

    unsafe impl Encode for MtlSize {
        const ENCODING: Encoding =
            Encoding::Struct("?", &[usize::ENCODING, usize::ENCODING, usize::ENCODING]);
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MtlRegion {
        origin: MtlOrigin,
        size: MtlSize,
    }

    unsafe impl Encode for MtlRegion {
        const ENCODING: Encoding =
            Encoding::Struct("?", &[MtlOrigin::ENCODING, MtlSize::ENCODING]);
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        static kCGColorSpaceSRGB: *const c_void;
        fn CGColorSpaceCreateWithName(name: *const c_void) -> *mut c_void;
        fn CGColorSpaceRelease(space: *mut c_void);
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRetain(cf: *const c_void) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "Metal", kind = "framework")]
    unsafe extern "C" {
        fn MTLCreateSystemDefaultDevice() -> *mut AnyObject;
    }

    #[link(name = "QuartzCore", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        fn CVPixelBufferGetPixelFormatType(pixel_buffer: CVPixelBufferRef) -> u32;
        fn CVMetalTextureCacheCreate(
            allocator: *const c_void,
            cache_attributes: *const c_void,
            metal_device: *mut AnyObject,
            texture_attributes: *const c_void,
            cache_out: *mut CVMetalTextureCacheRef,
        ) -> i32;
        fn CVMetalTextureCacheCreateTextureFromImage(
            allocator: *const c_void,
            texture_cache: CVMetalTextureCacheRef,
            source_image: CVPixelBufferRef,
            texture_attributes: *const c_void,
            pixel_format: usize,
            width: usize,
            height: usize,
            plane_index: usize,
            texture_out: *mut CVMetalTextureRef,
        ) -> i32;
        fn CVMetalTextureGetTexture(image: CVMetalTextureRef) -> *mut AnyObject;
        fn CVMetalTextureCacheFlush(texture_cache: CVMetalTextureCacheRef, options: u64);
        fn CVDisplayLinkCreateWithActiveCGDisplays(display_link_out: *mut CVDisplayLinkRef) -> i32;
        fn CVDisplayLinkSetOutputCallback(
            display_link: CVDisplayLinkRef,
            callback: CVDisplayLinkOutputCallback,
            user_info: *mut c_void,
        ) -> i32;
        fn CVDisplayLinkStart(display_link: CVDisplayLinkRef) -> i32;
        fn CVDisplayLinkStop(display_link: CVDisplayLinkRef) -> i32;
        fn CVDisplayLinkRelease(display_link: CVDisplayLinkRef);
    }

    pub(crate) fn compile_metal_pipelines(
        mtl_device: &AnyObject,
    ) -> Result<(Retained<AnyObject>, Retained<AnyObject>, Retained<AnyObject>)> {
        autoreleasepool(|_| unsafe {
            let source = NSString::from_str(MSL_VIDEO_SHADERS);
            let mut err: *mut NSError = std::ptr::null_mut();
            let library_raw: *mut AnyObject = msg_send![
                mtl_device,
                newLibraryWithSource: &*source,
                options: std::ptr::null_mut::<AnyObject>(),
                error: &mut err
            ];
            let Some(library) = Retained::from_raw(library_raw) else {
                bail!("Metal shader compilation failed: {}", describe_ns_error(err));
            };

            let vs_name = NSString::from_str("video_vs");
            let nv12_name = NSString::from_str("nv12_fs");
            let p010_name = NSString::from_str("p010_fs");
            let yuv444_name = NSString::from_str("yuv444_fs");

            let vs_fn: Retained<AnyObject> =
                Retained::from_raw(msg_send![&*library, newFunctionWithName: &*vs_name])
                    .ok_or_else(|| anyhow::anyhow!("Metal function video_vs not found"))?;
            let nv12_fn: Retained<AnyObject> =
                Retained::from_raw(msg_send![&*library, newFunctionWithName: &*nv12_name])
                    .ok_or_else(|| anyhow::anyhow!("Metal function nv12_fs not found"))?;
            let p010_fn: Retained<AnyObject> =
                Retained::from_raw(msg_send![&*library, newFunctionWithName: &*p010_name])
                    .ok_or_else(|| anyhow::anyhow!("Metal function p010_fs not found"))?;
            let yuv444_fn: Retained<AnyObject> =
                Retained::from_raw(msg_send![&*library, newFunctionWithName: &*yuv444_name])
                    .ok_or_else(|| anyhow::anyhow!("Metal function yuv444_fs not found"))?;

            let nv12_pso = build_pipeline_state(mtl_device, &vs_fn, &nv12_fn)?;
            let p010_pso = build_pipeline_state(mtl_device, &vs_fn, &p010_fn)?;
            let yuv444_pso = build_pipeline_state(mtl_device, &vs_fn, &yuv444_fn)?;
            Ok((nv12_pso, p010_pso, yuv444_pso))
        })
    }

    unsafe fn build_pipeline_state(
        mtl_device: &AnyObject,
        vs_fn: &AnyObject,
        fs_fn: &AnyObject,
    ) -> Result<Retained<AnyObject>> {
        let desc_cls = AnyClass::get(c"MTLRenderPipelineDescriptor")
            .ok_or_else(|| anyhow::anyhow!("MTLRenderPipelineDescriptor class unavailable"))?;
        unsafe {
            let alloc: *mut AnyObject = msg_send![desc_cls, alloc];
            let desc: Retained<AnyObject> = Retained::from_raw(msg_send![alloc, init])
                .ok_or_else(|| anyhow::anyhow!("MTLRenderPipelineDescriptor init failed"))?;
            let _: () = msg_send![&*desc, setVertexFunction: vs_fn];
            let _: () = msg_send![&*desc, setFragmentFunction: fs_fn];
            let attachments: *mut AnyObject = msg_send![&*desc, colorAttachments];
            let att0: *mut AnyObject = msg_send![attachments, objectAtIndexedSubscript: 0usize];
            let _: () = msg_send![att0, setPixelFormat: MTL_PIXEL_FORMAT_BGRA8_UNORM];

            let mut err: *mut NSError = std::ptr::null_mut();
            let pso_raw: *mut AnyObject = msg_send![
                mtl_device,
                newRenderPipelineStateWithDescriptor: &*desc,
                error: &mut err
            ];
            Retained::from_raw(pso_raw).ok_or_else(|| {
                anyhow::anyhow!(
                    "newRenderPipelineStateWithDescriptor failed: {}",
                    describe_ns_error(err)
                )
            })
        }
    }

    fn describe_ns_error(err: *mut NSError) -> String {
        if err.is_null() {
            return "unknown Metal error".to_string();
        }
        unsafe {
            let desc: Retained<NSString> = msg_send![err, localizedDescription];
            desc.to_string()
        }
    }

    enum LastMetalFrame {
        None,
        Cv {
            y_cv: CVMetalTextureRef,
            uv_cv: CVMetalTextureRef,
            width: u32,
            height: u32,
            is_p010: bool,
            is_full_range: bool,
        },
        CpuNv12 {
            width: u32,
            height: u32,
            is_full_range: bool,
        },
        CpuYuv444 {
            width: u32,
            height: u32,
            is_full_range: bool,
        },
    }

    impl LastMetalFrame {
        fn clear(&mut self) {
            if let Self::Cv { y_cv, uv_cv, .. } = std::mem::replace(self, Self::None) {
                unsafe {
                    if !y_cv.is_null() {
                        CFRelease(y_cv);
                    }
                    if !uv_cv.is_null() {
                        CFRelease(uv_cv);
                    }
                }
            }
        }
    }

    enum PendingMetalFrame {
        Cv {
            pb: CVPixelBufferRef,
            width: u32,
            height: u32,
        },
        CpuNv12 {
            width: u32,
            height: u32,
            y_plane: Vec<u8>,
            y_stride: usize,
            uv_plane: Vec<u8>,
            uv_stride: usize,
            is_full_range: bool,
        },
        CpuYuv444 {
            width: u32,
            height: u32,
            y_plane: Vec<u8>,
            y_stride: usize,
            u_plane: Vec<u8>,
            u_stride: usize,
            v_plane: Vec<u8>,
            v_stride: usize,
            is_full_range: bool,
        },
    }

    unsafe impl Send for PendingMetalFrame {}

    impl Drop for PendingMetalFrame {
        fn drop(&mut self) {
            if let Self::Cv { pb, .. } = self {
                if !pb.is_null() {
                    unsafe {
                        CFRelease(*pb);
                    }
                    *pb = std::ptr::null_mut();
                }
            }
        }
    }

    struct VsyncQueueState {
        pending: Option<PendingMetalFrame>,
        re_present: bool,
        stop: bool,
    }

    struct VsyncShared {
        state: Mutex<VsyncQueueState>,
        cv: Condvar,
        vsync_seq: AtomicU64,
        has_display_link: AtomicBool,
        render_us_ema: AtomicU32,
    }

    unsafe extern "C" fn vsync_display_link_callback(
        _display_link: CVDisplayLinkRef,
        _in_now: *const c_void,
        _in_output_time: *const c_void,
        _flags_in: u64,
        _flags_out: *mut u64,
        display_link_context: *mut c_void,
    ) -> i32 {
        if !display_link_context.is_null() {
            let shared = unsafe { &*(display_link_context as *const VsyncShared) };
            shared.vsync_seq.fetch_add(1, Ordering::Release);
            shared.cv.notify_one();
        }
        0
    }

    struct MetalRenderCore {
        mtl_device: Retained<AnyObject>,
        cmd_queue: Retained<AnyObject>,
        metal_layer: Retained<AnyObject>,
        nv12_pipeline: Retained<AnyObject>,
        p010_pipeline: Retained<AnyObject>,
        yuv444_pipeline: Retained<AnyObject>,
        tex_cache: CVMetalTextureCacheRef,
        cpu_y_tex: Option<Retained<AnyObject>>,
        cpu_uv_tex: Option<Retained<AnyObject>>,
        cpu_u_tex: Option<Retained<AnyObject>>,
        cpu_v_tex: Option<Retained<AnyObject>>,
        cpu_tex_size: (u32, u32),
        cpu_444_size: (u32, u32),
        last_frame: LastMetalFrame,
        client_size: (u32, u32),
        video_size: (u32, u32),
        scale_mode: VideoScaleMode,
        sharpen: bool,
    }

    unsafe impl Send for MetalRenderCore {}

    /// macOS bottom-layer `CAMetalLayer` dual-layer native video compositor mounted below GPUI's
    /// transparent Metal `CALayer` inside the shared `NSView`. Decoded `CVPixelBuffer` frames are
    /// mapped zero-copy via `CVMetalTextureCacheCreateTextureFromImage` and presented on a
    /// `CVDisplayLink`-paced VSync thread so network/encode jitter does not cause micro-stutter.
    pub struct MetalDualLayerRenderer {
        ns_view: usize,
        video_view: Option<Retained<AnyObject>>,
        metal_layer: Retained<AnyObject>,
        backing_scale: f64,
        client_size: (u32, u32),
        core: Arc<Mutex<MetalRenderCore>>,
        vsync: Arc<VsyncShared>,
        display_link: CVDisplayLinkRef,
        display_link_ctx: *const VsyncShared,
        present_thread: Option<JoinHandle<()>>,
    }

    unsafe impl Send for MetalDualLayerRenderer {}

    impl MetalDualLayerRenderer {
        pub fn new(ns_view_isize: isize, client_w: u32, client_h: u32) -> Result<Self> {
            if ns_view_isize == 0 {
                bail!("invalid NSView pointer for CAMetalLayer dual-layer compositor");
            }
            autoreleasepool(|_| unsafe {
                let mtl_device = Retained::from_raw(MTLCreateSystemDefaultDevice())
                    .ok_or_else(|| anyhow::anyhow!("MTLCreateSystemDefaultDevice returned null"))?;

                let cmd_queue = Retained::from_raw(msg_send![&*mtl_device, newCommandQueue])
                    .ok_or_else(|| anyhow::anyhow!("Metal newCommandQueue returned null"))?;

                let (nv12_pipeline, p010_pipeline, yuv444_pipeline) =
                    compile_metal_pipelines(&mtl_device)?;

                let mut tex_cache: CVMetalTextureCacheRef = std::ptr::null_mut();
                let status = CVMetalTextureCacheCreate(
                    std::ptr::null(),
                    std::ptr::null(),
                    Retained::as_ptr(&mtl_device) as *mut AnyObject,
                    std::ptr::null(),
                    &mut tex_cache,
                );
                if status != 0 || tex_cache.is_null() {
                    bail!("CVMetalTextureCacheCreate failed with status {status}");
                }

                let view = ns_view_isize as *mut AnyObject;
                let superview: *mut AnyObject = msg_send![view, superview];
                let view_bounds: CgRect = msg_send![view, bounds];
                let view_frame: CgRect = msg_send![view, frame];

                let win: *mut AnyObject = msg_send![view, window];
                let backing_scale: f64 = if !win.is_null() {
                    let s: f64 = msg_send![win, backingScaleFactor];
                    if s > 0.0 { s } else { 1.0 }
                } else {
                    1.0
                };

                let layer_cls = AnyClass::get(c"CAMetalLayer")
                    .ok_or_else(|| anyhow::anyhow!("CAMetalLayer class unavailable"))?;
                let layer_alloc: *mut AnyObject = msg_send![layer_cls, alloc];
                let metal_layer: Retained<AnyObject> =
                    Retained::from_raw(msg_send![layer_alloc, init])
                        .ok_or_else(|| anyhow::anyhow!("CAMetalLayer init failed"))?;

                let w = client_w.max(1);
                let h = client_h.max(1);

                begin_no_anim_transaction();
                let _: () = msg_send![&*metal_layer, setDevice: &*mtl_device];
                let _: () = msg_send![&*metal_layer, setPixelFormat: MTL_PIXEL_FORMAT_BGRA8_UNORM];
                let srgb_space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
                if !srgb_space.is_null() {
                    let _: () = msg_send![&*metal_layer, setColorspace: srgb_space];
                    CGColorSpaceRelease(srgb_space);
                }
                let _: () = msg_send![&*metal_layer, setFramebufferOnly: Bool::YES];
                let _: () = msg_send![&*metal_layer, setDisplaySyncEnabled: Bool::YES];
                let _: () = msg_send![&*metal_layer, setMaximumDrawableCount: 3usize];
                let _: () = msg_send![&*metal_layer, setOpaque: Bool::YES];
                let _: () = msg_send![&*metal_layer, setContentsScale: backing_scale];
                let _: () = msg_send![&*metal_layer, setFrame: view_bounds];
                let _: () = msg_send![
                    &*metal_layer,
                    setDrawableSize: CgSize {
                        width: f64::from(w),
                        height: f64::from(h),
                    }
                ];
                let _: () = msg_send![&*metal_layer, setAutoresizingMask: CA_LAYER_FLEXIBLE_SIZE_MASK];

                // Mount the video CAMetalLayer on a sibling layer-hosting NSView ordered strictly
                // BELOW GPUI's native_view so GPUI's transparent overlay (toolbar/HUD) stays on top.
                let video_view = if !superview.is_null() {
                    let ns_view_cls = AnyClass::get(c"NSView")
                        .ok_or_else(|| anyhow::anyhow!("NSView class unavailable"))?;
                    let alloc: *mut AnyObject = msg_send![ns_view_cls, alloc];
                    let vv = Retained::from_raw(msg_send![alloc, initWithFrame: view_frame])
                        .ok_or_else(|| anyhow::anyhow!("NSView initWithFrame failed"))?;
                    let _: () = msg_send![&*vv, setAutoresizingMask: NS_VIEW_FLEXIBLE_SIZE_MASK];
                    let _: () = msg_send![&*vv, setLayer: &*metal_layer];
                    let _: () = msg_send![&*vv, setWantsLayer: Bool::YES];
                    let _: () = msg_send![
                        superview,
                        addSubview: &*vv,
                        positioned: NS_WINDOW_BELOW,
                        relativeTo: view
                    ];
                    Some(vv)
                } else {
                    let _: () = msg_send![view, setWantsLayer: Bool::YES];
                    let host_layer: *mut AnyObject = msg_send![view, layer];
                    if !host_layer.is_null() {
                        let _: () = msg_send![host_layer, insertSublayer: &*metal_layer, atIndex: 0u32];
                    }
                    None
                };
                commit_transaction();

                let core = Arc::new(Mutex::new(MetalRenderCore {
                    mtl_device,
                    cmd_queue,
                    metal_layer: metal_layer.clone(),
                    nv12_pipeline,
                    p010_pipeline,
                    yuv444_pipeline,
                    tex_cache,
                    cpu_y_tex: None,
                    cpu_uv_tex: None,
                    cpu_u_tex: None,
                    cpu_v_tex: None,
                    cpu_tex_size: (0, 0),
                    cpu_444_size: (0, 0),
                    last_frame: LastMetalFrame::None,
                    client_size: (w, h),
                    video_size: (0, 0),
                    scale_mode: VideoScaleMode::Contain,
                    sharpen: true,
                }));

                let vsync = Arc::new(VsyncShared {
                    state: Mutex::new(VsyncQueueState {
                        pending: None,
                        re_present: false,
                        stop: false,
                    }),
                    cv: Condvar::new(),
                    vsync_seq: AtomicU64::new(0),
                    has_display_link: AtomicBool::new(false),
                    render_us_ema: AtomicU32::new(0),
                });

                let mut display_link: CVDisplayLinkRef = std::ptr::null_mut();
                let mut display_link_ctx: *const VsyncShared = std::ptr::null();
                if CVDisplayLinkCreateWithActiveCGDisplays(&mut display_link) == 0
                    && !display_link.is_null()
                {
                    let ctx_ptr = Arc::into_raw(Arc::clone(&vsync));
                    if CVDisplayLinkSetOutputCallback(
                        display_link,
                        vsync_display_link_callback,
                        ctx_ptr as *mut c_void,
                    ) == 0
                        && CVDisplayLinkStart(display_link) == 0
                    {
                        vsync.has_display_link.store(true, Ordering::Release);
                        display_link_ctx = ctx_ptr;
                    } else {
                        CVDisplayLinkRelease(display_link);
                        display_link = std::ptr::null_mut();
                        drop(Arc::from_raw(ctx_ptr));
                    }
                }

                let core_bg = Arc::clone(&core);
                let vsync_bg = Arc::clone(&vsync);
                let present_thread = std::thread::Builder::new()
                    .name("fluxdesk-metal-vsync".to_string())
                    .spawn(move || {
                        let mut last_presented_vsync =
                            vsync_bg.vsync_seq.load(Ordering::Acquire);
                        loop {
                            let (frame_to_draw, do_re_present) = {
                                let Ok(mut st) = vsync_bg.state.lock() else {
                                    break;
                                };
                                loop {
                                    if st.stop {
                                        return;
                                    }
                                    if st.re_present {
                                        st.re_present = false;
                                        break (st.pending.take(), true);
                                    }
                                    if st.pending.is_some() {
                                        if vsync_bg.has_display_link.load(Ordering::Acquire) {
                                            let cur = vsync_bg.vsync_seq.load(Ordering::Acquire);
                                            if cur == last_presented_vsync {
                                                let Ok((g, timeout)) = vsync_bg
                                                    .cv
                                                    .wait_timeout(st, Duration::from_millis(18))
                                                else {
                                                    return;
                                                };
                                                st = g;
                                                if st.stop {
                                                    return;
                                                }
                                                let after =
                                                    vsync_bg.vsync_seq.load(Ordering::Acquire);
                                                if after != last_presented_vsync
                                                    || timeout.timed_out()
                                                    || st.re_present
                                                {
                                                    last_presented_vsync = after;
                                                    let re = std::mem::replace(
                                                        &mut st.re_present,
                                                        false,
                                                    );
                                                    break (st.pending.take(), re);
                                                }
                                                continue;
                                            }
                                            last_presented_vsync = cur;
                                        }
                                        break (st.pending.take(), false);
                                    }
                                    let Ok(g) = vsync_bg.cv.wait(st) else {
                                        return;
                                    };
                                    st = g;
                                }
                            };

                            let t0 = Instant::now();
                            let draw_res = if let Ok(mut c) = core_bg.lock() {
                                if let Some(pending) = frame_to_draw {
                                    c.present_pending(pending)
                                } else if do_re_present {
                                    c.re_present_last_frame()
                                } else {
                                    Ok(())
                                }
                            } else {
                                break;
                            };
                            if let Err(err) = draw_res {
                                warn!("macOS VSync Metal present error: {err:#}");
                            } else {
                                let elapsed = t0.elapsed().as_micros() as u32;
                                let prev = vsync_bg.render_us_ema.load(Ordering::Relaxed);
                                let next = if prev == 0 {
                                    elapsed
                                } else {
                                    (prev * 3 + elapsed) / 4
                                };
                                vsync_bg.render_us_ema.store(next, Ordering::Relaxed);
                            }
                        }
                    })
                    .ok();

                info!(
                    "macOS CAMetalLayer dual-layer compositor attached ({}x{}, scale={:.1}x, sibling_view={}, vsync_display_link={})",
                    w,
                    h,
                    backing_scale,
                    video_view.is_some(),
                    vsync.has_display_link.load(Ordering::Acquire)
                );
                Ok(Self {
                    ns_view: ns_view_isize as usize,
                    video_view,
                    metal_layer,
                    backing_scale,
                    client_size: (w, h),
                    core,
                    vsync,
                    display_link,
                    display_link_ctx,
                    present_thread,
                })
            })
        }

        pub fn resize(&mut self, width: u32, height: u32) {
            let w = width.max(1);
            let h = height.max(1);
            let live_scale = if self.ns_view != 0 {
                unsafe {
                    let view = self.ns_view as *mut AnyObject;
                    let win: *mut AnyObject = msg_send![view, window];
                    if !win.is_null() {
                        let s: f64 = msg_send![win, backingScaleFactor];
                        if s > 0.0 { s } else { self.backing_scale }
                    } else {
                        self.backing_scale
                    }
                }
            } else {
                self.backing_scale
            };
            let scale_changed = (live_scale - self.backing_scale).abs() > 0.01;
            if self.client_size == (w, h) && !scale_changed {
                return;
            }
            self.client_size = (w, h);
            self.backing_scale = live_scale;
            if let Ok(mut c) = self.core.lock() {
                c.client_size = (w, h);
            }
            autoreleasepool(|_| unsafe {
                let scale = self.backing_scale.max(1.0);
                let frame = CgRect {
                    origin: CgPoint { x: 0.0, y: 0.0 },
                    size: CgSize {
                        width: f64::from(w) / scale,
                        height: f64::from(h) / scale,
                    },
                };
                begin_no_anim_transaction();
                if scale_changed {
                    let _: () = msg_send![&*self.metal_layer, setContentsScale: scale];
                }
                if let Some(ref vv) = self.video_view {
                    let _: () = msg_send![&**vv, setFrame: frame];
                } else {
                    let _: () = msg_send![&*self.metal_layer, setFrame: frame];
                }
                let _: () = msg_send![
                    &*self.metal_layer,
                    setDrawableSize: CgSize {
                        width: f64::from(w),
                        height: f64::from(h),
                    }
                ];
                commit_transaction();
            });
            if let Ok(mut st) = self.vsync.state.lock() {
                st.re_present = true;
                self.vsync.cv.notify_one();
            }
        }

        pub fn set_scale_mode(&mut self, mode: VideoScaleMode) {
            let changed = if let Ok(mut c) = self.core.lock() {
                if c.scale_mode == mode {
                    false
                } else {
                    c.scale_mode = mode;
                    true
                }
            } else {
                false
            };
            if changed {
                if let Ok(mut st) = self.vsync.state.lock() {
                    st.re_present = true;
                    self.vsync.cv.notify_one();
                }
            }
        }

        pub fn set_sharpen(&mut self, enabled: bool) {
            let changed = if let Ok(mut c) = self.core.lock() {
                if c.sharpen == enabled {
                    false
                } else {
                    c.sharpen = enabled;
                    true
                }
            } else {
                false
            };
            if changed {
                if let Ok(mut st) = self.vsync.state.lock() {
                    st.re_present = true;
                    self.vsync.cv.notify_one();
                }
            }
        }

        pub fn render_frame(&mut self, frame: &DecodedVideoFrame) -> Result<()> {
            let pending = match frame {
                DecodedVideoFrame::CvPixelBuffer {
                    raw_ptr,
                    width,
                    height,
                    ..
                } => {
                    let pb = *raw_ptr as CVPixelBufferRef;
                    if pb.is_null() {
                        bail!("null CVPixelBuffer pointer");
                    }
                    unsafe {
                        CFRetain(pb);
                    }
                    PendingMetalFrame::Cv {
                        pb,
                        width: (*width).max(1),
                        height: (*height).max(1),
                    }
                }
                DecodedVideoFrame::CpuNv12 {
                    y_plane,
                    uv_plane,
                    y_stride,
                    uv_stride,
                    width,
                    height,
                    is_full_range,
                    ..
                } => PendingMetalFrame::CpuNv12 {
                    width: (*width).max(1),
                    height: (*height).max(1),
                    y_plane: y_plane.clone(),
                    y_stride: *y_stride,
                    uv_plane: uv_plane.clone(),
                    uv_stride: *uv_stride,
                    is_full_range: *is_full_range,
                },
                DecodedVideoFrame::CpuYuv444 {
                    y_plane,
                    u_plane,
                    v_plane,
                    y_stride,
                    u_stride,
                    v_stride,
                    width,
                    height,
                    is_full_range,
                    ..
                } => PendingMetalFrame::CpuYuv444 {
                    width: (*width & !1).max(2),
                    height: (*height & !1).max(2),
                    y_plane: y_plane.clone(),
                    y_stride: *y_stride,
                    u_plane: u_plane.clone(),
                    u_stride: *u_stride,
                    v_plane: v_plane.clone(),
                    v_stride: *v_stride,
                    is_full_range: *is_full_range,
                },
            };

            if let Ok(mut st) = self.vsync.state.lock() {
                // Overwrite any unpresented older frame (dropping it releases its CVPixelBuffer)
                // so the VSync thread always displays the freshest decoded frame with zero backlog.
                st.pending = Some(pending);
                self.vsync.cv.notify_one();
            }
            Ok(())
        }

        pub fn render_p50_us(&self) -> u32 {
            self.vsync.render_us_ema.load(Ordering::Relaxed)
        }
    }

    impl MetalRenderCore {
        fn present_pending(&mut self, pending: PendingMetalFrame) -> Result<()> {
            match &pending {
                PendingMetalFrame::Cv { pb, width, height } => {
                    self.video_size = (*width, *height);
                    // `pending` drops right after returning, releasing our retained CVPixelBuffer.
                    self.render_cv_pixel_buffer(*pb, *width, *height)
                }
                PendingMetalFrame::CpuNv12 {
                    width,
                    height,
                    y_plane,
                    y_stride,
                    uv_plane,
                    uv_stride,
                    is_full_range,
                } => {
                    self.video_size = (*width, *height);
                    self.render_cpu_nv12(
                        *width,
                        *height,
                        y_plane,
                        *y_stride,
                        uv_plane,
                        *uv_stride,
                        *is_full_range,
                    )
                }
                PendingMetalFrame::CpuYuv444 {
                    width,
                    height,
                    y_plane,
                    y_stride,
                    u_plane,
                    u_stride,
                    v_plane,
                    v_stride,
                    is_full_range,
                } => {
                    self.video_size = (*width, *height);
                    self.render_cpu_yuv444(
                        *width,
                        *height,
                        y_plane,
                        *y_stride,
                        u_plane,
                        *u_stride,
                        v_plane,
                        *v_stride,
                        *is_full_range,
                    )
                }
            }
        }

        fn re_present_last_frame(&mut self) -> Result<()> {
            match self.last_frame {
                LastMetalFrame::None => Ok(()),
                LastMetalFrame::Cv {
                    y_cv,
                    uv_cv,
                    width,
                    height,
                    is_p010,
                    is_full_range,
                } => autoreleasepool(|_| unsafe {
                    let y_mtl = CVMetalTextureGetTexture(y_cv);
                    let uv_mtl = CVMetalTextureGetTexture(uv_cv);
                    if y_mtl.is_null() || uv_mtl.is_null() {
                        return Ok(());
                    }
                    CFRetain(y_cv);
                    CFRetain(uv_cv);
                    self.encode_and_present_yuv(
                        y_mtl,
                        uv_mtl,
                        None,
                        width,
                        height,
                        is_p010,
                        is_full_range,
                        Some((y_cv, uv_cv)),
                    )
                }),
                LastMetalFrame::CpuNv12 {
                    width,
                    height,
                    is_full_range,
                } => {
                    let (Some(y_tex), Some(uv_tex)) =
                        (self.cpu_y_tex.as_ref(), self.cpu_uv_tex.as_ref())
                    else {
                        return Ok(());
                    };
                    let y_mtl = Retained::as_ptr(y_tex) as *mut AnyObject;
                    let uv_mtl = Retained::as_ptr(uv_tex) as *mut AnyObject;
                    autoreleasepool(|_| unsafe {
                        self.encode_and_present_yuv(
                            y_mtl,
                            uv_mtl,
                            None,
                            width,
                            height,
                            false,
                            is_full_range,
                            None,
                        )
                    })
                }
                LastMetalFrame::CpuYuv444 {
                    width,
                    height,
                    is_full_range,
                } => {
                    let (Some(y_tex), Some(u_tex), Some(v_tex)) = (
                        self.cpu_y_tex.as_ref(),
                        self.cpu_u_tex.as_ref(),
                        self.cpu_v_tex.as_ref(),
                    ) else {
                        return Ok(());
                    };
                    let y_mtl = Retained::as_ptr(y_tex) as *mut AnyObject;
                    let u_mtl = Retained::as_ptr(u_tex) as *mut AnyObject;
                    let v_mtl = Retained::as_ptr(v_tex) as *mut AnyObject;
                    autoreleasepool(|_| unsafe {
                        self.encode_and_present_yuv(
                            y_mtl,
                            u_mtl,
                            Some(v_mtl),
                            width,
                            height,
                            false,
                            is_full_range,
                            None,
                        )
                    })
                }
            }
        }

        fn ensure_cpu_nv12_textures(&mut self, width: u32, height: u32) -> Result<()> {
            let w = (width & !1).max(2);
            let h = (height & !1).max(2);
            if self.cpu_y_tex.is_some()
                && self.cpu_uv_tex.is_some()
                && self.cpu_tex_size == (w, h)
            {
                return Ok(());
            }
            let (y_tex, uv_tex) = create_metal_cpu_nv12_textures(&self.mtl_device, w, h)?;
            self.cpu_y_tex = Some(y_tex);
            self.cpu_uv_tex = Some(uv_tex);
            self.cpu_tex_size = (w, h);
            Ok(())
        }

        fn ensure_cpu_yuv444_textures(&mut self, width: u32, height: u32) -> Result<()> {
            let w = (width & !1).max(2);
            let h = (height & !1).max(2);
            if self.cpu_y_tex.is_some()
                && self.cpu_u_tex.is_some()
                && self.cpu_v_tex.is_some()
                && self.cpu_tex_size == (w, h)
                && self.cpu_444_size == (w, h)
            {
                return Ok(());
            }
            let (y_tex, u_tex, v_tex) = create_metal_cpu_yuv444_textures(&self.mtl_device, w, h)?;
            self.cpu_y_tex = Some(y_tex);
            self.cpu_u_tex = Some(u_tex);
            self.cpu_v_tex = Some(v_tex);
            self.cpu_tex_size = (w, h);
            self.cpu_444_size = (w, h);
            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        fn render_cpu_yuv444(
            &mut self,
            width: u32,
            height: u32,
            y_plane: &[u8],
            y_stride: usize,
            u_plane: &[u8],
            u_stride: usize,
            v_plane: &[u8],
            v_stride: usize,
            is_full_range: bool,
        ) -> Result<()> {
            let w = (width & !1).max(2);
            let h = (height & !1).max(2);
            if y_stride < (w as usize)
                || u_stride < (w as usize)
                || v_stride < (w as usize)
                || y_plane.len() < y_stride * (h as usize)
                || u_plane.len() < u_stride * (h as usize)
                || v_plane.len() < v_stride * (h as usize)
            {
                bail!("invalid CpuYuv444 plane stride/length");
            }
            self.ensure_cpu_yuv444_textures(w, h)?;
            let y_tex = self
                .cpu_y_tex
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Metal CPU YUV444 Y texture missing"))?;
            let u_tex = self
                .cpu_u_tex
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Metal CPU YUV444 U texture missing"))?;
            let v_tex = self
                .cpu_v_tex
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Metal CPU YUV444 V texture missing"))?;

            upload_metal_r8_plane(y_tex, w, h, y_plane, y_stride);
            upload_metal_r8_plane(u_tex, w, h, u_plane, u_stride);
            upload_metal_r8_plane(v_tex, w, h, v_plane, v_stride);

            let y_mtl = Retained::as_ptr(y_tex) as *mut AnyObject;
            let u_mtl = Retained::as_ptr(u_tex) as *mut AnyObject;
            let v_mtl = Retained::as_ptr(v_tex) as *mut AnyObject;
            self.last_frame.clear();
            self.last_frame = LastMetalFrame::CpuYuv444 {
                width: w,
                height: h,
                is_full_range,
            };
            autoreleasepool(|_| unsafe {
                self.encode_and_present_yuv(
                    y_mtl,
                    u_mtl,
                    Some(v_mtl),
                    w,
                    h,
                    false,
                    is_full_range,
                    None,
                )
            })
        }

        #[allow(clippy::too_many_arguments)]
        fn render_cpu_nv12(
            &mut self,
            width: u32,
            height: u32,
            y_plane: &[u8],
            y_stride: usize,
            uv_plane: &[u8],
            uv_stride: usize,
            is_full_range: bool,
        ) -> Result<()> {
            let w = (width & !1).max(2);
            let h = (height & !1).max(2);
            if y_stride < (w as usize)
                || uv_stride < (w as usize)
                || y_plane.len() < y_stride * (h as usize)
                || uv_plane.len() < uv_stride * ((h / 2) as usize)
            {
                bail!("invalid CpuNv12 plane stride/length");
            }
            self.ensure_cpu_nv12_textures(w, h)?;
            let y_tex = self
                .cpu_y_tex
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Metal CPU NV12 Y texture missing"))?;
            let uv_tex = self
                .cpu_uv_tex
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Metal CPU NV12 UV texture missing"))?;

            upload_metal_nv12_planes(y_tex, uv_tex, w, h, y_plane, y_stride, uv_plane, uv_stride);

            let y_mtl = Retained::as_ptr(y_tex) as *mut AnyObject;
            let uv_mtl = Retained::as_ptr(uv_tex) as *mut AnyObject;
            self.last_frame.clear();
            self.last_frame = LastMetalFrame::CpuNv12 {
                width: width.max(1),
                height: height.max(1),
                is_full_range,
            };
            autoreleasepool(|_| unsafe {
                self.encode_and_present_yuv(
                    y_mtl,
                    uv_mtl,
                    None,
                    width.max(1),
                    height.max(1),
                    false,
                    is_full_range,
                    None,
                )
            })
        }

        fn render_cv_pixel_buffer(
            &mut self,
            pb: CVPixelBufferRef,
            width: u32,
            height: u32,
        ) -> Result<()> {
            autoreleasepool(|_| unsafe {
                let fmt = CVPixelBufferGetPixelFormatType(pb);
                let is_p010 =
                    fmt == K_CV_PIXEL_FORMAT_P010_FULL || fmt == K_CV_PIXEL_FORMAT_P010_VIDEO;
                let is_full_range =
                    fmt == K_CV_PIXEL_FORMAT_420F || fmt == K_CV_PIXEL_FORMAT_P010_FULL;
                let (y_fmt, uv_fmt) = if is_p010 {
                    (MTL_PIXEL_FORMAT_R16_UNORM, MTL_PIXEL_FORMAT_RG16_UNORM)
                } else {
                    (MTL_PIXEL_FORMAT_R8_UNORM, MTL_PIXEL_FORMAT_RG8_UNORM)
                };

                let mut y_cv: CVMetalTextureRef = std::ptr::null_mut();
                let mut uv_cv: CVMetalTextureRef = std::ptr::null_mut();
                let rc_y = CVMetalTextureCacheCreateTextureFromImage(
                    std::ptr::null(),
                    self.tex_cache,
                    pb,
                    std::ptr::null(),
                    y_fmt,
                    width as usize,
                    height as usize,
                    0,
                    &mut y_cv,
                );
                let rc_uv = CVMetalTextureCacheCreateTextureFromImage(
                    std::ptr::null(),
                    self.tex_cache,
                    pb,
                    std::ptr::null(),
                    uv_fmt,
                    (width as usize / 2).max(1),
                    (height as usize / 2).max(1),
                    1,
                    &mut uv_cv,
                );
                if rc_y != 0 || rc_uv != 0 || y_cv.is_null() || uv_cv.is_null() {
                    if !y_cv.is_null() {
                        CFRelease(y_cv);
                    }
                    if !uv_cv.is_null() {
                        CFRelease(uv_cv);
                    }
                    bail!("CVMetalTextureCacheCreateTextureFromImage failed (rc_y={rc_y}, rc_uv={rc_uv})");
                }

                let y_mtl = CVMetalTextureGetTexture(y_cv);
                let uv_mtl = CVMetalTextureGetTexture(uv_cv);
                if y_mtl.is_null() || uv_mtl.is_null() {
                    CFRelease(y_cv);
                    CFRelease(uv_cv);
                    bail!("CVMetalTextureGetTexture returned null");
                }

                // Keep a retained reference to the latest CVMetalTextures so scale/sharpen/resize
                // changes can re-present immediately even when the remote desktop is static.
                self.last_frame.clear();
                CFRetain(y_cv);
                CFRetain(uv_cv);
                self.last_frame = LastMetalFrame::Cv {
                    y_cv,
                    uv_cv,
                    width,
                    height,
                    is_p010,
                    is_full_range,
                };

                self.encode_and_present_yuv(
                    y_mtl,
                    uv_mtl,
                    None,
                    width,
                    height,
                    is_p010,
                    is_full_range,
                    Some((y_cv, uv_cv)),
                )
            })
        }

        #[allow(clippy::too_many_arguments)]
        unsafe fn encode_and_present_yuv(
            &mut self,
            y_mtl: *mut AnyObject,
            uv_or_u_mtl: *mut AnyObject,
            v_mtl: Option<*mut AnyObject>,
            width: u32,
            height: u32,
            is_p010: bool,
            is_full_range: bool,
            cv_textures: Option<(CVMetalTextureRef, CVMetalTextureRef)>,
        ) -> Result<()> {
            let release_cv = |cv: Option<(CVMetalTextureRef, CVMetalTextureRef)>| {
                if let Some((y_cv, uv_cv)) = cv {
                    unsafe {
                        CFRelease(y_cv);
                        CFRelease(uv_cv);
                    }
                }
            };

            let pipeline = if v_mtl.is_some() {
                &*self.yuv444_pipeline
            } else if is_p010 {
                &*self.p010_pipeline
            } else {
                &*self.nv12_pipeline
            };
            let drawable: *mut AnyObject = unsafe { msg_send![&*self.metal_layer, nextDrawable] };
            if drawable.is_null() {
                release_cv(cv_textures);
                bail!("CAMetalLayer nextDrawable returned null");
            }

            let drawable_tex: *mut AnyObject = unsafe { msg_send![drawable, texture] };
            let Some(pass_cls) = AnyClass::get(c"MTLRenderPassDescriptor") else {
                release_cv(cv_textures);
                bail!("MTLRenderPassDescriptor class unavailable");
            };
            let pass_desc: *mut AnyObject = unsafe { msg_send![pass_cls, renderPassDescriptor] };
            let color_atts: *mut AnyObject = unsafe { msg_send![pass_desc, colorAttachments] };
            let att0: *mut AnyObject = unsafe { msg_send![color_atts, objectAtIndexedSubscript: 0usize] };
            unsafe {
                let _: () = msg_send![att0, setTexture: drawable_tex];
                let _: () = msg_send![att0, setLoadAction: MTL_LOAD_ACTION_CLEAR];
                let _: () = msg_send![att0, setStoreAction: MTL_STORE_ACTION_STORE];
                let _: () = msg_send![
                    att0,
                    setClearColor: MtlClearColor {
                        red: 0.0667,
                        green: 0.0745,
                        blue: 0.0902,
                        alpha: 1.0,
                    }
                ];
            }

            let cmd_buf: *mut AnyObject = unsafe { msg_send![&*self.cmd_queue, commandBuffer] };
            if cmd_buf.is_null() {
                release_cv(cv_textures);
                bail!("Metal commandBuffer returned null");
            }

            let encoder: *mut AnyObject =
                unsafe { msg_send![cmd_buf, renderCommandEncoderWithDescriptor: pass_desc] };
            if encoder.is_null() {
                release_cv(cv_textures);
                bail!("Metal renderCommandEncoderWithDescriptor returned null");
            }

            let (vx, vy, vw, vh) = compute_video_rect(
                self.client_size.0,
                self.client_size.1,
                width,
                height,
                self.scale_mode,
            );
            #[repr(C)]
            struct MetalParams {
                is_full_range: u32,
                sharpen: u32,
            }
            let params = MetalParams {
                is_full_range: u32::from(is_full_range),
                sharpen: u32::from(self.sharpen),
            };
            unsafe {
                let _: () = msg_send![
                    encoder,
                    setViewport: MtlViewport {
                        origin_x: f64::from(vx),
                        origin_y: f64::from(vy),
                        width: f64::from(vw),
                        height: f64::from(vh),
                        znear: 0.0,
                        zfar: 1.0,
                    }
                ];
                let _: () = msg_send![encoder, setRenderPipelineState: pipeline];
                let _: () = msg_send![encoder, setFragmentTexture: y_mtl, atIndex: 0usize];
                let _: () = msg_send![encoder, setFragmentTexture: uv_or_u_mtl, atIndex: 1usize];
                if let Some(v_tex) = v_mtl {
                    let _: () = msg_send![encoder, setFragmentTexture: v_tex, atIndex: 2usize];
                }
                let _: () = msg_send![
                    encoder,
                    setFragmentBytes: (&params as *const MetalParams as *const c_void),
                    length: std::mem::size_of::<MetalParams>(),
                    atIndex: 0usize
                ];
                let _: () = msg_send![
                    encoder,
                    drawPrimitives: MTL_PRIMITIVE_TYPE_TRIANGLE,
                    vertexStart: 0usize,
                    vertexCount: 3usize
                ];
                let _: () = msg_send![encoder, endEncoding];
                let _: () = msg_send![cmd_buf, presentDrawable: drawable];
            }

            if let Some((y_cv, uv_cv)) = cv_textures {
                // Extend CVMetalTexture (and underlying CVPixelBuffer) lifetime until GPU completion
                // to avoid tearing or black frames under low-quota VideoToolbox buffer pools.
                let y_raw = y_cv as usize;
                let uv_raw = uv_cv as usize;
                let completion = RcBlock::new(move |_cb: *mut AnyObject| {
                    unsafe {
                        CFRelease(y_raw as *const c_void);
                        CFRelease(uv_raw as *const c_void);
                    }
                });
                unsafe {
                    let _: () = msg_send![cmd_buf, addCompletedHandler: &*completion];
                }
            }
            unsafe {
                let _: () = msg_send![cmd_buf, commit];
                if cv_textures.is_some() {
                    CVMetalTextureCacheFlush(self.tex_cache, 0);
                }
            }
            Ok(())
        }
    }

    impl Drop for MetalRenderCore {
        fn drop(&mut self) {
            self.last_frame.clear();
            autoreleasepool(|_| unsafe {
                if !self.tex_cache.is_null() {
                    CVMetalTextureCacheFlush(self.tex_cache, 0);
                    CFRelease(self.tex_cache);
                    self.tex_cache = std::ptr::null_mut();
                }
                let _ = &self.mtl_device;
            });
        }
    }

    impl Drop for MetalDualLayerRenderer {
        fn drop(&mut self) {
            if let Ok(mut st) = self.vsync.state.lock() {
                st.stop = true;
                st.pending = None;
                self.vsync.cv.notify_all();
            }
            if !self.display_link.is_null() {
                unsafe {
                    CVDisplayLinkStop(self.display_link);
                    CVDisplayLinkRelease(self.display_link);
                }
                self.display_link = std::ptr::null_mut();
            }
            if !self.display_link_ctx.is_null() {
                unsafe {
                    drop(Arc::from_raw(self.display_link_ctx));
                }
                self.display_link_ctx = std::ptr::null();
            }
            if let Some(handle) = self.present_thread.take() {
                let _ = handle.join();
            }
            autoreleasepool(|_| unsafe {
                begin_no_anim_transaction();
                if let Some(vv) = self.video_view.take() {
                    let _: () = msg_send![&*vv, removeFromSuperview];
                } else {
                    let _: () = msg_send![&*self.metal_layer, removeFromSuperlayer];
                }
                commit_transaction();
            });
        }
    }

    unsafe fn begin_no_anim_transaction() {
        if let Some(cls) = AnyClass::get(c"CATransaction") {
            let _: () = msg_send![cls, begin];
            let _: () = msg_send![cls, setDisableActions: Bool::YES];
        }
    }

    unsafe fn commit_transaction() {
        if let Some(cls) = AnyClass::get(c"CATransaction") {
            let _: () = msg_send![cls, commit];
        }
    }

    #[cfg(test)]
    pub(crate) fn create_system_metal_device() -> Option<Retained<AnyObject>> {
        unsafe { Retained::from_raw(MTLCreateSystemDefaultDevice()) }
    }

    pub(crate) fn create_metal_cpu_nv12_textures(
        mtl_device: &AnyObject,
        width: u32,
        height: u32,
    ) -> Result<(Retained<AnyObject>, Retained<AnyObject>)> {
        autoreleasepool(|_| unsafe {
            let desc_cls = AnyClass::get(c"MTLTextureDescriptor")
                .ok_or_else(|| anyhow::anyhow!("MTLTextureDescriptor class unavailable"))?;
            let make_plane = |fmt: usize, pw: usize, ph: usize| -> Result<Retained<AnyObject>> {
                let desc_raw: *mut AnyObject = msg_send![
                    desc_cls,
                    texture2DDescriptorWithPixelFormat: fmt,
                    width: pw,
                    height: ph,
                    mipmapped: Bool::NO
                ];
                if desc_raw.is_null() {
                    bail!("texture2DDescriptorWithPixelFormat returned null");
                }
                let tex_raw: *mut AnyObject = msg_send![mtl_device, newTextureWithDescriptor: desc_raw];
                Retained::from_raw(tex_raw)
                    .ok_or_else(|| anyhow::anyhow!("newTextureWithDescriptor returned null"))
            };
            let w = (width & !1).max(2) as usize;
            let h = (height & !1).max(2) as usize;
            Ok((
                make_plane(MTL_PIXEL_FORMAT_R8_UNORM, w, h)?,
                make_plane(MTL_PIXEL_FORMAT_RG8_UNORM, w / 2, h / 2)?,
            ))
        })
    }

    pub(crate) fn create_metal_cpu_yuv444_textures(
        mtl_device: &AnyObject,
        width: u32,
        height: u32,
    ) -> Result<(Retained<AnyObject>, Retained<AnyObject>, Retained<AnyObject>)> {
        autoreleasepool(|_| unsafe {
            let desc_cls = AnyClass::get(c"MTLTextureDescriptor")
                .ok_or_else(|| anyhow::anyhow!("MTLTextureDescriptor class unavailable"))?;
            let make_r8 = |pw: usize, ph: usize| -> Result<Retained<AnyObject>> {
                let desc_raw: *mut AnyObject = msg_send![
                    desc_cls,
                    texture2DDescriptorWithPixelFormat: MTL_PIXEL_FORMAT_R8_UNORM,
                    width: pw,
                    height: ph,
                    mipmapped: Bool::NO
                ];
                if desc_raw.is_null() {
                    bail!("texture2DDescriptorWithPixelFormat returned null");
                }
                let tex_raw: *mut AnyObject =
                    msg_send![mtl_device, newTextureWithDescriptor: desc_raw];
                Retained::from_raw(tex_raw)
                    .ok_or_else(|| anyhow::anyhow!("newTextureWithDescriptor returned null"))
            };
            let w = (width & !1).max(2) as usize;
            let h = (height & !1).max(2) as usize;
            Ok((make_r8(w, h)?, make_r8(w, h)?, make_r8(w, h)?))
        })
    }

    pub(crate) fn upload_metal_r8_plane(
        tex: &AnyObject,
        width: u32,
        height: u32,
        plane: &[u8],
        stride: usize,
    ) {
        let w = (width & !1).max(2) as usize;
        let h = (height & !1).max(2) as usize;
        let region = MtlRegion {
            origin: MtlOrigin { x: 0, y: 0, z: 0 },
            size: MtlSize {
                width: w,
                height: h,
                depth: 1,
            },
        };
        unsafe {
            let _: () = msg_send![
                tex,
                replaceRegion: region,
                mipmapLevel: 0usize,
                withBytes: plane.as_ptr().cast::<c_void>(),
                bytesPerRow: stride
            ];
        }
    }

    pub(crate) fn upload_metal_nv12_planes(
        y_tex: &AnyObject,
        uv_tex: &AnyObject,
        width: u32,
        height: u32,
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
    ) {
        let w = (width & !1).max(2) as usize;
        let h = (height & !1).max(2) as usize;
        let y_region = MtlRegion {
            origin: MtlOrigin { x: 0, y: 0, z: 0 },
            size: MtlSize {
                width: w,
                height: h,
                depth: 1,
            },
        };
        let uv_region = MtlRegion {
            origin: MtlOrigin { x: 0, y: 0, z: 0 },
            size: MtlSize {
                width: w / 2,
                height: h / 2,
                depth: 1,
            },
        };
        unsafe {
            let _: () = msg_send![
                y_tex,
                replaceRegion: y_region,
                mipmapLevel: 0usize,
                withBytes: y_plane.as_ptr().cast::<c_void>(),
                bytesPerRow: y_stride
            ];
            let _: () = msg_send![
                uv_tex,
                replaceRegion: uv_region,
                mipmapLevel: 0usize,
                withBytes: uv_plane.as_ptr().cast::<c_void>(),
                bytesPerRow: uv_stride
            ];
        }
    }
}

/// Cross-platform handle to the native bottom-layer video renderer attached to a stream window.
pub struct NativeVideoRenderer {
    #[cfg(target_os = "windows")]
    inner: win32_impl::DirectCompositionVideoLayer,
    #[cfg(target_os = "macos")]
    inner: metal_impl::MetalDualLayerRenderer,
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    client_size: (u32, u32),
    last_video_size: (u32, u32),
}

impl NativeVideoRenderer {
    #[cfg(target_os = "windows")]
    pub fn from_raw_hwnd(hwnd_isize: isize, client_w: u32, client_h: u32) -> Result<Self> {
        let hwnd = windows::Win32::Foundation::HWND(hwnd_isize as *mut std::ffi::c_void);
        Ok(Self {
            inner: win32_impl::DirectCompositionVideoLayer::new(hwnd, client_w, client_h)?,
            last_video_size: (0, 0),
        })
    }

    #[cfg(target_os = "macos")]
    pub fn from_raw_hwnd(ns_view_isize: isize, client_w: u32, client_h: u32) -> Result<Self> {
        Ok(Self {
            inner: metal_impl::MetalDualLayerRenderer::new(ns_view_isize, client_w, client_h)?,
            last_video_size: (0, 0),
        })
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    pub fn from_raw_hwnd(_hwnd_isize: isize, client_w: u32, client_h: u32) -> Result<Self> {
        Ok(Self {
            client_size: (client_w.max(1), client_h.max(1)),
            last_video_size: (0, 0),
        })
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        self.inner.resize(width, height);
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            self.client_size = (width.max(1), height.max(1));
        }
    }

    pub fn render_frame(&mut self, frame: &DecodedVideoFrame) -> Result<()> {
        match frame {
            #[cfg(target_os = "windows")]
            DecodedVideoFrame::D3D11(f) => self.last_video_size = (f.width.max(1), f.height.max(1)),
            #[cfg(target_os = "macos")]
            DecodedVideoFrame::CvPixelBuffer { width, height, .. } => {
                self.last_video_size = ((*width).max(1), (*height).max(1));
            }
            DecodedVideoFrame::CpuNv12 { width, height, .. }
            | DecodedVideoFrame::CpuYuv444 { width, height, .. } => {
                self.last_video_size = ((*width).max(1), (*height).max(1));
            }
        }
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            self.inner.render_frame(frame)
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            let _ = frame;
            Ok(())
        }
    }

    pub fn set_scale_mode(&mut self, mode: VideoScaleMode) {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        self.inner.set_scale_mode(mode);
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        let _ = mode;
    }

    pub fn set_sharpen(&mut self, enabled: bool) {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        self.inner.set_sharpen(enabled);
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        let _ = enabled;
    }

    pub fn video_size(&self) -> (u32, u32) {
        self.last_video_size
    }

    pub fn render_p50_us(&self) -> u32 {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            self.inner.render_p50_us()
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contain_rect_centers_letterbox_preserving_aspect() {
        let (x, y, w, h) = compute_video_rect(1000, 800, 1920, 1080, VideoScaleMode::Contain);
        assert!((w - 1000.0).abs() < 0.01);
        assert!((h - 562.5).abs() < 0.01);
        assert!((x - 0.0).abs() < 0.01);
        assert!((y - 118.75).abs() < 0.01);
    }

    #[test]
    fn original_scale_preserves_native_pixels_when_viewport_fits() {
        let (x, y, w, h) = compute_video_rect(2560, 1440, 1920, 1080, VideoScaleMode::Original);
        assert!((x - 320.0).abs() < 0.01);
        assert!((y - 180.0).abs() < 0.01);
        assert!((w - 1920.0).abs() < 0.01);
        assert!((h - 1080.0).abs() < 0.01);

        // When viewport is smaller than video, shrink uniformly rather than cropping
        let (_sx, _sy, sw, sh) =
            compute_video_rect(1280, 720, 2560, 1440, VideoScaleMode::Original);
        assert!((sw - 1280.0).abs() < 0.01);
        assert!((sh - 720.0).abs() < 0.01);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn nv12_video_shaders_compile() {
        let (vs, ps, ps444, psp010) = win32_impl::compile_video_shaders().expect("compile shaders");
        unsafe {
            assert!(vs.GetBufferSize() > 0);
            assert!(ps.GetBufferSize() > 0);
            assert!(ps444.GetBufferSize() > 0);
            assert!(psp010.GetBufferSize() > 0);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn metal_nv12_and_p010_shaders_compile() {
        let dev = metal_impl::create_system_metal_device().expect("Metal device");
        let (_nv12, _p010, _yuv444) = metal_impl::compile_metal_pipelines(&dev).expect("compile MSL");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn metal_cpu_nv12_texture_upload_with_padded_stride_succeeds() {
        let dev = metal_impl::create_system_metal_device().expect("Metal device");
        let (y_tex, uv_tex) =
            metal_impl::create_metal_cpu_nv12_textures(&dev, 64, 48).expect("create nv12 textures");
        let y_stride = 96usize;
        let uv_stride = 96usize;
        let y_plane = vec![128u8; y_stride * 48];
        let uv_plane = vec![128u8; uv_stride * 24];
        metal_impl::upload_metal_nv12_planes(
            &y_tex, &uv_tex, 64, 48, &y_plane, y_stride, &uv_plane, uv_stride,
        );
    }
}
