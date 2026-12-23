#![cfg(target_os = "macos")]

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

use anyhow::Result;
use block2::RcBlock;
use fluxdesk_core::macos_keycode_to_hid_usage;
use fluxdesk_proto::InputEvent;
use objc2::msg_send;
use objc2::runtime::{AnyClass, AnyObject, Bool};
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
        if hid < 256 {
            let word = (hid / 64) as usize;
            let bit = 1u64 << (hid % 64);
            if active {
                self.words[word].fetch_or(bit, Ordering::Relaxed);
            } else {
                self.words[word].fetch_and(!bit, Ordering::Relaxed);
            }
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
        if kb.pressed_hids.contains(hid) != pressed {
            kb.pressed_hids.set(hid, pressed);
            bridge.flush_mouse_before_action();
            bridge.send_input(InputEvent::Key {
                hid_usage: hid,
                pressed,
                modifiers,
            });
        }
    }
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopCommonModes: *const c_void;
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: *const c_void);
    fn CFRunLoopRemoveSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: *const c_void);
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: CFMachPortRef,
        order: isize,
    ) -> CFMachPortSourceRefAlias;
    fn CFMachPortInvalidate(port: CFMachPortRef);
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
        && is_stream_key_window(ctx.bridge.stream_hwnd.load(Ordering::Relaxed))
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

/// macOS controller input attachment handling:
/// - In-process `NSEvent` local monitor capturing physical `keyCode`s, exact L/R modifiers, and
///   CapsLock without requiring Accessibility permission and bypassing local IME / menu shortcuts;
/// - Optional `CGEventTapCreate` for OS-reserved shortcuts (`Cmd+Tab`, `Cmd+Space`, Mission Control)
///   and `CGAssociateMouseAndMouseCursorPosition(false)` relative pointer lock;
/// - Hardware cursor visibility sync.
pub struct MacOsInputAttachment {
    bridge: Arc<StreamBridge>,
    kb: Arc<MacKeyboardState>,
    local_monitor: *mut AnyObject,
    _local_monitor_block: Option<RcBlock<dyn Fn(*mut AnyObject) -> *mut AnyObject>>,
    tap_port: CFMachPortRef,
    run_loop_source: CFRunLoopSourceRef,
    ctx_ptr: *mut TapContext,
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

        let ctx = Box::new(TapContext {
            bridge: Arc::clone(&bridge),
            kb: Arc::clone(&kb),
            tap_port: AtomicPtr::new(std::ptr::null_mut()),
        });
        let ctx_ptr = Box::into_raw(ctx);

        let mut att = Self {
            bridge,
            kb,
            local_monitor,
            _local_monitor_block: local_monitor_block,
            tap_port: std::ptr::null_mut(),
            run_loop_source: std::ptr::null_mut(),
            ctx_ptr,
            pointer_disassociated: false,
        };
        if !att.try_attach_event_tap() {
            warn!("macOS CGEventTapCreate returned null (grant Accessibility permission to intercept Cmd+Tab/Cmd+Space and lock pointer)");
        }
        Ok(att)
    }

    /// Attempt to attach the system-level `CGEventTap` if not already active (e.g. after the user
    /// grants Accessibility permission in System Settings without reconnecting the stream).
    pub fn try_attach_event_tap(&mut self) -> bool {
        if !self.tap_port.is_null() && !self.run_loop_source.is_null() {
            return true;
        }
        let mask = (1u64 << K_CG_EVENT_KEY_DOWN)
            | (1u64 << K_CG_EVENT_KEY_UP)
            | (1u64 << K_CG_EVENT_MOUSE_MOVED)
            | (1u64 << K_CG_EVENT_LEFT_MOUSE_DRAGGED)
            | (1u64 << K_CG_EVENT_RIGHT_MOUSE_DRAGGED)
            | (1u64 << K_CG_EVENT_OTHER_MOUSE_DRAGGED);
        let tap_port = unsafe {
            CGEventTapCreate(
                K_CG_SESSION_EVENT_TAP,
                K_CG_HEAD_INSERT_EVENT_TAP,
                K_CG_EVENT_TAP_OPTION_DEFAULT,
                mask,
                macos_event_tap_cb,
                self.ctx_ptr as *mut c_void,
            )
        };
        if tap_port.is_null() {
            self.bridge
                .accessibility_tap_active
                .store(false, Ordering::Relaxed);
            return false;
        }
        let run_loop_source =
            unsafe { CFMachPortCreateRunLoopSource(std::ptr::null(), tap_port, 0) };
        if run_loop_source.is_null() {
            unsafe {
                CFMachPortInvalidate(tap_port);
                CFRelease(tap_port);
            }
            self.bridge
                .accessibility_tap_active
                .store(false, Ordering::Relaxed);
            return false;
        }
        unsafe {
            (*self.ctx_ptr).tap_port.store(tap_port, Ordering::Release);
            CFRunLoopAddSource(
                CFRunLoopGetCurrent(),
                run_loop_source,
                kCFRunLoopCommonModes,
            );
            CGEventTapEnable(tap_port, true);
        }
        self.tap_port = tap_port;
        self.run_loop_source = run_loop_source;
        self.bridge
            .accessibility_tap_active
            .store(true, Ordering::Relaxed);
        info!("macOS CGEventTap attached for Cmd+Tab/Cmd+Space and relative mouse");
        true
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
        // permission), otherwise relative deltas cannot be read and the user's cursor freezes.
        let tap_ready = !self.tap_port.is_null() && !self.run_loop_source.is_null();
        let should_lock = tap_ready && self.bridge.is_pointer_locked();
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
        unsafe {
            if !self.tap_port.is_null() {
                CGEventTapEnable(self.tap_port, false);
                if !self.run_loop_source.is_null() {
                    CFRunLoopRemoveSource(
                        CFRunLoopGetCurrent(),
                        self.run_loop_source,
                        kCFRunLoopCommonModes,
                    );
                    CFRelease(self.run_loop_source);
                }
                CFMachPortInvalidate(self.tap_port);
                CFRelease(self.tap_port);
            }
            if !self.ctx_ptr.is_null() {
                drop(Box::from_raw(self.ctx_ptr));
            }
        }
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
}
