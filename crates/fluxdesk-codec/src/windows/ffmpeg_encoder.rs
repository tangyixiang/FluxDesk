use std::collections::VecDeque;
use std::ffi::c_char;

use fluxdesk_capture::{CapturePixelFormat, CaptureRotation, CapturedFrame};
use fluxdesk_proto::{MediaBackend, VideoCodec};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_TEXTURE2D_DESC,
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIResource;
use windows::core::Interface;

use crate::windows::d3d11_preprocess::{
    CrossAdapterBridge, D3D11Preprocessor, PreprocessFormat, bgra_to_nv12_cpu,
    create_video_d3d11_device_for_vendor, lock_shared_texture, upload_bgra_texture,
};
use crate::windows::ffi::{
    FF_STATUS_NEED_MORE_INPUT, FF_STATUS_OK, FfEncConfig, FfEncPacket, FfEncPacketGuard, FfEncoder,
    backend_to_ff, codec_to_ff, ff_enc_create, ff_enc_destroy, ff_enc_drain,
    ff_enc_encode_d3d11, ff_enc_encode_nv12, ff_enc_reconfigure_bitrate, map_ff_status,
};
use crate::{EncodedPacket, EncoderConfig, MediaError, VideoEncoder};

/// Unified Windows FFmpeg encoder covering NVENC / AMF / QSV (D3D11 zero-copy)
/// and OpenH264 / VP9 software fallback.
pub struct FfmpegEncoder {
    config: EncoderConfig,
    is_hardware: bool,
    enc_ptr: *mut FfEncoder,
    device: Option<ID3D11Device>,
    context: Option<ID3D11DeviceContext>,
    preprocess: Option<D3D11Preprocessor>,
    cached_shared_src: [Option<(usize, ID3D11Texture2D)>; 3],
    cached_shared_next: usize,
    cross_adapter_bridge: Option<CrossAdapterBridge>,
    pending: VecDeque<EncodedPacket>,
    sw_y: Vec<u8>,
    sw_uv: Vec<u8>,
}

unsafe impl Send for FfmpegEncoder {}

