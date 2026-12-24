use std::collections::VecDeque;
use std::mem::size_of;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use fluxdesk_proto::SystemCursorKind;
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{HMODULE, RECT, S_OK};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_RESOURCE_MISC_SHARED,
    D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_MODE_ROTATION_ROTATE90, DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME, IDXGIAdapter1, IDXGIFactory1, IDXGIKeyedMutex,
    IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, OpenInputDesktop, SetThreadDesktop,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSORINFO, GetCursorInfo, HCURSOR, IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP,
    IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE,
    IDC_UPARROW, IDC_WAIT, LoadCursorW,
};
use windows::core::{HRESULT, Interface};

use crate::{
    CaptureConfig, CapturePixelFormat, CaptureRotation, CaptureTick, CapturedFrame,
    CapturedPointerShape, D3D11CapturedFrame, ScreenCapturer,
};

const DESKTOP_GENERIC_READ_WRITE: u32 = 0x0001 | 0x0002 | 0x0004 | 0x0008 | 0x0040 | 0x0080 | 0x0100;
const WAIT_ABANDONED_HR: HRESULT = HRESULT(0x0000_0080);

pub(crate) struct SharedTextureWriteGuard(Option<IDXGIKeyedMutex>);

impl Drop for SharedTextureWriteGuard {
    fn drop(&mut self) {
        if let Some(km) = self.0.take() {
            unsafe {
                let _ = km.ReleaseSync(0);
            }
        }
    }
}

pub(crate) fn acquire_shared_texture_write(
    tex: &ID3D11Texture2D,
    timeout_ms: u32,
) -> Option<SharedTextureWriteGuard> {
    let Ok(km) = tex.cast::<IDXGIKeyedMutex>() else {
        return Some(SharedTextureWriteGuard(None));
    };
    let hr = unsafe { (Interface::vtable(&km).AcquireSync)(km.as_raw(), 0, timeout_ms) };
    if hr == S_OK || hr == WAIT_ABANDONED_HR {
        Some(SharedTextureWriteGuard(Some(km)))
    } else {
        None
    }
}

/// GPU zero-copy DXGI Desktop Duplication capturer (`IDXGIOutput5::DuplicateOutput1`).
/// Creates its D3D11 device on the exact `IDXGIAdapter1` owning the target monitor
/// to avoid hybrid-GPU cross-adapter duplication failures.
pub struct DxgiDesktopCapturer {
    config: CaptureConfig,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: Option<IDXGIOutputDuplication>,
    staging_gpu_tex: [Option<ID3D11Texture2D>; 3],
    staging_idx: usize,
    width: u32,
    height: u32,
    format: CapturePixelFormat,
    rotation: CaptureRotation,
    started_at: Instant,
    pointer_buf: Vec<u8>,
    meta_buf: Vec<u8>,
    last_pointer_hash: u64,
    last_pointer_visible: Option<bool>,
    last_pointer_shape: Option<CapturedPointerShape>,
    cursor_resync_pending: bool,
    center_reset_streak: u8,
    pointer_locked_emitted: bool,
    backoff_ms: u64,
    access_lost_events: VecDeque<Instant>,
}

unsafe impl Send for DxgiDesktopCapturer {}

impl DxgiDesktopCapturer {
    pub fn new(config: CaptureConfig) -> Result<Self> {
        Self::new_with_clock(config, Instant::now())
    }

    pub fn new_with_clock(config: CaptureConfig, started_at: Instant) -> Result<Self> {
        let init = open_duplication(config.display_id.as_deref())?;
        Ok(Self {
            config,
            device: init.device,
            context: init.context,
            duplication: Some(init.duplication),
            staging_gpu_tex: [
                Some(init.staging_gpu_tex_a),
                Some(init.staging_gpu_tex_b),
                Some(init.staging_gpu_tex_c),
            ],
            staging_idx: 0,
            width: init.width,
            height: init.height,
            format: init.format,
            rotation: init.rotation,
            started_at,
            pointer_buf: Vec::new(),
            meta_buf: Vec::new(),
            last_pointer_hash: 0,
            last_pointer_visible: None,
            last_pointer_shape: None,
            cursor_resync_pending: true,
            center_reset_streak: 0,
            pointer_locked_emitted: false,
            backoff_ms: 20,
            access_lost_events: VecDeque::with_capacity(8),
        })
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    pub(crate) fn frequent_access_lost(&mut self) -> bool {
        let now = Instant::now();
        while self
            .access_lost_events
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > Duration::from_secs(20))
        {
            self.access_lost_events.pop_front();
        }
        self.access_lost_events.len() >= 3
    }

