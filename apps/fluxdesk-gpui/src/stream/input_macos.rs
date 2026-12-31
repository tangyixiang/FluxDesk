#![cfg(target_os = "macos")]

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};

use anyhow::Result;
use block2::RcBlock;
use fluxdesk_core::macos_keycode_to_hid_usage;
use fluxdesk_proto::{CursorShapeUpdate, InputEvent, SystemCursorKind};
use objc2::rc::autoreleasepool;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2::{Encode, Encoding, msg_send};
use objc2_foundation::NSString;
use tracing::{info, warn};

use super::bridge::StreamBridge;

type CGEventRef = *mut c_void;
type CGEventTapProxy = *mut c_void;
type CFMachPortRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CFRunLoopRef = *mut c_void;

const K_CG_SESSION_EVENT_TAP: u32 = 1;
const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;
const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
const K_CG_EVENT_KEY_DOWN: u32 = 10;
const K_CG_EVENT_KEY_UP: u32 = 11;
const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;

const NS_EVENT_TYPE_KEY_DOWN: u64 = 10;
const NS_EVENT_TYPE_KEY_UP: u64 = 11;
const NS_EVENT_TYPE_FLAGS_CHANGED: u64 = 12;

const K_CG_EVENT_FLAG_ALPHA_SHIFT: u64 = 0x0001_0000;
const K_CG_EVENT_FLAG_SHIFT: u64 = 0x0002_0000;
const K_CG_EVENT_FLAG_CONTROL: u64 = 0x0004_0000;
const K_CG_EVENT_FLAG_ALTERNATE: u64 = 0x0008_0000;
const K_CG_EVENT_FLAG_COMMAND: u64 = 0x0010_0000;

// Device-dependent modifier masks from IOLLEvent.h for exact left/right modifier tracking.
const NX_DEVICELCTLKEYMASK: u64 = 0x0000_0001;
const NX_DEVICELSHIFTKEYMASK: u64 = 0x0000_0002;
const NX_DEVICERSHIFTKEYMASK: u64 = 0x0000_0004;
const NX_DEVICELCMDKEYMASK: u64 = 0x0000_0008;
const NX_DEVICERCMDKEYMASK: u64 = 0x0000_0010;
const NX_DEVICELALTKEYMASK: u64 = 0x0000_0020;
const NX_DEVICERALTKEYMASK: u64 = 0x0000_0040;
const NX_DEVICERCTLKEYMASK: u64 = 0x0000_2000;

const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;

const MAC_KEYCODE_CAPS_LOCK: u16 = 0x39;
const NS_BITMAP_FORMAT_ALPHA_NONPREMULTIPLIED: usize = 1 << 1;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NSPoint {
    x: f64,
    y: f64,
}

unsafe impl Encode for NSPoint {
    const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NSSize {
    width: f64,
    height: f64,
}

unsafe impl Encode for NSSize {
    const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NSRect {
    origin: NSPoint,
    size: NSSize,
}

unsafe impl Encode for NSRect {
    const ENCODING: Encoding =
        Encoding::Struct("CGRect", &[NSPoint::ENCODING, NSSize::ENCODING]);
}

#[link(name = "System")]
unsafe extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}

struct MacCursorCache {
    cached: HashMap<(u64, u16), usize>,
    last_bridge_ptr: usize,
    last_seq: u64,
    last_ptr: usize,
}

impl MacCursorCache {
    fn new() -> Self {
        Self {
            cached: HashMap::new(),
            last_bridge_ptr: 0,
            last_seq: 0,
            last_ptr: 0,
        }
    }

    fn resolve_for_bridge(&mut self, bridge: &StreamBridge) -> *mut AnyObject {
        let bridge_ptr = bridge as *const StreamBridge as usize;
        let seq = bridge.cursor_seq();
        if seq != 0 && self.last_bridge_ptr == bridge_ptr && self.last_seq == seq {
            return self.last_ptr as *mut AnyObject;
        }
        let resolved = bridge
            .with_latest_cursor(|shape| self.resolve_or_create(shape))
            .unwrap_or(std::ptr::null_mut());
        self.last_bridge_ptr = bridge_ptr;
        self.last_seq = seq;
        self.last_ptr = resolved as usize;
        resolved
    }

    fn resolve_or_create(&mut self, shape: &CursorShapeUpdate) -> *mut AnyObject {
        if !shape.visible {
            return std::ptr::null_mut();
        }
        let w = usize::from(shape.width);
        let h = usize::from(shape.height);
        if w > 0 && h > 0 && shape.rgba32.len() >= w * h * 4 {
            let dpi_pct = shape.host_dpi_scale_pct.max(100);
            let key = (shape.shape_hash, dpi_pct);
            if let Some(&ptr) = self.cached.get(&key) {
                return ptr as *mut AnyObject;
            }
            if let Some(cursor) = create_nscursor_from_rgba32(shape) {
                if self.cached.len() >= 64 {
                    for (_, old) in self.cached.drain() {
                        unsafe {
                            let _: () = msg_send![old as *mut AnyObject, release];
                        }
                    }
                }
                self.cached.insert(key, cursor as usize);
                return cursor;
            }
        }
        if let Some(kind) = shape.system_cursor {
            return load_macos_fallback_cursor(kind);
        }
        std::ptr::null_mut()
    }

