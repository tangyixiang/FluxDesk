use std::collections::{HashMap, HashSet};
use std::mem::size_of;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use fluxdesk_platform::{attach_thread_to_active_input_desktop, is_running_as_system};
use fluxdesk_proto::{CursorShapeUpdate, InputEvent, OsKind, SystemCursorKind};
use tracing::warn;
use windows::Win32::Foundation::{GetLastError, LPARAM, RECT};
use windows::core::BOOL;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, EnumDisplayMonitors, GetDC, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
    MONITORINFOEXW, ReleaseDC,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    SendInput, VIRTUAL_KEY, VK_PAUSE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, DestroyIcon, GetSystemMetrics, HCURSOR, HICON, ICONINFO, IDC_APPSTARTING,
    IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW,
    IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_UPARROW, IDC_WAIT, LoadCursorW, SM_CXCURSOR,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::hid_map::{WinScancode, hid_usage_to_win_scancode, translate_hid_usage};
use crate::{InputInjector, KeyMappingMode};

/// Windows `SendInput` scancode + multi-monitor normalized absolute/relative mouse injector.
pub struct WindowsInputInjector {
    source_os: OsKind,
    mode: KeyMappingMode,
    pressed_scancodes: HashSet<(u16, bool)>,
    pressed_buttons: HashSet<u8>,
    cached_monitors: Vec<(String, RECT)>,
    active_display_id: Option<String>,
    monitors_refreshed_at: Instant,
}

impl WindowsInputInjector {
    pub fn new(source_os: OsKind, mode: KeyMappingMode) -> Self {
        Self {
            source_os,
            mode,
            pressed_scancodes: HashSet::new(),
            pressed_buttons: HashSet::new(),
            cached_monitors: enumerate_monitor_rects(),
            active_display_id: None,
            monitors_refreshed_at: Instant::now(),
        }
    }

    fn monitors(&mut self) -> &[(String, RECT)] {
        if self.monitors_refreshed_at.elapsed() >= Duration::from_secs(2)
            || self.cached_monitors.is_empty()
        {
            self.cached_monitors = enumerate_monitor_rects();
            self.monitors_refreshed_at = Instant::now();
        }
        &self.cached_monitors
    }

    fn send_vk_key(&self, vk: VIRTUAL_KEY, pressed: bool) {
        let flags = if pressed {
            KEYBD_EVENT_FLAGS::default()
        } else {
            KEYEVENTF_KEYUP
        };
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        dispatch_send_input(&[input]);
    }

    fn send_key(&mut self, scan: WinScancode, pressed: bool) {
        let mut flags = KEYEVENTF_SCANCODE;
        if scan.extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !pressed {
            flags |= KEYEVENTF_KEYUP;
            self.pressed_scancodes.remove(&(scan.code, scan.extended));
        } else {
            self.pressed_scancodes.insert((scan.code, scan.extended));
        }

        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: scan.code,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        dispatch_send_input(&[input]);
    }

    fn send_mouse(&self, mi: MOUSEINPUT) {
        self.send_mouse_batch(&[mi]);
    }

    fn send_mouse_batch(&self, mis: &[MOUSEINPUT]) {
        let inputs: Vec<INPUT> = mis
            .iter()
            .copied()
            .map(|mi| INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 { mi },
            })
            .collect();
        dispatch_send_input(&inputs);
    }

    fn track_mouse_button(&mut self, button: u8, pressed: bool) {
        if pressed {
            self.pressed_buttons.insert(button);
        } else {
            self.pressed_buttons.remove(&button);
        }
    }

    fn abs_mouse_input(&mut self, display_id: u32, x: u16, y: u16) -> MOUSEINPUT {
        let active_name = self.active_display_id.clone();
        let monitors = self.monitors().to_vec();
        let (vx, vy) =
            map_normalized_to_virtual_desktop(&monitors, active_name.as_deref(), display_id, x, y);
        MOUSEINPUT {
            dx: vx,
            dy: vy,
            mouseData: 0,
            dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            time: 0,
            dwExtraInfo: 0,
        }
    }
}