    pub(crate) fn clear_access_lost_history(&mut self) {
        self.access_lost_events.clear();
    }

    pub(crate) fn init_duplication(&mut self) -> Result<()> {
        self.duplication = None;
        self.staging_gpu_tex = [None, None, None];
        let init = open_duplication(self.config.display_id.as_deref())?;
        self.device = init.device;
        self.context = init.context;
        self.duplication = Some(init.duplication);
        self.staging_gpu_tex = [
            Some(init.staging_gpu_tex_a),
            Some(init.staging_gpu_tex_b),
            Some(init.staging_gpu_tex_c),
        ];
        self.staging_idx = 0;
        self.width = init.width;
        self.height = init.height;
        self.format = init.format;
        self.rotation = init.rotation;
        self.last_pointer_hash = 0;
        self.last_pointer_visible = None;
        self.center_reset_streak = 0;
        self.pointer_locked_emitted = false;
        self.cursor_resync_pending = true;
        self.backoff_ms = 20;
        Ok(())
    }

    fn recover_from_access_lost(&mut self) {
        self.duplication = None;
        self.staging_gpu_tex = [None, None, None];
        if !fluxdesk_platform::is_secure_desktop_active() {
            let now = Instant::now();
            while self
                .access_lost_events
                .front()
                .is_some_and(|t| now.saturating_duration_since(*t) > Duration::from_secs(20))
            {
                self.access_lost_events.pop_front();
            }
            self.access_lost_events.push_back(now);
        }
        warn!(
            "DXGI_ERROR_ACCESS_LOST; switching input desktop and rebuilding in {} ms",
            self.backoff_ms
        );
        std::thread::sleep(std::time::Duration::from_millis(self.backoff_ms));
        self.backoff_ms = (self.backoff_ms * 2).min(120);
        if let Err(err) = self.init_duplication() {
            debug!("DXGI recovery deferred (desktop still transitioning): {err:#}");
        }
    }
}

