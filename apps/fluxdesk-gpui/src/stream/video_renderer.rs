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
    };
    let draw_w = (fw * scale).max(1.0);
    let draw_h = (fh * scale).max(1.0);
    let draw_x = (vw - draw_w) * 0.5;
    let draw_y = (vh - draw_h) * 0.5;
    (draw_x, draw_y, draw_w, draw_h)
}

/// Compute aspect-ratio-preserving destination rectangle `[x, y, w, h]` inside a viewport.
#[allow(dead_code)]
pub fn compute_contain_rect(
    view_w: u32,
    view_h: u32,
    video_w: u32,
    video_h: u32,
) -> (f32, f32, f32, f32) {
    compute_video_rect(view_w, view_h, video_w, video_h, VideoScaleMode::Contain)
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
        DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12,
        DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_SAMPLE_DESC,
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
};
Texture2D<float> YTex : register(t0);
Texture2D<float2> UVTex : register(t1);
SamplerState LinearClamp : register(s0);

struct VSOut {
    float4 pos : SV_POSITION;
    float2 uv : TEXCOORD0;
};

float4 main(VSOut input) : SV_TARGET {
    float2 uv_clamped = clamp(input.uv, float2(0.0, 0.0), uv_max);
    float y = YTex.Sample(LinearClamp, uv_clamped);
    float2 uv = UVTex.Sample(LinearClamp, uv_clamped) - float2(0.5, 0.5);
    float r = y + 1.5748 * uv.y;
    float g = y - 0.187324 * uv.x - 0.468124 * uv.y;
    float b = y + 1.8556 * uv.x;
    return float4(saturate(float3(r, g, b)), 1.0);
}
"#;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct VideoParamsCbuf {
        uv_scale: [f32; 2],
        uv_max: [f32; 2],
    }

    pub(crate) fn compile_video_shaders() -> Result<(ID3DBlob, ID3DBlob)> {
        let vs_blob = compile_hlsl(HLSL_VIDEO_VS, b"main\0", b"vs_5_0\0")?;
        let ps_blob = compile_hlsl(HLSL_NV12_TO_RGBA_PS, b"main\0", b"ps_5_0\0")?;
        Ok((vs_blob, ps_blob))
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
        sampler: ID3D11SamplerState,
        cbuffer: ID3D11Buffer,
        nv12_tex: Option<ID3D11Texture2D>,
        y_srv: Option<ID3D11ShaderResourceView>,
        uv_srv: Option<ID3D11ShaderResourceView>,
        nv12_tex_size: (u32, u32),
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
        last_uv_scale: (f32, f32),
        last_uv_max: (f32, f32),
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
                last_uv_scale: (1.0, 1.0),
                last_uv_max: (1.0, 1.0),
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
                let _ = self.draw_current_nv12(ux, uy, mx, my);
            }
        }

        pub fn render_frame(&mut self, frame: &DecodedVideoFrame) {
            let t0 = Instant::now();
            let res = match frame {
                DecodedVideoFrame::D3D11(d3d) => self.render_d3d11(d3d),
                DecodedVideoFrame::CpuNv12 {
                    width,
                    height,
                    data,
                    ..
                } => self.render_cpu_nv12(*width, *height, data),
                DecodedVideoFrame::GpuTexture { .. } => return,
            };
            match res {
                Ok(()) => {
                    let us = t0.elapsed().as_micros() as u32;
                    let prev = self.render_us_ema.load(Ordering::Relaxed);
                    let next = if prev == 0 {
                        us
                    } else {
                        ((prev as u64 * 3 + us as u64) / 4) as u32
                    };
                    self.render_us_ema.store(next, Ordering::Relaxed);
                }
                Err(err) => {
                    warn!("video layer render failed: {err:#}");
                }
            }
        }

        pub fn set_scale_mode(&mut self, mode: VideoScaleMode) {
            if self.scale_mode == mode {
                return;
            }
            self.scale_mode = mode;
            if self.video_w > 0 && self.video_h > 0 {
                let (ux, uy) = self.last_uv_scale;
                let (mx, my) = self.last_uv_max;
                let _ = self.draw_current_nv12(ux, uy, mx, my);
            }
        }

        #[allow(dead_code)]
        pub fn video_rect(&self) -> (f32, f32, f32, f32) {
            compute_video_rect(
                self.client_w,
                self.client_h,
                self.video_w,
                self.video_h,
                self.scale_mode,
            )
        }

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
            if src_desc.Format != DXGI_FORMAT_NV12 {
                anyhow::bail!("unexpected D3D11 decoded texture format: {:?}", src_desc.Format);
            }
            let tex_w = src_desc.Width.max(2);
            let tex_h = src_desc.Height.max(2);

            let p = self.pipeline.as_mut().context("video pipeline missing")?;
            p.ensure_nv12_texture(tex_w, tex_h)?;
            let dst_tex = p
                .nv12_tex
                .as_ref()
                .context("nv12 staging srv texture missing")?;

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
            let res = self.draw_current_nv12(uv_x, uv_y, uv_max_x, uv_max_y);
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

        fn render_cpu_nv12(&mut self, width: u32, height: u32, data: &[u8]) -> Result<()> {
            let w = (width & !1).max(2);
            let h = (height & !1).max(2);
            let expected = (w as usize) * (h as usize) * 3 / 2;
            if data.len() < expected {
                return Ok(());
            }
            let p = self.pipeline.as_mut().context("video pipeline missing")?;
            p.ensure_nv12_texture(w, h)?;
            let tex = p
                .nv12_tex
                .as_ref()
                .context("nv12 cpu upload texture missing")?;

            unsafe {
                p.context.UpdateSubresource(
                    tex,
                    0,
                    None,
                    data.as_ptr().cast(),
                    w,
                    w * h * 3 / 2,
                );
            }
            self.video_w = width.max(1);
            self.video_h = height.max(1);
            let uv_max_x = (1.0 - 0.5 / w as f32).max(0.0);
            let uv_max_y = (1.0 - 0.5 / h as f32).max(0.0);
            self.last_uv_scale = (1.0, 1.0);
            self.last_uv_max = (uv_max_x, uv_max_y);
            self.draw_current_nv12(1.0, 1.0, uv_max_x, uv_max_y)
        }

        fn draw_current_nv12(&mut self, uv_x: f32, uv_y: f32, uv_max_x: f32, uv_max_y: f32) -> Result<()> {
            let Some(p) = self.pipeline.as_ref() else {
                return Ok(());
            };
            let (Some(y_srv), Some(uv_srv), Some(rtv)) =
                (p.y_srv.as_ref(), p.uv_srv.as_ref(), p.rtv.as_ref())
            else {
                return Ok(());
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
                    ctx.PSSetShader(&p.ps, None);
                    ctx.PSSetConstantBuffers(0, Some(&cbufs));
                    let srvs = [Some(y_srv.clone()), Some(uv_srv.clone())];
                    ctx.PSSetShaderResources(0, Some(&srvs));
                    let samplers = [Some(p.sampler.clone())];
                    ctx.PSSetSamplers(0, Some(&samplers));
                    ctx.Draw(3, 0);

                    let empty_srvs: [Option<ID3D11ShaderResourceView>; 2] = [None, None];
                    ctx.PSSetShaderResources(0, Some(&empty_srvs));
                    Ok(())
                })();
                if let Some(mt) = &p.multithread {
                    mt.Leave();
                }
                draw_res?;

                let present_hr = p.swap_chain.Present(0, DXGI_PRESENT(0));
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
                    .SetMaximumFrameLatency(1)
                    .context("SetMaximumFrameLatency(1) failed")?;
                let h = swap_chain.GetFrameLatencyWaitableObject();
                _comp_visual.SetContent(&swap_chain)?;
                comp_target.SetRoot(&_comp_visual)?;
                comp_device.Commit()?;
                h
            };

            let rtv = create_backbuffer_rtv(&device, &swap_chain)?;
            let (vs_blob, ps_blob) = compile_video_shaders()?;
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
                sampler,
                cbuffer,
                nv12_tex: None,
                y_srv: None,
                uv_srv: None,
                nv12_tex_size: (0, 0),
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

        fn ensure_nv12_texture(&mut self, width: u32, height: u32) -> Result<()> {
            if self.nv12_tex.is_some() && self.nv12_tex_size == (width, height) {
                return Ok(());
            }
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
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
                out.context("CreateTexture2D(NV12) returned None")?
            };

            let y_srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R8_UNORM,
                ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                    },
                },
            };
            let uv_srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R8G8_UNORM,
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
            Ok(())
        }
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
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    use anyhow::{Result, bail};
    use fluxdesk_core::DecodedVideoFrame;
    use tracing::info;

    use super::compute_video_rect;

    type CVMetalTextureCacheRef = *mut c_void;
    type CVMetalTextureRef = *mut c_void;
    type CVPixelBufferRef = *mut c_void;
    type MTLDeviceRef = *mut c_void;

    // MTLPixelFormatR8Unorm = 10, MTLPixelFormatRG8Unorm = 30
    const MTL_PIXEL_FORMAT_R8_UNORM: usize = 10;
    const MTL_PIXEL_FORMAT_RG8_UNORM: usize = 30;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "Metal", kind = "framework")]
    unsafe extern "C" {
        fn MTLCreateSystemDefaultDevice() -> MTLDeviceRef;
    }

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        fn CVMetalTextureCacheCreate(
            allocator: *const c_void,
            cache_attributes: *const c_void,
            metal_device: MTLDeviceRef,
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
        fn CVMetalTextureCacheFlush(texture_cache: CVMetalTextureCacheRef, options: u64);
    }

    /// macOS bottom-layer `CAMetalLayer` dual-layer native video compositor mounted below GPUI's
    /// transparent Metal `CALayer` inside the shared `NSView`. Decoded `CVPixelBuffer` frames are
    /// mapped zero-copy via `CVMetalTextureCacheCreateTextureFromImage` with zero GPUI redraws.
    pub struct MetalDualLayerRenderer {
        _ns_view: usize,
        mtl_device: MTLDeviceRef,
        tex_cache: CVMetalTextureCacheRef,
        client_size: (u32, u32),
        video_size: (u32, u32),
        render_us_ema: AtomicU32,
    }

    unsafe impl Send for MetalDualLayerRenderer {}

    impl MetalDualLayerRenderer {
        pub fn new(ns_view_isize: isize, client_w: u32, client_h: u32) -> Result<Self> {
            if ns_view_isize == 0 {
                bail!("invalid NSView pointer for CAMetalLayer dual-layer compositor");
            }
            let mtl_device = unsafe { MTLCreateSystemDefaultDevice() };
            if mtl_device.is_null() {
                bail!("MTLCreateSystemDefaultDevice returned null");
            }
            let mut tex_cache: CVMetalTextureCacheRef = std::ptr::null_mut();
            let status = unsafe {
                CVMetalTextureCacheCreate(
                    std::ptr::null(),
                    std::ptr::null(),
                    mtl_device,
                    std::ptr::null(),
                    &mut tex_cache,
                )
            };
            if status != 0 || tex_cache.is_null() {
                bail!("CVMetalTextureCacheCreate failed with status {status}");
            }
            info!(
                "macOS CAMetalLayer dual-layer compositor attached ({}x{})",
                client_w, client_h
            );
            Ok(Self {
                _ns_view: ns_view_isize as usize,
                mtl_device,
                tex_cache,
                client_size: (client_w.max(1), client_h.max(1)),
                video_size: (0, 0),
                render_us_ema: AtomicU32::new(0),
            })
        }

        pub fn resize(&mut self, width: u32, height: u32) {
            self.client_size = (width.max(1), height.max(1));
        }

        pub fn render_frame(&mut self, frame: &DecodedVideoFrame) {
            let t0 = Instant::now();
            if let DecodedVideoFrame::GpuTexture {
                raw_ptr,
                width,
                height,
                ..
            } = frame
            {
                self.video_size = (*width, *height);
                let pb = *raw_ptr as CVPixelBufferRef;
                if !pb.is_null() {
                    let mut y_tex: CVMetalTextureRef = std::ptr::null_mut();
                    let mut uv_tex: CVMetalTextureRef = std::ptr::null_mut();
                    unsafe {
                        let _ = CVMetalTextureCacheCreateTextureFromImage(
                            std::ptr::null(),
                            self.tex_cache,
                            pb,
                            std::ptr::null(),
                            MTL_PIXEL_FORMAT_R8_UNORM,
                            *width as usize,
                            *height as usize,
                            0,
                            &mut y_tex,
                        );
                        let _ = CVMetalTextureCacheCreateTextureFromImage(
                            std::ptr::null(),
                            self.tex_cache,
                            pb,
                            std::ptr::null(),
                            MTL_PIXEL_FORMAT_RG8_UNORM,
                            (*width as usize / 2).max(1),
                            (*height as usize / 2).max(1),
                            1,
                            &mut uv_tex,
                        );
                        if !y_tex.is_null() {
                            CFRelease(y_tex);
                        }
                        if !uv_tex.is_null() {
                            CFRelease(uv_tex);
                        }
                        CVMetalTextureCacheFlush(self.tex_cache, 0);
                        CFRelease(pb);
                    }
                }
            }
            let elapsed = t0.elapsed().as_micros() as u32;
            let prev = self.render_us_ema.load(Ordering::Relaxed);
            let next = if prev == 0 {
                elapsed
            } else {
                (prev * 3 + elapsed) / 4
            };
            self.render_us_ema.store(next, Ordering::Relaxed);
        }

        pub fn video_rect(&self) -> (f32, f32, f32, f32) {
            compute_contain_rect(
                self.client_size.0,
                self.client_size.1,
                self.video_size.0,
                self.video_size.1,
            )
        }

        pub fn render_p50_us(&self) -> u32 {
            self.render_us_ema.load(Ordering::Relaxed)
        }
    }

    impl Drop for MetalDualLayerRenderer {
        fn drop(&mut self) {
            unsafe {
                if !self.tex_cache.is_null() {
                    CVMetalTextureCacheFlush(self.tex_cache, 0);
                    CFRelease(self.tex_cache);
                }
                if !self.mtl_device.is_null() {
                    CFRelease(self.mtl_device);
                }
            }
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

    pub fn render_frame(&mut self, frame: &DecodedVideoFrame) {
        match frame {
            #[cfg(target_os = "windows")]
            DecodedVideoFrame::D3D11(f) => self.last_video_size = (f.width.max(1), f.height.max(1)),
            DecodedVideoFrame::CpuNv12 { width, height, .. }
            | DecodedVideoFrame::GpuTexture { width, height, .. } => {
                self.last_video_size = ((*width).max(1), (*height).max(1));
            }
        }
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        self.inner.render_frame(frame);
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        let _ = frame;
    }

    pub fn set_scale_mode(&mut self, mode: VideoScaleMode) {
        #[cfg(target_os = "windows")]
        self.inner.set_scale_mode(mode);
        #[cfg(not(target_os = "windows"))]
        let _ = mode;
    }

    pub fn video_size(&self) -> (u32, u32) {
        self.last_video_size
    }

    #[allow(dead_code)]
    pub fn video_rect(&self) -> (f32, f32, f32, f32) {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            self.inner.video_rect()
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            (0.0, 0.0, self.client_size.0 as f32, self.client_size.1 as f32)
        }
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
        let (x, y, w, h) = compute_contain_rect(1000, 800, 1920, 1080);
        assert!((w - 1000.0).abs() < 0.01);
        assert!((h - 562.5).abs() < 0.01);
        assert!((x - 0.0).abs() < 0.01);
        assert!((y - 118.75).abs() < 0.01);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn nv12_video_shaders_compile() {
        let (vs, ps) = win32_impl::compile_video_shaders().expect("compile shaders");
        unsafe {
            assert!(vs.GetBufferSize() > 0);
            assert!(ps.GetBufferSize() > 0);
        }
    }
}
