use std::ffi::c_char;
use std::sync::Arc;

use fluxdesk_proto::{MediaBackend, VideoCodec};
use tracing::info;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::core::Interface;

use crate::windows::d3d11_preprocess::{create_video_d3d11_device, readback_d3d11_nv12_to_cpu};
use crate::windows::ffi::{
    AvFrameKeepalive, FF_STATUS_NEED_MORE_INPUT, FF_STATUS_OK, FfDecConfig, FfDecFrame, FfDecoder,
    backend_to_ff, codec_to_ff, ff_dec_create, ff_dec_decode, ff_dec_destroy, ff_dec_flush,
    map_ff_status,
};
use crate::{D3D11DecodedFrame, DecodedVideoFrame, DecoderConfig, MediaError, VideoDecoder};

/// Unified Windows FFmpeg video decoder covering `FfmpegD3d11va` zero-copy hardware
/// decoding and `FfmpegSw` CPU software fallback.
pub struct FfmpegDecoder {
    config: DecoderConfig,
    dec_ptr: *mut FfDecoder,
    device: Option<ID3D11Device>,
    context: Option<ID3D11DeviceContext>,
    logged_first_frame_color: bool,
}

unsafe impl Send for FfmpegDecoder {}

impl FfmpegDecoder {
    pub fn new(config: DecoderConfig) -> Result<Self, MediaError> {
        let ff_backend = backend_to_ff(config.backend)?;
        let ff_codec = codec_to_ff(config.codec);
        let is_d3d11va = config.backend == MediaBackend::FfmpegD3d11va;

        let (device, context) = if is_d3d11va {
            let (dev, ctx) =
                create_video_d3d11_device().map_err(|err| MediaError::InitFailed {
                    backend: config.backend,
                    detail: format!("{err:#}"),
                })?;
            (Some(dev), Some(ctx))
        } else {
            (None, None)
        };

        let ff_cfg = FfDecConfig {
            codec: ff_codec,
            backend: ff_backend,
            width: config.width.max(2),
            height: config.height.max(2),
            d3d11_device: device
                .as_ref()
                .map(|d| d.as_raw())
                .unwrap_or(std::ptr::null_mut()),
        };

        let mut dec_ptr: *mut FfDecoder = std::ptr::null_mut();
        let mut err_buf = [0 as c_char; 512];
        let rc = unsafe {
            ff_dec_create(
                &ff_cfg,
                &mut dec_ptr,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc != FF_STATUS_OK || dec_ptr.is_null() {
            return Err(map_ff_status(
                rc,
                config.backend,
                config.codec,
                config.width,
                config.height,
                &err_buf,
            ));
        }

        Ok(Self {
            config,
            dec_ptr,
            device,
            context,
            logged_first_frame_color: false,
        })
    }

    fn log_first_frame_color(&mut self, out: &FfDecFrame, d3d_tex: Option<&ID3D11Texture2D>) {
        if self.logged_first_frame_color {
            return;
        }
        self.logged_first_frame_color = true;

        let luma_summary = if let (Some(tex), Some(dev), Some(ctx)) =
            (d3d_tex, self.device.as_ref(), self.context.as_ref())
        {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { tex.GetDesc(&mut desc) };
            if desc.Format == DXGI_FORMAT_NV12 {
                match readback_d3d11_nv12_to_cpu(
                    dev,
                    ctx,
                    tex,
                    out.array_slice,
                    out.width,
                    out.height,
                ) {
                    Ok((y_buf, uv_buf)) => {
                        let w = (out.width & !1) as usize;
                        let h = (out.height & !1) as usize;
                        summarize_nv12_stats(&y_buf, w, &uv_buf, w, w, h)
                    }
                    Err(err) => format!("d3d11_readback_err={err:#}"),
                }
            } else {
                format!("dxgi_fmt={:?}", desc.Format)
            }
        } else if out.is_yuv444 != 0 && !out.y_plane.is_null() && !out.u_plane.is_null() && !out.v_plane.is_null() {
            let w = out.width as usize;
            let h = out.height as usize;
            let ys = out.y_stride as usize;
            let us = out.u_stride as usize;
            let vs = out.v_stride as usize;
            let y_slice = unsafe { std::slice::from_raw_parts(out.y_plane, ys * h) };
            let u_slice = unsafe { std::slice::from_raw_parts(out.u_plane, us * h) };
            let v_slice = unsafe { std::slice::from_raw_parts(out.v_plane, vs * h) };
            summarize_yuv444_stats(y_slice, ys, u_slice, us, v_slice, vs, w, h)
        } else if !out.y_plane.is_null() && !out.uv_plane.is_null() {
            let w = out.width as usize;
            let h = out.height as usize;
            let ch = h.div_ceil(2);
            let ys = out.y_stride as usize;
            let uvs = out.uv_stride as usize;
            let y_slice = unsafe { std::slice::from_raw_parts(out.y_plane, ys * h) };
            let uv_slice = unsafe { std::slice::from_raw_parts(out.uv_plane, uvs * ch) };
            summarize_nv12_stats(y_slice, ys, uv_slice, uvs, w, h)
        } else {
            "pixels=unavailable".to_string()
        };

        info!(
            "Windows decoded first-frame color check: codec={:?} backend={:?} {}x{} d3d11={} yuv444={} av_fmt={} frame_range={} ctx_range={} colorspace={} primaries={} trc={} is_full_range={} {}",
            self.config.codec,
            self.config.backend,
            out.width,
            out.height,
            out.is_d3d11 != 0,
            out.is_yuv444 != 0,
            out.av_pix_fmt,
            av_color_range_name(out.color_range),
            av_color_range_name(out.ctx_color_range),
            av_colorspace_name(out.colorspace),
            out.color_primaries,
            out.color_trc,
            out.is_full_range != 0,
            luma_summary,
        );
    }
}

fn av_color_range_name(v: i32) -> &'static str {
    match v {
        0 => "unspecified(0)",
        1 => "mpeg/limited(1)",
        2 => "jpeg/full(2)",
        _ => "other",
    }
}

fn av_colorspace_name(v: i32) -> &'static str {
    match v {
        0 => "rgb(0)",
        1 => "bt709(1)",
        2 => "unspecified(2)",
        5 => "bt470bg/601(5)",
        6 => "smpte170m/601(6)",
        9 => "bt2020ncl(9)",
        _ => "other",
    }
}