    fn clear(&mut self) {
        self.last_bridge_ptr = 0;
        self.last_seq = 0;
        self.last_ptr = 0;
        for (_, ptr) in self.cached.drain() {
            unsafe {
                let _: () = msg_send![ptr as *mut AnyObject, release];
            }
        }
    }
}

impl Drop for MacCursorCache {
    fn drop(&mut self) {
        self.clear();
    }
}

fn compute_logical_cursor_metrics(shape: &CursorShapeUpdate) -> (f64, f64, f64, f64) {
    let src_w = f64::from(shape.width.max(1));
    let src_h = f64::from(shape.height.max(1));
    let host_dpi = f64::from(shape.host_dpi_scale_pct.max(100)) / 100.0;
    let raw_w = src_w / host_dpi;
    let raw_h = src_h / host_dpi;
    let max_dim = raw_w.max(raw_h);
    let scale = if max_dim < 14.0 {
        14.0 / max_dim
    } else if max_dim > 48.0 {
        48.0 / max_dim
    } else {
        1.0
    };
    let lw = (raw_w * scale).clamp(1.0, 64.0);
    let lh = (raw_h * scale).clamp(1.0, 64.0);
    let hx = (f64::from(shape.hotspot_x.max(0)) * (lw / src_w)).clamp(0.0, (lw - 1.0).max(0.0));
    let hy = (f64::from(shape.hotspot_y.max(0)) * (lh / src_h)).clamp(0.0, (lh - 1.0).max(0.0));
    (lw, lh, hx, hy)
}

fn create_nscursor_from_rgba32(shape: &CursorShapeUpdate) -> Option<*mut AnyObject> {
    let w = usize::from(shape.width);
    let h = usize::from(shape.height);
    let byte_len = w.checked_mul(h)?.checked_mul(4)?;
    if w == 0 || h == 0 || shape.rgba32.len() < byte_len {
        return None;
    }
    let (lw, lh, hx, hy) = compute_logical_cursor_metrics(shape);

    autoreleasepool(|_| unsafe {
        let rep_cls = AnyClass::get(c"NSBitmapImageRep")?;
        let img_cls = AnyClass::get(c"NSImage")?;
        let cur_cls = AnyClass::get(c"NSCursor")?;

        let rep_alloc: *mut AnyObject = msg_send![rep_cls, alloc];
        if rep_alloc.is_null() {
            return None;
        }
        let color_space = NSString::from_str("NSCalibratedRGBColorSpace");
        let color_space_ptr: *const AnyObject = (&*color_space as *const NSString).cast();
        let rep: *mut AnyObject = msg_send![
            rep_alloc,
            initWithBitmapDataPlanes: std::ptr::null_mut::<*mut u8>(),
            pixelsWide: w as isize,
            pixelsHigh: h as isize,
            bitsPerSample: 8isize,
            samplesPerPixel: 4isize,
            hasAlpha: Bool::YES,
            isPlanar: Bool::NO,
            colorSpaceName: color_space_ptr,
            bitmapFormat: NS_BITMAP_FORMAT_ALPHA_NONPREMULTIPLIED,
            bytesPerRow: (w * 4) as isize,
            bitsPerPixel: 32isize
        ];
        if rep.is_null() {
            return None;
        }
        let dst: *mut u8 = msg_send![rep, bitmapData];
        if dst.is_null() {
            let _: () = msg_send![rep, release];
            return None;
        }
        std::ptr::copy_nonoverlapping(shape.rgba32.as_ptr(), dst, byte_len);

        let img_alloc: *mut AnyObject = msg_send![img_cls, alloc];
        let img: *mut AnyObject = msg_send![img_alloc, initWithSize: NSSize { width: lw, height: lh }];
        if img.is_null() {
            let _: () = msg_send![rep, release];
            return None;
        }
        let _: () = msg_send![img, addRepresentation: rep];
        let _: () = msg_send![rep, release];

        let cur_alloc: *mut AnyObject = msg_send![cur_cls, alloc];
        let cursor: *mut AnyObject = msg_send![
            cur_alloc,
            initWithImage: img,
            hotSpot: NSPoint { x: hx, y: hy }
        ];
        let _: () = msg_send![img, release];
        if cursor.is_null() {
            None
        } else {
            Some(cursor)
        }
    })
}

fn load_macos_fallback_cursor(kind: SystemCursorKind) -> *mut AnyObject {
    let Some(cur_cls) = AnyClass::get(c"NSCursor") else {
        return std::ptr::null_mut();
    };
    unsafe {
        match kind {
            SystemCursorKind::Arrow
            | SystemCursorKind::Wait
            | SystemCursorKind::AppStarting
            | SystemCursorKind::Help
            | SystemCursorKind::UpArrow
            | SystemCursorKind::SizeAll
            | SystemCursorKind::SizeNwSe
            | SystemCursorKind::SizeNeSw => msg_send![cur_cls, arrowCursor],
            SystemCursorKind::IBeam => msg_send![cur_cls, IBeamCursor],
            SystemCursorKind::Hand => msg_send![cur_cls, pointingHandCursor],
            SystemCursorKind::Cross => msg_send![cur_cls, crosshairCursor],
            SystemCursorKind::SizeWe => msg_send![cur_cls, resizeLeftRightCursor],
            SystemCursorKind::SizeNs => msg_send![cur_cls, resizeUpDownCursor],
            SystemCursorKind::No => msg_send![cur_cls, operationNotAllowedCursor],
        }
    }
}

static ACTIVE_CURSOR_SYNCS: OnceLock<Mutex<HashMap<isize, Arc<StreamBridge>>>> =
    OnceLock::new();
static CURSOR_CACHE: OnceLock<Mutex<MacCursorCache>> = OnceLock::new();
static CURSOR_SYNC_QUEUED: AtomicBool = AtomicBool::new(false);

fn active_cursor_syncs() -> &'static Mutex<HashMap<isize, Arc<StreamBridge>>> {
    ACTIVE_CURSOR_SYNCS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cursor_cache() -> &'static Mutex<MacCursorCache> {
    CURSOR_CACHE.get_or_init(|| Mutex::new(MacCursorCache::new()))
}

fn is_mouse_in_stream_canvas(ns_view_isize: isize, bridge: &StreamBridge) -> bool {
    if ns_view_isize == 0 {
        return false;
    }
    unsafe {
        let view = ns_view_isize as *mut AnyObject;
        let win: *mut AnyObject = msg_send![view, window];
        if win.is_null() {
            return false;
        }
        let is_key: Bool = msg_send![win, isKeyWindow];
        if !is_key.as_bool() {
            return false;
        }
        let pt_in_win: NSPoint = msg_send![win, mouseLocationOutsideOfEventStream];
        let pt_in_view: NSPoint =
            msg_send![view, convertPoint: pt_in_win, fromView: std::ptr::null::<AnyObject>()];
        let bounds: NSRect = msg_send![view, bounds];
        if pt_in_view.x < bounds.origin.x
            || pt_in_view.x > bounds.origin.x + bounds.size.width
            || pt_in_view.y < bounds.origin.y
            || pt_in_view.y > bounds.origin.y + bounds.size.height
        {
            return false;
        }
        let is_flipped: Bool = msg_send![view, isFlipped];
        let logical_x = (pt_in_view.x - bounds.origin.x) as f32;
        let logical_y = if is_flipped.as_bool() {
            (pt_in_view.y - bounds.origin.y) as f32
        } else {
            (bounds.origin.y + bounds.size.height - pt_in_view.y) as f32
        };
        !bridge.point_in_overlay(logical_x, logical_y)
    }
}

