use std::time::{Duration, Instant};

use fluxdesk_media::{AbrController, AbrDecision, min_bitrate_for_route};
use fluxdesk_proto::{MediaBackend, StreamProfile};

use crate::transport::RouteKind;

use super::ABR_EPOCH_WARMUP;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HostAbrAction {
    Rate { bitrate_kbps: u32, fps: u16 },
    Resolution { width: u32, height: u32, fps: u16, bitrate_kbps: u32 },
}

pub(super) struct HostAbrState {
    pub(super) abr: AbrController,
    pub(super) last_decision: AbrDecision,
    base_width: u32,
    base_height: u32,
    epoch_started_at: Instant,
    is_lan_direct: bool,
    is_mobile_peer: bool,
    baseline_rtt_ms: Option<f32>,
    rtt_inflated_since: Option<Instant>,
    consecutive_rtt_inflated: u8,
    pub(super) last_feedback_at: Instant,
    applied_enc_bitrate_kbps: u32,
    last_enc_rate_update_at: Instant,
}

impl HostAbrState {
    #[cfg(test)]
    pub(super) fn new(profile: &StreamProfile, route: RouteKind, now: Instant) -> Self {
        Self::new_with_initial_bitrate(profile, route, profile.bitrate_kbps, now)
    }

    pub(super) fn new_with_initial_bitrate(
        profile: &StreamProfile,
        route: RouteKind,
        initial_bitrate_kbps: u32,
        now: Instant,
    ) -> Self {
        let is_lan_direct = matches!(route, RouteKind::LanDirect);
        let is_mobile_peer = matches!(
            profile.client_backend,
            MediaBackend::AndroidMediacodec | MediaBackend::IosVt
        );
        let normal_floor = min_bitrate_for_route(
            profile.encode_width,
            profile.encode_height,
            is_lan_direct,
        );
        let max_kbps = profile.bitrate_kbps.max(normal_floor);
        let start_kbps = initial_bitrate_kbps.clamp(1_500, max_kbps);
        let floor = normal_floor.min(start_kbps);
        let abr = AbrController::with_floor(start_kbps, max_kbps, profile.fps, floor, false);
        let last_decision = abr.current();
        Self {
            abr,
            last_decision,
            base_width: profile.encode_width,
            base_height: profile.encode_height,
            epoch_started_at: now,
            is_lan_direct,
            is_mobile_peer,
            baseline_rtt_ms: None,
            rtt_inflated_since: None,
            consecutive_rtt_inflated: 0,
            last_feedback_at: now,
            applied_enc_bitrate_kbps: last_decision.bitrate_kbps,
            last_enc_rate_update_at: now,
        }
    }

    pub(super) fn set_mobile_peer(&mut self, is_mobile_peer: bool) {
        self.is_mobile_peer = is_mobile_peer;
    }

    pub(super) fn on_direct_udp_promoted(
        &mut self,
        lan_direct: bool,
        restore_bitrate_kbps: u32,
        now: Instant,
    ) -> u32 {
        self.set_lan_direct(lan_direct);
        let direct_floor = min_bitrate_for_route(
            self.base_width,
            self.base_height,
            self.is_lan_direct,
        );
        let target = if self.is_lan_direct {
            restore_bitrate_kbps.max(self.abr.max_bitrate_kbps())
        } else {
            restore_bitrate_kbps
        };
        self.abr.on_path_upgraded(target, direct_floor);
        self.last_decision = self.abr.current();
        self.epoch_started_at = now;
        self.baseline_rtt_ms = None;
        self.rtt_inflated_since = None;
        self.consecutive_rtt_inflated = 0;
        self.last_feedback_at = now;
        self.last_decision.bitrate_kbps
    }

    pub(super) fn set_lan_direct(&mut self, lan_direct: bool) {
        if self.is_lan_direct == lan_direct {
            return;
        }
        self.is_lan_direct = lan_direct;
        self.rtt_inflated_since = None;
        self.consecutive_rtt_inflated = 0;
        if lan_direct {
            let pixels = u64::from(self.base_width) * u64::from(self.base_height);
            let direct_ceiling = if pixels >= 3840 * 2160 {
                35_000
            } else if pixels >= 2560 * 1440 {
                20_000
            } else {
                12_000
            };
            if self.abr.max_bitrate_kbps() < direct_ceiling {
                self.abr.set_max_bitrate_kbps(direct_ceiling);
            }
        }
    }

