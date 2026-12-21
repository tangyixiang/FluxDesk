#![cfg(target_os = "macos")]

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Result;
use fluxdesk_core::macos_keycode_to_hid_usage;
use fluxdesk_proto::InputEvent;
use objc2::msg_send;
use objc2::runtime::{AnyObject, Bool};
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
const K_CG_EVENT_KEY_DOWN: u32 = 10;
const K_CG_EVENT_KEY_UP: u32 = 11;
const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;
const K_CG_EVENT_FLAG_SHIFT: u64 = 0x0002_0000;
const K_CG_EVENT_FLAG_CONTROL: u64 = 0x0004_0000;
const K_CG_EVENT_FLAG_ALTERNATE: u64 = 0x0008_0000;
const K_CG_EVENT_FLAG_COMMAND: u64 = 0x0010_0000;
const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;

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

fn is_macos_function_key(keycode: i64) -> bool {
    matches!(
        keycode,
        0x7A | 0x78 | 0x63 | 0x76 | 0x60 | 0x61 | 0x62 | 0x64 | 0x65 | 0x6D | 0x67 | 0x6F
    )
}

fn is_macos_arrow_key(keycode: i64) -> bool {
    matches!(keycode, 0x7B..=0x7E)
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
    ) -> CFRunLoopSourceRef;
    fn CFMachPortInvalidate(port: CFMachPortRef);
    fn CFRelease(cf: *const c_void);
}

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
}

extern "C" fn macos_event_tap_cb(
    _proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef {
    if user_info.is_null() || event.is_null() {
        return event;
    }
    let ctx = unsafe { &*(user_info as *const TapContext) };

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
        let keycode = unsafe { CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) };
        let cmd_down = (flags & K_CG_EVENT_FLAG_COMMAND) != 0;
        let ctrl_arrow = (flags & K_CG_EVENT_FLAG_CONTROL) != 0 && is_macos_arrow_key(keycode);
        let fn_key = is_macos_function_key(keycode);
        if cmd_down || ctrl_arrow || fn_key {
            if let Ok(kc_u16) = u16::try_from(keycode) {
                if let Some(hid) = macos_keycode_to_hid_usage(kc_u16) {
                    ctx.bridge.flush_mouse_before_action();
                    ctx.bridge.send_input(InputEvent::Key {
                        hid_usage: hid,
                        pressed: event_type == K_CG_EVENT_KEY_DOWN,
                        modifiers: cg_flags_to_modifiers(flags),
                    });
                    // Swallow macOS host system shortcuts while stream window is key window.
                    return std::ptr::null_mut();
                }
            }
        }
    }

    event
}

/// macOS controller input attachment handling:
/// - `CGAssociateMouseAndMouseCursorPosition(false)` relative pointer lock;
/// - `CGEventTapCreate` full shortcut interception (`Cmd+Tab`, `Cmd+Space`);
/// - Hardware cursor visibility sync.
pub struct MacOsInputAttachment {
    bridge: Arc<StreamBridge>,
    tap_port: CFMachPortRef,
    run_loop_source: CFRunLoopSourceRef,
    ctx_ptr: *mut TapContext,
    pointer_disassociated: bool,
}

impl MacOsInputAttachment {
    pub fn attach(ns_view_isize: isize, bridge: Arc<StreamBridge>) -> Result<Self> {
        bridge.stream_hwnd.store(ns_view_isize, Ordering::Relaxed);
        suppress_view_ime(ns_view_isize);
        let ctx = Box::new(TapContext {
            bridge: Arc::clone(&bridge),
        });
        let ctx_ptr = Box::into_raw(ctx);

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
                ctx_ptr as *mut c_void,
            )
        };

        let mut run_loop_source = std::ptr::null_mut();
        if !tap_port.is_null() {
            unsafe {
                run_loop_source = CFMachPortCreateRunLoopSource(std::ptr::null(), tap_port, 0);
                if !run_loop_source.is_null() {
                    CFRunLoopAddSource(CFRunLoopGetCurrent(), run_loop_source, kCFRunLoopCommonModes);
                    CGEventTapEnable(tap_port, true);
                }
            }
            bridge
                .accessibility_tap_active
                .store(!run_loop_source.is_null(), Ordering::Relaxed);
            info!("macOS CGEventTap attached for Cmd+Tab/Cmd+Space and relative mouse");
        } else {
            bridge
                .accessibility_tap_active
                .store(false, Ordering::Relaxed);
            warn!("macOS CGEventTapCreate returned null (grant Accessibility permission to intercept Cmd+Tab/Cmd+Space and lock pointer)");
        }

        Ok(Self {
            bridge,
            tap_port,
            run_loop_source,
            ctx_ptr,
            pointer_disassociated: false,
        })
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
        self.bridge.stream_hwnd.store(0, Ordering::Relaxed);
        self.bridge
            .accessibility_tap_active
            .store(false, Ordering::Relaxed);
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