extern "C" fn resolve_remote_cursor_for_gpui() -> *mut c_void {
    let entries: Vec<(isize, Arc<StreamBridge>)> = active_cursor_syncs()
        .lock()
        .ok()
        .map(|g| g.iter().map(|(&v, b)| (v, Arc::clone(b))).collect())
        .unwrap_or_default();
    let matched = entries.into_iter().find(|(ns_view, bridge)| {
        *ns_view != 0
            && bridge.stream_hwnd.load(Ordering::Relaxed) == *ns_view
            && bridge.active_meta().is_some()
            && !bridge.is_pointer_locked()
            && is_mouse_in_stream_canvas(*ns_view, bridge)
    });
    let Some((_, bridge)) = matched else {
        return std::ptr::null_mut();
    };
    cursor_cache()
        .lock()
        .ok()
        .map(|mut c| c.resolve_for_bridge(&bridge) as *mut c_void)
        .unwrap_or(std::ptr::null_mut())
}

fn set_nscursor_if_changed(cursor_ptr: *mut AnyObject) {
    if !cursor_ptr.is_null() {
        unsafe {
            let cur_cls = AnyClass::get(c"NSCursor");
            let current: *mut AnyObject = cur_cls
                .map(|cls| msg_send![cls, currentCursor])
                .unwrap_or(std::ptr::null_mut());
            if current != cursor_ptr {
                let _: () = msg_send![cursor_ptr, set];
            }
        }
    }
}

/// Fast-path remote cursor sync invoked on mouse motion with already-known logical window
/// coordinates, avoiding AppKit view/window queries and cursor bitmap cloning.
pub fn apply_remote_cursor_at(bridge: &StreamBridge, logical_x: f32, logical_y: f32) {
    if bridge.is_pointer_locked() || bridge.point_in_overlay(logical_x, logical_y) {
        return;
    }
    let cursor_ptr = cursor_cache()
        .lock()
        .ok()
        .map(|mut c| c.resolve_for_bridge(bridge))
        .unwrap_or(std::ptr::null_mut());
    set_nscursor_if_changed(cursor_ptr);
}

/// Apply the latest remote OS cursor bitmap on the macOS main thread if the pointer is over
/// the remote video canvas (outside floating overlays and outside the window).
pub fn apply_remote_cursor_now() {
    let cursor_ptr = resolve_remote_cursor_for_gpui() as *mut AnyObject;
    set_nscursor_if_changed(cursor_ptr);
}

extern "C" fn main_thread_cursor_sync(_ctx: *mut c_void) {
    CURSOR_SYNC_QUEUED.store(false, Ordering::Release);
    apply_remote_cursor_now();
}

/// Coalesced main-thread notification triggered when a new remote cursor shape arrives or
/// after a GPUI frame redraw so the remote OS cursor stays active without flickering.
pub fn notify_cursor_updated() {
    if !CURSOR_SYNC_QUEUED.swap(true, Ordering::AcqRel) {
        unsafe {
            dispatch_async_f(
                &_dispatch_main_q as *const c_void,
                std::ptr::null_mut(),
                main_thread_cursor_sync,
            );
        }
    }
}

struct HidBitmap {
    words: [AtomicU64; 4],
}

impl HidBitmap {
    const fn new() -> Self {
        Self {
            words: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
        }
    }

    fn set(&self, hid: u16, active: bool) {
        let _ = self.try_set(hid, active);
    }

    /// Atomically updates the bit for `hid` and returns `true` iff its state changed.
    fn try_set(&self, hid: u16, active: bool) -> bool {
        if hid < 256 {
            let word = (hid / 64) as usize;
            let bit = 1u64 << (hid % 64);
            let prev = if active {
                self.words[word].fetch_or(bit, Ordering::AcqRel)
            } else {
                self.words[word].fetch_and(!bit, Ordering::AcqRel)
            };
            ((prev & bit) != 0) != active
        } else {
            false
        }
    }

    fn contains(&self, hid: u16) -> bool {
        if hid < 256 {
            let word = (hid / 64) as usize;
            let bit = 1u64 << (hid % 64);
            (self.words[word].load(Ordering::Relaxed) & bit) != 0
        } else {
            false
        }
    }

    fn clear(&self) {
        for w in &self.words {
            w.store(0, Ordering::Relaxed);
        }
    }
}

struct MacKeyboardState {
    pressed_hids: HidBitmap,
    tap_intercepted: HidBitmap,
    local_hotkeys: HidBitmap,
}

impl MacKeyboardState {
    const fn new() -> Self {
        Self {
            pressed_hids: HidBitmap::new(),
            tap_intercepted: HidBitmap::new(),
            local_hotkeys: HidBitmap::new(),
        }
    }

    fn clear_all(&self) {
        self.pressed_hids.clear();
        self.tap_intercepted.clear();
        self.local_hotkeys.clear();
    }
}

fn is_stream_key_window(ns_view_isize: isize) -> bool {
    if ns_view_isize == 0 {
        return false;
    }
    unsafe {
        let view = ns_view_isize as *mut AnyObject;
        let win: *mut AnyObject = msg_send![view, window];
        if win.is_null() {
            return false;
        }
        let is_key: Bool = msg_send![win, isKeyWindow];
        is_key.as_bool()
    }
}

