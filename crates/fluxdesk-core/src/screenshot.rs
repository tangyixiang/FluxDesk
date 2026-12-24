use std::path::Path;

use anyhow::{Context, Result};
use fluxdesk_codec::DecodedVideoFrame;
use image::{ImageBuffer, Rgb};

/// Convert BT.709 YUV (full or limited range) to RGB8.
#[inline]
fn yuv709_to_rgb(y_u8: u8, u_u8: u8, v_u8: u8, full_range: bool) -> [u8; 3] {
    let (y, cb, cr) = if full_range {
        (f32::from(y_u8), f32::from(u_u8) - 128.0, f32::from(v_u8) - 128.0)
    } else {
        (
            (f32::from(y_u8) - 16.0) * (255.0 / 219.0),
            (f32::from(u_u8) - 128.0) * (255.0 / 224.0),
            (f32::from(v_u8) - 128.0) * (255.0 / 224.0),
        )
    };
    let r = (y + 1.5748 * cr).round().clamp(0.0, 255.0) as u8;
    let g = (y - 0.1873 * cb - 0.4681 * cr).round().clamp(0.0, 255.0) as u8;
    let b = (y + 1.8556 * cb).round().clamp(0.0, 255.0) as u8;
    [r, g, b]
}

fn nv12_to_rgb_buffer(
    y_plane: &[u8],
    uv_plane: &[u8],
    y_stride: usize,
    uv_stride: usize,
    width: u32,
    height: u32,
    is_full_range: bool,
) -> Result<ImageBuffer<Rgb<u8>, Vec<u8>>> {
    let w = width as usize;
    let h = height as usize;
    let mut rgb = vec![0u8; w * h * 3];
    for row in 0..h {
        let y_row = row * y_stride;
        let uv_row = (row / 2) * uv_stride;
        for col in 0..w {
            let y_idx = y_row + col;
            let uv_idx = uv_row + (col & !1);
            let y_val = *y_plane.get(y_idx).unwrap_or(&0);
            let u_val = *uv_plane.get(uv_idx).unwrap_or(&128);
            let v_val = *uv_plane.get(uv_idx + 1).unwrap_or(&128);
            let px = yuv709_to_rgb(y_val, u_val, v_val, is_full_range);
            let dst = (row * w + col) * 3;
            rgb[dst..dst + 3].copy_from_slice(&px);
        }
    }
    ImageBuffer::from_raw(width, height, rgb)
        .context("failed to build RGB image buffer from NV12 frame")
}

/// Save a decoded remote video frame as a PNG image at `path`.
pub fn save_decoded_frame_png(frame: &DecodedVideoFrame, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match frame {
        DecodedVideoFrame::CpuNv12 {
            y_plane,
            uv_plane,
            y_stride,
            uv_stride,
            width,
            height,
            is_full_range,
            ..
        } => {
            let img = nv12_to_rgb_buffer(
                y_plane,
                uv_plane,
                *y_stride,
                *uv_stride,
                *width,
                *height,
                *is_full_range,
            )?;
            img.save(path).context("failed to encode NV12 screenshot PNG")
        }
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
        } => {
            let w = *width as usize;
            let h = *height as usize;
            let mut rgb = vec![0u8; w * h * 3];
            for row in 0..h {
                for col in 0..w {
                    let y_val = *y_plane.get(row * *y_stride + col).unwrap_or(&0);
                    let u_val = *u_plane.get(row * *u_stride + col).unwrap_or(&128);
                    let v_val = *v_plane.get(row * *v_stride + col).unwrap_or(&128);
                    let px = yuv709_to_rgb(y_val, u_val, v_val, *is_full_range);
                    let dst = (row * w + col) * 3;
                    rgb[dst..dst + 3].copy_from_slice(&px);
                }
            }
            let img = ImageBuffer::<Rgb<u8>, _>::from_raw(*width, *height, rgb)
                .context("failed to build RGB image buffer from YUV444 frame")?;
            img.save(path).context("failed to encode YUV444 screenshot PNG")
        }
        #[cfg(target_os = "macos")]
        DecodedVideoFrame::CvPixelBuffer {
            raw_ptr,
            width,
            height,
            ..
        } => save_cv_pixel_buffer_png(*raw_ptr, *width, *height, path),
        #[cfg(target_os = "windows")]
        DecodedVideoFrame::D3D11(d3d) => save_d3d11_frame_png(d3d, path),
    }
}