impl ScreenCapturer for DxgiDesktopCapturer {
    fn backend_name(&self) -> &'static str {
        "dxgi-duplicate-output1"
    }

    fn acquire_next(&mut self, timeout_ms: u32) -> Result<CaptureTick> {
        if self.duplication.is_none() {
            self.recover_from_access_lost();
            if self.duplication.is_none() {
                return Ok(CaptureTick::default());
            }
        }

        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        let mut access_lost = false;
        let mut tick = CaptureTick::default();

        {
            let dupl = self.duplication.as_ref().unwrap();
            let hr = unsafe { dupl.AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource) };
            if let Err(err) = hr {
                if err.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    return Ok(CaptureTick::default());
                }
                if err.code() == DXGI_ERROR_ACCESS_LOST {
                    access_lost = true;
                } else {
                    return Err(anyhow::anyhow!("AcquireNextFrame failed: {err}"));
                }
            } else {
                if self.config.capture_cursor_separately && frame_info.LastMouseUpdateTime != 0 {
                    let px = frame_info.PointerPosition.Position.x;
                    let py = frame_info.PointerPosition.Position.y;
                    let visible = frame_info.PointerPosition.Visible.as_bool();
                    tick.pointer_position = Some((px, py, visible));

                    // Detect FPS/3D cursor confinement (hidden or repeatedly snapped to center).
                    let cx = (self.width / 2) as i32;
                    let cy = (self.height / 2) as i32;
                    if !visible {
                        self.center_reset_streak = self.center_reset_streak.saturating_add(1).min(4);
                    } else if (px - cx).abs() <= 4 && (py - cy).abs() <= 4 {
                        self.center_reset_streak = self.center_reset_streak.saturating_add(1).min(4);
                    } else {
                        self.center_reset_streak = 0;
                    }
                    // Require sustained hidden/center-snapped mouse updates (>= 3) before engaging
                    // pointer lock so brief cursor hides during typing do not trigger false locks.
                    let prev_vis = self.last_pointer_visible.replace(visible);
                    if !visible && self.center_reset_streak >= 3 {
                        if !self.pointer_locked_emitted {
                            self.pointer_locked_emitted = true;
                            tick.pointer_locked_hint = Some(true);
                        }
                    } else if visible && self.pointer_locked_emitted {
                        self.pointer_locked_emitted = false;
                        tick.pointer_locked_hint = Some(false);
                    }

                    if frame_info.PointerShapeBufferSize > 0 {
                        if let Some(shape) = extract_pointer_shape(
                            dupl,
                            frame_info.PointerShapeBufferSize,
                            visible,
                            &mut self.pointer_buf,
                            &mut self.last_pointer_hash,
                        ) {
                            self.last_pointer_shape = Some(shape.clone());
                            tick.pointer_shape = Some(shape);
                        }
                    } else if prev_vis != Some(visible) {
                        // Emit visibility-only cursor update even when bitmap did not change.
                        if let Some(mut cached) = self.last_pointer_shape.clone() {
                            cached.visible = visible;
                            tick.pointer_shape = Some(cached);
                        } else {
                            let sys = if visible {
                                detect_windows_system_cursor().or(Some(SystemCursorKind::Arrow))
                            } else {
                                None
                            };
                            tick.pointer_shape = Some(CapturedPointerShape {
                                shape_hash: 0,
                                width: 0,
                                height: 0,
                                hotspot_x: 0,
                                hotspot_y: 0,
                                visible,
                                rgba32: Vec::new(),
                                system_cursor: sys,
                            });
                        }
                    }
                    if tick.pointer_shape.is_some() {
                        self.cursor_resync_pending = false;
                    }
                }

                // Per DXGI spec, LastPresentTime == 0 indicates no desktop image update occurred.
                let has_image_update = frame_info.LastPresentTime != 0;
                if has_image_update {
                    let dirty_count = query_dirty_and_move_rect_count(
                        dupl,
                        frame_info.TotalMetadataBufferSize,
                        &mut self.meta_buf,
                    );
                    let slot_idx = self.staging_idx % self.staging_gpu_tex.len();
                    self.staging_idx = self.staging_idx.wrapping_add(1);
                    if let (Some(res), Some(dst_tex)) =
                        (resource, self.staging_gpu_tex[slot_idx].as_ref())
                    {
                        if let Ok(src_tex) = res.cast::<ID3D11Texture2D>() {
                            if let Some(_km_guard) = acquire_shared_texture_write(dst_tex, 100) {
                                unsafe {
                                    self.context.CopyResource(dst_tex, &src_tex);
                                    // Flush inside KeyedMutex so WDDM orders cross-device GPU reads
                                    // strictly after CopyResource finishes writing the new frame.
                                    self.context.Flush();
                                }
                                drop(_km_guard);
                                let pts_us = self.started_at.elapsed().as_micros() as u64;
                                tick.frame = Some(CapturedFrame::D3D11(D3D11CapturedFrame {
                                    device: self.device.clone(),
                                    context: self.context.clone(),
                                    texture: dst_tex.clone(),
                                    width: self.width,
                                    height: self.height,
                                    format: self.format,
                                    rotation: self.rotation,
                                    pts_us,
                                    dirty_rect_count: dirty_count,
                                }));
                            }
                        }
                    }
                }

                if let Err(err) = unsafe { dupl.ReleaseFrame() } {
                    if err.code() == DXGI_ERROR_ACCESS_LOST {
                        access_lost = true;
                    } else {
                        debug!("ReleaseFrame warning: {err}");
                    }
                }
            }
        }

        if access_lost {
            // `dupl` borrow ended above; self.duplication is dropped cleanly before re-duplicating.
            self.recover_from_access_lost();
            return Ok(CaptureTick::default());
        }

        if self.config.capture_cursor_separately
            && self.cursor_resync_pending
            && tick.pointer_shape.is_none()
        {
            self.cursor_resync_pending = false;
            let sys = detect_windows_system_cursor().or(Some(SystemCursorKind::Arrow));
            tick.pointer_shape = Some(CapturedPointerShape {
                shape_hash: 0,
                width: 0,
                height: 0,
                hotspot_x: 0,
                hotspot_y: 0,
                visible: true,
                rgba32: Vec::new(),
                system_cursor: sys,
            });
        }

        Ok(tick)
    }

    fn reconfigure(&mut self, config: CaptureConfig) -> Result<()> {
        let display_changed = self.config.display_id != config.display_id;
        self.config = config;
        self.access_lost_events.clear();
        if display_changed {
            self.init_duplication()?;
        }
        Ok(())
    }
}