fn suppress_view_ime(ns_view_isize: isize) {
    if ns_view_isize == 0 {
        return;
    }
    unsafe {
        let view = ns_view_isize as *mut AnyObject;
        let ctx: *mut AnyObject = msg_send![view, inputContext];
        if !ctx.is_null() {
            let _: () = msg_send![ctx, discardMarkedText];
            let _: () = msg_send![ctx, deactivate];
        }
    }
}

fn cg_flags_to_modifiers(flags: u64) -> u8 {
    let mut mask = 0u8;
    if (flags & K_CG_EVENT_FLAG_CONTROL) != 0 {
        mask |= 0x01;
    }
    if (flags & K_CG_EVENT_FLAG_SHIFT) != 0 {
        mask |= 0x02;
    }
    if (flags & K_CG_EVENT_FLAG_ALTERNATE) != 0 {
        mask |= 0x04;
    }
    if (flags & K_CG_EVENT_FLAG_COMMAND) != 0 {
        mask |= 0x08;
    }
    mask
}

fn is_macos_function_key(keycode: u16) -> bool {
    matches!(
        keycode,
        0x7A | 0x78 | 0x63 | 0x76 | 0x60 | 0x61 | 0x62 | 0x64 | 0x65 | 0x6D | 0x67 | 0x6F
    )
}

fn is_macos_arrow_key(keycode: u16) -> bool {
    matches!(keycode, 0x7B..=0x7E)
}

fn should_intercept_macos_tap_key(keycode: u16, hid: u16, flags: u64) -> bool {
    let cmd_down = (flags & K_CG_EVENT_FLAG_COMMAND) != 0;
    let ctrl_down = (flags & K_CG_EVENT_FLAG_CONTROL) != 0;
    let ctrl_arrow = ctrl_down && is_macos_arrow_key(keycode);
    // Intercept Ctrl+Space (macOS input source switch) and Ctrl+0..9 (Mission Control desktops).
    let ctrl_space = ctrl_down && hid == 0x2C;
    let ctrl_digit = ctrl_down && (0x1E..=0x27).contains(&hid);
    let fn_key = is_macos_function_key(keycode);
    cmd_down || ctrl_arrow || ctrl_space || ctrl_digit || fn_key
}

fn is_local_fluxdesk_hotkey(hid: u16, flags: u64, panel_open: bool) -> bool {
    if panel_open && hid == 0x29 {
        return true;
    }
    let ctrl = (flags & K_CG_EVENT_FLAG_CONTROL) != 0;
    let shift = (flags & K_CG_EVENT_FLAG_SHIFT) != 0;
    let alt = (flags & K_CG_EVENT_FLAG_ALTERNATE) != 0;
    let cmd = (flags & K_CG_EVENT_FLAG_COMMAND) != 0;
    // Ctrl+Shift+M (panel), L (pointer lock), H (HUD), F (fullscreen)
    ctrl && shift && !alt && !cmd && matches!(hid, 0x10 | 0x0F | 0x0B | 0x09)
}

/// Resolve exact left/right modifier press state from macOS `keyCode` + `modifierFlags`.
fn modifier_pressed_from_flags(keycode: u16, flags: u64) -> Option<(u16, bool)> {
    let (hid, dev_mask, both_dev_mask, generic_mask) = match keycode {
        0x3B => (
            0xE0,
            NX_DEVICELCTLKEYMASK,
            NX_DEVICELCTLKEYMASK | NX_DEVICERCTLKEYMASK,
            K_CG_EVENT_FLAG_CONTROL,
        ),
        0x3E => (
            0xE4,
            NX_DEVICERCTLKEYMASK,
            NX_DEVICELCTLKEYMASK | NX_DEVICERCTLKEYMASK,
            K_CG_EVENT_FLAG_CONTROL,
        ),
        0x38 => (
            0xE1,
            NX_DEVICELSHIFTKEYMASK,
            NX_DEVICELSHIFTKEYMASK | NX_DEVICERSHIFTKEYMASK,
            K_CG_EVENT_FLAG_SHIFT,
        ),
        0x3C => (
            0xE5,
            NX_DEVICERSHIFTKEYMASK,
            NX_DEVICELSHIFTKEYMASK | NX_DEVICERSHIFTKEYMASK,
            K_CG_EVENT_FLAG_SHIFT,
        ),
        0x3A => (
            0xE2,
            NX_DEVICELALTKEYMASK,
            NX_DEVICELALTKEYMASK | NX_DEVICERALTKEYMASK,
            K_CG_EVENT_FLAG_ALTERNATE,
        ),
        0x3D => (
            0xE6,
            NX_DEVICERALTKEYMASK,
            NX_DEVICELALTKEYMASK | NX_DEVICERALTKEYMASK,
            K_CG_EVENT_FLAG_ALTERNATE,
        ),
        0x37 => (
            0xE3,
            NX_DEVICELCMDKEYMASK,
            NX_DEVICELCMDKEYMASK | NX_DEVICERCMDKEYMASK,
            K_CG_EVENT_FLAG_COMMAND,
        ),
        0x36 => (
            0xE7,
            NX_DEVICERCMDKEYMASK,
            NX_DEVICELCMDKEYMASK | NX_DEVICERCMDKEYMASK,
            K_CG_EVENT_FLAG_COMMAND,
        ),
        _ => return None,
    };
    let pressed = if (flags & generic_mask) == 0 {
        false
    } else if (flags & both_dev_mask) != 0 {
        (flags & dev_mask) != 0
    } else {
        true
    };
    Some((hid, pressed))
}

fn dispatch_flags_changed(
    bridge: &StreamBridge,
    kb: &MacKeyboardState,
    keycode: u16,
    flags: u64,
) {
    let modifiers = cg_flags_to_modifiers(flags);
    if keycode == MAC_KEYCODE_CAPS_LOCK {
        // macOS emits a single NSFlagsChanged per CapsLock toggle rather than a press/release pair;
        // send a clean down+up pulse so the remote OS toggles CapsLock without sticking.
        let _ = (flags & K_CG_EVENT_FLAG_ALPHA_SHIFT) != 0;
        bridge.flush_mouse_before_action();
        bridge.send_input(InputEvent::Key {
            hid_usage: 0x39,
            pressed: true,
            modifiers,
        });
        bridge.send_input(InputEvent::Key {
            hid_usage: 0x39,
            pressed: false,
            modifiers,
        });
        return;
    }

    if let Some((hid, pressed)) = modifier_pressed_from_flags(keycode, flags) {
        if kb.pressed_hids.try_set(hid, pressed) {
            bridge.flush_mouse_before_action();
            bridge.send_input(InputEvent::Key {
                hid_usage: hid,
                pressed,
                modifiers,
            });
        }
    }
}