#[cfg(target_os = "macos")]
fn save_cv_pixel_buffer_png(raw_ptr: usize, width: u32, height: u32, path: &Path) -> Result<()> {
    use std::ffi::c_void;

    const K_CV_PIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1;
    const K_CV_PIXEL_FORMAT_420_YP_CB_CR_8_BI_PLANAR_FULL: u32 = 0x34323066; // '420f'
    const K_CV_PIXEL_FORMAT_420_YP_CB_CR_8_BI_PLANAR_VIDEO: u32 = 0x34323076; // '420v'
    const K_CV_PIXEL_FORMAT_32_BGRA: u32 = 0x42475241; // 'BGRA'

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        fn CVPixelBufferLockBaseAddress(buf: *mut c_void, flags: u64) -> i32;
        fn CVPixelBufferUnlockBaseAddress(buf: *mut c_void, flags: u64) -> i32;
        fn CVPixelBufferGetPixelFormatType(buf: *mut c_void) -> u32;
        fn CVPixelBufferGetPlaneCount(buf: *mut c_void) -> usize;
        fn CVPixelBufferGetBaseAddress(buf: *mut c_void) -> *const u8;
        fn CVPixelBufferGetBytesPerRow(buf: *mut c_void) -> usize;
        fn CVPixelBufferGetBaseAddressOfPlane(buf: *mut c_void, plane_idx: usize) -> *const u8;
        fn CVPixelBufferGetBytesPerRowOfPlane(buf: *mut c_void, plane_idx: usize) -> usize;
    }

    if raw_ptr == 0 || width == 0 || height == 0 {
        anyhow::bail!("invalid CVPixelBuffer handle");
    }
    let buf = raw_ptr as *mut c_void;
    let lock_rc = unsafe { CVPixelBufferLockBaseAddress(buf, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) };
    if lock_rc != 0 {
        anyhow::bail!("CVPixelBufferLockBaseAddress failed ({lock_rc})");
    }
    let res = (|| -> Result<()> {
        let fmt = unsafe { CVPixelBufferGetPixelFormatType(buf) };
        let planes = unsafe { CVPixelBufferGetPlaneCount(buf) };
        if planes >= 2 {
            let y_ptr = unsafe { CVPixelBufferGetBaseAddressOfPlane(buf, 0) };
            let uv_ptr = unsafe { CVPixelBufferGetBaseAddressOfPlane(buf, 1) };
            let y_stride = unsafe { CVPixelBufferGetBytesPerRowOfPlane(buf, 0) };
            let uv_stride = unsafe { CVPixelBufferGetBytesPerRowOfPlane(buf, 1) };
            if y_ptr.is_null() || uv_ptr.is_null() {
                anyhow::bail!("CVPixelBuffer planar base address is null");
            }
            let y_len = y_stride * (height as usize);
            let uv_len = uv_stride * ((height as usize).div_ceil(2));
            let y_slice = unsafe { std::slice::from_raw_parts(y_ptr, y_len) };
            let uv_slice = unsafe { std::slice::from_raw_parts(uv_ptr, uv_len) };
            let is_full = fmt == K_CV_PIXEL_FORMAT_420_YP_CB_CR_8_BI_PLANAR_FULL
                || fmt != K_CV_PIXEL_FORMAT_420_YP_CB_CR_8_BI_PLANAR_VIDEO;
            let img = nv12_to_rgb_buffer(
                y_slice, uv_slice, y_stride, uv_stride, width, height, is_full,
            )?;
            img.save(path).context("failed to encode macOS NV12 screenshot PNG")
        } else if fmt == K_CV_PIXEL_FORMAT_32_BGRA {
            let base = unsafe { CVPixelBufferGetBaseAddress(buf) };
            let stride = unsafe { CVPixelBufferGetBytesPerRow(buf) };
            if base.is_null() {
                anyhow::bail!("CVPixelBuffer BGRA base address is null");
            }
            let w = width as usize;
            let h = height as usize;
            let src = unsafe { std::slice::from_raw_parts(base, stride * h) };
            let mut rgb = vec![0u8; w * h * 3];
            for row in 0..h {
                let s_row = row * stride;
                for col in 0..w {
                    let s = s_row + col * 4;
                    let d = (row * w + col) * 3;
                    rgb[d] = src[s + 2];
                    rgb[d + 1] = src[s + 1];
                    rgb[d + 2] = src[s];
                }
            }
            let img = ImageBuffer::<Rgb<u8>, _>::from_raw(width, height, rgb)
                .context("failed to build RGB image from BGRA CVPixelBuffer")?;
            img.save(path).context("failed to encode macOS BGRA screenshot PNG")
        } else {
            anyhow::bail!("unsupported CVPixelBuffer pixel format 0x{fmt:08x} for screenshot")
        }
    })();
    unsafe {
        CVPixelBufferUnlockBaseAddress(buf, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY);
    }
    res
}

