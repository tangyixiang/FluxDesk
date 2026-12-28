#![cfg(target_os = "macos")]

use std::collections::HashSet;
use std::ffi::c_void;
use std::time::{Duration, Instant};

use anyhow::Result;
use fluxdesk_proto::{InputEvent, OsKind};

use crate::hid_map::{hid_usage_to_macos_keycode, translate_hid_usage};
use crate::{InputInjector, KeyMappingMode};

type CGEventRef = *mut c_void;
type CGEventSourceRef = *mut c_void;
type CGDirectDisplayID = u32;

const K_CG_HID_EVENT_TAP: u32 = 0;
const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE: i32 = 1;
const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;
const K_CG_EVENT_SCROLL_WHEEL: u32 = 22;

const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;
const K_CG_MOUSE_BUTTON_RIGHT: u32 = 1;
const K_CG_MOUSE_BUTTON_CENTER: u32 = 2;

const K_CG_SCROLL_EVENT_UNIT_PIXEL: u32 = 0;
const K_CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;
const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;

const MULTI_CLICK_MAX_INTERVAL: Duration = Duration::from_millis(500);
const MULTI_CLICK_MAX_DIST_SQ: f64 = 36.0; // 6px radius

const K_CG_EVENT_FLAG_SHIFT: u64 = 0x0002_0000;
const K_CG_EVENT_FLAG_CONTROL: u64 = 0x0004_0000;
const K_CG_EVENT_FLAG_ALTERNATE: u64 = 0x0008_0000;
const K_CG_EVENT_FLAG_COMMAND: u64 = 0x0010_0000;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGMainDisplayID() -> CGDirectDisplayID;
    fn CGGetActiveDisplayList(
        max_displays: u32,
        active_displays: *mut CGDirectDisplayID,
        display_count: *mut u32,
    ) -> i32;
    fn CGDisplayBounds(display: CGDirectDisplayID) -> CGRect;
    fn CGEventSourceCreate(state_id: i32) -> CGEventSourceRef;
    fn CGEventCreate(source: CGEventSourceRef) -> CGEventRef;
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGEventCreateKeyboardEvent(
        source: CGEventSourceRef,
        virtual_key: u16,
        key_down: bool,
    ) -> CGEventRef;
    fn CGEventCreateMouseEvent(
        source: CGEventSourceRef,
        mouse_type: u32,
        mouse_cursor_position: CGPoint,
        mouse_button: u32,
    ) -> CGEventRef;
    fn CGEventCreateScrollWheelEvent(
        source: CGEventSourceRef,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
    ) -> CGEventRef;
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    fn CGEventPost(tap: u32, event: CGEventRef);
}

/// Native macOS HID input injector built directly on `CGEventPost(kCGHIDEventTap)`.
/// Supports OfficeIntuitive (`Ctrl <-> Cmd`) and GameRawPassthrough (`1:1`) modes,
/// multi-display normalized absolute positioning, relative delta injection, and stuck-key cleanup.
pub struct MacOsInputInjector {
    source_os: OsKind,
    mode: KeyMappingMode,
    source: CGEventSourceRef,
    pressed_keys: HashSet<u16>,
    pressed_buttons: HashSet<u8>,
    last_pos: CGPoint,
    active_flags: u64,
    active_display_id: Option<CGDirectDisplayID>,
    last_click_at: Option<Instant>,
    last_click_button: Option<u8>,
    last_click_pos: CGPoint,
    click_count: i64,
}

unsafe impl Send for MacOsInputInjector {}

