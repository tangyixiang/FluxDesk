use std::mem::size_of;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use fluxdesk_proto::SystemCursorKind;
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
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_RESOURCE_MISC_SHARED,
    D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject,
    EnumDisplayMonitors, GetDC, GetDIBits, GetMonitorInfoW, GetObjectW, HDC, HMONITOR,
    MONITORINFO, MONITORINFOEXW, ReleaseDC,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, GetCursorInfo, GetIconInfo, HCURSOR, ICONINFO,
};
use windows::core::{BOOL, Interface};

use crate::windows_dxgi::{
    acquire_shared_texture_write, create_d3d11_device_on_adapter, find_target_output,
    hash_pointer_state, match_windows_system_cursor_handle, trim_transparent_cursor_padding,
};
use crate::{
    CaptureConfig, CapturePixelFormat, CaptureRotation, CaptureTick, CapturedFrame,
    CapturedPointerShape, D3D11CapturedFrame, ScreenCapturer,
};

const MONITORINFOF_PRIMARY_FLAG: u32 = 1;

/// Screen capturer backed by Windows.Graphics.Capture (WGC) using
/// `Direct3D11CaptureFramePool::CreateFreeThreaded` with shared double-buffered
/// D3D11 textures for zero-copy hardware encode and Win32 cursor tracking.
pub struct WgcDesktopCapturer {
    config: CaptureConfig,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    _item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    staging_gpu_tex: [Option<ID3D11Texture2D>; 2],
    staging_idx: usize,
    monitor_rect: RECT,
    width: u32,
    height: u32,
    frame_signal: Arc<(Mutex<bool>, Condvar)>,
    started_at: Instant,
    last_cursor_handle: isize,
    last_cursor_visible: Option<bool>,
    last_cursor_pos: Option<(i32, i32)>,
    last_cursor_hash: u64,
    cursor_resync_pending: bool,
    hidden_cursor_streak: u8,
    pointer_locked_emitted: bool,
}

unsafe impl Send for WgcDesktopCapturer {}

struct WgcSessionHandles {
    item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    monitor_rect: RECT,
    width: u32,
    height: u32,
    staging_a: ID3D11Texture2D,
    staging_b: ID3D11Texture2D,
    frame_signal: Arc<(Mutex<bool>, Condvar)>,
}

impl WgcDesktopCapturer {
    pub fn new(config: CaptureConfig) -> Result<Self> {
        Self::new_with_clock(config, Instant::now())
    }

    pub fn new_with_clock(config: CaptureConfig, started_at: Instant) -> Result<Self> {
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }

        let (device, context) = create_wgc_d3d11_device(config.display_id.as_deref())?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        let dxgi_device: IDXGIDevice = device.cast()?;
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
            .context("CreateDirect3D11DeviceFromDXGIDevice failed")?;
        let winrt_device: IDirect3DDevice = inspectable.cast()?;

        let handles = open_wgc_session(&device, &winrt_device, &config)?;
        info!(
            "WGC capturer initialized ({}x{}, display={:?})",
            handles.width, handles.height, config.display_id
        );