/// Collect modifier HID usages currently held according to `CGEventFlags`, preserving
/// exact left/right distinctions when device-dependent modifier masks are present.
fn active_modifier_hids_from_flags(flags: u64, already_pressed: &HidBitmap) -> Vec<u16> {
    let specs = [
        (
            K_CG_EVENT_FLAG_CONTROL,
            NX_DEVICELCTLKEYMASK,
            NX_DEVICERCTLKEYMASK,
            0xE0u16,
            0xE4u16,
        ),
        (
            K_CG_EVENT_FLAG_SHIFT,
            NX_DEVICELSHIFTKEYMASK,
            NX_DEVICERSHIFTKEYMASK,
            0xE1u16,
            0xE5u16,
        ),
        (
            K_CG_EVENT_FLAG_ALTERNATE,
            NX_DEVICELALTKEYMASK,
            NX_DEVICERALTKEYMASK,
            0xE2u16,
            0xE6u16,
        ),
        (
            K_CG_EVENT_FLAG_COMMAND,
            NX_DEVICELCMDKEYMASK,
            NX_DEVICERCMDKEYMASK,
            0xE3u16,
            0xE7u16,
        ),
    ];
    let mut hids = Vec::with_capacity(4);
    for (generic_mask, left_mask, right_mask, left_hid, right_hid) in specs {
        if (flags & generic_mask) == 0 {
            continue;
        }
        let left_down = (flags & left_mask) != 0;
        let right_down = (flags & right_mask) != 0;
        if left_down || right_down {
            if left_down {
                hids.push(left_hid);
            }
            if right_down {
                hids.push(right_hid);
            }
        } else if !already_pressed.contains(left_hid) && !already_pressed.contains(right_hid) {
            hids.push(left_hid);
        }
    }
    hids
}

/// Ensure modifiers reported in `flags` are emitted ahead of an intercepted `CGEventTap` key-down
/// even if the main-thread `NSEvent` `NSFlagsChanged` delivery lags behind the background tap thread.
fn sync_pressed_modifiers_from_flags(bridge: &StreamBridge, kb: &MacKeyboardState, flags: u64) {
    let modifiers = cg_flags_to_modifiers(flags);
    for hid in active_modifier_hids_from_flags(flags, &kb.pressed_hids) {
        if kb.pressed_hids.try_set(hid, true) {
            bridge.flush_mouse_before_action();
            bridge.send_input(InputEvent::Key {
                hid_usage: hid,
                pressed: true,
                modifiers,
            });
        }
    }
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopCommonModes: *const c_void;
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopRun();
    fn CFRunLoopStop(rl: CFRunLoopRef);
    fn CFRunLoopWakeUp(rl: CFRunLoopRef);
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: *const c_void);
    fn CFRunLoopRemoveSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: *const c_void);
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: CFMachPortRef,
        order: isize,
    ) -> CFMachPortSourceRefAlias;
    fn CFMachPortInvalidate(port: CFMachPortRef);
    fn CFRetain(cf: *const c_void) -> *const c_void;
    fn CFRelease(cf: *const c_void);
}

type CFMachPortSourceRefAlias = CFRunLoopSourceRef;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGAssociateMouseAndMouseCursorPosition(connected: bool) -> i32;
    fn CGDisplayHideCursor(display: u32) -> i32;
    fn CGDisplayShowCursor(display: u32) -> i32;
    fn CGMainDisplayID() -> u32;
    fn CGEventGetFlags(event: CGEventRef) -> u64;
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: extern "C" fn(
            proxy: CGEventTapProxy,
            event_type: u32,
            event: CGEventRef,
            user_info: *mut c_void,
        ) -> CGEventRef,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
}

struct TapContext {
    bridge: Arc<StreamBridge>,
    kb: Arc<MacKeyboardState>,
    tap_port: AtomicPtr<c_void>,
}

extern "C" fn macos_event_tap_cb(
    _proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef {
    if user_info.is_null() {
        return event;
    }
    let ctx = unsafe { &*(user_info as *const TapContext) };

    if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT
        || event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT
    {
        let port = ctx.tap_port.load(Ordering::Acquire);
        if !port.is_null() {
            unsafe {
                CGEventTapEnable(port, true);
            }
            warn!("macOS CGEventTap disabled by system ({event_type:#x}); re-enabled");
        }
        return event;
    }

    if event.is_null() {
        return event;
    }

    if matches!(
        event_type,
        K_CG_EVENT_MOUSE_MOVED
            | K_CG_EVENT_LEFT_MOUSE_DRAGGED
            | K_CG_EVENT_RIGHT_MOUSE_DRAGGED
            | K_CG_EVENT_OTHER_MOUSE_DRAGGED
    ) && ctx.bridge.is_pointer_locked()
        && ctx.bridge.window_active.load(Ordering::Relaxed)
    {
        let dx = unsafe { CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_X) as i32 };
        let dy = unsafe { CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_Y) as i32 };
        if dx != 0 || dy != 0 {
            ctx.bridge.push_relative_mouse(dx, dy);
        }
        return event;
    }

    if (event_type == K_CG_EVENT_KEY_DOWN || event_type == K_CG_EVENT_KEY_UP)
        && ctx.bridge.intercept_shortcuts.load(Ordering::Relaxed)
        && ctx.bridge.window_active.load(Ordering::Relaxed)
    {
        let flags = unsafe { CGEventGetFlags(event) };
        let raw_kc = unsafe { CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) };
        let Ok(kc_u16) = u16::try_from(raw_kc) else {
            return event;
        };
        let Some(hid) = macos_keycode_to_hid_usage(kc_u16) else {
            return event;
        };
        let pressed = event_type == K_CG_EVENT_KEY_DOWN;
        let panel_open = ctx.bridge.panel_open.load(Ordering::Relaxed);
        if is_local_fluxdesk_hotkey(hid, flags, panel_open) {
            return event;
        }

        // Always pair key-up for any key whose key-down was intercepted by this tap,
        // even if the user released Cmd/Ctrl before releasing the key.
        let paired_up = !pressed && ctx.kb.tap_intercepted.contains(hid);
        if should_intercept_macos_tap_key(kc_u16, hid, flags) || paired_up {
            if pressed {
                sync_pressed_modifiers_from_flags(&ctx.bridge, &ctx.kb, flags);
            }
            ctx.kb.tap_intercepted.set(hid, pressed);
            ctx.kb.pressed_hids.set(hid, pressed);
            ctx.bridge.flush_mouse_before_action();
            ctx.bridge.send_input(InputEvent::Key {
                hid_usage: hid,
                pressed,
                modifiers: cg_flags_to_modifiers(flags),
            });
            return std::ptr::null_mut();
        }
    }

    event
}