    pub(super) fn reset(&mut self, profile: &StreamProfile, now: Instant) {
        let floor = min_bitrate_for_route(
            profile.encode_width,
            profile.encode_height,
            self.is_lan_direct,
        );
        let max_kbps = profile.bitrate_kbps.max(floor);
        self.abr = AbrController::with_floor(
            profile.bitrate_kbps,
            max_kbps,
            profile.fps,
            floor,
            false,
        );
        self.last_decision = self.abr.current();
        self.base_width = profile.encode_width;
        self.base_height = profile.encode_height;
        self.epoch_started_at = now;
        self.rtt_inflated_since = None;
        self.consecutive_rtt_inflated = 0;
        self.last_feedback_at = now;
        self.applied_enc_bitrate_kbps = profile.bitrate_kbps;
        self.last_enc_rate_update_at = now;
    }

    pub(super) fn note_encoder_recreated(&mut self, bitrate_kbps: u32, now: Instant) {
        self.epoch_started_at = now;
        self.applied_enc_bitrate_kbps = bitrate_kbps;
        self.last_enc_rate_update_at = now;
    }

    pub(super) fn on_pli_storm_backoff(&mut self, clamped_kbps: u32, now: Instant) {
        self.abr.force_backoff_bitrate(clamped_kbps, now);
        self.last_decision.bitrate_kbps = self.abr.current().bitrate_kbps;
        self.epoch_started_at = now;
        self.applied_enc_bitrate_kbps = self.last_decision.bitrate_kbps;
        self.last_enc_rate_update_at = now;
    }

    pub(super) fn should_update_encoder_rate(&self, target_kbps: u32, now: Instant) -> bool {
        should_apply_encoder_rate_update(
            self.applied_enc_bitrate_kbps,
            target_kbps,
            now.saturating_duration_since(self.last_enc_rate_update_at),
        )
    }

    pub(super) fn should_recreate_encoder_for_rate(
        &self,
        target_kbps: u32,
        recent_measured_kbps: u32,
        now: Instant,
    ) -> bool {
        should_recreate_encoder_for_rate(
            self.applied_enc_bitrate_kbps,
            target_kbps,
            recent_measured_kbps,
            now.saturating_duration_since(self.last_enc_rate_update_at),
        )
    }

    pub(super) fn mark_encoder_rate_applied(&mut self, bitrate_kbps: u32, now: Instant) {
        self.applied_enc_bitrate_kbps = bitrate_kbps;
        self.last_enc_rate_update_at = now;
    }

    pub(super) fn applied_enc_bitrate_kbps(&self) -> u32 {
        self.applied_enc_bitrate_kbps
    }

    pub(super) fn update_rtt_baseline(&mut self, rtt_ms: f32) -> (f32, bool, bool) {
        if !rtt_ms.is_finite() || rtt_ms <= 0.0 {
            let base = self.baseline_rtt_ms.unwrap_or(20.0);
            return (base, false, false);
        }
        let base = match self.baseline_rtt_ms {
            None => rtt_ms.clamp(6.0, 200.0),
            Some(prev) => {
                if rtt_ms < prev {
                    (prev * 0.7 + rtt_ms * 0.3).max(6.0)
                } else {
                    (prev * 0.995 + rtt_ms.min(prev * 1.5) * 0.005).max(6.0)
                }
            }
        };
        self.baseline_rtt_ms = Some(base);
        // Mobile Wi-Fi/5G peers routinely exhibit 40-70 ms radio airtime/DTIM spikes with 0% loss;
        // desktop links stay tight while mobile wireless peers require wider margin before declaring
        // bufferbloat.
        let (inflated, severe) = if self.is_mobile_peer {
            let inf = if self.is_lan_direct {
                rtt_ms > (base * 3.0).max(base + 45.0)
            } else {
                rtt_ms > (base * 3.5).max(base + 70.0)
            };
            let sev = rtt_ms > (base * 5.0).max(base + 110.0);
            (inf, sev)
        } else {
            let inf = if self.is_lan_direct {
                rtt_ms > (base * 2.5).max(base + 30.0)
            } else {
                rtt_ms > (base * 3.0).max(base + 55.0)
            };
            let sev = rtt_ms > (base * 4.5).max(base + 85.0);
            (inf, sev)
        };
        (base, inflated, severe)
    }

    pub(super) fn is_rtt_severe(&self, rtt_ms: f32) -> bool {
        if !rtt_ms.is_finite() || rtt_ms <= 0.0 {
            return false;
        }
        let base = self.baseline_rtt_ms.unwrap_or(20.0);
        rtt_ms > (base * 4.0).max(base + 65.0)
    }

