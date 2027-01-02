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
    soft_ceiling_kbps: Option<u32>,
    congestion_hold_until: Option<Instant>,
    last_probe_at: Option<Instant>,
    last_backoff_at: Option<Instant>,
    in_congestion_episode: bool,
    consecutive_congested_ticks: u8,
    congestion_started_at: Option<Instant>,
    pre_burst_bitrate_kbps: Option<u32>,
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
            soft_ceiling_kbps: None,
            congestion_hold_until: None,
            last_probe_at: None,
            last_backoff_at: None,
            in_congestion_episode: false,
            consecutive_congested_ticks: 0,
            congestion_started_at: None,
            pre_burst_bitrate_kbps: None,
            kalman: KalmanDelayFilter::new(),
        }
    }

    pub fn current(&self) -> AbrDecision {
        self.current
    }

    pub fn max_bitrate_kbps(&self) -> u32 {
        self.max_bitrate_kbps
    }

    pub fn soft_ceiling_kbps(&self) -> Option<u32> {
        self.soft_ceiling_kbps
    }

    pub fn set_max_bitrate_kbps(&mut self, max_kbps: u32) {
        let prev_max = self.max_bitrate_kbps;
        self.max_bitrate_kbps = max_kbps.max(self.min_bitrate_kbps);
        if self.max_bitrate_kbps > prev_max {
            self.soft_ceiling_kbps = None;
            self.congestion_hold_until = None;
        }
        if self.current.bitrate_kbps > self.max_bitrate_kbps {
            self.current.bitrate_kbps = self.max_bitrate_kbps;
        }
    }

    /// Clear congestion memory learned on a constrained path (e.g. EasyTier Relay) and restore
    /// live bitrate and floor when the transport hot-upgrades to direct UDP P2P/LAN.
    pub fn on_path_upgraded(&mut self, target_kbps: u32, min_bitrate_kbps: u32) {
        self.min_bitrate_kbps = min_bitrate_kbps.clamp(1_500, self.max_bitrate_kbps);
        self.soft_ceiling_kbps = None;
        self.congestion_hold_until = None;
        self.last_probe_at = None;
        self.last_backoff_at = None;
        self.zero_loss_since = None;
        self.in_congestion_episode = false;
        self.consecutive_congested_ticks = 0;
        self.congestion_started_at = None;
        self.pre_burst_bitrate_kbps = None;
        self.current.bitrate_kbps = target_kbps.clamp(self.min_bitrate_kbps, self.max_bitrate_kbps);
        self.current.fps = self.base_fps;
        self.current.resolution_scale_pct = 100;
    }

    /// Synchronize ABR state after an external congestion backoff (such as a WAN PLI storm)
    /// and anchor a soft ceiling so ABR does not immediately ramp back into the same uplink wall.
    pub fn force_backoff_bitrate(&mut self, target_kbps: u32, now: Instant) {
        let clamped = target_kbps.clamp(self.min_bitrate_kbps, self.max_bitrate_kbps);
        self.current.bitrate_kbps = clamped;
        self.soft_ceiling_kbps = Some(
            self.soft_ceiling_kbps
                .map_or(clamped, |prev| prev.min(clamped)),
        );
        self.congestion_hold_until = Some(now + Duration::from_secs(6));
        self.last_probe_at = Some(now);
        self.last_backoff_at = Some(now);
        self.zero_loss_since = None;
        self.in_congestion_episode = true;
        self.consecutive_congested_ticks = 3;
        self.congestion_started_at = Some(now);
        self.pre_burst_bitrate_kbps = None;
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
            let pre_burst = *self
                .pre_burst_bitrate_kbps
                .get_or_insert(self.current.bitrate_kbps);
            self.consecutive_congested_ticks = self.consecutive_congested_ticks.saturating_add(1);
            let started = *self.congestion_started_at.get_or_insert(now);
            let congestion_dur = now.saturating_duration_since(started);
            // Distinguish brief 1-2 tick radio/ISP blackholes (zero queueing delay, no saturated
            // link cap) from sustained congestion so isolated 150-300 ms drops dip gently without
            // anchoring a 6-second soft ceiling lock.
            let is_sustained = self.consecutive_congested_ticks >= 3
                || congestion_dur >= Duration::from_millis(500)
                || bw_state == BandwidthState::Overusing
                || estimated_link_kbps.is_some();
            let reduction = if !is_sustained {
                0.90
            } else if loss_rate >= 0.10 {
                0.78
            } else if loss_rate >= 0.06 {
                0.86
            } else {
                0.92
            };
            // Prevent Kalman delay-gradient tailing from stacking 8-10 back-to-back -8% cuts
            // during a single transient jitter spike while preserving rapid response on real loss.
            let backoff_cooldown = if loss_rate >= 0.04 {
                Duration::from_millis(280)
            } else {
                Duration::from_millis(800)
            };
            let cooldown_elapsed = self
                .last_backoff_at
                .is_none_or(|prev| now.saturating_duration_since(prev) >= backoff_cooldown);
            if cooldown_elapsed {
                // Apply multiplicative backoff OR link-capacity headroom cap (never stack both
                // 0.85 * 0.92 in the same tick, which caused a self-amplifying bitrate cliff).
                let multiplicative = ((self.current.bitrate_kbps as f32) * reduction) as u32;
                let next_kbps = multiplicative.min(headroom_cap);
                self.current.bitrate_kbps = next_kbps.clamp(self.min_bitrate_kbps, headroom_cap);
                self.last_backoff_at = Some(now);
            } else if self.current.bitrate_kbps > headroom_cap {
                self.current.bitrate_kbps = headroom_cap.max(self.min_bitrate_kbps);
            }
            if is_sustained {
                if !self.in_congestion_episode || estimated_link_kbps.is_some() {
                    let anchor = if estimated_link_kbps.is_some() {
                        self.current.bitrate_kbps
                    } else {
                        ((pre_burst as f32) * 0.80) as u32
                    }
                    .clamp(self.min_bitrate_kbps, headroom_cap);
                    self.soft_ceiling_kbps = Some(
                        self.soft_ceiling_kbps
                            .map_or(anchor, |prev| prev.min(anchor)),
                    );
                }
                self.in_congestion_episode = true;
                self.congestion_hold_until = Some(now + Duration::from_secs(6));
                self.last_probe_at = Some(now);
            }

            let step_cooldown = Duration::from_secs(2);
            if is_sustained
                && self.current.bitrate_kbps <= self.min_bitrate_kbps + 1_500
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
            self.in_congestion_episode = false;
            self.consecutive_congested_ticks = 0;
            self.congestion_started_at = None;
            self.pre_burst_bitrate_kbps = None;
            let start = *self.zero_loss_since.get_or_insert(now);
            if now.duration_since(start) >= Duration::from_millis(600) {
                let fast_cap = self
                    .soft_ceiling_kbps
                    .map(|c| c.min(headroom_cap))
                    .unwrap_or(headroom_cap);
                let hold_clear = self
                    .congestion_hold_until
                    .is_none_or(|until| now >= until);
                let probe_ready = self
                    .last_probe_at
                    .is_none_or(|prev| now.saturating_duration_since(prev) >= Duration::from_secs(3));

                if self.current.bitrate_kbps < fast_cap {
                    let raw_next = ((self.current.bitrate_kbps as f32) * 1.15) as u32;
                    if raw_next >= fast_cap
                        && self.soft_ceiling_kbps.is_some()
                        && hold_clear
                        && probe_ready
                        && fast_cap < headroom_cap
                    {
                        let probed = (((fast_cap as f32) * 1.08).round() as u32)
                            .max(fast_cap.saturating_add(500))
                            .min(headroom_cap);
                        self.current.bitrate_kbps = probed;
                        self.soft_ceiling_kbps = if probed >= self.max_bitrate_kbps {
                            None
                        } else {
                            Some(probed)
                        };
                        self.last_probe_at = Some(now);
                    } else {
                        self.current.bitrate_kbps = raw_next.min(fast_cap);
                    }
                    self.zero_loss_since = Some(now);
                } else if let Some(ceiling) = self.soft_ceiling_kbps {
                    if hold_clear && probe_ready && ceiling < headroom_cap {
                        let probed = (((ceiling as f32) * 1.08).round() as u32)
                            .max(ceiling.saturating_add(500))
                            .min(headroom_cap);
                        self.current.bitrate_kbps = probed;
                        self.soft_ceiling_kbps = if probed >= self.max_bitrate_kbps {
                            None
                        } else {
                            Some(probed)
                        };
                        self.last_probe_at = Some(now);
                        self.zero_loss_since = Some(now);
                    }
                } else {
                    let next_kbps = ((self.current.bitrate_kbps as f32) * 1.15) as u32;
                    self.current.bitrate_kbps = next_kbps.min(headroom_cap);
                    self.zero_loss_since = Some(now);
                }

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

    #[test]
    fn pli_backoff_anchors_soft_ceiling_and_probes_gently_without_sawtooth() {
        let t0 = Instant::now();
        let mut abr = AbrController::with_floor(25_000, 25_000, 60, 2_000, false);
        abr.force_backoff_bitrate(16_000, t0);
        assert_eq!(abr.current().bitrate_kbps, 16_000);
        assert_eq!(abr.soft_ceiling_kbps(), Some(16_000));

        // During the 6s post-congestion settle window, clean feedback must not slam back to 25 Mbps.
        let mut t = t0;
        for _ in 0..10 {
            t += Duration::from_millis(500);
            let d = abr.on_feedback(0.0, 0.0, t);
            assert_eq!(d.bitrate_kbps, 16_000);
        }

        // After the settle window clears, ABR probes gently (+8% step) rather than jumping to 25 Mbps.
        t = t0 + Duration::from_secs(7);
        let d1 = abr.on_feedback(0.0, 0.0, t);
        assert!(d1.bitrate_kbps > 16_000 && d1.bitrate_kbps <= 18_000, "got {}", d1.bitrate_kbps);
    }

    #[test]
    fn delay_only_overusing_applies_backoff_cooldown_instead_of_slashing_every_tick() {
        let t0 = Instant::now();
        let mut abr = AbrController::with_floor(16_000, 16_000, 60, 4_000, false);

        // Drive 10 consecutive 200ms ticks (2.0s) of delay-gradient Overusing with 0% loss.
        // Without a backoff cooldown this multiplied by 0.92 ten times (16000 -> ~6900 kbps).
        // With an 800ms delay-only cooldown it must make at most 2-3 gentle steps (>= 12 Mbps).
        let mut decision = abr.current();
        for step in 1..=10 {
            decision = abr.on_feedback(0.0, 18_000.0, t0 + Duration::from_millis(step * 200));
        }
        assert!(
            decision.bitrate_kbps < 16_000 && decision.bitrate_kbps >= 12_000,
            "expected gentle cooled-down backoff on 0% loss delay spike, got {} kbps",
            decision.bitrate_kbps
        );
    }

    #[test]
    fn on_path_upgraded_clears_relay_soft_ceiling_and_restores_bitrate_and_floor() {
        let t0 = Instant::now();
        let mut abr = AbrController::with_floor(4_500, 16_000, 60, 4_500, false);
        abr.force_backoff_bitrate(4_500, t0);
        assert_eq!(abr.soft_ceiling_kbps(), Some(4_500));

        abr.on_path_upgraded(16_000, 6_000);
        assert_eq!(abr.current().bitrate_kbps, 16_000);
        assert_eq!(abr.soft_ceiling_kbps(), None);

        // New 6 Mbps floor is enforced on subsequent direct P2P backoff.
        abr.force_backoff_bitrate(3_000, t0 + Duration::from_secs(1));
        assert_eq!(abr.current().bitrate_kbps, 6_000);
    }

    #[test]
    fn isolated_burst_blackhole_does_not_lock_soft_ceiling_and_recovers_fast() {
        let t0 = Instant::now();
        let mut abr = AbrController::with_floor(16_000, 16_000, 60, 4_000, false);

        // Single 200ms burst blackhole (45% loss, 0 queueing delay, no link cap) dips gently
        // without anchoring a 6-second soft ceiling lock.
        let d_burst = abr.on_feedback(0.45, 0.0, t0 + Duration::from_millis(200));
        assert!(
            d_burst.bitrate_kbps >= 14_000,
            "isolated 1-tick burst should dip gently, got {} kbps",
            d_burst.bitrate_kbps
        );
        assert_eq!(
            abr.soft_ceiling_kbps(),
            None,
            "isolated 1-tick burst must not lock soft_ceiling_kbps"
        );

        // Clean feedback rebounds back to 16 Mbps within ~1.5s.
        let mut d = d_burst;
        let mut t = t0 + Duration::from_millis(200);
        for _ in 0..8 {
            t += Duration::from_millis(250);
            d = abr.on_feedback(0.0, 0.0, t);
        }
        assert_eq!(d.bitrate_kbps, 16_000);

        // Sustained congestion (4 consecutive ticks spanning >= 600ms) DOES anchor soft_ceiling.
        for step in 1..=4 {
            t += Duration::from_millis(220);
            d = abr.on_feedback(0.12, 0.0, t);
            let _ = step;
        }
        assert!(d.bitrate_kbps < 14_000);
        assert!(
            abr.soft_ceiling_kbps().is_some(),
            "sustained congestion must anchor soft_ceiling_kbps"
        );
    }
}