fn mouse_button_flags(
    button: u8,
    pressed: bool,
) -> Option<(windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS, u32)> {
    match (button, pressed) {
        (0, true) => Some((MOUSEEVENTF_LEFTDOWN, 0)),
        (0, false) => Some((MOUSEEVENTF_LEFTUP, 0)),
        (1, true) => Some((MOUSEEVENTF_RIGHTDOWN, 0)),
        (1, false) => Some((MOUSEEVENTF_RIGHTUP, 0)),
        (2, true) => Some((MOUSEEVENTF_MIDDLEDOWN, 0)),
        (2, false) => Some((MOUSEEVENTF_MIDDLEUP, 0)),
        (3, true) => Some((MOUSEEVENTF_XDOWN, 1)),
        (3, false) => Some((MOUSEEVENTF_XUP, 1)),
        (4, true) => Some((MOUSEEVENTF_XDOWN, 2)),
        (4, false) => Some((MOUSEEVENTF_XUP, 2)),
        _ => None,
    }
}

impl InputInjector for WindowsInputInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<()> {
        match *event {
            InputEvent::Key {
                hid_usage, pressed, ..
            } => {
                let mapped =
                    translate_hid_usage(hid_usage, self.source_os, OsKind::Windows, self.mode);
                // Pause (HID 0x48) uses a multi-byte E1 scancode sequence on PS/2 that cannot
                // be injected cleanly via single-byte KEYEVENTF_SCANCODE; inject VK_PAUSE directly.
                if mapped == 0x48 {
                    self.send_vk_key(VK_PAUSE, pressed);
                    return Ok(());
                }
                if let Some(scan) = hid_usage_to_win_scancode(mapped) {
                    // Suppress duplicate press events for lock keys (CapsLock/ScrollLock/NumLock)
                    // while already held so remote key-repeat bursts never flicker toggle state.
                    let is_lock_key = matches!(mapped, 0x39 | 0x47 | 0x53);
                    if pressed && is_lock_key && self.pressed_scancodes.contains(&(scan.code, scan.extended)) {
                        return Ok(());
                    }
                    self.send_key(scan, pressed);
                }
            }
            InputEvent::MouseMoveAbs { display_id, x, y } => {
                let mi = self.abs_mouse_input(display_id, x, y);
                self.send_mouse(mi);
            }
            InputEvent::MouseMoveRel { dx, dy } => {
                self.send_mouse(MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: 0,
                });
            }
            InputEvent::MouseButton { button, pressed } => {
                let Some((flags, data)) = mouse_button_flags(button, pressed) else {
                    return Ok(());
                };
                self.track_mouse_button(button, pressed);
                self.send_mouse(MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                });
            }
            InputEvent::MouseButtonAbs {
                display_id,
                x,
                y,
                button,
                pressed,
            } => {
                let Some((flags, data)) = mouse_button_flags(button, pressed) else {
                    return Ok(());
                };
                self.track_mouse_button(button, pressed);
                let move_mi = self.abs_mouse_input(display_id, x, y);
                let btn_mi = MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                };
                self.send_mouse_batch(&[move_mi, btn_mi]);
            }
            InputEvent::MouseWheel { dx, dy } => {
                if dy != 0 {
                    self.send_mouse(MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: (i32::from(dy)) as u32,
                        dwFlags: MOUSEEVENTF_WHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    });
                }
                if dx != 0 {
                    // Wire convention matches macOS/GPUI (+dx = left, -dx = right);
                    // Windows MOUSEEVENTF_HWHEEL expects +mouseData = right.
                    let win_hwheel = (-i32::from(dx)) as u32;
                    self.send_mouse(MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: win_hwheel,
                        dwFlags: MOUSEEVENTF_HWHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    });
                }
            }
            InputEvent::PointerModeChanged { .. } => {}
            InputEvent::KeyMappingModeChanged { game_mode } => {
                self.mode = if game_mode {
                    KeyMappingMode::GameRawPassthrough
                } else {
                    KeyMappingMode::OfficeIntuitive
                };
            }
            InputEvent::ReleaseAllKeys => {
                self.release_all()?;
            }
        }
        Ok(())
    }

    fn release_all(&mut self) -> Result<()> {
        let held: Vec<(u16, bool)> = self.pressed_scancodes.iter().copied().collect();
        for (code, extended) in held {
            self.send_key(WinScancode { code, extended }, false);
        }
        let held_btns: Vec<u8> = self.pressed_buttons.drain().collect();
        for btn in held_btns {
            if let Some((flags, data)) = mouse_button_flags(btn, false) {
                self.send_mouse(MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                });
            }
        }
        Ok(())
    }

    fn set_mode(&mut self, mode: KeyMappingMode) {
        self.mode = mode;
    }

    fn set_active_display(&mut self, display_id: Option<&str>) {
        self.active_display_id = display_id.map(|s| s.to_string());
        self.cached_monitors = enumerate_monitor_rects();
        self.monitors_refreshed_at = Instant::now();
    }
}