fn format_y_uv_hist(y_hist: &[u32; 256], y_samples: u32, uv_min: u8, uv_max: u8) -> String {
    if y_samples == 0 {
        return "Y[empty]".to_string();
    }
    let mut y_min = 255u8;
    let mut y_max = 0u8;
    let mut p05 = 0u8;
    let mut p50 = 0u8;
    let mut p95 = 0u8;
    let t05 = (y_samples / 20).max(1);
    let t50 = (y_samples / 2).max(1);
    let t95 = ((y_samples * 19) / 20).max(1);
    let mut acc = 0u32;
    let mut got05 = false;
    let mut got50 = false;
    let mut got95 = false;
    for (v, &c) in y_hist.iter().enumerate() {
        if c == 0 {
            continue;
        }
        let b = v as u8;
        if b < y_min {
            y_min = b;
        }
        y_max = b;
        acc += c;
        if !got05 && acc >= t05 {
            p05 = b;
            got05 = true;
        }
        if !got50 && acc >= t50 {
            p50 = b;
            got50 = true;
        }
        if !got95 && acc >= t95 {
            p95 = b;
            got95 = true;
        }
    }
    format!(
        "Y[min={} p05={} p50={} p95={} max={}] UV[min={} max={}]",
        y_min, p05, p50, p95, y_max, uv_min, uv_max
    )
}