        Ok(Self {
            config,
            device,
            context,
            winrt_device,
            _item: handles.item,
            frame_pool: handles.frame_pool,
            session: handles.session,
            staging_gpu_tex: [Some(handles.staging_a), Some(handles.staging_b)],
            staging_idx: 0,
            monitor_rect: handles.monitor_rect,
            width: handles.width,
            height: handles.height,
            frame_signal: handles.frame_signal,
            started_at,
            last_cursor_handle: 0,
            last_cursor_visible: None,
            last_cursor_pos: None,
            last_cursor_hash: 0,
            cursor_resync_pending: true,
            hidden_cursor_streak: 0,
            pointer_locked_emitted: false,
        })
    }

    fn poll_cursor_into_tick(&mut self, tick: &mut CaptureTick) {
        if !self.config.capture_cursor_separately {
            return;
        }
        let mut ci = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetCursorInfo(&mut ci) }.is_err() {
            return;
        }

        let visible = (ci.flags.0 & CURSOR_SHOWING.0) != 0;
        let px = ci.ptScreenPos.x - self.monitor_rect.left;
        let py = ci.ptScreenPos.y - self.monitor_rect.top;
        let h_raw = ci.hCursor.0 as isize;

        let pos_changed = self.last_cursor_pos != Some((px, py));
        if pos_changed || self.last_cursor_visible != Some(visible) {
            self.last_cursor_pos = Some((px, py));
            tick.pointer_position = Some((px, py, visible));
        }

        let prev_vis = self.last_cursor_visible.replace(visible);
        if !visible {
            if pos_changed || prev_vis != Some(false) {
                self.hidden_cursor_streak = self.hidden_cursor_streak.saturating_add(1).min(4);
            }
            if self.hidden_cursor_streak >= 3 && !self.pointer_locked_emitted {
                self.pointer_locked_emitted = true;
                tick.pointer_locked_hint = Some(true);
            }
        } else {
            self.hidden_cursor_streak = 0;
            if self.pointer_locked_emitted {
                self.pointer_locked_emitted = false;
                tick.pointer_locked_hint = Some(false);
            }
        }

        let shape_changed =
            self.cursor_resync_pending || h_raw != self.last_cursor_handle || prev_vis != Some(visible);
        if !shape_changed {
            return;
        }
        self.cursor_resync_pending = false;
        self.last_cursor_handle = h_raw;

        if !visible {
            let hash = hash_pointer_state(&[], 0, 0, 0, 0, false, None);
            if hash != self.last_cursor_hash {
                self.last_cursor_hash = hash;
                tick.pointer_shape = Some(CapturedPointerShape {
                    shape_hash: hash,
                    width: 0,
                    height: 0,
                    hotspot_x: 0,
                    hotspot_y: 0,
                    visible: false,
                    rgba32: Vec::new(),
                    system_cursor: None,
                });
            }
            return;
        }

        if let Some(sys) = match_windows_system_cursor_handle(ci.hCursor) {
            let hash = hash_pointer_state(&[], 0, 0, 0, 0, true, Some(sys));
            if hash != self.last_cursor_hash {
                self.last_cursor_hash = hash;
                tick.pointer_shape = Some(CapturedPointerShape {
                    shape_hash: hash,
                    width: 0,
                    height: 0,
                    hotspot_x: 0,
                    hotspot_y: 0,
                    visible: true,
                    rgba32: Vec::new(),
                    system_cursor: Some(sys),
                });
            }
            return;
        }

        if let Some((w, h, hx, hy, rgba32)) = extract_hcursor_rgba32(ci.hCursor) {
            let (cw, ch, chx, chy, cropped) =
                trim_transparent_cursor_padding(w, h, hx, hy, rgba32);
            let hash = hash_pointer_state(&cropped, cw, ch, chx, chy, true, None);
            if hash != self.last_cursor_hash {
                self.last_cursor_hash = hash;
                tick.pointer_shape = Some(CapturedPointerShape {
                    shape_hash: hash,
                    width: cw,
                    height: ch,
                    hotspot_x: chx,
                    hotspot_y: chy,
                    visible: true,
                    rgba32: cropped,
                    system_cursor: None,
                });
            }
            return;
        }

        let fallback = Some(SystemCursorKind::Arrow);
        let hash = hash_pointer_state(&[], 0, 0, 0, 0, true, fallback);
        if hash != self.last_cursor_hash {
            self.last_cursor_hash = hash;
            tick.pointer_shape = Some(CapturedPointerShape {
                shape_hash: hash,
                width: 0,
                height: 0,
                hotspot_x: 0,
                hotspot_y: 0,
                visible: true,
                rgba32: Vec::new(),
                system_cursor: fallback,
            });
        }
    }
}