struct DuplicationInit {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging_gpu_tex_a: ID3D11Texture2D,
    staging_gpu_tex_b: ID3D11Texture2D,
    staging_gpu_tex_c: ID3D11Texture2D,
    width: u32,
    height: u32,
    format: CapturePixelFormat,
    rotation: CaptureRotation,
}

fn open_duplication(display_id: Option<&str>) -> Result<DuplicationInit> {
    bind_thread_to_active_input_desktop();

    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.context("CreateDXGIFactory1 failed")?;

    let (adapter, output) = find_target_output(&factory, display_id)?;
    let output_name = unsafe { output.GetDesc() }
        .ok()
        .map(|d| {
            let len = d
                .DeviceName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(d.DeviceName.len());
            String::from_utf16_lossy(&d.DeviceName[..len])
        })
        .unwrap_or_else(|| "<unknown>".to_string());
    let (device, context) = create_d3d11_device_on_adapter(&adapter)?;

    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }

    let duplication = create_output_duplication(&output, &device)?;
    let desc = unsafe { duplication.GetDesc() };
    let width = desc.ModeDesc.Width;
    let height = desc.ModeDesc.Height;
    let dxgi_fmt = desc.ModeDesc.Format;
    let format = match dxgi_fmt {
        DXGI_FORMAT_R16G16B16A16_FLOAT => CapturePixelFormat::Rgba16Float,
        _ => CapturePixelFormat::Bgra8Unorm,
    };
    let rotation = match desc.Rotation {
        DXGI_MODE_ROTATION_ROTATE90 => CaptureRotation::Rotate90,
        DXGI_MODE_ROTATION_ROTATE180 => CaptureRotation::Rotate180,
        DXGI_MODE_ROTATION_ROTATE270 => CaptureRotation::Rotate270,
        _ => CaptureRotation::Identity,
    };

    let staging_gpu_tex_a = create_gpu_copy_texture(&device, width, height, dxgi_fmt)?;
    let staging_gpu_tex_b = create_gpu_copy_texture(&device, width, height, dxgi_fmt)?;
    let staging_gpu_tex_c = create_gpu_copy_texture(&device, width, height, dxgi_fmt)?;
    info!(
        "DXGI Desktop Duplication initialized: {}x{} fmt={:?} rot={:?} output={} requested={:?}",
        width, height, format, rotation, output_name, display_id
    );

    Ok(DuplicationInit {
        device,
        context,
        duplication,
        staging_gpu_tex_a,
        staging_gpu_tex_b,
        staging_gpu_tex_c,
        width,
        height,
        format,
        rotation,
    })
}

fn bind_thread_to_active_input_desktop() {
    unsafe {
        if let Ok(hdesk) = OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(DESKTOP_GENERIC_READ_WRITE),
        ) {
            if !hdesk.is_invalid() {
                let _ = SetThreadDesktop(hdesk);
                let _ = CloseDesktop(hdesk);
            }
        }
    }
}

fn query_dirty_and_move_rect_count(
    dupl: &IDXGIOutputDuplication,
    meta_bytes: u32,
    scratch: &mut Vec<u8>,
) -> usize {
    if meta_bytes == 0 {
        return 0;
    }
    scratch.resize(meta_bytes as usize, 0);
    let mut total_rects = 0usize;

    let mut move_bytes = 0u32;
    if unsafe {
        dupl.GetFrameMoveRects(
            meta_bytes,
            scratch.as_mut_ptr() as *mut DXGI_OUTDUPL_MOVE_RECT,
            &mut move_bytes,
        )
    }
    .is_ok()
    {
        total_rects += (move_bytes as usize) / size_of::<DXGI_OUTDUPL_MOVE_RECT>();
    }

    let mut dirty_bytes = 0u32;
    if unsafe {
        dupl.GetFrameDirtyRects(
            meta_bytes,
            scratch.as_mut_ptr() as *mut RECT,
            &mut dirty_bytes,
        )
    }
    .is_ok()
    {
        total_rects += (dirty_bytes as usize) / size_of::<RECT>();
    }

    total_rects
}