impl Drop for WindowsInputInjector {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

fn map_normalized_to_virtual_desktop(
    monitors: &[(String, RECT)],
    active_display_id: Option<&str>,
    display_id: u32,
    norm_x: u16,
    norm_y: u16,
) -> (i32, i32) {
    let target_rect = active_display_id
        .and_then(|name| {
            monitors
                .iter()
                .find(|(dev, _)| dev.eq_ignore_ascii_case(name))
                .map(|(_, r)| *r)
        })
        .or_else(|| monitors.get(display_id as usize).map(|(_, r)| *r))
        .or_else(|| monitors.first().map(|(_, r)| *r));

    let v_left = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let v_top = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let v_width_span = (unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) } - 1).max(1);
    let v_height_span = (unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) } - 1).max(1);

    if let Some(r) = target_rect {
        let mon_w_span = (r.right - r.left - 1).max(1);
        let mon_h_span = (r.bottom - r.top - 1).max(1);
        let px = r.left + (i64::from(norm_x) * i64::from(mon_w_span) / 65535) as i32;
        let py = r.top + (i64::from(norm_y) * i64::from(mon_h_span) / 65535) as i32;
        let out_x = ((i64::from(px - v_left) * 65535) / i64::from(v_width_span)).clamp(0, 65535);
        let out_y = ((i64::from(py - v_top) * 65535) / i64::from(v_height_span)).clamp(0, 65535);
        (out_x as i32, out_y as i32)
    } else {
        (i32::from(norm_x), i32::from(norm_y))
    }
}

fn enumerate_monitor_rects() -> Vec<(String, RECT)> {
    let mut rects: Vec<(String, RECT)> = Vec::new();
    unsafe extern "system" fn cb(
        hmon: HMONITOR,
        _hdc: HDC,
        lprect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        if !lprect.is_null() {
            let list = unsafe { &mut *(lparam.0 as *mut Vec<(String, RECT)>) };
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
            let dev_name = if unsafe {
                GetMonitorInfoW(hmon, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO)
            }
            .as_bool()
            {
                let len = info
                    .szDevice
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(info.szDevice.len());
                String::from_utf16_lossy(&info.szDevice[..len])
            } else {
                String::new()
            };
            list.push((dev_name, unsafe { *lprect }));
        }
        BOOL(1)
    }
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(cb),
            LPARAM(&mut rects as *mut Vec<(String, RECT)> as isize),
        );
    }
    // Always place the primary display (origin 0,0) at index 0 to match DXGI target output 0,
    // and order secondary displays deterministically left-to-right, top-to-bottom.
    rects.sort_by_key(|(_, r)| {
        let is_secondary = if r.left == 0 && r.top == 0 { 0u8 } else { 1u8 };
        (is_secondary, r.left, r.top)
    });
    rects
}

fn dispatch_send_input(inputs: &[INPUT]) {
    let expected = inputs.len() as u32;
    if expected == 0 {
        return;
    }
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent == expected {
        return;
    }
    let first_err = unsafe { GetLastError().0 };
    // Immediately re-bind the input thread to the active input desktop and retry once so
    // transient Default <-> Winlogon / UAC desktop switches do not drop keystrokes or clicks.
    if attach_thread_to_active_input_desktop().is_ok() {
        let retry_sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
        if retry_sent == expected {
            return;
        }
    }
    let final_err = unsafe { GetLastError().0 };
    log_send_input_failure(first_err, final_err);
}

fn log_send_input_failure(first_err: u32, final_err: u32) {
    static LAST_WARN: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    let lock = LAST_WARN.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        let should_log = guard
            .map(|t| t.elapsed() >= Duration::from_secs(10))
            .unwrap_or(true);
        if !should_log {
            return;
        }
        *guard = Some(Instant::now());
    }
    if is_running_as_system() {
        warn!(
            "SendInput failed even after active input desktop re-attach under LocalSystem (first_err={first_err}, retry_err={final_err})"
        );
    } else {
        warn!(
            "SendInput failed (first_err={first_err}, retry_err={final_err}; likely blocked by Windows UIPI or secure desktop while FluxDesk is non-elevated)"
        );
    }
}

/// Resolution result for a remote cursor shape on Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorLookup {
    Hidden,
    Handle(HCURSOR),
    Failed,
}

