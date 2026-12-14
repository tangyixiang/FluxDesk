use std::time::{Duration, Instant};

/// Safety margin reserving 15% of link capacity for FEC, audio, and control streams.
pub const ABR_SAFETY_HEADROOM_RATIO: f32 = 0.85;

/// Three-tier Adaptive Bitrate decision following "smoothness over sharpness":
/// 1) adjust video bitrate -> 2) halve FPS (120 -> 60 -> 30) -> 3) step down resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbrDecision {
    pub bitrate_kbps: u32,
    pub fps: u16,
    pub resolution_scale_pct: u8,
}

/// Congestion signal produced by the Kalman inter-arrival delay-gradient filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BandwidthState {
    Normal,
    Overusing,
    Underusing,
}

/// 1D Kalman filter estimating one-way inter-arrival delay gradient (WebRTC GCC-style)
/// with an adaptive overuse threshold to catch EasyTier relay bufferbloat before packet loss.
#[derive(Debug)]
pub struct KalmanDelayFilter {
    /// Estimated delay gradient `m` in milliseconds per feedback interval.
    estimate_ms: f64,
    /// Estimate error covariance `P` (ms^2).
    error_cov: f64,
    /// Process noise `Q` (ms^2).
    process_noise: f64,
    /// Measurement noise variance `R` (ms^2), tracked dynamically.
    meas_noise: f64,
    /// Adaptive overuse threshold `gamma` in milliseconds.
    threshold_ms: f64,
    /// Consecutive overuse accumulator in milliseconds.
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
            threshold_ms: 4.5,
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