pub(crate) fn find_target_output(
    factory: &IDXGIFactory1,
    display_id: Option<&str>,
) -> Result<(IDXGIAdapter1, windows::Win32::Graphics::Dxgi::IDXGIOutput)> {
    let mut adapter_idx = 0u32;
    let mut fallback = None;

    while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
        adapter_idx += 1;
        let mut out_idx = 0u32;
        while let Ok(output) = unsafe { adapter.EnumOutputs(out_idx) } {
            out_idx += 1;
            let Ok(desc) = (unsafe { output.GetDesc() }) else {
                continue;
            };
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            let name_len = desc
                .DeviceName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.DeviceName.len());
            let name = String::from_utf16_lossy(&desc.DeviceName[..name_len]);

            if let Some(target) = display_id {
                if name.eq_ignore_ascii_case(target) {
                    return Ok((adapter, output));
                }
            }
            if fallback.is_none() || (desc.DesktopCoordinates.left == 0 && desc.DesktopCoordinates.top == 0) {
                fallback = Some((adapter.clone(), output));
                if display_id.is_none()
                    && desc.DesktopCoordinates.left == 0
                    && desc.DesktopCoordinates.top == 0
                {
                    return Ok(fallback.unwrap());
                }
            }
        }
    }

    fallback.context("no attached desktop output found via DXGI")
}

pub(crate) fn create_d3d11_device_on_adapter(
    adapter: &IDXGIAdapter1,
) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    let levels = [D3D_FEATURE_LEVEL_11_0];
    let with_video = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    let hr = unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            with_video,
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
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("D3D11CreateDevice failed on target DXGI adapter")?;
        }
    }
    Ok((
        device.context("missing ID3D11Device")?,
        context.context("missing ID3D11DeviceContext")?,
    ))
}

fn create_output_duplication(
    output: &windows::Win32::Graphics::Dxgi::IDXGIOutput,
    device: &ID3D11Device,
) -> Result<IDXGIOutputDuplication> {
    if let Ok(out5) = output.cast::<IDXGIOutput5>() {
        let formats = [
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            DXGI_FORMAT_B8G8R8A8_UNORM,
        ];
        if let Ok(dupl) = unsafe { out5.DuplicateOutput1(device, 0, &formats) } {
            return Ok(dupl);
        }
    }
    let out1 = output
        .cast::<IDXGIOutput1>()
        .context("IDXGIOutput1 not supported")?;
    unsafe { out1.DuplicateOutput(device) }.context("IDXGIOutput1::DuplicateOutput failed")
}

fn create_gpu_copy_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<ID3D11Texture2D> {
    // Prefer SHARED_KEYEDMUTEX so WDDM enforces a GPU-side fence between DXGI capture
    // CopyResource and the encoder D3D11Device compute shader (prevents stale-slot flicker).
    let mut desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32,
    };
    let mut tex: Option<ID3D11Texture2D> = None;
    if unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }.is_err() {
        desc.MiscFlags = D3D11_RESOURCE_MISC_SHARED.0 as u32;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }
            .context("CreateTexture2D for GPU capture copy failed")?;
    }
    tex.context("CreateTexture2D returned None")
}