impl ScreenCapturer for WgcDesktopCapturer {
    fn backend_name(&self) -> &'static str {
        "windows-graphics-capture"
    }

    fn acquire_next(&mut self, timeout_ms: u32) -> Result<CaptureTick> {
        let mut tick = CaptureTick::default();

        // Wait on FrameArrived condvar without 1ms spin-sleeping.
        {
            let (lock, cvar) = &*self.frame_signal;
            if let Ok(mut ready) = lock.lock() {
                if !*ready && timeout_ms > 0 {
                    let wait = Duration::from_millis(u64::from(timeout_ms));
                    if let Ok((mut g, _)) = cvar.wait_timeout(ready, wait) {
                        *g = false;
                    }
                } else {
                    *ready = false;
                }
            }
        }

        // Drain to the latest frame in the 2-slot pool so latency never builds up.
        let mut latest_frame = None;
        while let Ok(frame) = self.frame_pool.TryGetNextFrame() {
            if let Some(prev) = latest_frame.replace(frame) {
                let _ = prev.Close();
            }
        }

        if let Some(frame) = latest_frame {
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
                self.staging_gpu_tex = [
                    create_staging_copy_tex(&self.device, fw, fh).ok(),
                    create_staging_copy_tex(&self.device, fw, fh).ok(),
                ];
                self.staging_idx = 0;
            }

            let surface = frame.Surface().context("WGC frame missing Surface")?;
            let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
            let src_tex: ID3D11Texture2D = unsafe { access.GetInterface() }?;

            let slot = self.staging_idx & 1;
            self.staging_idx = self.staging_idx.wrapping_add(1);
            if let Some(dst_tex) = self.staging_gpu_tex[slot].as_ref() {
                if let Some(_km_guard) = acquire_shared_texture_write(dst_tex, 100) {
                    unsafe {
                        self.context.CopyResource(dst_tex, &src_tex);
                        self.context.Flush();
                    }
                    drop(_km_guard);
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
            }
            let _ = frame.Close();
        }

        self.poll_cursor_into_tick(&mut tick);
        Ok(tick)
    }

    fn reconfigure(&mut self, config: CaptureConfig) -> Result<()> {
        let display_changed = self.config.display_id != config.display_id;
        self.config = config;
        if display_changed {
            let _ = self.session.Close();
            let _ = self.frame_pool.Close();
            let handles = open_wgc_session(&self.device, &self.winrt_device, &self.config)?;
            self._item = handles.item;
            self.frame_pool = handles.frame_pool;
            self.session = handles.session;
            self.monitor_rect = handles.monitor_rect;
            self.width = handles.width;
            self.height = handles.height;
            self.staging_gpu_tex = [Some(handles.staging_a), Some(handles.staging_b)];
            self.staging_idx = 0;
            self.frame_signal = handles.frame_signal;
            self.last_cursor_handle = 0;
            self.last_cursor_visible = None;
            self.last_cursor_pos = None;
            self.last_cursor_hash = 0;
            self.cursor_resync_pending = true;
            info!(
                "WGC capturer switched monitor ({}x{}, display={:?})",
                self.width, self.height, self.config.display_id
            );
        } else {
            let _ = self
                .session
                .SetIsCursorCaptureEnabled(!self.config.capture_cursor_separately);
            self.cursor_resync_pending = true;
        }
        Ok(())
    }
}

impl Drop for WgcDesktopCapturer {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

fn open_wgc_session(
    device: &ID3D11Device,
    winrt_device: &IDirect3DDevice,
    config: &CaptureConfig,
) -> Result<WgcSessionHandles> {
    let (hmon, monitor_rect) = find_monitor_handle(config.display_id.as_deref())?;
    let interop: IGraphicsCaptureItemInterop =
        windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("IGraphicsCaptureItemInterop unavailable")?;
    let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(hmon) }
        .context("IGraphicsCaptureItemInterop::CreateForMonitor failed")?;
    let size = item.Size().context("GraphicsCaptureItem::Size failed")?;
    let width = (size.Width as u32).max(1);
    let height = (size.Height as u32).max(1);

    let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        winrt_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        size,
    )
    .context("Direct3D11CaptureFramePool::CreateFreeThreaded failed")?;

    let frame_signal = Arc::new((Mutex::new(false), Condvar::new()));
    let sig_cb = Arc::clone(&frame_signal);
    frame_pool
        .FrameArrived(&TypedEventHandler::<
            Direct3D11CaptureFramePool,
            windows::core::IInspectable,
        >::new(move |_pool, _| {
            let (lock, cvar) = &*sig_cb;
            if let Ok(mut ready) = lock.lock() {
                *ready = true;
                cvar.notify_one();
            }
            Ok(())
        }))
        .context("FrameArrived registration failed")?;

    let session = frame_pool
        .CreateCaptureSession(&item)
        .context("CreateCaptureSession failed")?;
    let _ = session.SetIsCursorCaptureEnabled(!config.capture_cursor_separately);
    let _ = session.SetIsBorderRequired(false);
    session
        .StartCapture()
        .context("GraphicsCaptureSession::StartCapture failed")?;

    let staging_a = create_staging_copy_tex(device, width, height)?;
    let staging_b = create_staging_copy_tex(device, width, height)?;

    Ok(WgcSessionHandles {
        item,
        frame_pool,
        session,
        monitor_rect,
        width,
        height,
        staging_a,
        staging_b,
        frame_signal,
    })
}

fn create_wgc_d3d11_device(display_id: Option<&str>) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    // Prefer the exact DXGI adapter owning the target monitor so shared textures open zero-copy
    // directly on NVENC/AMF/QSV without cross-adapter staging.
    if let Ok(factory) = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() } {
        if let Ok((adapter, _output)) = find_target_output(&factory, display_id) {
            if let Ok(pair) = create_d3d11_device_on_adapter(&adapter) {
                return Ok(pair);
            }
        }
    }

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
    let mut desc = D3D11_TEXTURE2D_DESC {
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
        CPUAccessFlags: 0,
        MiscFlags: D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32,
    };
    let mut tex = None;
    if unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }.is_err() {
        desc.MiscFlags = D3D11_RESOURCE_MISC_SHARED.0 as u32;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }?;
    }
    tex.context("CreateTexture2D returned None")
}