fn install_local_key_monitor(
    bridge: Arc<StreamBridge>,
    kb: Arc<MacKeyboardState>,
) -> Option<(
    *mut AnyObject,
    RcBlock<dyn Fn(*mut AnyObject) -> *mut AnyObject>,
)> {
    let ns_event_cls = AnyClass::get(c"NSEvent")?;
    let block = RcBlock::new(move |event: *mut AnyObject| -> *mut AnyObject {
        if event.is_null() {
            return event;
        }
        let hwnd = bridge.stream_hwnd.load(Ordering::Relaxed);
        if !is_stream_key_window(hwnd) {
            return event;
        }

        let (event_type, keycode, flags): (u64, u16, u64) = unsafe {
            (
                msg_send![event, type],
                msg_send![event, keyCode],
                msg_send![event, modifierFlags],
            )
        };

        if event_type == NS_EVENT_TYPE_FLAGS_CHANGED {
            dispatch_flags_changed(&bridge, &kb, keycode, flags);
            // Keep AppKit's internal modifier state in sync; GPUI skips remote forwarding when
            // `native_keyboard_active` is true.
            return event;
        }

        if event_type != NS_EVENT_TYPE_KEY_DOWN && event_type != NS_EVENT_TYPE_KEY_UP {
            return event;
        }

        let Some(hid) = macos_keycode_to_hid_usage(keycode) else {
            return event;
        };
        let pressed = event_type == NS_EVENT_TYPE_KEY_DOWN;
        let panel_open = bridge.panel_open.load(Ordering::Relaxed);

        if pressed && is_local_fluxdesk_hotkey(hid, flags, panel_open) {
            if !kb.local_hotkeys.contains(hid) {
                kb.local_hotkeys.set(hid, true);
                kb.pressed_hids.clear();
                kb.tap_intercepted.clear();
                bridge.send_input(InputEvent::ReleaseAllKeys);
            }
            return event;
        }
        if !pressed && kb.local_hotkeys.contains(hid) {
            kb.local_hotkeys.set(hid, false);
            return event;
        }

        kb.pressed_hids.set(hid, pressed);
        bridge.flush_mouse_before_action();
        bridge.send_input(InputEvent::Key {
            hid_usage: hid,
            pressed,
            modifiers: cg_flags_to_modifiers(flags),
        });
        // Swallow the NSEvent so local IME (pinyin/dead keys), NSBeep, and Cmd+Q/W/H/M menu
        // key equivalents never interfere with remote typing even without Accessibility permission.
        std::ptr::null_mut()
    });

    let mask: u64 = (1u64 << K_CG_EVENT_KEY_DOWN)
        | (1u64 << K_CG_EVENT_KEY_UP)
        | (1u64 << K_CG_EVENT_FLAGS_CHANGED);
    let monitor: *mut AnyObject = unsafe {
        msg_send![
            ns_event_cls,
            addLocalMonitorForEventsMatchingMask: mask,
            handler: &*block
        ]
    };
    if monitor.is_null() {
        return None;
    }
    Some((monitor, block))
}