impl MacOsInputInjector {
    pub fn new(source_os: OsKind, mode: KeyMappingMode) -> Self {
        let source = unsafe { CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE) };
        let main_bounds = unsafe { CGDisplayBounds(CGMainDisplayID()) };
        let initial_pos = unsafe {
            let ev = CGEventCreate(std::ptr::null_mut());
            if !ev.is_null() {
                let loc = CGEventGetLocation(ev);
                CFRelease(ev);
                loc
            } else {
                CGPoint {
                    x: main_bounds.origin.x + main_bounds.size.width * 0.5,
                    y: main_bounds.origin.y + main_bounds.size.height * 0.5,
                }
            }
        };
        Self {
            source_os,
            mode,
            source,
            pressed_keys: HashSet::new(),
            pressed_buttons: HashSet::new(),
            last_pos: initial_pos,
            active_flags: 0,
            active_display_id: None,
            last_click_at: None,
            last_click_button: None,
            last_click_pos: CGPoint::default(),
            click_count: 0,
        }
    }

    fn display_bounds(&self, display_id: u32) -> CGRect {
        unsafe {
            if let Some(cg_id) = self.active_display_id {
                let bounds = CGDisplayBounds(cg_id);
                if bounds.size.width > 0.0 && bounds.size.height > 0.0 {
                    return bounds;
                }
            }
            let mut displays = [0u32; 16];
            let mut count = 0u32;
            if CGGetActiveDisplayList(16, displays.as_mut_ptr(), &mut count) == 0 && count > 0 {
                let idx = (display_id as usize).min((count - 1) as usize);
                return CGDisplayBounds(displays[idx]);
            }
            CGDisplayBounds(CGMainDisplayID())
        }
    }

    fn recompute_modifier_flags(&mut self) {
        self.active_flags = modifier_flags_from_pressed_keys(&self.pressed_keys);
    }

    fn next_click_state(&mut self, button: u8, pressed: bool, now: Instant) -> i64 {
        if pressed {
            let same_chain = self.last_click_button == Some(button)
                && self
                    .last_click_at
                    .is_some_and(|t| now.saturating_duration_since(t) <= MULTI_CLICK_MAX_INTERVAL)
                && {
                    let dx = self.last_pos.x - self.last_click_pos.x;
                    let dy = self.last_pos.y - self.last_click_pos.y;
                    (dx * dx + dy * dy) <= MULTI_CLICK_MAX_DIST_SQ
                };
            self.click_count = if same_chain {
                (self.click_count + 1).min(3)
            } else {
                1
            };
            self.last_click_at = Some(now);
            self.last_click_button = Some(button);
            self.last_click_pos = self.last_pos;
            self.click_count
        } else {
            self.click_count.max(1)
        }
    }

    fn post_key(&mut self, translated_hid: u16, pressed: bool) {
        self.recompute_modifier_flags();
        let Some(keycode) = hid_usage_to_macos_keycode(translated_hid) else {
            return;
        };
        unsafe {
            let ev = CGEventCreateKeyboardEvent(self.source, keycode, pressed);
            if !ev.is_null() {
                CGEventSetFlags(ev, self.active_flags);
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
    }

    fn drag_or_move_event_type(&self) -> (u32, u32) {
        if self.pressed_buttons.contains(&0) {
            (K_CG_EVENT_LEFT_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_LEFT)
        } else if self.pressed_buttons.contains(&1) {
            (K_CG_EVENT_RIGHT_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_RIGHT)
        } else if self.pressed_buttons.contains(&2) {
            (K_CG_EVENT_OTHER_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_CENTER)
        } else {
            (K_CG_EVENT_MOUSE_MOVED, K_CG_MOUSE_BUTTON_LEFT)
        }
    }

    fn move_abs_pos(&mut self, display_id: u32, x: u16, y: u16) {
        let bounds = self.display_bounds(display_id);
        let pt = CGPoint {
            x: bounds.origin.x + (f64::from(x) / 65535.0) * bounds.size.width,
            y: bounds.origin.y + (f64::from(y) / 65535.0) * bounds.size.height,
        };
        self.last_pos = pt;
        let (ev_type, btn) = self.drag_or_move_event_type();
        unsafe {
            let ev = CGEventCreateMouseEvent(self.source, ev_type, pt, btn);
            if !ev.is_null() {
                CGEventSetFlags(ev, self.active_flags);
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
    }

    fn post_mouse_button(&mut self, button: u8, pressed: bool) {
        if pressed {
            self.pressed_buttons.insert(button);
        } else {
            self.pressed_buttons.remove(&button);
        }
        let (ev_type, cg_btn) = match (button, pressed) {
            (0, true) => (K_CG_EVENT_LEFT_MOUSE_DOWN, K_CG_MOUSE_BUTTON_LEFT),
            (0, false) => (K_CG_EVENT_LEFT_MOUSE_UP, K_CG_MOUSE_BUTTON_LEFT),
            (1, true) => (K_CG_EVENT_RIGHT_MOUSE_DOWN, K_CG_MOUSE_BUTTON_RIGHT),
            (1, false) => (K_CG_EVENT_RIGHT_MOUSE_UP, K_CG_MOUSE_BUTTON_RIGHT),
            (_, true) => (K_CG_EVENT_OTHER_MOUSE_DOWN, u32::from(button)),
            (_, false) => (K_CG_EVENT_OTHER_MOUSE_UP, u32::from(button)),
        };
        let click_state = self.next_click_state(button, pressed, Instant::now());
        unsafe {
            let ev = CGEventCreateMouseEvent(self.source, ev_type, self.last_pos, cg_btn);
            if !ev.is_null() {
                CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_CLICK_STATE, click_state);
                CGEventSetFlags(ev, self.active_flags);
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
    }
}

impl Drop for MacOsInputInjector {
    fn drop(&mut self) {
        let _ = self.release_all();
        if !self.source.is_null() {
            unsafe {
                CFRelease(self.source);
            }
        }
    }
}

impl InputInjector for MacOsInputInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<()> {
        match *event {
            InputEvent::Key {
                hid_usage, pressed, ..
            } => {
                let mapped = translate_hid_usage(hid_usage, self.source_os, OsKind::MacOs, self.mode);
                if pressed {
                    self.pressed_keys.insert(mapped);
                } else {
                    self.pressed_keys.remove(&mapped);
                }
                self.post_key(mapped, pressed);
            }
            InputEvent::MouseMoveAbs { display_id, x, y } => {
                self.move_abs_pos(display_id, x, y);
            }
            InputEvent::MouseMoveRel { dx, dy } => {
                let bounds = self.display_bounds(0);
                self.last_pos.x = (self.last_pos.x + f64::from(dx))
                    .clamp(bounds.origin.x, bounds.origin.x + bounds.size.width - 1.0);
                self.last_pos.y = (self.last_pos.y + f64::from(dy))
                    .clamp(bounds.origin.y, bounds.origin.y + bounds.size.height - 1.0);
                let (ev_type, btn) = self.drag_or_move_event_type();
                unsafe {
                    let ev = CGEventCreateMouseEvent(self.source, ev_type, self.last_pos, btn);
                    if !ev.is_null() {
                        CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_DELTA_X, i64::from(dx));
                        CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_DELTA_Y, i64::from(dy));
                        CGEventSetFlags(ev, self.active_flags);
                        CGEventPost(K_CG_HID_EVENT_TAP, ev);
                        CFRelease(ev);
                    }
                }
            }
            InputEvent::MouseButton { button, pressed } => {
                self.post_mouse_button(button, pressed);
            }
            InputEvent::MouseButtonAbs {
                display_id,
                x,
                y,
                button,
                pressed,
            } => {
                self.move_abs_pos(display_id, x, y);
                self.post_mouse_button(button, pressed);
            }
            InputEvent::MouseWheel { dx, dy } => unsafe {
                // Convert Windows WHEEL_DELTA (120 per notch) to smooth macOS pixel scroll deltas,
                // preserving fine non-zero trackpad/wheel increments instead of truncating to 0.
                let mut px_y = (i32::from(dy) * 32) / 120;
                let mut px_x = (i32::from(dx) * 32) / 120;
                if dy != 0 && px_y == 0 {
                    px_y = i32::from(dy.signum());
                }
                if dx != 0 && px_x == 0 {
                    px_x = i32::from(dx.signum());
                }
                let ev = CGEventCreateScrollWheelEvent(
                    self.source,
                    K_CG_SCROLL_EVENT_UNIT_PIXEL,
                    2,
                    px_y,
                    px_x,
                );
                if !ev.is_null() {
                    CGEventSetFlags(ev, self.active_flags);
                    CGEventPost(K_CG_HID_EVENT_TAP, ev);
                    CFRelease(ev);
                }
            },
            InputEvent::KeyMappingModeChanged { game_mode } => {
                self.set_mode(if game_mode {
                    KeyMappingMode::GameRawPassthrough
                } else {
                    KeyMappingMode::OfficeIntuitive
                });
            }
            InputEvent::ReleaseAllKeys => {
                self.release_all()?;
            }
            InputEvent::PointerModeChanged { .. } => {}
        }
        Ok(())
    }

    fn release_all(&mut self) -> Result<()> {
        let keys: Vec<u16> = self.pressed_keys.drain().collect();
        for k in keys {
            self.post_key(k, false);
        }
        let btns: Vec<u8> = self.pressed_buttons.drain().collect();
        for b in btns {
            let _ = self.inject(&InputEvent::MouseButton {
                button: b,
                pressed: false,
            });
        }
        self.active_flags = 0;
        self.click_count = 0;
        self.last_click_at = None;
        self.last_click_button = None;
        Ok(())
    }

    fn set_mode(&mut self, mode: KeyMappingMode) {
        self.mode = mode;
    }

    fn set_active_display(&mut self, display_id: Option<&str>) {
        self.active_display_id = display_id.and_then(|s| s.trim().parse::<u32>().ok());
    }
}

fn modifier_flags_from_pressed_keys(pressed_keys: &HashSet<u16>) -> u64 {
    let mut flags = 0u64;
    if pressed_keys.contains(&0xE0) || pressed_keys.contains(&0xE4) {
        flags |= K_CG_EVENT_FLAG_CONTROL;
    }
    if pressed_keys.contains(&0xE1) || pressed_keys.contains(&0xE5) {
        flags |= K_CG_EVENT_FLAG_SHIFT;
    }
    if pressed_keys.contains(&0xE2) || pressed_keys.contains(&0xE6) {
        flags |= K_CG_EVENT_FLAG_ALTERNATE;
    }
    if pressed_keys.contains(&0xE3) || pressed_keys.contains(&0xE7) {
        flags |= K_CG_EVENT_FLAG_COMMAND;
    }
    flags
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_modifier_flag_when_sibling_modifier_remains_held() {
        let mut keys = HashSet::new();
        keys.insert(0xE1); // LShift
        keys.insert(0xE5); // RShift
        assert_eq!(modifier_flags_from_pressed_keys(&keys), K_CG_EVENT_FLAG_SHIFT);

        keys.remove(&0xE1); // Release LShift while RShift still down
        assert_eq!(modifier_flags_from_pressed_keys(&keys), K_CG_EVENT_FLAG_SHIFT);

        keys.remove(&0xE5);
        assert_eq!(modifier_flags_from_pressed_keys(&keys), 0);
    }

    #[test]
    fn tracks_double_and_triple_click_state() {
        let mut inj = MacOsInputInjector::new(OsKind::Windows, KeyMappingMode::OfficeIntuitive);
        inj.last_pos = CGPoint { x: 100.0, y: 200.0 };
        let t0 = Instant::now();
        assert_eq!(inj.next_click_state(0, true, t0), 1);
        assert_eq!(inj.next_click_state(0, false, t0 + Duration::from_millis(40)), 1);
        assert_eq!(inj.next_click_state(0, true, t0 + Duration::from_millis(120)), 2);
        assert_eq!(inj.next_click_state(0, false, t0 + Duration::from_millis(160)), 2);
        assert_eq!(inj.next_click_state(0, true, t0 + Duration::from_millis(240)), 3);
        // Moving far away resets click chain to 1.
        inj.last_pos = CGPoint { x: 140.0, y: 200.0 };
        assert_eq!(inj.next_click_state(0, true, t0 + Duration::from_millis(300)), 1);
    }
}
