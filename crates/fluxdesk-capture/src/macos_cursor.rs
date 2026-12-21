#![cfg(target_os = "macos")]

use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use objc2::encode::{Encode, Encoding, RefEncode};
use objc2::msg_send;
use objc2::rc::autoreleasepool;
use objc2::runtime::{AnyClass, AnyObject};

use crate::CapturedPointerShape;

const RTLD_DEFAULT: *mut c_void = (-2isize) as *mut c_void;
// kCGImageAlphaPremultipliedLast (1) | kCGBitmapByteOrder32Big (4 << 12 = 16384) -> RGBA8888
const K_CG_BITMAP_RGBA8888: u32 = 1 | (4 << 12);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CgPoint {
    x: f64,
    y: f64,
}

unsafe impl Encode for CgPoint {
    const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CgSize {
    width: f64,
    height: f64,
}

unsafe impl Encode for CgSize {
    const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CgRect {
    origin: CgPoint,
    size: CgSize,
}

unsafe impl Encode for CgRect {
    const ENCODING: Encoding =
        Encoding::Struct("CGRect", &[CgPoint::ENCODING, CgSize::ENCODING]);
}

unsafe impl RefEncode for CgRect {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Self::ENCODING);
}

#[repr(C)]
struct CgImage {
    _priv: [u8; 0],
}

unsafe impl RefEncode for CgImage {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("CGImage", &[]));
}

unsafe extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn pthread_main_np() -> i32;
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventCreate(source: *const c_void) -> *mut c_void;
    fn CGEventGetLocation(event: *const c_void) -> CgPoint;
    fn CGImageGetWidth(image: *const c_void) -> usize;
    fn CGImageGetHeight(image: *const c_void) -> usize;
    fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
    fn CGColorSpaceRelease(space: *mut c_void);
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: *mut c_void,
        bitmap_info: u32,
    ) -> *mut c_void;
    fn CGContextDrawImage(ctx: *mut c_void, rect: CgRect, image: *const c_void);
    fn CGContextRelease(ctx: *mut c_void);
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

type CgsCurrentCursorSeedFn = unsafe extern "C" fn() -> i32;
type CgCursorIsVisibleFn = unsafe extern "C" fn() -> bool;

fn load_cursor_seed_fn() -> Option<CgsCurrentCursorSeedFn> {
    static FN: OnceLock<Option<CgsCurrentCursorSeedFn>> = OnceLock::new();
    *FN.get_or_init(|| unsafe {
        let sym = dlsym(RTLD_DEFAULT, CStr::from_bytes_with_nul(b"CGSCurrentCursorSeed\0").unwrap().as_ptr());
        if sym.is_null() {
            None
        } else {
            Some(std::mem::transmute::<*mut c_void, CgsCurrentCursorSeedFn>(sym))
        }
    })
}

fn load_cursor_visible_fn() -> Option<CgCursorIsVisibleFn> {
    static FN: OnceLock<Option<CgCursorIsVisibleFn>> = OnceLock::new();
    *FN.get_or_init(|| unsafe {
        let sym = dlsym(RTLD_DEFAULT, CStr::from_bytes_with_nul(b"CGCursorIsVisible\0").unwrap().as_ptr());
        if sym.is_null() {
            None
        } else {
            Some(std::mem::transmute::<*mut c_void, CgCursorIsVisibleFn>(sym))
        }
    })
}

struct AsyncCursorSlot {
    in_flight: AtomicBool,
    latest: Mutex<Option<CapturedPointerShape>>,
}

extern "C" fn capture_cursor_on_main_thread(ctx: *mut c_void) {
    // SAFETY: pointer came from Arc::into_raw in schedule_main_thread_cursor_capture.
    let slot = unsafe { Arc::from_raw(ctx as *const AsyncCursorSlot) };
    if let Some(shape) = capture_system_cursor_rgba_main_thread() {
        if let Ok(mut guard) = slot.latest.lock() {
            *guard = Some(shape);
        }
    }
    slot.in_flight.store(false, Ordering::Release);
}

