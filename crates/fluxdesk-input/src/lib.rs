pub mod hid_map;
#[cfg(target_os = "macos")]
pub mod macos_input;
#[cfg(target_os = "windows")]
pub mod windows_input;

use std::time::{Duration, Instant};

use anyhow::Result;
use fluxdesk_proto::{InputEvent, OsKind};

/// Cross-platform modifier mapping preset between Windows and macOS hosts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeyMappingMode {
    /// Swaps Cmd and Ctrl when crossing macOS <-> Windows boundaries (Option/Alt share the same HID usage).
    #[default]
    OfficeIntuitive,
    /// Passes physical USB HID Usage IDs 1:1 without modifier translation.
    GameRawPassthrough,
}

/// Coalesces high-polling-rate (1000-8000 Hz) relative and absolute mouse motion within a
/// short tick window while flushing immediately before button, wheel, or keyboard events
/// so click positions remain strictly causally ordered.
#[derive(Debug)]
pub struct MouseCoalescer {
    interval: Duration,
    pending_rel_dx: i32,
    pending_rel_dy: i32,
    last_rel_flush: Instant,
    pending_abs: Option<(u32, u16, u16)>,
    last_abs_flush: Instant,
}

impl MouseCoalescer {
    pub fn new(interval: Duration) -> Self {
        let now = Instant::now();
        Self {
            interval,
            pending_rel_dx: 0,
            pending_rel_dy: 0,
            last_rel_flush: now,
            pending_abs: None,
            last_abs_flush: now,
        }
    }

    /// Push a relative delta; returns `Some(InputEvent::MouseMoveRel)` when the
    /// coalescing window has elapsed.
    pub fn push_relative(&mut self, dx: i32, dy: i32, now: Instant) -> Option<InputEvent> {
        self.pending_rel_dx = self.pending_rel_dx.saturating_add(dx);
        self.pending_rel_dy = self.pending_rel_dy.saturating_add(dy);
        if now.duration_since(self.last_rel_flush) >= self.interval {
            self.flush(now)
        } else {
            None
        }
    }

    /// Push an absolute pointer coordinate; retains the latest coordinate in the window
    /// and emits `Some(InputEvent::MouseMoveAbs)` once the coalescing interval elapses.
    pub fn push_absolute(
        &mut self,
        display_id: u32,
        x: u16,
        y: u16,
        now: Instant,
    ) -> Option<InputEvent> {
        self.pending_abs = Some((display_id, x, y));
        if now.duration_since(self.last_abs_flush) >= self.interval {
            self.flush_absolute(now)
        } else {
            None
        }
    }

    /// Immediately flush any accumulated relative movement (called before clicks/keys).
    pub fn flush(&mut self, now: Instant) -> Option<InputEvent> {
        if self.pending_rel_dx == 0 && self.pending_rel_dy == 0 {
            return None;
        }
        let ev = InputEvent::MouseMoveRel {
            dx: self.pending_rel_dx,
            dy: self.pending_rel_dy,
        };
        self.pending_rel_dx = 0;
        self.pending_rel_dy = 0;
        self.last_rel_flush = now;
        Some(ev)
    }

    /// Immediately flush any pending absolute cursor coordinate (called before clicks/keys).
    pub fn flush_absolute(&mut self, now: Instant) -> Option<InputEvent> {
        let (display_id, x, y) = self.pending_abs.take()?;
        self.last_abs_flush = now;
        Some(InputEvent::MouseMoveAbs { display_id, x, y })
    }
}

/// Platform input injection interface (`SendInput` on Windows, `CGEventPost` on macOS).
pub trait InputInjector: Send {
    fn inject(&mut self, event: &InputEvent) -> Result<()>;
    fn release_all(&mut self) -> Result<()>;
    fn set_mode(&mut self, mode: KeyMappingMode);
    fn set_active_display(&mut self, _display_id: Option<&str>) {}
}

pub fn create_default_injector(
    source_os: OsKind,
    mode: KeyMappingMode,
) -> Result<Box<dyn InputInjector>> {
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(windows_input::WindowsInputInjector::new(
            source_os, mode,
        )))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos_input::MacOsInputInjector::new(
            source_os, mode,
        )))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (source_os, mode);
        anyhow::bail!("native input injector not yet implemented on this OS")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalescer_merges_within_window_and_flushes_on_deadline() {
        let t0 = Instant::now();
        let mut c = MouseCoalescer::new(Duration::from_millis(3));
        assert!(c.push_relative(2, -1, t0 + Duration::from_millis(1)).is_none());
        assert!(c.push_relative(5, 4, t0 + Duration::from_millis(2)).is_none());
        let flushed = c
            .push_relative(1, 2, t0 + Duration::from_millis(4))
            .expect("should flush past interval");
        assert_eq!(flushed, InputEvent::MouseMoveRel { dx: 8, dy: 5 });
        assert!(c.flush(t0 + Duration::from_millis(4)).is_none());

        assert!(c.push_absolute(0, 100, 200, t0 + Duration::from_millis(1)).is_none());
        assert!(c.push_absolute(0, 300, 400, t0 + Duration::from_millis(2)).is_none());
        let abs = c
            .push_absolute(0, 500, 600, t0 + Duration::from_millis(4))
            .expect("should flush latest absolute pos");
        assert_eq!(
            abs,
            InputEvent::MouseMoveAbs {
                display_id: 0,
                x: 500,
                y: 600,
            }
        );
        assert!(c.flush_absolute(t0 + Duration::from_millis(4)).is_none());
    }
}
