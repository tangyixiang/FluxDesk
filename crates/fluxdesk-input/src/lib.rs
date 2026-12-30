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

/// Accumulates fractional scroll deltas (e.g. macOS trackpad pixel scrolls) without
/// losing sub-unit increments to per-event rounding, resetting stale residue on idle
/// pauses or direction reversals.
#[derive(Debug)]
pub struct ScrollCoalescer {
    idle_reset: Duration,
    min_step: i16,
    accum_x: f32,
    accum_y: f32,
    last_event_at: Option<Instant>,
}

impl ScrollCoalescer {
    pub fn new(idle_reset: Duration) -> Self {
        Self::with_min_step(idle_reset, 1)
    }

    pub fn with_min_step(idle_reset: Duration, min_step: i16) -> Self {
        Self {
            idle_reset,
            min_step: min_step.max(1),
            accum_x: 0.0,
            accum_y: 0.0,
            last_event_at: None,
        }
    }

    pub fn reset(&mut self) {
        self.accum_x = 0.0;
        self.accum_y = 0.0;
        self.last_event_at = None;
    }

    /// Push a floating-point wheel delta in Windows `WHEEL_DELTA` units (120 per line).
    /// Returns an `InputEvent::MouseWheel` as soon as at least 1 whole unit has accumulated,
    /// preserving the fractional remainder for subsequent events.
    pub fn push_delta(&mut self, dx: f32, dy: f32, now: Instant) -> Option<InputEvent> {
        if !dx.is_finite() || !dy.is_finite() {
            return None;
        }
        if self
            .last_event_at
            .is_some_and(|prev| now.saturating_duration_since(prev) >= self.idle_reset)
        {
            self.accum_x = 0.0;
            self.accum_y = 0.0;
        }
        if dx != 0.0 && self.accum_x != 0.0 && dx.signum() != self.accum_x.signum() {
            self.accum_x = 0.0;
        }
        if dy != 0.0 && self.accum_y != 0.0 && dy.signum() != self.accum_y.signum() {
            self.accum_y = 0.0;
        }
        self.accum_x += dx;
        self.accum_y += dy;
        self.last_event_at = Some(now);

        let raw_x = self
            .accum_x
            .trunc()
            .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        let raw_y = self
            .accum_y
            .trunc()
            .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        let out_x = if raw_x.abs() >= self.min_step { raw_x } else { 0 };
        let out_y = if raw_y.abs() >= self.min_step { raw_y } else { 0 };
        if out_x == 0 && out_y == 0 {
            return None;
        }
        self.accum_x -= f32::from(out_x);
        self.accum_y -= f32::from(out_y);
        Some(InputEvent::MouseWheel {
            dx: out_x,
            dy: out_y,
        })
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

    #[test]
    fn scroll_coalescer_preserves_fractional_deltas_and_resets_on_reversal_or_idle() {
        let t0 = Instant::now();
        let mut s = ScrollCoalescer::new(Duration::from_millis(150));
        assert!(s.push_delta(0.0, 0.4, t0).is_none());
        assert!(s.push_delta(0.0, 0.4, t0 + Duration::from_millis(8)).is_none());
        let ev = s
            .push_delta(0.0, 0.4, t0 + Duration::from_millis(16))
            .expect("accumulated 1.2 should emit 1");
        assert_eq!(ev, InputEvent::MouseWheel { dx: 0, dy: 1 });
        // Remaining 0.2 plus 0.8 emits another 1.
        let ev2 = s
            .push_delta(0.0, 0.85, t0 + Duration::from_millis(24))
            .expect("remaining 0.2 + 0.85 should emit 1");
        assert_eq!(ev2, InputEvent::MouseWheel { dx: 0, dy: 1 });
        // Direction reversal clears stale positive remainder.
        assert!(s.push_delta(0.0, -0.5, t0 + Duration::from_millis(32)).is_none());
        let ev3 = s
            .push_delta(0.0, -0.6, t0 + Duration::from_millis(40))
            .expect("negative deltas should accumulate");
        assert_eq!(ev3, InputEvent::MouseWheel { dx: 0, dy: -1 });
        // Idle timeout clears stale remainder.
        assert!(s.push_delta(0.0, -0.6, t0 + Duration::from_millis(50)).is_none());
        assert!(s.push_delta(0.0, -0.6, t0 + Duration::from_millis(250)).is_none());
    }
}