    #[cfg(test)]
    pub(super) fn on_feedback(
        &mut self,
        loss_rate_pct: f32,
        delay_gradient_us: i32,
        delivered_kbps: u32,
        manual_override: bool,
        now: Instant,
    ) -> Option<HostAbrAction> {
        self.on_feedback_with_rtt(
            loss_rate_pct,
            delay_gradient_us,
            delivered_kbps,
            0.0,
            manual_override,
            now,
        )
    }

    pub(super) fn on_feedback_with_rtt(
        &mut self,
        loss_rate_pct: f32,
        delay_gradient_us: i32,
        delivered_kbps: u32,
        rtt_ms: f32,
        manual_override: bool,
        now: Instant,
    ) -> Option<HostAbrAction> {
        self.last_feedback_at = now;
        let loss_ratio = (loss_rate_pct / 100.0).clamp(0.0, 1.0);
        let (base_rtt, rtt_inflated, rtt_severe) = self.update_rtt_baseline(rtt_ms);
        let sustained_rtt_inflated = if rtt_inflated {
            self.consecutive_rtt_inflated = self.consecutive_rtt_inflated.saturating_add(1);
            let started = *self.rtt_inflated_since.get_or_insert(now);
            let inflated_dur = now.saturating_duration_since(started);
            if self.is_lan_direct || self.is_mobile_peer {
                // Absorb Wi-Fi power-save / beacon / cellular scheduling RTT spikes unless
                // accompanied by packet loss or sustained >= 1.5s across multiple probes.
                loss_ratio >= 0.02
                    || (self.consecutive_rtt_inflated >= 6
                        && inflated_dur >= Duration::from_millis(1500))
            } else {
                // A single client ping probe (~500-1000ms) is echoed across multiple 200ms TWCC
                // ticks; require >= 4 ticks spanning >= 900ms (at least 2 distinct probes) unless
                // accompanied by real packet loss.
                loss_ratio >= 0.02
                    || (self.consecutive_rtt_inflated >= 4
                        && inflated_dur >= Duration::from_millis(900))
            }
        } else {
            self.consecutive_rtt_inflated = 0;
            self.rtt_inflated_since = None;
            false
        };

        // Keep epoch warmup guard intact before making rate/resolution adjustments.
        if now.duration_since(self.epoch_started_at) < ABR_EPOCH_WARMUP {
            return None;
        }

        // If a session started on a conservative relay ceiling (e.g. 8 Mbps) and later
        // hot-upgraded to low-RTT direct P2P (<= 12 ms), lift the ABR ceiling so rapid 2K
        // scrolling has sufficient bitrate headroom instead of stalling hardware encoders.
        if !self.is_lan_direct
            && !manual_override
            && rtt_ms > 0.0
            && base_rtt <= 12.0
            && !rtt_inflated
            && loss_ratio < 0.01
        {
            let pixels = u64::from(self.base_width) * u64::from(self.base_height);
            let direct_ceiling = if pixels >= 2560 * 1440 { 20_000 } else { 12_000 };
            if self.abr.max_bitrate_kbps() < direct_ceiling {
                self.abr.set_max_bitrate_kbps(direct_ceiling);
            }
        }

        // On clean LAN/Wi-Fi, ignore transient single-ping spikes unless loss or sustained
        // RTT inflation indicates real congestion — while still allowing ABR to ramp up when
        // current bitrate is below the direct LAN ceiling (e.g. after EasyTier -> LAN upgrade).
        if self.is_lan_direct
            && loss_ratio < 0.02
            && !sustained_rtt_inflated
            && self.last_decision.bitrate_kbps >= self.abr.max_bitrate_kbps()
        {
            return None;
        }

        // After manual bitrate/resolution override, allow smooth bitrate backoff on real packet loss
        // (>= 4%) OR sustained RTT bufferbloat, while letting mild isolated drops recover via FEC + NACK.
        let congestion_override = loss_ratio >= 0.04 || sustained_rtt_inflated;

        let effective_grad_us = if sustained_rtt_inflated {
            let excess_ms = (rtt_ms - base_rtt).max(10.0);
            let synth_grad = (excess_ms * 350.0).clamp(8_000.0, 60_000.0) as i32;
            delay_gradient_us.max(synth_grad)
        } else {
            delay_gradient_us
        };

        // On desktop streaming, delivered_kbps reflects scene activity rather than true link
        // capacity unless throughput is actively saturating the current target (>= 75% on 0% loss,
        // or >= 65% with real packet loss). Treating a 40%-60% scrolling scene dip as a hard link
        // ceiling triggers a self-amplifying 0%-loss bitrate collapse down to floor.
        let saturated_delivery =
            delivered_kbps >= (self.last_decision.bitrate_kbps.saturating_mul(75)) / 100;
        let loss_saturated_delivery =
            delivered_kbps >= (self.last_decision.bitrate_kbps.saturating_mul(65)) / 100;
        let min_bw_cap = if self.is_lan_direct { 4_000 } else { 1_500 };
        let bw_cap = if (sustained_rtt_inflated
            && delivered_kbps >= min_bw_cap
            && (saturated_delivery || (rtt_severe && delivered_kbps >= 6_000)))
            || (loss_ratio >= 0.02 && delivered_kbps >= min_bw_cap && loss_saturated_delivery)
        {
            Some(delivered_kbps)
        } else {
            None
        };

        let next = self.abr.on_feedback_with_bandwidth(
            loss_ratio,
            f64::from(effective_grad_us),
            bw_cap,
            now,
        );
        let severe_collapse = loss_ratio >= 0.08 && rtt_severe;
        if (!manual_override || severe_collapse)
            && next.resolution_scale_pct != self.last_decision.resolution_scale_pct
        {
            let width = ((self.base_width * u32::from(next.resolution_scale_pct)) / 100).max(640);
            let height = ((self.base_height * u32::from(next.resolution_scale_pct)) / 100).max(360);
            self.last_decision = next;
            return Some(HostAbrAction::Resolution {
                width,
                height,
                fps: next.fps,
                bitrate_kbps: next.bitrate_kbps,
            });
        }
        if (congestion_override
            || !manual_override
            || next.bitrate_kbps > self.last_decision.bitrate_kbps
            || next.fps > self.last_decision.fps)
            && (next.bitrate_kbps != self.last_decision.bitrate_kbps || next.fps != self.last_decision.fps)
        {
            self.last_decision.bitrate_kbps = next.bitrate_kbps;
            self.last_decision.fps = next.fps;
            return Some(HostAbrAction::Rate {
                bitrate_kbps: next.bitrate_kbps,
                fps: next.fps,
            });
        }
        None
    }
}