/// Client-side Win32 hardware cursor cache converting remote `CursorShapeUpdate`
/// into native `HCURSOR` handles for 0 ms local pointer rendering.
#[derive(Default)]
pub struct WindowsCursorCache {
    cached: HashMap<(u64, u16), HCURSOR>,
}

unsafe impl Send for WindowsCursorCache {}

impl WindowsCursorCache {
    pub fn resolve_scaled(&mut self, shape: &CursorShapeUpdate, scale: f32) -> CursorLookup {
        if !shape.visible {
            return CursorLookup::Hidden;
        }
        // Standard OS cursors are rendered natively via `LoadCursorW` so they always match
        // the local Windows DPI & theme at 0 ms with zero bitmap scaling distortion.
        if let Some(kind) = shape.system_cursor {
            if let Some(hcursor) = load_system_cursor(kind) {
                return CursorLookup::Handle(hcursor);
            }
        }
        let clamped = if scale.is_finite() {
            scale.clamp(0.25, 2.5)
        } else {
            1.0
        };
        let scale_pct = (clamped * 100.0).round() as u16;
        let key = (shape.shape_hash, scale_pct);
        if let Some(&hcursor) = self.cached.get(&key) {
            return CursorLookup::Handle(hcursor);
        }
        let Some(hcursor) = create_hcursor_from_rgba32(shape, clamped) else {
            return CursorLookup::Failed;
        };
        if self.cached.len() >= 64 {
            for (_, old) in self.cached.drain() {
                unsafe {
                    let _ = DestroyIcon(HICON(old.0));
                }
            }
        }
        self.cached.insert(key, hcursor);
        CursorLookup::Handle(hcursor)
    }
}

impl Drop for WindowsCursorCache {
    fn drop(&mut self) {
        for (_, hcursor) in self.cached.drain() {
            unsafe {
                let _ = DestroyIcon(HICON(hcursor.0));
            }
        }
    }
}

fn load_system_cursor(kind: SystemCursorKind) -> Option<HCURSOR> {
    let idc = match kind {
        SystemCursorKind::Arrow => IDC_ARROW,
        SystemCursorKind::IBeam => IDC_IBEAM,
        SystemCursorKind::Hand => IDC_HAND,
        SystemCursorKind::Wait => IDC_WAIT,
        SystemCursorKind::AppStarting => IDC_APPSTARTING,
        SystemCursorKind::Cross => IDC_CROSS,
        SystemCursorKind::SizeAll => IDC_SIZEALL,
        SystemCursorKind::SizeNwSe => IDC_SIZENWSE,
        SystemCursorKind::SizeNeSw => IDC_SIZENESW,
        SystemCursorKind::SizeWe => IDC_SIZEWE,
        SystemCursorKind::SizeNs => IDC_SIZENS,
        SystemCursorKind::No => IDC_NO,
        SystemCursorKind::Help => IDC_HELP,
        SystemCursorKind::UpArrow => IDC_UPARROW,
    };
    unsafe { LoadCursorW(None, idc) }
        .ok()
        .filter(|h| !h.is_invalid())
}