fn extract_pointer_shape(
    dupl: &IDXGIOutputDuplication,
    buf_size: u32,
    visible: bool,
    scratch: &mut Vec<u8>,
    last_hash: &mut u64,
) -> Option<CapturedPointerShape> {
    scratch.resize(buf_size as usize, 0);
    let mut required = 0u32;
    let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
    let res = unsafe {
        dupl.GetFramePointerShape(
            buf_size,
            scratch.as_mut_ptr() as *mut _,
            &mut required,
            &mut shape_info,
        )
    };
    if res.is_err() {
        return None;
    }

    let actual_height = if shape_info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
        shape_info.Height / 2
    } else {
        shape_info.Height
    };
    let system_cursor = detect_windows_system_cursor();
    let raw = &scratch[..(required as usize).min(scratch.len())];
    let raw_rgba32 = convert_pointer_to_rgba32(&shape_info, raw)?;
    // Trim transparent outer padding on custom bitmaps so 64x64 / 96x96 padded OS cursors
    // never blow up in size on the client. For recognized system cursors we still keep the
    // trimmed fallback bitmap (or empty) in case a non-Windows client wants a bitmap.
    let (w, h, hx, hy, rgba32) = trim_transparent_cursor_padding(
        shape_info.Width as u16,
        actual_height as u16,
        shape_info.HotSpot.x as i16,
        shape_info.HotSpot.y as i16,
        raw_rgba32,
    );
    let hash = hash_pointer_state(&rgba32, w, h, hx, hy, visible, system_cursor);
    if hash == *last_hash {
        return None;
    }
    *last_hash = hash;

    Some(CapturedPointerShape {
        shape_hash: hash,
        width: w,
        height: h,
        hotspot_x: hx,
        hotspot_y: hy,
        visible,
        rgba32,
        system_cursor,
    })
}

pub(crate) fn match_windows_system_cursor_handle(hcursor: HCURSOR) -> Option<SystemCursorKind> {
    if hcursor == HCURSOR::default() {
        return None;
    }
    static STANDARD_HANDLES: OnceLock<Vec<(isize, SystemCursorKind)>> = OnceLock::new();
    let table = STANDARD_HANDLES.get_or_init(|| {
        let pairs = [
            (IDC_ARROW, SystemCursorKind::Arrow),
            (IDC_IBEAM, SystemCursorKind::IBeam),
            (IDC_HAND, SystemCursorKind::Hand),
            (IDC_WAIT, SystemCursorKind::Wait),
            (IDC_APPSTARTING, SystemCursorKind::AppStarting),
            (IDC_CROSS, SystemCursorKind::Cross),
            (IDC_SIZEALL, SystemCursorKind::SizeAll),
            (IDC_SIZENWSE, SystemCursorKind::SizeNwSe),
            (IDC_SIZENESW, SystemCursorKind::SizeNeSw),
            (IDC_SIZEWE, SystemCursorKind::SizeWe),
            (IDC_SIZENS, SystemCursorKind::SizeNs),
            (IDC_NO, SystemCursorKind::No),
            (IDC_HELP, SystemCursorKind::Help),
            (IDC_UPARROW, SystemCursorKind::UpArrow),
        ];
        let mut out = Vec::with_capacity(pairs.len());
        for (idc, kind) in pairs {
            if let Ok(h) = unsafe { LoadCursorW(None, idc) } {
                if !h.is_invalid() {
                    out.push((h.0 as isize, kind));
                }
            }
        }
        out
    });

    let cur = hcursor.0 as isize;
    table
        .iter()
        .find_map(|&(h, kind)| if h == cur { Some(kind) } else { None })
}

pub(crate) fn detect_windows_system_cursor() -> Option<SystemCursorKind> {
    let mut ci = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetCursorInfo(&mut ci) }.is_err() {
        return None;
    }
    match_windows_system_cursor_handle(ci.hCursor)
}

pub(crate) fn trim_transparent_cursor_padding(
    width: u16,
    height: u16,
    hotspot_x: i16,
    hotspot_y: i16,
    rgba32: Vec<u8>,
) -> (u16, u16, i16, i16, Vec<u8>) {
    let w = usize::from(width);
    let h = usize::from(height);
    if w == 0 || h == 0 || rgba32.len() < w * h * 4 {
        return (width, height, hotspot_x, hotspot_y, rgba32);
    }

    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut any_visible = false;
    for y in 0..h {
        for x in 0..w {
            let a = rgba32[(y * w + x) * 4 + 3];
            if a > 0 {
                any_visible = true;
                if x < min_x {
                    min_x = x;
                }
                if y < min_y {
                    min_y = y;
                }
                if x > max_x {
                    max_x = x;
                }
                if y > max_y {
                    max_y = y;
                }
            }
        }
    }
    if !any_visible {
        return (width, height, hotspot_x, hotspot_y, rgba32);
    }

    // Ensure the hotspot stays inside the cropped bounding box.
    let hx_u = hotspot_x.clamp(0, (w - 1) as i16) as usize;
    let hy_u = hotspot_y.clamp(0, (h - 1) as i16) as usize;
    min_x = min_x.min(hx_u);
    min_y = min_y.min(hy_u);
    max_x = max_x.max(hx_u);
    max_y = max_y.max(hy_u);

    let nw = max_x - min_x + 1;
    let nh = max_y - min_y + 1;
    if nw == w && nh == h {
        return (width, height, hotspot_x, hotspot_y, rgba32);
    }

    let mut cropped = Vec::with_capacity(nw * nh * 4);
    for y in min_y..=max_y {
        let start = (y * w + min_x) * 4;
        cropped.extend_from_slice(&rgba32[start..start + nw * 4]);
    }
    (
        nw as u16,
        nh as u16,
        hotspot_x - min_x as i16,
        hotspot_y - min_y as i16,
        cropped,
    )
}

