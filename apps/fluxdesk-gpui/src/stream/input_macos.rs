#![cfg(target_os = "macos")]

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Result;
use fluxdesk_proto::InputEvent;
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
const K_CG_EVENT_FLAG_COMMAND: u64 = 0x0010_0000;
const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;

// ANSI macOS keycodes for Tab (0x30) and Space (0x31)
const KVK_TAB: i64 = 0x30;
const KVK_SPACE: i64 = 0x31;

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

    if event_type == K_CG_EVENT_MOUSE_MOVED && ctx.bridge.is_pointer_locked() {
        if !ctx.bridge.cursor_over_overlay.load(Ordering::Relaxed) {
            let dx = unsafe { CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_X) as i32 };
            let dy = unsafe { CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_Y) as i32 };
            if dx != 0 || dy != 0 {
                ctx.bridge.push_relative_mouse(dx, dy);
            }
        }
        return event;
    }

    if (event_type == K_CG_EVENT_KEY_DOWN || event_type == K_CG_EVENT_KEY_UP)
        && ctx.bridge.intercept_shortcuts.load(Ordering::Relaxed)
    {
        let flags = unsafe { CGEventGetFlags(event) };
        let keycode = unsafe { CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) };
        if (flags & K_CG_EVENT_FLAG_COMMAND) != 0 && (keycode == KVK_TAB || keycode == KVK_SPACE) {
            let hid = if keycode == KVK_TAB { 0x2B } else { 0x2C };
            ctx.bridge.flush_mouse_before_action();
            ctx.bridge.send_input(InputEvent::Key {
                hid_usage: hid,
                pressed: event_type == K_CG_EVENT_KEY_DOWN,
                modifiers: 0x08, // Meta/Cmd mask
            });
            // Swallow Cmd+Tab / Cmd+Space locally so macOS host switcher does not steal focus.
            return std::ptr::null_mut();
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
        let ctx = Box::new(TapContext {
            bridge: Arc::clone(&bridge),
        });
        let ctx_ptr = Box::into_raw(ctx);

        let mask = (1u64 << K_CG_EVENT_KEY_DOWN)
            | (1u64 << K_CG_EVENT_KEY_UP)
            | (1u64 << K_CG_EVENT_MOUSE_MOVED);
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
            info!("macOS CGEventTap attached for Cmd+Tab/Cmd+Space and relative mouse");
        } else {
            warn!("macOS CGEventTapCreate returned null (grant Accessibility permission to intercept Cmd+Tab/Cmd+Space)");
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
        let should_lock =
            self.bridge.is_pointer_locked() && !self.bridge.cursor_over_overlay.load(Ordering::Relaxed);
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
