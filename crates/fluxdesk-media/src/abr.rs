use std::time::{Duration, Instant};

/// Safety margin reserving 15% of link capacity for FEC, audio, and control traffic.
pub const ABR_SAFETY_HEADROOM_RATIO: f32 = 0.85;

/// Compute sharpness-preserving minimum bitrate floor for desktop text legibility on LAN.
pub fn min_bitrate_for_resolution(width: u32, height: u32) -> u32 {
    let pixels = u64::from(width) * u64::from(height);
    if pixels >= 3840 * 2160 {
        10_000
    } else if pixels >= 2560 * 1440 {
        6_000
    } else {
        4_000
    }
}

/// Compute minimum ABR bitrate floor taking route type into account.
/// LAN keeps high text-legibility floors; WAN/P2P/Relay allows deeper backoff
/// so congested mobile or relay links stay smooth instead of stalling.
pub fn min_bitrate_for_route(width: u32, height: u32, is_lan_direct: bool) -> u32 {
    if is_lan_direct {
        return min_bitrate_for_resolution(width, height);
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels >= 3840 * 2160 {
        6_000
    } else if pixels >= 2560 * 1440 {
        4_000
    } else {
        2_000
    }
}

/// Adaptive Bitrate decision following "sharpness + smoothness without resolution thrashing":
/// 1) adjust video bitrate above text-legibility floor -> 2) step down FPS (60 -> 45 -> 30)
/// -> 3) only scale resolution if explicitly enabled under sustained severe collapse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbrDecision {
    pub bitrate_kbps: u32,
    pub fps: u16,
    pub resolution_scale_pct: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BandwidthState {
    Normal,
    Overusing,
    Underusing,
}

#[derive(Debug)]
pub struct KalmanDelayFilter {
    estimate_ms: f64,
    error_cov: f64,
    process_noise: f64,
    meas_noise: f64,
    threshold_ms: f64,
    overuse_ms: f64,
    last_update: Option<Instant>,
}

impl KalmanDelayFilter {
    pub fn new() -> Self {
        Self {
            estimate_ms: 0.0,
            error_cov: 1.0,
            process_noise: 0.15,
            meas_noise: 2.0,
            threshold_ms: 5.5,
            overuse_ms: 0.0,
            last_update: None,
        }
    }

    pub fn estimate_us(&self) -> f64 {
        self.estimate_ms * 1000.0
    }

    pub fn threshold_us(&self) -> f64 {
        self.threshold_ms * 1000.0
    }

    pub fn update(&mut self, measured_gradient_us: f64, now: Instant) -> BandwidthState {
        let dt_ms = self
            .last_update
            .map(|prev| now.duration_since(prev).as_secs_f64() * 1000.0)
            .unwrap_or(200.0)
            .clamp(10.0, 1000.0);
        self.last_update = Some(now);

        let measured_ms = measured_gradient_us / 1000.0;
        let pred_cov = self.error_cov + self.process_noise;
        let residual = measured_ms - self.estimate_ms;
        let clamped_res = residual.clamp(-10.0, 10.0);
        self.meas_noise = (0.95 * self.meas_noise + 0.05 * clamped_res * clamped_res).clamp(0.5, 16.0);

        let k = pred_cov / (pred_cov + self.meas_noise);
        self.estimate_ms += k * residual;
        self.error_cov = (1.0 - k) * pred_cov;

        let abs_est = self.estimate_ms.abs();
        let coeff = if abs_est < self.threshold_ms {
            0.004
        } else {
            0.015
        };
        let delta_thresh = coeff * (abs_est - self.threshold_ms) * (dt_ms / 100.0);
        self.threshold_ms = (self.threshold_ms + delta_thresh).clamp(3.5, 20.0);

        if self.estimate_ms > self.threshold_ms {
            self.overuse_ms += dt_ms;
            if self.overuse_ms >= 150.0 {
                BandwidthState::Overusing
            } else {
                BandwidthState::Normal
            }
        } else if self.estimate_ms < -self.threshold_ms {
            self.overuse_ms = 0.0;
            BandwidthState::Underusing
        } else {
            self.overuse_ms = 0.0;
            BandwidthState::Normal
        }
    }
}

impl Default for KalmanDelayFilter {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
pub struct AbrController {
    min_bitrate_kbps: u32,
    max_bitrate_kbps: u32,
    base_fps: u16,
    allow_resolution_downscale: bool,
    current: AbrDecision,
    zero_loss_since: Option<Instant>,
    last_step_change: Instant,
    kalman: KalmanDelayFilter,
}

impl AbrController {
    pub fn new(initial_bitrate_kbps: u32, max_bitrate_kbps: u32, base_fps: u16) -> Self {
        Self::with_floor(initial_bitrate_kbps, max_bitrate_kbps, base_fps, 4_000, false)
    }

    pub fn with_floor(
        initial_bitrate_kbps: u32,
        max_bitrate_kbps: u32,
        base_fps: u16,
        min_bitrate_kbps: u32,
        allow_resolution_downscale: bool,
    ) -> Self {
        let floor = min_bitrate_kbps.clamp(1_500, max_bitrate_kbps.max(1_500));
        let max_cap = max_bitrate_kbps.max(floor);
        let clamped_init = initial_bitrate_kbps.clamp(floor, max_cap);
        Self {
            min_bitrate_kbps: floor,
            max_bitrate_kbps: max_cap,
            base_fps: base_fps.max(30),
            allow_resolution_downscale,
            current: AbrDecision {
                bitrate_kbps: clamped_init,
                fps: base_fps.max(30),
                resolution_scale_pct: 100,
            },
            zero_loss_since: None,
            last_step_change: Instant::now() - Duration::from_secs(10),
            kalman: KalmanDelayFilter::new(),
        }
    }

    pub fn current(&self) -> AbrDecision {
        self.current
    }

    pub fn max_bitrate_kbps(&self) -> u32 {
        self.max_bitrate_kbps
    }

    pub fn set_max_bitrate_kbps(&mut self, max_kbps: u32) {
        self.max_bitrate_kbps = max_kbps.max(self.min_bitrate_kbps);
        if self.current.bitrate_kbps > self.max_bitrate_kbps {
            self.current.bitrate_kbps = self.max_bitrate_kbps;
        }
    }

    pub fn estimated_delay_gradient_us(&self) -> f64 {
        self.kalman.estimate_us()
    }

    pub fn on_feedback(&mut self, loss_rate: f32, delay_gradient_us: f64, now: Instant) -> AbrDecision {
        self.on_feedback_with_bandwidth(loss_rate, delay_gradient_us, None, now)
    }

    pub fn on_feedback_with_bandwidth(
        &mut self,
        loss_rate: f32,
        delay_gradient_us: f64,
        estimated_link_kbps: Option<u32>,
        now: Instant,
    ) -> AbrDecision {
        let headroom_cap = estimated_link_kbps
            .filter(|&bw| bw > 0)
            .map(|bw| ((bw as f32) * ABR_SAFETY_HEADROOM_RATIO) as u32)
            .map(|cap| cap.clamp(self.min_bitrate_kbps, self.max_bitrate_kbps))
            .unwrap_or(self.max_bitrate_kbps);

        let bw_state = self.kalman.update(delay_gradient_us, now);
        // Treat mild isolated packet loss (< 4% with stable queueing delay) as recoverable by
        // FEC + fast selective NACK rather than slashing bitrate/FPS on every transient drop.
        let congested = loss_rate >= 0.04 || bw_state == BandwidthState::Overusing;

        if congested {
            self.zero_loss_since = None;
            let reduction = if loss_rate >= 0.10 {
                0.78
            } else if loss_rate >= 0.06 {
                0.86
            } else {
                0.92
            };
            let base = self.current.bitrate_kbps.min(headroom_cap);
            let next_kbps = ((base as f32) * reduction) as u32;
            self.current.bitrate_kbps = next_kbps.clamp(self.min_bitrate_kbps, headroom_cap);

            let step_cooldown = Duration::from_secs(2);
            if self.current.bitrate_kbps <= self.min_bitrate_kbps + 1_500
                && now.duration_since(self.last_step_change) >= step_cooldown
            {
                if self.current.fps > 45 {
                    self.current.fps = 45;
                    self.last_step_change = now;
                } else if self.current.fps > 30 {
                    self.current.fps = 30;
                    self.last_step_change = now;
                } else if self.allow_resolution_downscale
                    && loss_rate >= 0.12
                    && self.current.resolution_scale_pct > 75
                {
                    self.current.resolution_scale_pct = 75;
                    self.last_step_change = now;
                }
            }
            return self.current;
        }

        if self.current.bitrate_kbps > headroom_cap {
            self.current.bitrate_kbps = headroom_cap;
        }

        if loss_rate < 0.01 && bw_state != BandwidthState::Overusing && self.kalman.estimate_us() < 3_500.0 {
            let start = *self.zero_loss_since.get_or_insert(now);
            if now.duration_since(start) >= Duration::from_millis(600) {
                let next_kbps = ((self.current.bitrate_kbps as f32) * 1.15) as u32;
                self.current.bitrate_kbps = next_kbps.min(headroom_cap);
                self.zero_loss_since = Some(now);

                if now.duration_since(self.last_step_change) >= Duration::from_millis(1_500) {
                    if self.current.resolution_scale_pct < 100 {
                        self.current.resolution_scale_pct = 100;
                        self.last_step_change = now;
                    } else if self.current.fps < self.base_fps {
                        self.current.fps = if self.current.fps < 45 {
                            45.min(self.base_fps)
                        } else if self.current.fps < 60 {
                            60.min(self.base_fps)
                        } else {
                            self.base_fps
                        };
                        self.last_step_change = now;
                    }
                }
            }
        } else {
            self.zero_loss_since = None;
        }

        self.current
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_abr_never_downscales_resolution_and_preserves_text_floor() {
        let t0 = Instant::now();
        let mut abr = AbrController::with_floor(25_000, 40_000, 60, 6_000, false);
        let mut decision = abr.current();
        for step in 1..=30 {
            decision = abr.on_feedback(0.10, 12_000.0, t0 + Duration::from_millis(step * 300));
        }
        assert_eq!(decision.resolution_scale_pct, 100);
        assert!(decision.bitrate_kbps >= 6_000);
        assert_eq!(decision.fps, 30);
    }

    #[test]
    fn mild_isolated_loss_preserves_fps_and_bitrate_and_recovers_quickly() {
        let t0 = Instant::now();
        let mut abr = AbrController::with_floor(24_000, 40_000, 120, 6_000, false);
        // 2.5% isolated loss with zero delay inflation should not slash bitrate or FPS.
        let mut decision = abr.current();
        for step in 1..=5 {
            decision = abr.on_feedback(0.025, 0.0, t0 + Duration::from_millis(step * 200));
        }
        assert_eq!(decision.bitrate_kbps, 24_000);
        assert_eq!(decision.fps, 120);

        // After real congestion drops FPS, clean feedback recovers FPS back to 120 rapidly.
        let mut t = t0 + Duration::from_secs(2);
        for _ in 0..25 {
            t += Duration::from_millis(300);
            decision = abr.on_feedback(0.10, 15_000.0, t);
        }
        assert!(decision.fps < 120);

        for _ in 0..32 {
            t += Duration::from_millis(400);
            decision = abr.on_feedback(0.0, 0.0, t);
        }
        assert_eq!(decision.fps, 120);
        assert!(decision.bitrate_kbps >= 20_000);
    }
}