fn summarize_nv12_stats(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    width: usize,
    height: usize,
) -> String {
    let mut y_hist = [0u32; 256];
    let mut y_samples = 0u32;
    let step = (width.min(height) / 160).max(4);
    for row in (0..height).step_by(step) {
        let base = row * y_stride;
        for col in (0..width).step_by(step) {
            if let Some(&v) = y_plane.get(base + col) {
                y_hist[v as usize] += 1;
                y_samples += 1;
            }
        }
    }
    let ch = height / 2;
    let mut uv_min = 255u8;
    let mut uv_max = 0u8;
    for row in (0..ch).step_by(step.max(2)) {
        let base = row * uv_stride;
        for col in (0..width).step_by(step.max(2) * 2) {
            if let Some(&u) = uv_plane.get(base + col) {
                uv_min = uv_min.min(u);
                uv_max = uv_max.max(u);
            }
            if let Some(&v) = uv_plane.get(base + col + 1) {
                uv_min = uv_min.min(v);
                uv_max = uv_max.max(v);
            }
        }
    }
    format_y_uv_hist(&y_hist, y_samples, uv_min, uv_max)
}

fn summarize_yuv444_stats(
    y_plane: &[u8],
    y_stride: usize,
    u_plane: &[u8],
    u_stride: usize,
    v_plane: &[u8],
    v_stride: usize,
    width: usize,
    height: usize,
) -> String {
    let mut y_hist = [0u32; 256];
    let mut y_samples = 0u32;
    let mut uv_min = 255u8;
    let mut uv_max = 0u8;
    let step = (width.min(height) / 160).max(4);
    for row in (0..height).step_by(step) {
        let yb = row * y_stride;
        let ub = row * u_stride;
        let vb = row * v_stride;
        for col in (0..width).step_by(step) {
            if let Some(&v) = y_plane.get(yb + col) {
                y_hist[v as usize] += 1;
                y_samples += 1;
            }
            if let Some(&u) = u_plane.get(ub + col) {
                uv_min = uv_min.min(u);
                uv_max = uv_max.max(u);
            }
            if let Some(&v) = v_plane.get(vb + col) {
                uv_min = uv_min.min(v);
                uv_max = uv_max.max(v);
            }
        }
    }
    format_y_uv_hist(&y_hist, y_samples, uv_min, uv_max)
}

impl Drop for FfmpegDecoder {
    fn drop(&mut self) {
        if !self.dec_ptr.is_null() {
            unsafe {
                ff_dec_destroy(self.dec_ptr);
            }
            self.dec_ptr = std::ptr::null_mut();
        }
        if let Some(ctx) = self.context.take() {
            unsafe {
                ctx.Flush();
            }
            drop(ctx);
        }
        self.device = None;
    }
}

impl VideoDecoder for FfmpegDecoder {
    fn backend(&self) -> MediaBackend {
        self.config.backend
    }

    fn codec(&self) -> VideoCodec {
        self.config.codec
    }