pub(super) fn should_apply_encoder_rate_update(
    applied_kbps: u32,
    target_kbps: u32,
    elapsed: Duration,
) -> bool {
    if applied_kbps == 0 || applied_kbps == target_kbps {
        return false;
    }
    let diff = applied_kbps.abs_diff(target_kbps);
    let severe_drop = target_kbps < applied_kbps
        && u64::from(target_kbps) * 100 <= u64::from(applied_kbps) * 70
        && elapsed >= Duration::from_millis(800);
    let meaningful_delta =
        u64::from(diff) * 100 >= u64::from(applied_kbps) * 18 && elapsed >= Duration::from_secs(2);
    // Guarantee residual recovery/backoff drift (>= 5%) converges once the cooldown settles
    // instead of trapping the hardware encoder below ABR target indefinitely.
    let final_convergence =
        u64::from(diff) * 100 >= u64::from(applied_kbps) * 5 && elapsed >= Duration::from_secs(4);
    severe_drop || meaningful_delta || final_convergence
}

pub(super) fn should_recreate_encoder_for_rate(
    applied_kbps: u32,
    target_kbps: u32,
    recent_measured_kbps: u32,
    elapsed: Duration,
) -> bool {
    if applied_kbps == 0 || applied_kbps == target_kbps {
        return false;
    }
    let severe_drop = target_kbps < applied_kbps
        && u64::from(target_kbps) * 100 <= u64::from(applied_kbps) * 68
        && elapsed >= Duration::from_secs(8);
    // Avoid destructive encoder teardown to raise target bitrate on idle/sparse desktops
    // that are not even saturating the currently configured bitrate ceiling.
    let demand_or_low_cap = u64::from(recent_measured_kbps) * 100 >= u64::from(applied_kbps) * 55
        || applied_kbps < 8_000;
    let meaningful_recover = target_kbps > applied_kbps
        && demand_or_low_cap
        && u64::from(target_kbps) * 100 >= u64::from(applied_kbps) * 140
        && elapsed >= Duration::from_secs(15);
    severe_drop || meaningful_recover
}