pub(crate) fn hash_pointer_state(
    rgba32: &[u8],
    width: u16,
    height: u16,
    hotspot_x: i16,
    hotspot_y: i16,
    visible: bool,
    system_cursor: Option<SystemCursorKind>,
) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let sys_tag = system_cursor.map(|k| (k as u8).wrapping_add(1)).unwrap_or(0);
    for &b in rgba32 {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    for b in width
        .to_le_bytes()
        .into_iter()
        .chain(height.to_le_bytes())
        .chain(hotspot_x.to_le_bytes())
        .chain(hotspot_y.to_le_bytes())
        .chain([u8::from(visible), sys_tag])
    {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn convert_pointer_to_rgba32(
    info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    raw: &[u8],
) -> Option<Vec<u8>> {
    let w = info.Width as usize;
    let h = info.Height as usize;
    let pitch = info.Pitch as usize;
    if w == 0 || h == 0 {
        return None;
    }

    if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32
        || info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32
    {
        let mut out = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            let row_start = y * pitch;
            if row_start + w * 4 > raw.len() {
                return None;
            }
            for x in 0..w {
                let p = &raw[row_start + x * 4..row_start + x * 4 + 4];
                // BGRA -> RGBA. In DXGI MASKED_COLOR, p[3] == 0 means opaque RGB pixel,
                // while p[3] == 0xFF means XOR with background (black 0,0,0 = fully transparent).
                let a = if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
                    if p[3] == 0 {
                        255
                    } else if (p[0] | p[1] | p[2]) == 0 {
                        0
                    } else {
                        255
                    }
                } else {
                    p[3]
                };
                out.extend_from_slice(&[p[2], p[1], p[0], a]);
            }
        }
        return Some(out);
    }

    if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
        let actual_h = h / 2;
        if actual_h == 0 {
            return None;
        }
        let mut out = Vec::with_capacity(w * actual_h * 4);
        for y in 0..actual_h {
            let and_row = y * pitch;
            let xor_row = (y + actual_h) * pitch;
            if xor_row + (w + 7) / 8 > raw.len() {
                return None;
            }
            for x in 0..w {
                let byte_idx = x / 8;
                let mask = 0x80u8 >> (x % 8);
                let and_bit = (raw[and_row + byte_idx] & mask) != 0;
                let xor_bit = (raw[xor_row + byte_idx] & mask) != 0;
                match (and_bit, xor_bit) {
                    (true, false) => out.extend_from_slice(&[0, 0, 0, 0]),
                    (false, false) => out.extend_from_slice(&[0, 0, 0, 255]),
                    (false, true) => out.extend_from_slice(&[255, 255, 255, 255]),
                    (true, true) => out.extend_from_slice(&[255, 255, 255, 255]),
                }
            }
        }
        return Some(out);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dxgi_capturer_acquires_live_desktop_frame_on_windows() {
        // Real desktop check (skips gracefully in headless CI without attached monitor)
        let Ok(mut cap) = DxgiDesktopCapturer::new(CaptureConfig::default()) else {
            return;
        };
        assert_eq!(cap.backend_name(), "dxgi-duplicate-output1");
        let tick = cap.acquire_next(100).unwrap();
        if let Some(frame) = tick.frame {
            let (w, h) = frame.dimensions();
            assert!(w > 0 && h > 0);
        }
    }
}
