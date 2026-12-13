use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tracing::{debug, info};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Win32::Foundation::{HMODULE, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::core::{BOOL, Interface};

use crate::{
    CaptureConfig, CapturePixelFormat, CaptureRotation, CaptureTick, CapturedFrame,
    D3D11CapturedFrame, ScreenCapturer,
};

/// Hybrid-GPU fallback screen capturer backed by Windows.Graphics.Capture (WGC)
/// using `Direct3D11CaptureFramePool::CreateFreeThreaded` for zero-copy D3D11 delivery.
pub struct WgcDesktopCapturer {
    config: CaptureConfig,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    _item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    staging_gpu_tex: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    frame_ready: Arc<AtomicBool>,
    started_at: Instant,
}

unsafe impl Send for WgcDesktopCapturer {}

impl WgcDesktopCapturer {
    pub fn new(config: CaptureConfig) -> Result<Self> {
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }

        let (device, context) = create_wgc_d3d11_device()?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        let dxgi_device: IDXGIDevice = device.cast()?;
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
            .context("CreateDirect3D11DeviceFromDXGIDevice failed")?;
        let winrt_device: IDirect3DDevice = inspectable.cast()?;

        let hmon = primary_monitor_handle()?;
        let interop: IGraphicsCaptureItemInterop =
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .context("IGraphicsCaptureItemInterop unavailable")?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(hmon) }
            .context("IGraphicsCaptureItemInterop::CreateForMonitor failed")?;
        let size = item.Size().context("GraphicsCaptureItem::Size failed")?;
        let width = (size.Width as u32).max(1);
        let height = (size.Height as u32).max(1);

        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .context("Direct3D11CaptureFramePool::CreateFreeThreaded failed")?;

        let frame_ready = Arc::new(AtomicBool::new(false));
        let ready_cb = Arc::clone(&frame_ready);
        frame_pool
            .FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, windows::core::IInspectable>::new(
                move |_pool, _| {
                    ready_cb.store(true, Ordering::Release);
                    Ok(())
                },
            ))
            .context("FrameArrived registration failed")?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .context("CreateCaptureSession failed")?;
        let _ = session.SetIsCursorCaptureEnabled(!config.capture_cursor_separately);
        let _ = session.SetIsBorderRequired(false);
        session
            .StartCapture()
            .context("GraphicsCaptureSession::StartCapture failed")?;

        let staging_gpu_tex = create_staging_copy_tex(&device, width, height)?;
        info!("WGC fallback capturer initialized ({width}x{height})");

        Ok(Self {
            config,
            device,
            context,
            winrt_device,
            _item: item,
            frame_pool,
            session,
            staging_gpu_tex: Some(staging_gpu_tex),
            width,
            height,
            frame_ready,
            started_at: Instant::now(),
        })
    }
}

impl ScreenCapturer for WgcDesktopCapturer {
    fn backend_name(&self) -> &'static str {
        "windows-graphics-capture"
    }

    fn acquire_next(&mut self, timeout_ms: u32) -> Result<CaptureTick> {
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        while !self.frame_ready.swap(false, Ordering::AcqRel) {
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }

        let Ok(frame) = self.frame_pool.TryGetNextFrame() else {
            return Ok(CaptureTick::default());
        };
        let content_size = frame.ContentSize().unwrap_or(windows::Graphics::SizeInt32 {
            Width: self.width as i32,
            Height: self.height as i32,
        });
        let fw = (content_size.Width as u32).max(1);
        let fh = (content_size.Height as u32).max(1);
        if fw != self.width || fh != self.height {
            debug!("WGC monitor resized {}x{} -> {}x{}", self.width, self.height, fw, fh);
            self.width = fw;
            self.height = fh;
            let _ = self.frame_pool.Recreate(
                &self.winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                content_size,
            );
            self.staging_gpu_tex = create_staging_copy_tex(&self.device, fw, fh).ok();
        }

        let surface = frame.Surface().context("WGC frame missing Surface")?;
        let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
        let src_tex: ID3D11Texture2D = unsafe { access.GetInterface() }?;

        let mut tick = CaptureTick::default();
        if let Some(dst_tex) = self.staging_gpu_tex.as_ref() {
            unsafe {
                self.context.CopyResource(dst_tex, &src_tex);
            }
            tick.frame = Some(CapturedFrame::D3D11(D3D11CapturedFrame {
                device: self.device.clone(),
                context: self.context.clone(),
                texture: dst_tex.clone(),
                width: self.width,
                height: self.height,
                format: CapturePixelFormat::Bgra8Unorm,
                rotation: CaptureRotation::Identity,
                pts_us: self.started_at.elapsed().as_micros() as u64,
                dirty_rect_count: 1,
            }));
        }
        let _ = frame.Close();
        Ok(tick)
    }

    fn reconfigure(&mut self, config: CaptureConfig) -> Result<()> {
        let _ = self
            .session
            .SetIsCursorCaptureEnabled(!config.capture_cursor_separately);
        self.config = config;
        Ok(())
    }
}

impl Drop for WgcDesktopCapturer {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

fn create_wgc_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device = None;
    let mut context = None;
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    let hr = unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            flags,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    };
    if hr.is_err() {
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("D3D11CreateDevice failed for WGC")?;
        }
    }
    Ok((
        device.context("missing WGC ID3D11Device")?,
        context.context("missing WGC ID3D11DeviceContext")?,
    ))
}

fn create_staging_copy_tex(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width.max(1),
        Height: height.max(1),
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
    let mut tex = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }?;
    tex.context("CreateTexture2D returned None")
}

fn primary_monitor_handle() -> Result<HMONITOR> {
    struct Probe {
        primary: Option<HMONITOR>,
        first: Option<HMONITOR>,
    }
    unsafe extern "system" fn cb(hmon: HMONITOR, _hdc: HDC, rc: *mut RECT, lparam: LPARAM) -> BOOL {
        let p = unsafe { &mut *(lparam.0 as *mut Probe) };
        if p.first.is_none() {
            p.first = Some(hmon);
        }
        if !rc.is_null() {
            let r = unsafe { *rc };
            if r.left == 0 && r.top == 0 {
                p.primary = Some(hmon);
            }
        }
        BOOL(1)
    }
    let mut probe = Probe {
        primary: None,
        first: None,
    };
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(cb),
            LPARAM(&mut probe as *mut Probe as isize),
        );
    }
    probe
        .primary
        .or(probe.first)
        .context("no display monitor handle found for WGC")
}