#[cfg(target_os = "windows")]
fn save_d3d11_frame_png(d3d: &fluxdesk_codec::D3D11DecodedFrame, path: &Path) -> Result<()> {
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_STAGING, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { d3d.texture.GetDesc(&mut desc) };
    if desc.Format != DXGI_FORMAT_NV12 {
        anyhow::bail!(
            "unsupported D3D11 texture format {:?} for screenshot",
            desc.Format
        );
    }
    desc.ArraySize = 1;
    desc.MipLevels = 1;
    desc.BindFlags = 0;
    desc.MiscFlags = 0;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;

    let mut staging: Option<ID3D11Texture2D> = None;
    unsafe {
        d3d.device
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .context("CreateTexture2D staging for screenshot failed")?;
    }
    let staging = staging.context("CreateTexture2D returned null staging texture")?;
    unsafe {
        d3d.context.CopySubresourceRegion(
            &staging,
            0,
            0,
            0,
            0,
            &d3d.texture,
            d3d.subresource_index,
            None,
        );
    }
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        d3d.context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .context("Map staging texture for screenshot failed")?;
    }
    let res = (|| -> Result<()> {
        let stride = mapped.RowPitch as usize;
        let tex_h = desc.Height as usize;
        let uv_h = tex_h.div_ceil(2);
        let total = stride * (tex_h + uv_h);
        let slice = unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, total) };
        let y_slice = &slice[..stride * tex_h];
        let uv_slice = &slice[stride * tex_h..];
        let img = nv12_to_rgb_buffer(
            y_slice,
            uv_slice,
            stride,
            stride,
            d3d.width.min(desc.Width),
            d3d.height.min(desc.Height),
            d3d.is_full_range,
        )?;
        img.save(path).context("failed to encode D3D11 screenshot PNG")
    })();
    unsafe {
        d3d.context.Unmap(&staging, 0);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_cpu_nv12_frame_to_png() {
        let dir = std::env::temp_dir().join(format!("fluxdesk-shot-test-{}", std::process::id()));
        let path = dir.join("frame.png");
        let frame = DecodedVideoFrame::CpuNv12 {
            y_plane: vec![200; 16],
            uv_plane: vec![128; 8],
            y_stride: 4,
            uv_stride: 4,
            width: 4,
            height: 4,
            pts_us: 0,
            is_full_range: true,
        };
        save_decoded_frame_png(&frame, &path).expect("screenshot saved");
        let meta = std::fs::metadata(&path).expect("png exists");
        assert!(meta.len() > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