    fn decode(
        &mut self,
        data: &[u8],
        pts_us: u64,
    ) -> Result<Option<DecodedVideoFrame>, MediaError> {
        if data.is_empty() {
            return Ok(None);
        }

        let mut out = FfDecFrame::default();
        let mut err_buf = [0 as c_char; 512];
        let rc = unsafe {
            ff_dec_decode(
                self.dec_ptr,
                data.as_ptr(),
                data.len(),
                pts_us as i64,
                &mut out,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };

        if rc == FF_STATUS_NEED_MORE_INPUT {
            return Ok(None);
        }
        if rc != FF_STATUS_OK {
            return Err(map_ff_status(
                rc,
                self.config.backend,
                self.config.codec,
                self.config.width,
                self.config.height,
                &err_buf,
            ));
        }

        let keepalive = unsafe { AvFrameKeepalive::from_raw(out.keepalive_avframe) };
        if out.is_d3d11 != 0 {
            let borrowed = unsafe { ID3D11Texture2D::from_raw_borrowed(&out.d3d11_texture) };
            let Some(tex_ref) = borrowed else {
                return Err(MediaError::RuntimeFailed {
                    backend: self.config.backend,
                    detail: "D3D11VA returned null ID3D11Texture2D".to_string(),
                });
            };
            let texture = tex_ref.clone();
            self.log_first_frame_color(&out, Some(&texture));
            let device = self.device.clone().ok_or_else(|| MediaError::RuntimeFailed {
                backend: self.config.backend,
                detail: "missing D3D11Device for decoded texture".to_string(),
            })?;
            let context = self.context.clone().ok_or_else(|| MediaError::RuntimeFailed {
                backend: self.config.backend,
                detail: "missing D3D11DeviceContext for decoded texture".to_string(),
            })?;
            let keepalive_arc: Option<Arc<dyn std::any::Any + Send + Sync>> =
                keepalive.map(|k| Arc::new(k) as Arc<dyn std::any::Any + Send + Sync>);

            return Ok(Some(DecodedVideoFrame::D3D11(D3D11DecodedFrame {
                device,
                context,
                texture,
                subresource_index: out.array_slice,
                width: out.width,
                height: out.height,
                pts_us: out.pts_us.max(0) as u64,
                is_full_range: out.is_full_range != 0,
                _keepalive: keepalive_arc,
            })));
        }

        if out.is_yuv444 != 0 {
            if out.y_plane.is_null()
                || out.u_plane.is_null()
                || out.v_plane.is_null()
                || out.width == 0
                || out.height == 0
            {
                return Err(MediaError::RuntimeFailed {
                    backend: self.config.backend,
                    detail: "CPU YUV444 decoder returned empty planes".to_string(),
                });
            }
            let y_stride = out.y_stride as usize;
            let u_stride = out.u_stride as usize;
            let v_stride = out.v_stride as usize;
            let h = out.height as usize;
            self.log_first_frame_color(&out, None);
            let y_plane = unsafe { std::slice::from_raw_parts(out.y_plane, y_stride * h) }.to_vec();
            let u_plane = unsafe { std::slice::from_raw_parts(out.u_plane, u_stride * h) }.to_vec();
            let v_plane = unsafe { std::slice::from_raw_parts(out.v_plane, v_stride * h) }.to_vec();
            drop(keepalive);
            return Ok(Some(DecodedVideoFrame::CpuYuv444 {
                y_plane,
                u_plane,
                v_plane,
                y_stride,
                u_stride,
                v_stride,
                width: out.width,
                height: out.height,
                pts_us: out.pts_us.max(0) as u64,
                is_full_range: out.is_full_range != 0,
            }));
        }

        if out.y_plane.is_null() || out.uv_plane.is_null() || out.width == 0 || out.height == 0 {
            return Err(MediaError::RuntimeFailed {
                backend: self.config.backend,
                detail: "CPU decoder returned empty planes".to_string(),
            });
        }

        let y_stride = out.y_stride as usize;
        let uv_stride = out.uv_stride as usize;
        let h = out.height as usize;
        let ch = h.div_ceil(2);
        self.log_first_frame_color(&out, None);
        let y_plane = unsafe { std::slice::from_raw_parts(out.y_plane, y_stride * h) }.to_vec();
        let uv_plane =
            unsafe { std::slice::from_raw_parts(out.uv_plane, uv_stride * ch) }.to_vec();
        drop(keepalive);

        Ok(Some(DecodedVideoFrame::CpuNv12 {
            y_plane,
            uv_plane,
            y_stride,
            uv_stride,
            width: out.width,
            height: out.height,
            pts_us: out.pts_us.max(0) as u64,
            is_full_range: out.is_full_range != 0,
        }))
    }

    fn flush(&mut self) {
        if !self.dec_ptr.is_null() {
            unsafe {
                ff_dec_flush(self.dec_ptr);
            }
        }
    }
}