impl FfmpegEncoder {
    pub fn new(config: EncoderConfig) -> Result<Self, MediaError> {
        let width = (config.width.max(2) + 1) & !1;
        let height = (config.height.max(2) + 1) & !1;
        if config.width < 2 || config.height < 2 {
            return Err(MediaError::UnsupportedResolution {
                codec: config.codec,
                backend: config.backend,
                width: config.width,
                height: config.height,
            });
        }

        let ff_backend = backend_to_ff(config.backend)?;
        let ff_codec = codec_to_ff(config.codec);
        let is_hardware = matches!(
            config.backend,
            MediaBackend::FfmpegNvenc | MediaBackend::FfmpegAmf
        );

        let preferred_vendor = match config.backend {
            MediaBackend::FfmpegNvenc => Some(0x10DE),
            MediaBackend::FfmpegAmf => Some(0x1002),
            MediaBackend::FfmpegQsv => Some(0x8086),
            _ => None,
        };

        // Verify Intel GPU exists before initializing QSV (which uses AV_PIX_FMT_NV12 via libvpl).
        if config.backend == MediaBackend::FfmpegQsv {
            create_video_d3d11_device_for_vendor(preferred_vendor).map_err(|err| {
                MediaError::InitFailed {
                    backend: config.backend,
                    detail: format!("{err:#}"),
                }
            })?;
        }

        let (device, context) = if is_hardware {
            let (dev, ctx) = create_video_d3d11_device_for_vendor(preferred_vendor).map_err(
                |err| MediaError::InitFailed {
                    backend: config.backend,
                    detail: format!("{err:#}"),
                },
            )?;
            (Some(dev), Some(ctx))
        } else {
            (None, None)
        };

        let ff_cfg = FfEncConfig {
            codec: ff_codec,
            backend: ff_backend,
            width,
            height,
            fps: config.fps.max(1),
            bitrate_bps: config.bitrate_kbps.saturating_mul(1000).max(100_000),
            is_p010: i32::from(config.hdr && config.codec == VideoCodec::Hevc),
            is_yuv444: i32::from(config.yuv444 && config.backend == MediaBackend::FfmpegNvenc),
            d3d11_device: device
                .as_ref()
                .map(|d| d.as_raw())
                .unwrap_or(std::ptr::null_mut()),
        };

        let mut enc_ptr: *mut FfEncoder = std::ptr::null_mut();
        let mut err_buf = [0 as c_char; 512];
        let rc = unsafe {
            ff_enc_create(
                &ff_cfg,
                &mut enc_ptr,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc != FF_STATUS_OK || enc_ptr.is_null() {
            return Err(map_ff_status(
                rc,
                config.backend,
                config.codec,
                width,
                height,
                &err_buf,
            ));
        }

        let preprocess = if let (Some(dev), Some(ctx)) = (device.as_ref(), context.as_ref()) {
            let fmt = if config.yuv444 && config.backend == MediaBackend::FfmpegNvenc {
                PreprocessFormat::Bgra8
            } else if config.hdr && config.codec == VideoCodec::Hevc {
                PreprocessFormat::P010
            } else {
                PreprocessFormat::Nv12
            };
            Some(
                D3D11Preprocessor::new(dev.clone(), ctx.clone(), width, height, fmt).map_err(
                    |err| {
                        unsafe { ff_enc_destroy(enc_ptr) };
                        MediaError::InitFailed {
                            backend: config.backend,
                            detail: format!("D3D11Preprocessor init failed: {err:#}"),
                        }
                    },
                )?,
            )
        } else {
            None
        };

        let mut normalized = config;
        normalized.width = width;
        normalized.height = height;

        Ok(Self {
            config: normalized,
            is_hardware,
            enc_ptr,
            device,
            context,
            preprocess,
            cached_shared_src: [None, None, None],
            cached_shared_next: 0,
            cross_adapter_bridge: None,
            pending: VecDeque::new(),
            sw_y: Vec::new(),
            sw_uv: Vec::new(),
        })
    }

    fn drain_available(&mut self, convert_us: u32) -> Result<(), MediaError> {
        loop {
            let mut pkt_guard = FfEncPacketGuard(FfEncPacket::default());
            let mut err_buf = [0 as c_char; 512];
            let rc = unsafe {
                ff_enc_drain(
                    self.enc_ptr,
                    &mut pkt_guard.0,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if rc == FF_STATUS_NEED_MORE_INPUT {
                break;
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
            self.push_ff_packet(&pkt_guard.0, convert_us);
        }
        Ok(())
    }

    fn push_ff_packet(&mut self, pkt: &FfEncPacket, convert_us: u32) {
        if pkt.data.is_null() || pkt.size == 0 {
            return;
        }
        let bytes = unsafe { std::slice::from_raw_parts(pkt.data, pkt.size) }.to_vec();
        self.pending.push_back(EncodedPacket {
            codec: self.config.codec,
            backend: self.config.backend,
            is_keyframe: pkt.is_keyframe != 0,
            pts_us: pkt.pts_us.max(0) as u64,
            encode_width: self.config.width,
            encode_height: self.config.height,
            convert_us,
            data: bytes,
        });
    }

    fn open_or_reuse_shared_texture(
        &mut self,
        src_tex: &ID3D11Texture2D,
        src_dev: &ID3D11Device,
        src_ctx: &ID3D11DeviceContext,
    ) -> Result<ID3D11Texture2D, MediaError> {
        let enc_dev = self.device.as_ref().ok_or_else(|| MediaError::RuntimeFailed {
            backend: self.config.backend,
            detail: "missing encoder D3D11Device".to_string(),
        })?;
        let enc_ctx = self.context.as_ref().ok_or_else(|| MediaError::RuntimeFailed {
            backend: self.config.backend,
            detail: "missing encoder D3D11DeviceContext".to_string(),
        })?;
        if src_dev.as_raw() == enc_dev.as_raw() {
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
                    if unsafe { enc_dev.OpenSharedResource(shared_handle, &mut opened) }.is_ok() {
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

        // Cross-adapter Optimus/hybrid-GPU fallback: stage BGRA across adapters.
        CrossAdapterBridge::transfer(
            &mut self.cross_adapter_bridge,
            src_dev,
            src_ctx,
            src_tex,
            enc_dev,
            enc_ctx,
        )
        .map_err(|err| MediaError::RuntimeFailed {
            backend: self.config.backend,
            detail: format!("cross-adapter texture transfer failed: {err:#}"),
        })
    }

    fn ensure_sw_preprocess(&mut self, dev: &ID3D11Device, ctx: &ID3D11DeviceContext) -> Result<(), MediaError> {
        let same = self
            .preprocess
            .as_ref()
            .is_some_and(|p| p.device().as_raw() == dev.as_raw());
        if !same {
            self.preprocess = Some(
                D3D11Preprocessor::new(
                    dev.clone(),
                    ctx.clone(),
                    self.config.width,
                    self.config.height,
                    PreprocessFormat::Nv12,
                )
                .map_err(|err| MediaError::RuntimeFailed {
                    backend: self.config.backend,
                    detail: format!("SW D3D11Preprocessor init failed: {err:#}"),
                })?,
            );
        }
        Ok(())
    }
}

impl Drop for FfmpegEncoder {
    fn drop(&mut self) {
        if !self.enc_ptr.is_null() {
            unsafe {
                ff_enc_destroy(self.enc_ptr);
            }
            self.enc_ptr = std::ptr::null_mut();
        }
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
        self.device = None;
    }
}

impl VideoEncoder for FfmpegEncoder {
    fn backend(&self) -> MediaBackend {
        self.config.backend
    }

    fn codec(&self) -> VideoCodec {
        self.config.codec
    }

    fn encode(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
    ) -> Result<Option<EncodedPacket>, MediaError> {
        let pts_us = frame.pts_us() as i64;
        let force_i32 = i32::from(force_idr);

        if self.is_hardware {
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
                    let dev = self.device.as_ref().ok_or_else(|| MediaError::RuntimeFailed {
                        backend: self.config.backend,
                        detail: "missing D3D11Device".to_string(),
                    })?;
                    let tex = upload_bgra_texture(dev, *width, *height, *stride, data).map_err(
                        |err| MediaError::RuntimeFailed {
                            backend: self.config.backend,
                            detail: format!("{err:#}"),
                        },
                    )?;
                    (tex, CapturePixelFormat::Bgra8Unorm, *rotation)
                }
                CapturedFrame::CpuBuffer { .. } | CapturedFrame::GpuHandle { .. } => {
                    return Err(MediaError::RuntimeFailed {
                        backend: self.config.backend,
                        detail: "hardware encoder expects D3D11 or BGRA8 CpuBuffer frame"
                            .to_string(),
                    });
                }
            };

            let (enc_tex, convert_us, direct_shared) = if self.config.yuv444
                && self.config.backend == MediaBackend::FfmpegNvenc
                && format == CapturePixelFormat::Bgra8Unorm
                && rotation == CaptureRotation::Identity
            {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { gpu_tex.GetDesc(&mut desc) };
                if desc.Width == self.config.width && desc.Height == self.config.height {
                    (gpu_tex, 0u32, true)
                } else {
                    let pre = self.preprocess.as_mut().ok_or_else(|| MediaError::RuntimeFailed {
                        backend: self.config.backend,
                        detail: "missing D3D11Preprocessor for YUV444 GPU scaling".to_string(),
                    })?;
                    let (t, us) = pre.process(&gpu_tex, format, rotation).map_err(|err| {
                        MediaError::RuntimeFailed {
                            backend: self.config.backend,
                            detail: format!("D3D11 BGRA scale failed: {err:#}"),
                        }
                    })?;
                    (t, us, false)
                }
            } else {
                let pre = self.preprocess.as_mut().ok_or_else(|| MediaError::RuntimeFailed {
                    backend: self.config.backend,
                    detail: "missing D3D11Preprocessor".to_string(),
                })?;
                let (t, us) = pre.process(&gpu_tex, format, rotation).map_err(|err| {
                    MediaError::RuntimeFailed {
                        backend: self.config.backend,
                        detail: format!("D3D11 preprocess failed: {err:#}"),
                    }
                })?;
                (t, us, false)
            };

            let _direct_km = if direct_shared {
                Some(lock_shared_texture(&enc_tex, 100).map_err(|err| {
                    MediaError::RuntimeFailed {
                        backend: self.config.backend,
                        detail: format!("shared texture sync failed: {err:#}"),
                    }
                })?)
            } else {
                None
            };

            let mut pkt_guard = FfEncPacketGuard(FfEncPacket::default());
            let mut err_buf = [0 as c_char; 512];
            let rc = unsafe {
                ff_enc_encode_d3d11(
                    self.enc_ptr,
                    enc_tex.as_raw(),
                    0,
                    pts_us,
                    force_i32,
                    &mut pkt_guard.0,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            drop(_direct_km);
            if rc != FF_STATUS_OK && rc != FF_STATUS_NEED_MORE_INPUT {
                return Err(map_ff_status(
                    rc,
                    self.config.backend,
                    self.config.codec,
                    self.config.width,
                    self.config.height,
                    &err_buf,
                ));
            }
            if rc == FF_STATUS_OK {
                self.push_ff_packet(&pkt_guard.0, convert_us);
            }
            self.drain_available(convert_us)?;
            return Ok(self.pending.pop_front());
        }

        // Software encoder path (`FfmpegOpenH264` / `FfmpegVpx`): supply NV12 planes.
        let convert_us = match frame {
            CapturedFrame::D3D11(d3d) => {
                self.ensure_sw_preprocess(&d3d.device, &d3d.context)?;
                let pre = self.preprocess.as_mut().unwrap();
                let (nv12_tex, c_us) = pre.process(&d3d.texture, d3d.format, d3d.rotation).map_err(
                    |err| MediaError::RuntimeFailed {
                        backend: self.config.backend,
                        detail: format!("SW D3D11 preprocess failed: {err:#}"),
                    },
                )?;
                pre.readback_nv12(&nv12_tex, &mut self.sw_y, &mut self.sw_uv)
                    .map_err(|err| MediaError::RuntimeFailed {
                        backend: self.config.backend,
                        detail: format!("SW NV12 readback failed: {err:#}"),
                    })?;
                c_us
            }
            CapturedFrame::CpuBuffer {
                width,
                height,
                stride,
                format: CapturePixelFormat::Bgra8Unorm,
                data,
                ..
            } => {
                if *width != self.config.width || *height != self.config.height {
                    return Err(MediaError::UnsupportedResolution {
                        codec: self.config.codec,
                        backend: self.config.backend,
                        width: *width,
                        height: *height,
                    });
                }
                bgra_to_nv12_cpu(
                    *width,
                    *height,
                    *stride,
                    data,
                    &mut self.sw_y,
                    &mut self.sw_uv,
                )
                .map_err(|err| MediaError::RuntimeFailed {
                    backend: self.config.backend,
                    detail: format!("{err:#}"),
                })?;
                0
            }
            CapturedFrame::CpuBuffer {
                width,
                height,
                stride,
                format: CapturePixelFormat::Nv12,
                data,
                ..
            } => {
                let w = (*width & !1) as usize;
                let h = (*height & !1) as usize;
                let s = (*stride as usize).max(w);
                let y_bytes = s * h;
                let uv_bytes = s * (h / 2);
                if w as u32 != self.config.width
                    || h as u32 != self.config.height
                    || data.len() < y_bytes + uv_bytes
                {
                    return Err(MediaError::RuntimeFailed {
                        backend: self.config.backend,
                        detail: "invalid NV12 CpuBuffer size".to_string(),
                    });
                }
                self.sw_y.resize(w * h, 0);
                self.sw_uv.resize(w * (h / 2), 0);
                for row in 0..h {
                    self.sw_y[row * w..(row + 1) * w]
                        .copy_from_slice(&data[row * s..row * s + w]);
                }
                for row in 0..(h / 2) {
                    let src_off = y_bytes + row * s;
                    self.sw_uv[row * w..(row + 1) * w]
                        .copy_from_slice(&data[src_off..src_off + w]);
                }
                0
            }
            CapturedFrame::CpuBuffer { .. } | CapturedFrame::GpuHandle { .. } => {
                return Err(MediaError::RuntimeFailed {
                    backend: self.config.backend,
                    detail: "unsupported CapturedFrame format for software encoder".to_string(),
                });
            }
        };

        let mut pkt_guard = FfEncPacketGuard(FfEncPacket::default());
        let mut err_buf = [0 as c_char; 512];
        let rc = unsafe {
            ff_enc_encode_nv12(
                self.enc_ptr,
                self.sw_y.as_ptr(),
                self.config.width,
                self.sw_uv.as_ptr(),
                self.config.width,
                pts_us,
                force_i32,
                &mut pkt_guard.0,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc != FF_STATUS_OK && rc != FF_STATUS_NEED_MORE_INPUT {
            return Err(map_ff_status(
                rc,
                self.config.backend,
                self.config.codec,
                self.config.width,
                self.config.height,
                &err_buf,
            ));
        }
        if rc == FF_STATUS_OK {
            self.push_ff_packet(&pkt_guard.0, convert_us);
        }
        self.drain_available(convert_us)?;
        Ok(self.pending.pop_front())
    }

    fn drain_pending(&mut self) -> Result<Option<EncodedPacket>, MediaError> {
        if self.pending.is_empty() {
            self.drain_available(0)?;
        }
        Ok(self.pending.pop_front())
    }

    fn supports_dynamic_rate(&self) -> bool {
        !matches!(self.config.backend, MediaBackend::FfmpegAmf)
    }

    fn update_rate(&mut self, bitrate_kbps: u32, fps: u16) -> Result<(), MediaError> {
        let mut err_buf = [0 as c_char; 512];
        let bitrate_bps = bitrate_kbps.saturating_mul(1000).max(100_000);
        let rc = unsafe {
            ff_enc_reconfigure_bitrate(
                self.enc_ptr,
                bitrate_bps,
                u32::from(fps.max(1)),
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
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
        self.config.bitrate_kbps = bitrate_kbps;
        self.config.fps = u32::from(fps.max(1));
        Ok(())
    }
}