fn find_monitor_handle(display_id: Option<&str>) -> Result<(HMONITOR, RECT)> {
    struct Probe<'a> {
        target_id: Option<&'a str>,
        matched: Option<(HMONITOR, RECT)>,
        primary: Option<(HMONITOR, RECT)>,
        first: Option<(HMONITOR, RECT)>,
    }

    unsafe extern "system" fn cb(hmon: HMONITOR, _hdc: HDC, rc: *mut RECT, lparam: LPARAM) -> BOOL {
        let p = unsafe { &mut *(lparam.0 as *mut Probe<'_>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        let (rect, is_primary, dev_name) = if unsafe {
            GetMonitorInfoW(hmon, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO)
        }
        .as_bool()
        {
            let name_len = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let name = String::from_utf16_lossy(&info.szDevice[..name_len]);
            let primary = (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY_FLAG) != 0;
            (info.monitorInfo.rcMonitor, primary, Some(name))
        } else {
            let r = if !rc.is_null() {
                unsafe { *rc }
            } else {
                RECT::default()
            };
            (r, r.left == 0 && r.top == 0, None)
        };

        if p.first.is_none() {
            p.first = Some((hmon, rect));
        }
        if is_primary && p.primary.is_none() {
            p.primary = Some((hmon, rect));
        }
        if let (Some(target), Some(name)) = (p.target_id, dev_name.as_deref()) {
            if name.eq_ignore_ascii_case(target) {
                p.matched = Some((hmon, rect));
                return BOOL(0);
            }
        }
        BOOL(1)
    }

    let mut probe = Probe {
        target_id: display_id,
        matched: None,
        primary: None,
        first: None,
    };
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(cb),
            LPARAM(&mut probe as *mut Probe<'_> as isize),
        );
    }
    probe
        .matched
        .or(probe.primary)
        .or(probe.first)
        .context("no display monitor handle found for WGC")
}

fn extract_hcursor_rgba32(hcursor: HCURSOR) -> Option<(u16, u16, i16, i16, Vec<u8>)> {
    if hcursor == HCURSOR::default() {
        return None;
    }
    let mut icon_info = ICONINFO::default();
    if unsafe { GetIconInfo(hcursor.into(), &mut icon_info) }.is_err() {
        return None;
    }

    let result = (|| {
        if icon_info.hbmColor.is_invalid() {
            return None;
        }
        let mut bmp = BITMAP::default();
        let got = unsafe {
            GetObjectW(
                icon_info.hbmColor.into(),
                size_of::<BITMAP>() as i32,
                Some(&mut bmp as *mut BITMAP as *mut _),
            )
        };
        if got <= 0 || bmp.bmWidth <= 0 || bmp.bmHeight <= 0 || bmp.bmWidth > 256 || bmp.bmHeight > 256
        {
            return None;
        }

        let w = bmp.bmWidth as usize;
        let h = bmp.bmHeight as usize;
        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32), // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bgra = vec![0u8; w * h * 4];
        let hdc = unsafe { GetDC(None) };
        if hdc.is_invalid() {
            return None;
        }
        let lines = unsafe {
            GetDIBits(
                hdc,
                icon_info.hbmColor,
                0,
                h as u32,
                Some(bgra.as_mut_ptr() as *mut _),
                &mut bi,
                DIB_RGB_COLORS,
            )
        };
        unsafe {
            let _ = ReleaseDC(None, hdc);
        }
        if lines == 0 {
            return None;
        }

        let mut any_alpha = false;
        let mut rgba = Vec::with_capacity(bgra.len());
        for px in bgra.chunks_exact(4) {
            if px[3] != 0 {
                any_alpha = true;
            }
            rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
        if !any_alpha {
            // Color cursor without alpha channel: treat non-black pixels as opaque.
            for px in rgba.chunks_exact_mut(4) {
                if (px[0] | px[1] | px[2]) != 0 {
                    px[3] = 255;
                }
            }
        }
        Some((
            w as u16,
            h as u16,
            icon_info.xHotspot as i16,
            icon_info.yHotspot as i16,
            rgba,
        ))
    })();

    unsafe {
        if !icon_info.hbmColor.is_invalid() {
            let _ = DeleteObject(icon_info.hbmColor.into());
        }
        if !icon_info.hbmMask.is_invalid() {
            let _ = DeleteObject(icon_info.hbmMask.into());
        }
    }
    result
}
