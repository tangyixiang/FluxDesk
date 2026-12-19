use std::ffi::c_char;
use std::sync::Arc;

use fluxdesk_proto::{MediaBackend, VideoCodec};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};
use windows::core::Interface;

use crate::windows::d3d11_preprocess::create_video_d3d11_device;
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
        })
    }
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