struct EventTapThread {
    run_loop: usize,
    join_handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for EventTapThread {
    fn drop(&mut self) {
        if self.run_loop != 0 {
            unsafe {
                let rl = self.run_loop as CFRunLoopRef;
                CFRunLoopStop(rl);
                CFRunLoopWakeUp(rl);
            }
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
        if self.run_loop != 0 {
            unsafe {
                CFRelease(self.run_loop as *const c_void);
            }
            self.run_loop = 0;
        }
    }
}

/// macOS controller input attachment handling:
/// - In-process `NSEvent` local monitor capturing physical `keyCode`s, exact L/R modifiers, and
///   CapsLock without requiring Accessibility permission and bypassing local IME / menu shortcuts;
/// - Optional `CGEventTapCreate` on a dedicated background `CFRunLoop` thread for OS-reserved
///   shortcuts (`Cmd+Tab`, `Cmd+Space`, Mission Control) and
///   `CGAssociateMouseAndMouseCursorPosition(false)` relative pointer lock;
/// - Hardware cursor visibility sync.
pub struct MacOsInputAttachment {
    ns_view_isize: isize,
    bridge: Arc<StreamBridge>,
    kb: Arc<MacKeyboardState>,
    local_monitor: *mut AnyObject,
    _local_monitor_block: Option<RcBlock<dyn Fn(*mut AnyObject) -> *mut AnyObject>>,
    tap_thread: Option<EventTapThread>,
    pointer_disassociated: bool,
}

impl MacOsInputAttachment {
    pub fn attach(ns_view_isize: isize, bridge: Arc<StreamBridge>) -> Result<Self> {
        bridge.stream_hwnd.store(ns_view_isize, Ordering::Relaxed);
        suppress_view_ime(ns_view_isize);
        let kb = Arc::new(MacKeyboardState::new());

        let (local_monitor, local_monitor_block) =
            match install_local_key_monitor(Arc::clone(&bridge), Arc::clone(&kb)) {
                Some((m, b)) => {
                    bridge.native_keyboard_active.store(true, Ordering::Relaxed);
                    info!("macOS local physical keyboard monitor attached");
                    (m, Some(b))
                }
                None => {
                    bridge
                        .native_keyboard_active
                        .store(false, Ordering::Relaxed);
                    warn!("macOS NSEvent local monitor unavailable; falling back to GPUI key events");
                    (std::ptr::null_mut(), None)
                }
            };

        let mut att = Self {
            ns_view_isize,
            bridge,
            kb,
            local_monitor,
            _local_monitor_block: local_monitor_block,
            tap_thread: None,
            pointer_disassociated: false,
        };
        if !att.try_attach_event_tap() {
            warn!("macOS CGEventTapCreate returned null (grant Accessibility permission to intercept Cmd+Tab/Cmd+Space and lock pointer)");
        }
        if let Ok(mut g) = active_cursor_syncs().lock() {
            g.insert(ns_view_isize, Arc::clone(&att.bridge));
        }
        gpui::set_macos_arrow_cursor_resolver(Some(resolve_remote_cursor_for_gpui));
        notify_cursor_updated();
        Ok(att)
    }

    /// Attempt to attach the system-level `CGEventTap` on a dedicated background `CFRunLoop`
    /// thread so WindowServer event delivery never stalls behind GPUI/Metal main-thread work.
    pub fn try_attach_event_tap(&mut self) -> bool {
        if self.tap_thread.is_some() {
            return true;
        }
        let ctx = Arc::new(TapContext {
            bridge: Arc::clone(&self.bridge),
            kb: Arc::clone(&self.kb),
            tap_port: AtomicPtr::new(std::ptr::null_mut()),
        });
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Option<usize>>(1);
        let join_handle = match std::thread::Builder::new()
            .name("fluxdesk-macos-event-tap".to_string())
            .spawn(move || {
                let mask = (1u64 << K_CG_EVENT_KEY_DOWN)
                    | (1u64 << K_CG_EVENT_KEY_UP)
                    | (1u64 << K_CG_EVENT_MOUSE_MOVED)
                    | (1u64 << K_CG_EVENT_LEFT_MOUSE_DRAGGED)
                    | (1u64 << K_CG_EVENT_RIGHT_MOUSE_DRAGGED)
                    | (1u64 << K_CG_EVENT_OTHER_MOUSE_DRAGGED);
                let ctx_raw = Arc::into_raw(ctx);
                let tap_port = unsafe {
                    CGEventTapCreate(
                        K_CG_SESSION_EVENT_TAP,
                        K_CG_HEAD_INSERT_EVENT_TAP,
                        K_CG_EVENT_TAP_OPTION_DEFAULT,
                        mask,
                        macos_event_tap_cb,
                        ctx_raw as *mut c_void,
                    )
                };
                if tap_port.is_null() {
                    unsafe {
                        drop(Arc::from_raw(ctx_raw));
                    }
                    let _ = ready_tx.send(None);
                    return;
                }
                let run_loop_source =
                    unsafe { CFMachPortCreateRunLoopSource(std::ptr::null(), tap_port, 0) };
                if run_loop_source.is_null() {
                    unsafe {
                        CFMachPortInvalidate(tap_port);
                        CFRelease(tap_port);
                        drop(Arc::from_raw(ctx_raw));
                    }
                    let _ = ready_tx.send(None);
                    return;
                }
                unsafe {
                    (*ctx_raw).tap_port.store(tap_port, Ordering::Release);
                    let rl = CFRunLoopGetCurrent();
                    CFRetain(rl as *const c_void);
                    CFRunLoopAddSource(rl, run_loop_source, kCFRunLoopCommonModes);
                    CGEventTapEnable(tap_port, true);
                    let _ = ready_tx.send(Some(rl as usize));
                    CFRunLoopRun();
                    CGEventTapEnable(tap_port, false);
                    CFRunLoopRemoveSource(rl, run_loop_source, kCFRunLoopCommonModes);
                    CFRelease(run_loop_source);
                    CFMachPortInvalidate(tap_port);
                    CFRelease(tap_port);
                    drop(Arc::from_raw(ctx_raw));
                }
            }) {
            Ok(h) => h,
            Err(err) => {
                warn!("failed to spawn macOS CGEventTap thread: {err}");
                self.bridge
                    .accessibility_tap_active
                    .store(false, Ordering::Relaxed);
                return false;
            }
        };

        match ready_rx.recv() {
            Ok(Some(run_loop)) => {
                self.tap_thread = Some(EventTapThread {
                    run_loop,
                    join_handle: Some(join_handle),
                });
                self.bridge
                    .accessibility_tap_active
                    .store(true, Ordering::Relaxed);
                info!("macOS CGEventTap attached on dedicated thread for Cmd+Tab/Cmd+Space and relative mouse");
                true
            }
            _ => {
                let _ = join_handle.join();
                self.bridge
                    .accessibility_tap_active
                    .store(false, Ordering::Relaxed);
                false
            }
        }
    }

    pub fn clear_pressed_keys(&self) {
        self.kb.clear_all();
    }

    pub fn refresh_pointer_lock(&mut self) {
        let hwnd = self.bridge.stream_hwnd.load(Ordering::Relaxed);
        if is_stream_key_window(hwnd) {
            suppress_view_ime(hwnd);
        }
        // Never disassociate or hide cursor when CGEventTap is unavailable (no Accessibility
        // permission) or the stream window is inactive, otherwise relative deltas cannot be read
        // or the local pointer stays trapped after focus loss.
        let tap_ready = self.tap_thread.is_some();
        let active = self.bridge.window_active.load(Ordering::Relaxed);
        let should_lock = tap_ready && active && self.bridge.is_pointer_locked();
        if should_lock != self.pointer_disassociated {
            unsafe {
                let _ = CGAssociateMouseAndMouseCursorPosition(!should_lock);
                let main = CGMainDisplayID();
                if should_lock {
                    let _ = CGDisplayHideCursor(main);
                } else {
                    let _ = CGDisplayShowCursor(main);
                }
            }
            self.pointer_disassociated = should_lock;
        }
    }
}

impl Drop for MacOsInputAttachment {
    fn drop(&mut self) {
        let empty = if let Ok(mut g) = active_cursor_syncs().lock() {
            g.remove(&self.ns_view_isize);
            g.is_empty()
        } else {
            true
        };
        if empty {
            gpui::set_macos_arrow_cursor_resolver(None);
            if let Ok(mut c) = cursor_cache().lock() {
                c.clear();
            }
        }
        self.kb.clear_all();
        self.bridge.stream_hwnd.store(0, Ordering::Relaxed);
        self.bridge
            .accessibility_tap_active
            .store(false, Ordering::Relaxed);
        self.bridge
            .native_keyboard_active
            .store(false, Ordering::Relaxed);
        if !self.local_monitor.is_null() {
            if let Some(ns_event_cls) = AnyClass::get(c"NSEvent") {
                unsafe {
                    let _: () = msg_send![ns_event_cls, removeMonitor: self.local_monitor];
                }
            }
            self.local_monitor = std::ptr::null_mut();
        }
        self._local_monitor_block = None;

        if self.pointer_disassociated {
            unsafe {
                let _ = CGAssociateMouseAndMouseCursorPosition(true);
                let _ = CGDisplayShowCursor(CGMainDisplayID());
            }
            self.pointer_disassociated = false;
        }
        self.tap_thread = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_left_and_right_modifiers_independently() {
        let both_shifts =
            K_CG_EVENT_FLAG_SHIFT | NX_DEVICELSHIFTKEYMASK | NX_DEVICERSHIFTKEYMASK;
        assert_eq!(modifier_pressed_from_flags(0x38, both_shifts), Some((0xE1, true)));
        assert_eq!(modifier_pressed_from_flags(0x3C, both_shifts), Some((0xE5, true)));

        // Releasing left shift while right shift remains held.
        let right_only = K_CG_EVENT_FLAG_SHIFT | NX_DEVICERSHIFTKEYMASK;
        assert_eq!(modifier_pressed_from_flags(0x38, right_only), Some((0xE1, false)));
        assert_eq!(modifier_pressed_from_flags(0x3C, right_only), Some((0xE5, true)));

        // Fallback when synthetic event omits device-specific bit.
        assert_eq!(
            modifier_pressed_from_flags(0x37, K_CG_EVENT_FLAG_COMMAND),
            Some((0xE3, true))
        );
        assert_eq!(modifier_pressed_from_flags(0x37, 0), Some((0xE3, false)));
    }

    #[test]
    fn local_hotkey_detection_matches_fluxdesk_bindings() {
        let ctrl_shift = K_CG_EVENT_FLAG_CONTROL | K_CG_EVENT_FLAG_SHIFT;
        assert!(is_local_fluxdesk_hotkey(0x10, ctrl_shift, false)); // Ctrl+Shift+M
        assert!(is_local_fluxdesk_hotkey(0x09, ctrl_shift, false)); // Ctrl+Shift+F
        assert!(!is_local_fluxdesk_hotkey(0x10, ctrl_shift | K_CG_EVENT_FLAG_COMMAND, false));
        assert!(is_local_fluxdesk_hotkey(0x29, 0, true)); // Esc when panel open
        assert!(!is_local_fluxdesk_hotkey(0x29, 0, false)); // Esc forwarded when panel closed
    }

    #[test]
    fn event_tap_intercepts_ctrl_space_and_ctrl_digits() {
        assert!(should_intercept_macos_tap_key(0x31, 0x2C, K_CG_EVENT_FLAG_CONTROL)); // Ctrl+Space
        assert!(should_intercept_macos_tap_key(0x12, 0x1E, K_CG_EVENT_FLAG_CONTROL)); // Ctrl+1
        assert!(should_intercept_macos_tap_key(0x1D, 0x27, K_CG_EVENT_FLAG_CONTROL)); // Ctrl+0
        assert!(!should_intercept_macos_tap_key(0x31, 0x2C, 0)); // Plain Space goes to local monitor
        assert!(!should_intercept_macos_tap_key(0x00, 0x04, K_CG_EVENT_FLAG_CONTROL)); // Ctrl+A
    }

    #[test]
    fn logical_cursor_metrics_scale_by_host_dpi() {
        let shape = CursorShapeUpdate {
            shape_hash: 1,
            width: 48,
            height: 48,
            hotspot_x: 12,
            hotspot_y: 6,
            visible: true,
            rgba32: vec![0xFF; 48 * 48 * 4],
            system_cursor: Some(SystemCursorKind::Arrow),
            host_dpi_scale_pct: 150,
        };
        let (lw, lh, hx, hy) = compute_logical_cursor_metrics(&shape);
        assert!((lw - 32.0).abs() < 0.01);
        assert!((lh - 32.0).abs() < 0.01);
        assert!((hx - 8.0).abs() < 0.01);
        assert!((hy - 4.0).abs() < 0.01);
    }

    #[test]
    fn hid_bitmap_try_set_is_edge_triggered() {
        let bm = HidBitmap::new();
        assert!(bm.try_set(0xE3, true));
        assert!(!bm.try_set(0xE3, true));
        assert!(bm.contains(0xE3));
        assert!(bm.try_set(0xE3, false));
        assert!(!bm.try_set(0xE3, false));
        assert!(!bm.contains(0xE3));
    }

    #[test]
    fn active_modifier_hids_respects_left_right_and_generic_fallback() {
        let bm = HidBitmap::new();
        let rcmd_lshift = K_CG_EVENT_FLAG_COMMAND
            | NX_DEVICERCMDKEYMASK
            | K_CG_EVENT_FLAG_SHIFT
            | NX_DEVICELSHIFTKEYMASK;
        assert_eq!(active_modifier_hids_from_flags(rcmd_lshift, &bm), vec![0xE1, 0xE7]);

        // Synthetic flag without device mask falls back to left modifier only when neither side is held.
        assert_eq!(
            active_modifier_hids_from_flags(K_CG_EVENT_FLAG_COMMAND, &bm),
            vec![0xE3]
        );
        bm.set(0xE7, true);
        assert!(active_modifier_hids_from_flags(K_CG_EVENT_FLAG_COMMAND, &bm).is_empty());
    }
}