/// Tracks macOS system cursor shape and visibility changes via `CGSCurrentCursorSeed` and
/// `NSCursor.currentSystemCursor`, rasterizing changed cursors on the main thread to RGBA32
/// with 64-bit FNV-1a deduplication for 0 ms native cursor rendering on the client.
pub struct MacOsCursorTracker {
    last_seed: Option<i32>,
    last_visible: Option<bool>,
    last_hash: Option<u64>,
    last_shape: Option<CapturedPointerShape>,
    async_slot: Arc<AsyncCursorSlot>,
}

impl Default for MacOsCursorTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl MacOsCursorTracker {
    pub fn new() -> Self {
        Self {
            last_seed: None,
            last_visible: None,
            last_hash: None,
            last_shape: None,
            async_slot: Arc::new(AsyncCursorSlot {
                in_flight: AtomicBool::new(false),
                latest: Mutex::new(None),
            }),
        }
    }

    fn schedule_main_thread_cursor_capture(&self) {
        if self
            .async_slot
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let raw = Arc::into_raw(Arc::clone(&self.async_slot)) as *mut c_void;
            unsafe {
                dispatch_async_f(
                    &raw const _dispatch_main_q,
                    raw,
                    capture_cursor_on_main_thread,
                );
            }
        }
    }

    /// Poll system cursor position, visibility, and bitmap shape.
    /// Returns `(optional_new_shape, optional_position_xy_visible)`.
    pub fn poll(&mut self) -> (Option<CapturedPointerShape>, Option<(i32, i32, bool)>) {
        let visible = query_cursor_visible();
        let pos = query_cursor_position().map(|(x, y)| (x, y, visible));
        let seed = query_cursor_seed();

        let seed_unchanged = seed.is_some() && seed == self.last_seed;
        let vis_unchanged = self.last_visible == Some(visible);

        // Drain any asynchronously rasterized cursor from the main thread.
        if visible {
            let ready_shape = self
                .async_slot
                .latest
                .lock()
                .ok()
                .and_then(|mut g| g.take());
            if let Some(shape) = ready_shape {
                if self.last_hash != Some(shape.shape_hash) || !vis_unchanged {
                    self.last_seed = seed;
                    self.last_visible = Some(visible);
                    self.last_hash = Some(shape.shape_hash);
                    self.last_shape = Some(shape.clone());
                    return (Some(shape), pos);
                }
            }
        }

        if seed_unchanged && vis_unchanged {
            return (None, pos);
        }

        self.last_seed = seed;
        self.last_visible = Some(visible);

        if !visible {
            let hidden = if let Some(mut cached) = self.last_shape.clone() {
                cached.visible = false;
                cached
            } else {
                CapturedPointerShape {
                    shape_hash: 0,
                    width: 0,
                    height: 0,
                    hotspot_x: 0,
                    hotspot_y: 0,
                    visible: false,
                    rgba32: Vec::new(),
                    system_cursor: None,
                }
            };
            self.last_hash = Some(0);
            return (Some(hidden), pos);
        }

        if unsafe { pthread_main_np() } == 0 {
            self.schedule_main_thread_cursor_capture();
            return (None, pos);
        }

        let Some(shape) = capture_system_cursor_rgba_main_thread() else {
            return (None, pos);
        };

        if self.last_hash == Some(shape.shape_hash) && vis_unchanged {
            return (None, pos);
        }

        self.last_hash = Some(shape.shape_hash);
        self.last_shape = Some(shape.clone());
        (Some(shape), pos)
    }
}

fn query_cursor_seed() -> Option<i32> {
    load_cursor_seed_fn().map(|f| unsafe { f() })
}

fn query_cursor_visible() -> bool {
    load_cursor_visible_fn().map(|f| unsafe { f() }).unwrap_or(true)
}

fn query_cursor_position() -> Option<(i32, i32)> {
    unsafe {
        let ev = CGEventCreate(std::ptr::null());
        if ev.is_null() {
            return None;
        }
        let loc = CGEventGetLocation(ev);
        CFRelease(ev);
        Some((loc.x.round() as i32, loc.y.round() as i32))
    }
}