fn resample_cursor_rgba(
    shape: &CursorShapeUpdate,
    scale: f32,
) -> Option<(i32, i32, u32, u32, Vec<u8>)> {
    let src_w = i32::from(shape.width);
    let src_h = i32::from(shape.height);
    if src_w <= 0 || src_h <= 0 || shape.rgba32.len() < (src_w * src_h * 4) as usize {
        return None;
    }

    let sys_cursor_px = (unsafe { GetSystemMetrics(SM_CXCURSOR) }).clamp(24, 96) as f32;
    let min_dim = (sys_cursor_px * 0.5).clamp(16.0, 32.0);
    let max_dim = (sys_cursor_px * 1.6).clamp(48.0, 96.0);
    let raw_dw = (src_w as f32 * scale).round();
    let raw_dh = (src_h as f32 * scale).round();
    // Enforce sensible Windows pointer floor/ceiling relative to local SM_CXCURSOR.
    let fit_factor = if raw_dw.max(raw_dh) < min_dim {
        min_dim / (src_w.max(src_h) as f32)
    } else if raw_dw.max(raw_dh) > max_dim {
        max_dim / (src_w.max(src_h) as f32)
    } else {
        scale
    };
    let max_i32 = max_dim.round() as i32;
    let dst_w = ((src_w as f32 * fit_factor).round() as i32).clamp(1, max_i32);
    let dst_h = ((src_h as f32 * fit_factor).round() as i32).clamp(1, max_i32);
    let hx = ((f32::from(shape.hotspot_x.max(0)) * (dst_w as f32 / src_w as f32)).round() as i32)
        .clamp(0, dst_w - 1) as u32;
    let hy = ((f32::from(shape.hotspot_y.max(0)) * (dst_h as f32 / src_h as f32)).round() as i32)
        .clamp(0, dst_h - 1) as u32;

    if dst_w == src_w && dst_h == src_h {
        let out = shape.rgba32[..(src_w * src_h * 4) as usize].to_vec();
        return Some((dst_w, dst_h, hx, hy, out));
    }

    let mut out = vec![0u8; (dst_w * dst_h * 4) as usize];
    let src = &shape.rgba32;
    let sw_u = src_w as usize;
    for dy in 0..dst_h {
        let sy = ((dy as f32 + 0.5) * (src_h as f32 / dst_h as f32) - 0.5)
            .clamp(0.0, (src_h - 1) as f32);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min((src_h - 1) as usize);
        let wy = sy - (y0 as f32);
        for dx in 0..dst_w {
            let sx = ((dx as f32 + 0.5) * (src_w as f32 / dst_w as f32) - 0.5)
                .clamp(0.0, (src_w - 1) as f32);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min((src_w - 1) as usize);
            let wx = sx - (x0 as f32);

            let i00 = (y0 * sw_u + x0) * 4;
            let i10 = (y0 * sw_u + x1) * 4;
            let i01 = (y1 * sw_u + x0) * 4;
            let i11 = (y1 * sw_u + x1) * 4;
            let o = ((dy * dst_w + dx) * 4) as usize;
            for c in 0..4 {
                let top = src[i00 + c] as f32 * (1.0 - wx) + src[i10 + c] as f32 * wx;
                let bot = src[i01 + c] as f32 * (1.0 - wx) + src[i11 + c] as f32 * wx;
                out[o + c] = (top * (1.0 - wy) + bot * wy).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    Some((dst_w, dst_h, hx, hy, out))
}

fn create_hcursor_from_rgba32(shape: &CursorShapeUpdate, scale: f32) -> Option<HCURSOR> {
    let (w, h, hx, hy, rgba) = resample_cursor_rgba(shape, scale)?;

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    unsafe {
        let hdc = GetDC(None);
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let Ok(color_bmp) = CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
        else {
            ReleaseDC(None, hdc);
            return None;
        };
        if bits.is_null() {
            let _ = DeleteObject(color_bmp.into());
            ReleaseDC(None, hdc);
            return None;
        }
        // RGBA -> BGRA copy
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
        for (i, px) in rgba.chunks_exact(4).enumerate() {
            let o = i * 4;
            dst[o] = px[2];
            dst[o + 1] = px[1];
            dst[o + 2] = px[0];
            dst[o + 3] = px[3];
        }

        // Zero-initialized 1bpp mask ensures clean alpha rendering on all Windows builds.
        let mask_stride = (((w as usize) + 15) / 16) * 2;
        let zero_mask = vec![0u8; mask_stride * (h as usize)];
        let mask_bmp = CreateBitmap(w, h, 1, 1, Some(zero_mask.as_ptr().cast()));
        let icon_info = ICONINFO {
            fIcon: BOOL(0),
            xHotspot: hx,
            yHotspot: hy,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&icon_info).ok();
        let _ = DeleteObject(color_bmp.into());
        let _ = DeleteObject(mask_bmp.into());
        ReleaseDC(None, hdc);
        icon.map(|ic| HCURSOR(ic.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaled_cursor_resizes_bitmap_and_hotspot_proportionally() {
        let shape = CursorShapeUpdate {
            shape_hash: 42,
            width: 64,
            height: 64,
            hotspot_x: 16,
            hotspot_y: 8,
            visible: true,
            rgba32: vec![0xff; 64 * 64 * 4],
            system_cursor: None,
            host_dpi_scale_pct: 100,
        };
        let (w, h, hx, hy, rgba) = resample_cursor_rgba(&shape, 0.5).expect("resample cursor");
        assert_eq!((w, h), (32, 32));
        assert_eq!((hx, hy), (8, 4));
        assert_eq!(rgba.len(), 32 * 32 * 4);

        let mut cache = WindowsCursorCache::default();
        assert!(matches!(
            cache.resolve_scaled(&shape, 0.5),
            CursorLookup::Handle(_)
        ));
    }
}