    /// Feed a new observed inter-arrival delay gradient sample (microseconds) and classify link state.
    pub fn update(&mut self, measured_gradient_us: f64, now: Instant) -> BandwidthState {
        let dt_ms = self
            .last_update
            .map(|prev| now.duration_since(prev).as_secs_f64() * 1000.0)
            .unwrap_or(200.0)
            .clamp(10.0, 1000.0);
        self.last_update = Some(now);

        let measured_ms = measured_gradient_us / 1000.0;

        // Predict step
        let pred_cov = self.error_cov + self.process_noise;
        let residual = measured_ms - self.estimate_ms;

        // Adapt measurement noise variance conservatively (clamped to prevent outlier lockup)
        let clamped_res = residual.clamp(-10.0, 10.0);
        self.meas_noise = (0.95 * self.meas_noise + 0.05 * clamped_res * clamped_res).clamp(0.5, 16.0);

        // Kalman gain & state update
        let k = pred_cov / (pred_cov + self.meas_noise);
        self.estimate_ms += k * residual;
        self.error_cov = (1.0 - k) * pred_cov;

        // Adapt threshold gamma slowly toward |estimate| (asymmetric GCC coefficients)
        let abs_est = self.estimate_ms.abs();
        let coeff = if abs_est < self.threshold_ms {
            0.004
        } else {
            0.015
        };
        let delta_thresh = coeff * (abs_est - self.threshold_ms) * (dt_ms / 100.0);
        self.threshold_ms = (self.threshold_ms + delta_thresh).clamp(3.0, 18.0);

        if self.estimate_ms > self.threshold_ms {
            self.overuse_ms += dt_ms;
            if self.overuse_ms >= 120.0 {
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
    current: AbrDecision,
    zero_loss_since: Option<Instant>,
    last_step_change: Instant,
    kalman: KalmanDelayFilter,
}

impl AbrController {
    pub fn new(initial_bitrate_kbps: u32, max_bitrate_kbps: u32, base_fps: u16) -> Self {
        let clamped_init = initial_bitrate_kbps.clamp(1_000, max_bitrate_kbps.max(1_000));
        Self {
            min_bitrate_kbps: 1_500,
            max_bitrate_kbps: max_bitrate_kbps.max(clamped_init),
            base_fps: base_fps.max(30),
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

    pub fn estimated_delay_gradient_us(&self) -> f64 {
        self.kalman.estimate_us()
    }

    /// Update bandwidth controller using observed loss rate `[0.0..1.0]` and
    /// one-way inter-arrival delay gradient in microseconds.
    pub fn on_feedback(&mut self, loss_rate: f32, delay_gradient_us: f64, now: Instant) -> AbrDecision {
        self.on_feedback_with_bandwidth(loss_rate, delay_gradient_us, None, now)
    }

    /// Update bandwidth controller with an optional measured link capacity (`kbps`),
    /// enforcing the 15% safety headroom for FEC, audio, and control plane traffic.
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
        let congested = loss_rate >= 0.015 || bw_state == BandwidthState::Overusing;

        if congested {
            self.zero_loss_since = None;
            let reduction = if loss_rate >= 0.08 {
                0.72
            } else if loss_rate >= 0.03 {
                0.82
            } else {
                0.88
            };
            let base = self.current.bitrate_kbps.min(headroom_cap);
            let next_kbps = ((base as f32) * reduction) as u32;
            self.current.bitrate_kbps = next_kbps.clamp(self.min_bitrate_kbps, headroom_cap);

            // Step down FPS / resolution smoothly when bitrate hits quality floor.
            let step_cooldown = if loss_rate >= 0.08 {
                Duration::from_millis(600)
            } else {
                Duration::from_secs(2)
            };
            if self.current.bitrate_kbps <= self.min_bitrate_kbps + 1_500
                && now.duration_since(self.last_step_change) >= step_cooldown
            {
                if self.current.fps > 30 {
                    self.current.fps = (self.current.fps / 2).max(30);
                    self.last_step_change = now;
                } else if loss_rate >= 0.015 && self.current.resolution_scale_pct > 50 {
                    self.current.resolution_scale_pct =
                        self.current.resolution_scale_pct.saturating_sub(25).max(50);
                    self.last_step_change = now;
                }
            }
            return self.current;
        }

        if self.current.bitrate_kbps > headroom_cap {
            self.current.bitrate_kbps = headroom_cap;
        }

        if loss_rate < 0.002 && bw_state != BandwidthState::Overusing && self.kalman.estimate_us() < 1_800.0 {
            let start = *self.zero_loss_since.get_or_insert(now);
            if now.duration_since(start) >= Duration::from_millis(1_500) {
                // Smoothly probe upward by +10% (within 8-15% spec) while keeping 5s hysteresis on FPS/res upgrades.
                let next_kbps = ((self.current.bitrate_kbps as f32) * 1.10) as u32;
                self.current.bitrate_kbps = next_kbps.min(headroom_cap);
                self.zero_loss_since = Some(now);

                if now.duration_since(self.last_step_change) >= Duration::from_secs(5) {
                    if self.current.resolution_scale_pct < 100 {
                        self.current.resolution_scale_pct =
                            (self.current.resolution_scale_pct + 25).min(100);
                        self.last_step_change = now;
                    } else if self.current.fps < self.base_fps {
                        self.current.fps = (self.current.fps * 2).min(self.base_fps);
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
    fn kalman_detects_bufferbloat_before_packet_loss() {
        let t0 = Instant::now();
        let mut abr = AbrController::new(25_000, 40_000, 60);
        // Zero packet loss, but rising one-way delay gradient (+12 ms/interval) from relay queue buildup
        let mut decision = abr.current();
        for step in 1..=6 {
            decision = abr.on_feedback(0.0, 12_000.0, t0 + Duration::from_millis(step * 200));
        }
        assert!(
            decision.bitrate_kbps < 25_000,
            "Kalman BWE must reduce bitrate before packet loss occurs, got {}",
            decision.bitrate_kbps
        );
    }

    #[test]
    fn ten_percent_loss_completes_smooth_downgrade_within_two_seconds() {
        let t0 = Instant::now();
        let mut abr = AbrController::new(20_000, 40_000, 60);
        let mut decision = abr.current();
        // 10 ticks at 200 ms = 2.0 seconds under 10% packet loss
        for tick in 1..=10 {
            decision = abr.on_feedback(0.10, 8_000.0, t0 + Duration::from_millis(tick * 200));
        }
        assert!(decision.bitrate_kbps <= 3_000, "bitrate should drop near floor: {}", decision.bitrate_kbps);
        assert_eq!(decision.fps, 30, "FPS should step down from 60 to 30 within 2s");
    }

    #[test]
    fn abr_backs_off_on_congestion_and_recovers_after_stable_window_with_hysteresis() {
        let t0 = Instant::now();
        let mut abr = AbrController::new(20_000, 40_000, 60);
        let down = abr.on_feedback(0.05, 8_000.0, t0 + Duration::from_millis(200));
        assert!(down.bitrate_kbps < 20_000);

        // Clean window settles Kalman delay gradient and triggers gradual ramp-up after 1.5s
        let mut up = down;
        for step in 1..=20 {
            up = abr.on_feedback(0.0, 0.0, t0 + Duration::from_millis(400 + step * 300));
        }
        assert!(up.bitrate_kbps > down.bitrate_kbps);
    }

    #[test]
    fn zero_loss_delay_jitter_does_not_downscale_resolution() {
        let t0 = Instant::now();
        let mut abr = AbrController::new(25_000, 40_000, 60);
        let mut decision = abr.current();
        for step in 1..=30 {
            decision = abr.on_feedback(0.0, 12_000.0, t0 + Duration::from_millis(step * 200));
        }
        assert_eq!(decision.resolution_scale_pct, 100);
    }
}