/// Capture the active macOS system cursor (`NSCursor.currentSystemCursor`) and rasterize it
/// to premultiplied RGBA32 with pixel-space hotspot and 64-bit FNV-1a hash.
/// Only invokes AppKit on the main thread to avoid background-thread AppKit crashes.
pub fn capture_system_cursor_rgba() -> Option<CapturedPointerShape> {
    if unsafe { pthread_main_np() } == 0 {
        return None;
    }
    capture_system_cursor_rgba_main_thread()
}

fn capture_system_cursor_rgba_main_thread() -> Option<CapturedPointerShape> {
    autoreleasepool(|_| {
        let cls = AnyClass::get(c"NSCursor")?;
        unsafe {
            let cursor: *mut AnyObject = msg_send![cls, currentSystemCursor];
            if cursor.is_null() {
                return None;
            }
            let image: *mut AnyObject = msg_send![cursor, image];
            if image.is_null() {
                return None;
            }
            let hot_spot: CgPoint = msg_send![cursor, hotSpot];
            let logical_size: CgSize = msg_send![image, size];

            let cg_img: *const CgImage = msg_send![
                image,
                CGImageForProposedRect: std::ptr::null_mut::<CgRect>(),
                context: std::ptr::null_mut::<AnyObject>(),
                hints: std::ptr::null_mut::<AnyObject>()
            ];
            if cg_img.is_null() {
                return None;
            }
            let cg_img = cg_img.cast::<c_void>();

            let width = CGImageGetWidth(cg_img);
            let height = CGImageGetHeight(cg_img);
            if width == 0 || height == 0 || width > 512 || height > 512 {
                return None;
            }

            let mut rgba32 = vec![0u8; width * height * 4];
            let color_space = CGColorSpaceCreateDeviceRGB();
            if color_space.is_null() {
                return None;
            }
            let ctx = CGBitmapContextCreate(
                rgba32.as_mut_ptr().cast(),
                width,
                height,
                8,
                width * 4,
                color_space,
                K_CG_BITMAP_RGBA8888,
            );
            if ctx.is_null() {
                CGColorSpaceRelease(color_space);
                return None;
            }

            let rect = CgRect {
                origin: CgPoint { x: 0.0, y: 0.0 },
                size: CgSize {
                    width: width as f64,
                    height: height as f64,
                },
            };
            CGContextDrawImage(ctx, rect, cg_img);
            CGContextRelease(ctx);
            CGColorSpaceRelease(color_space);

            let scale_x = if logical_size.width > 0.0 {
                width as f64 / logical_size.width
            } else {
                1.0
            };
            let scale_y = if logical_size.height > 0.0 {
                height as f64 / logical_size.height
            } else {
                1.0
            };
            let hotspot_x = (hot_spot.x * scale_x).round().clamp(0.0, width as f64) as i16;
            let hotspot_y = (hot_spot.y * scale_y).round().clamp(0.0, height as f64) as i16;

            let shape_hash = fnv1a_cursor_hash(
                width as u16,
                height as u16,
                hotspot_x,
                hotspot_y,
                true,
                &rgba32,
            );

            Some(CapturedPointerShape {
                shape_hash,
                width: width as u16,
                height: height as u16,
                hotspot_x,
                hotspot_y,
                visible: true,
                rgba32,
                system_cursor: None,
            })
        }
    })
}

fn fnv1a_cursor_hash(
    width: u16,
    height: u16,
    hotspot_x: i16,
    hotspot_y: i16,
    visible: bool,
    rgba: &[u8],
) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in width
        .to_le_bytes()
        .into_iter()
        .chain(height.to_le_bytes())
        .chain(hotspot_x.to_le_bytes())
        .chain(hotspot_y.to_le_bytes())
        .chain([u8::from(visible)])
    {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    for &b in rgba {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv1a_cursor_hash_is_deterministic_and_sensitive() {
        let a = fnv1a_cursor_hash(16, 16, 1, 2, true, &[1, 2, 3, 4]);
        let b = fnv1a_cursor_hash(16, 16, 1, 2, true, &[1, 2, 3, 4]);
        let c = fnv1a_cursor_hash(16, 16, 1, 3, true, &[1, 2, 3, 4]);
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn cursor_tracker_polls_without_panicking() {
        let mut tracker = MacOsCursorTracker::new();
        let (_shape, pos) = tracker.poll();
        assert!(pos.is_some());
    }
}
