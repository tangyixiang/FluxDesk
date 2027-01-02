use std::collections::VecDeque;
use std::time::{Duration, Instant};

use fluxdesk_media::{
    AbrController, AbrDecision, compute_fec_overhead_ratio, min_bitrate_for_route,
    video_bitrate_for_wire_budget,
};
use fluxdesk_proto::{MediaBackend, StreamProfile, StreamQualityMode};

use crate::transport::RouteKind;

use super::ABR_EPOCH_WARMUP;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HostAbrAction {
    Rate { bitrate_kbps: u32, fps: u16 },
    Resolution { width: u32, height: u32, fps: u16, bitrate_kbps: u32 },
}

/// Resolve discrete even-aligned resolution rungs (`100 -> 67 -> 50`) without shrinking below 720p.
pub(super) fn resolve_scaled_dimensions(base_w: u32, base_h: u32, scale_pct: u8) -> (u32, u32) {
    if scale_pct >= 100 {
        return (base_w, base_h);
    }
    if scale_pct >= 60 {
        if base_w == 3840 && base_h == 2160 {
            return (2560, 1440);
        }
        if base_w == 2560 && base_h == 1440 {
            return (1920, 1080);
        }
        let w = ((base_w * 2 / 3) & !1).clamp(1280.min(base_w), base_w);
        let h = ((base_h * 2 / 3) & !1).clamp(720.min(base_h), base_h);
        return (w, h);
    }
    if base_w == 3840 && base_h == 2160 {
        return (1920, 1080);
    }
    if base_w == 2560 && base_h == 1440 {
        return (1280, 720);
    }
    let w = ((base_w / 2) & !1).clamp(1280.min(base_w), base_w);
    let h = ((base_h / 2) & !1).clamp(720.min(base_h), base_h);
    (w, h)
}

pub(super) struct HostAbrState {
    pub(super) abr: AbrController,
    pub(super) last_decision: AbrDecision,
    base_width: u32,
    base_height: u32,
    quality_mode: StreamQualityMode,
    active_scale_pct: u8,
    client_decode_ms_ema: f32,
    client_render_ms_ema: f32,
    decode_pressure_since: Option<Instant>,
    net_pressure_since: Option<Instant>,
    scale_recover_since: Option<Instant>,
    last_res_change_at: Instant,
    epoch_started_at: Instant,
    is_lan_direct: bool,
    is_direct_p2p: bool,
    clean_direct_since: Option<Instant>,
    is_mobile_peer: bool,
    baseline_rtt_ms: Option<f32>,
    rtt_inflated_since: Option<Instant>,
    consecutive_rtt_inflated: u8,
    smoothed_fec_loss: f32,
    pub(super) last_feedback_at: Instant,
    recent_tx_kbps: u32,
    sustained_tx_kbps: u32,
    delivered_1s_ema_kbps: f32,
    applied_enc_bitrate_kbps: u32,
    last_enc_rate_update_at: Instant,
    recent_wire_peaks: VecDeque<(Instant, u32)>,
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
        let is_direct_p2p = matches!(route, RouteKind::DirectUdpP2p);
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
            quality_mode: StreamQualityMode::Auto,
            active_scale_pct: 100,
            client_decode_ms_ema: 0.0,
            client_render_ms_ema: 0.0,
            decode_pressure_since: None,
            net_pressure_since: None,
            scale_recover_since: None,
            last_res_change_at: now,
            epoch_started_at: now,
            is_lan_direct,
            is_direct_p2p,
            clean_direct_since: None,
            is_mobile_peer,
            baseline_rtt_ms: None,
            rtt_inflated_since: None,
            consecutive_rtt_inflated: 0,
            smoothed_fec_loss: 0.0,
            last_feedback_at: now,
            recent_tx_kbps: 0,
            sustained_tx_kbps: 0,
            delivered_1s_ema_kbps: 0.0,
            applied_enc_bitrate_kbps: last_decision.bitrate_kbps,
            last_enc_rate_update_at: now,
            recent_wire_peaks: VecDeque::new(),
        }
    }

    pub(super) fn note_tx_bitrate_kbps(&mut self, tx_kbps: u32) {
        self.recent_tx_kbps = tx_kbps;
    }

    pub(super) fn note_sustained_tx_bitrate_kbps(&mut self, tx_kbps: u32) {
        self.sustained_tx_kbps = tx_kbps;
    }

    pub(super) fn set_mobile_peer(&mut self, is_mobile_peer: bool) {
        self.is_mobile_peer = is_mobile_peer;
    }

    #[cfg(test)]
    pub(super) fn quality_mode(&self) -> StreamQualityMode {
        self.quality_mode
    }

    pub(super) fn set_quality_mode(
        &mut self,
        mode: StreamQualityMode,
        now: Instant,
    ) -> Option<HostAbrAction> {
        self.quality_mode = mode;
        self.decode_pressure_since = None;
        self.net_pressure_since = None;
        self.scale_recover_since = None;
        if mode == StreamQualityMode::Sharp && self.active_scale_pct < 100 {
            self.active_scale_pct = 100;
            self.last_res_change_at = now;
            return Some(HostAbrAction::Resolution {
                width: self.base_width,
                height: self.base_height,
                fps: self.last_decision.fps,
                bitrate_kbps: self.last_decision.bitrate_kbps,
            });
        }
        None
    }

    #[cfg(test)]
    pub(super) fn active_scale_pct(&self) -> u8 {
        self.active_scale_pct
    }

    pub(super) fn on_direct_udp_promoted(
        &mut self,
        lan_direct: bool,
        restore_bitrate_kbps: u32,
        now: Instant,
    ) -> u32 {
        self.set_lan_direct(lan_direct);
        self.is_direct_p2p = !lan_direct;
        self.clean_direct_since = None;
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
        self.smoothed_fec_loss = 0.0;
        self.last_feedback_at = now;
        self.recent_tx_kbps = 0;
        self.sustained_tx_kbps = 0;
        self.delivered_1s_ema_kbps = 0.0;
        self.recent_wire_peaks.clear();
        self.last_decision.bitrate_kbps
    }

    pub(super) fn on_direct_udp_reverted(&mut self) {
        self.set_lan_direct(false);
        self.is_direct_p2p = false;
        self.clean_direct_since = None;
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
            let direct_ceiling = if self.is_mobile_peer {
                if pixels >= 3840 * 2160 {
                    35_000
                } else if pixels >= 2560 * 1440 {
                    20_000
                } else {
                    12_000
                }
            } else if pixels >= 3840 * 2160 {
                45_000
            } else if pixels >= 2560 * 1440 {
                30_000
            } else {
                18_000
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
        self.active_scale_pct = 100;
        self.client_decode_ms_ema = 0.0;
        self.client_render_ms_ema = 0.0;
        self.decode_pressure_since = None;
        self.net_pressure_since = None;
        self.scale_recover_since = None;
        self.last_res_change_at = now;
        self.epoch_started_at = now;
        self.rtt_inflated_since = None;
        self.consecutive_rtt_inflated = 0;
        self.clean_direct_since = None;
        self.smoothed_fec_loss = 0.0;
        self.last_feedback_at = now;
        self.recent_tx_kbps = 0;
        self.sustained_tx_kbps = 0;
        self.delivered_1s_ema_kbps = 0.0;
        self.applied_enc_bitrate_kbps = profile.bitrate_kbps;
        self.last_enc_rate_update_at = now;
        self.recent_wire_peaks.clear();
    }

    /// Compute the smoothed FEC overhead ratio (`0.0..=0.50`) used to conserve total wire
    /// bandwidth (`enc_bitrate_kbps * (1 + fec_ratio) <= wire_budget_kbps`).
    pub(super) fn budget_fec_overhead_ratio(&self, is_wan: bool, rtt_ms: f32) -> f32 {
        compute_fec_overhead_ratio(false, self.smoothed_fec_loss, is_wan, rtt_ms)
    }

    /// Compute the encoder bitrate target corresponding to `wire_budget_kbps` after reserving
    /// active FEC parity overhead so encoded video + FEC stays within the pacer budget.
    pub(super) fn encoder_bitrate_for_wire_budget(
        &self,
        wire_budget_kbps: u32,
        is_wan: bool,
        rtt_ms: f32,
    ) -> u32 {
        let fec_ratio = self.budget_fec_overhead_ratio(is_wan, rtt_ms);
        let enc_floor = min_bitrate_for_route(self.base_width, self.base_height, !is_wan) / 2;
        video_bitrate_for_wire_budget(wire_budget_kbps, fec_ratio, enc_floor.max(1_500))
    }

    pub(super) fn note_encoder_recreated(&mut self, bitrate_kbps: u32, now: Instant) {
        self.epoch_started_at = now;
        self.applied_enc_bitrate_kbps = bitrate_kbps;
        self.last_enc_rate_update_at = now;
        self.recent_wire_peaks.clear();
    }

    pub(super) fn note_live_wire_backoff(&mut self, prev_wire_kbps: u32, now: Instant) {
        self.prune_wire_peaks(now);
        self.recent_wire_peaks.push_back((now, prev_wire_kbps));
    }

    /// Returns true when a dynamic-rate encoder already absorbed a >= 30% ABR wire backoff
    /// within the last 2 s, preventing `host PLI storm` from stacking a redundant 0.75x cut.
    /// Never suppresses fixed-rate encoders (e.g. AMF) or mild (< 30%) cuts on constrained links.
    pub(super) fn should_suppress_pli_storm_backoff(
        &mut self,
        supports_live_rate: bool,
        current_wire_kbps: u32,
        now: Instant,
    ) -> bool {
        if !supports_live_rate {
            return false;
        }
        self.prune_wire_peaks(now);
        let Some(peak_kbps) = self.recent_wire_peaks.iter().map(|&(_, kbps)| kbps).max() else {
            return false;
        };
        if u64::from(current_wire_kbps) * 100 <= u64::from(peak_kbps) * 70 {
            self.recent_wire_peaks.clear();
            true
        } else {
            false
        }
    }

    fn prune_wire_peaks(&mut self, now: Instant) {
        while self
            .recent_wire_peaks
            .front()
            .is_some_and(|(t, _)| now.saturating_duration_since(*t) > Duration::from_secs(2))
        {
            self.recent_wire_peaks.pop_front();
        }
    }

    pub(super) fn on_pli_storm_backoff(&mut self, clamped_kbps: u32, now: Instant) {
        self.abr.force_backoff_bitrate(clamped_kbps, now);
        self.last_decision.bitrate_kbps = self.abr.current().bitrate_kbps;
        self.epoch_started_at = now;
        self.clean_direct_since = None;
        self.recent_wire_peaks.clear();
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
        self.on_feedback_with_telemetry(
            loss_rate_pct,
            delay_gradient_us,
            delivered_kbps,
            rtt_ms,
            0,
            0,
            manual_override,
            now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_feedback_with_telemetry(
        &mut self,
        loss_rate_pct: f32,
        delay_gradient_us: i32,
        delivered_kbps: u32,
        rtt_ms: f32,
        client_decode_us: u32,
        client_render_us: u32,
        manual_override: bool,
        now: Instant,
    ) -> Option<HostAbrAction> {
        self.last_feedback_at = now;
        if client_decode_us > 0 {
            let sample = (client_decode_us as f32) / 1000.0;
            self.client_decode_ms_ema = if self.client_decode_ms_ema <= 0.0 {
                sample
            } else {
                self.client_decode_ms_ema * 0.65 + sample * 0.35
            };
        }
        if client_render_us > 0 {
            let sample = (client_render_us as f32) / 1000.0;
            self.client_render_ms_ema = if self.client_render_ms_ema <= 0.0 {
                sample
            } else {
                self.client_render_ms_ema * 0.65 + sample * 0.35
            };
        }
        let loss_ratio = (loss_rate_pct / 100.0).clamp(0.0, 1.0);
        // Track a ~1s EWMA of received throughput (~5 x 200ms ticks) so brief 200ms micro-bursts
        // do not prematurely trigger upward probing above a proven congestion soft ceiling.
        self.delivered_1s_ema_kbps =
            self.delivered_1s_ema_kbps * 0.80 + (delivered_kbps as f32) * 0.20;
        // Smooth loss for FEC-vs-video budget partitioning so a single 200ms burst blackhole
        // does not thrash encoder rate, while sustained loss quickly reserves FEC headroom.
        self.smoothed_fec_loss = if loss_ratio > self.smoothed_fec_loss {
            self.smoothed_fec_loss * 0.5 + loss_ratio * 0.5
        } else if loss_ratio < 0.01 {
            let decayed = self.smoothed_fec_loss * 0.65;
            if decayed < 0.005 { 0.0 } else { decayed }
        } else {
            self.smoothed_fec_loss * 0.8 + loss_ratio * 0.2
        };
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

        // On a verified direct UDP P2P link, qualify higher bitrate headroom from sustained clean
        // delivery (< 0.5% loss, no RTT inflation, base_rtt <= 60ms for >= 3s), and unlock higher
        // fiber-grade ceilings after >= 8s of sustained low-RTT (< 25ms) zero-loss delivery.
        if self.is_direct_p2p && !self.is_lan_direct && !manual_override {
            if rtt_ms > 0.0 && base_rtt <= 60.0 && !rtt_inflated && loss_ratio < 0.005 {
                let clean_start = *self.clean_direct_since.get_or_insert(now);
                let clean_dur = now.saturating_duration_since(clean_start);
                if clean_dur >= Duration::from_secs(3) {
                    let pixels = u64::from(self.base_width) * u64::from(self.base_height);
                    let ultra_clean_low_rtt =
                        clean_dur >= Duration::from_secs(8) && base_rtt <= 25.0 && loss_ratio < 0.002;
                    let direct_ceiling = if ultra_clean_low_rtt {
                        if pixels >= 3840 * 2160 {
                            38_000
                        } else if pixels >= 2560 * 1440 {
                            30_000
                        } else {
                            18_000
                        }
                    } else if pixels >= 3840 * 2160 {
                        28_000
                    } else if pixels >= 2560 * 1440 {
                        26_000
                    } else {
                        16_000
                    };
                    if self.abr.max_bitrate_kbps() < direct_ceiling {
                        self.abr.set_max_bitrate_kbps(direct_ceiling);
                    }
                }
            } else if loss_ratio >= 0.02 || rtt_inflated {
                self.clean_direct_since = None;
            }
        }

        // Stage C: closed-loop dynamic resolution solver balancing client decode/render pressure
        // and network BPP headroom under Auto / Smooth strategies (Sharp locks native resolution).
        if !manual_override && self.quality_mode != StreamQualityMode::Sharp {
            let frame_budget_ms = 1000.0 / f32::from(self.last_decision.fps.max(30));
            let decode_thresh = if self.quality_mode == StreamQualityMode::Smooth {
                frame_budget_ms * 0.60
            } else {
                frame_budget_ms * 0.72
            };
            let decode_overloaded = self.client_decode_ms_ema > decode_thresh
                || (self.client_decode_ms_ema + self.client_render_ms_ema)
                    > frame_budget_ms * 0.90;

            let base_pixels = u64::from(self.base_width) * u64::from(self.base_height);
            let low_bpp_kbps = if base_pixels >= 3840 * 2160 {
                if self.quality_mode == StreamQualityMode::Smooth {
                    10_000
                } else {
                    7_500
                }
            } else if base_pixels >= 2560 * 1440 {
                if self.quality_mode == StreamQualityMode::Smooth {
                    6_000
                } else {
                    4_500
                }
            } else {
                0
            };
            let net_squeezed = low_bpp_kbps > 0
                && self.last_decision.bitrate_kbps <= low_bpp_kbps
                && (loss_ratio >= 0.04 || sustained_rtt_inflated);

            let decode_hold = if self.quality_mode == StreamQualityMode::Smooth {
                Duration::from_millis(1_000)
            } else {
                Duration::from_millis(1_500)
            };
            let net_hold = if self.quality_mode == StreamQualityMode::Smooth {
                Duration::from_secs(2)
            } else {
                Duration::from_secs(3)
            };

            let decode_triggered = if decode_overloaded {
                let since = *self.decode_pressure_since.get_or_insert(now);
                self.scale_recover_since = None;
                now.saturating_duration_since(since) >= decode_hold
            } else {
                self.decode_pressure_since = None;
                false
            };
            let net_triggered = if net_squeezed {
                let since = *self.net_pressure_since.get_or_insert(now);
                self.scale_recover_since = None;
                now.saturating_duration_since(since) >= net_hold
            } else {
                self.net_pressure_since = None;
                false
            };

            if (decode_triggered || net_triggered)
                && self.active_scale_pct > 50
                && now.saturating_duration_since(self.last_res_change_at) >= Duration::from_secs(4)
            {
                let next_scale = if self.active_scale_pct > 67 { 67 } else { 50 };
                let cur_dims =
                    resolve_scaled_dimensions(self.base_width, self.base_height, self.active_scale_pct);
                let next_dims =
                    resolve_scaled_dimensions(self.base_width, self.base_height, next_scale);
                if next_dims != cur_dims {
                    self.active_scale_pct = next_scale;
                    self.last_res_change_at = now;
                    self.decode_pressure_since = None;
                    self.net_pressure_since = None;
                    self.scale_recover_since = None;
                    return Some(HostAbrAction::Resolution {
                        width: next_dims.0,
                        height: next_dims.1,
                        fps: self.last_decision.fps,
                        bitrate_kbps: self.last_decision.bitrate_kbps,
                    });
                }
            }

            if self.active_scale_pct < 100
                && !decode_overloaded
                && !net_squeezed
                && loss_ratio < 0.01
                && !sustained_rtt_inflated
            {
                let next_scale = if self.active_scale_pct < 67 { 67 } else { 100 };
                let decode_has_headroom = self.client_decode_ms_ema <= frame_budget_ms * 0.40;
                let recover_kbps = if next_scale == 100 && base_pixels >= 3840 * 2160 {
                    12_000
                } else if next_scale >= 67 && base_pixels >= 2560 * 1440 {
                    8_000
                } else {
                    5_000
                };
                let recover_hold = if self.quality_mode == StreamQualityMode::Smooth {
                    Duration::from_secs(12)
                } else {
                    Duration::from_secs(8)
                };
                if decode_has_headroom && self.last_decision.bitrate_kbps >= recover_kbps {
                    let since = *self.scale_recover_since.get_or_insert(now);
                    if now.saturating_duration_since(since) >= recover_hold
                        && now.saturating_duration_since(self.last_res_change_at)
                            >= Duration::from_secs(8)
                    {
                        self.active_scale_pct = next_scale;
                        self.last_res_change_at = now;
                        self.scale_recover_since = None;
                        let next_dims = resolve_scaled_dimensions(
                            self.base_width,
                            self.base_height,
                            next_scale,
                        );
                        return Some(HostAbrAction::Resolution {
                            width: next_dims.0,
                            height: next_dims.1,
                            fps: self.last_decision.fps,
                            bitrate_kbps: self.last_decision.bitrate_kbps,
                        });
                    }
                } else {
                    self.scale_recover_since = None;
                }
            }
        }

        // Never ramp bitrate upward during an active transient RTT spike (before sustained
        // inflation confirms real bufferbloat); hold steady until RTT settles.
        if rtt_inflated && !sustained_rtt_inflated && loss_ratio < 0.02 {
            return None;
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
        // or >= 65% with real packet loss). However, when an ISP upload policer hard-drops
        // >= 15% of an active >= 8 Mbps burst, delivered_kbps collapses well below 65% of wire
        // target; anchor the capacity estimate off actual host transmit rate (`recent_tx_kbps`)
        // so ABR immediately learns and respects the real uplink wall.
        let active_rate_kbps = delivered_kbps.max(self.recent_tx_kbps);
        let saturated_delivery =
            delivered_kbps >= (self.last_decision.bitrate_kbps.saturating_mul(75)) / 100;
        let loss_saturated_delivery =
            delivered_kbps >= (self.last_decision.bitrate_kbps.saturating_mul(65)) / 100;
        let policer_burst_drop = loss_ratio >= 0.15 && self.recent_tx_kbps >= 8_000;
        let min_bw_cap = if self.is_lan_direct { 4_000 } else { 1_500 };
        let bw_cap = if policer_burst_drop {
            Some(self.recent_tx_kbps.min(self.last_decision.bitrate_kbps))
        } else if (sustained_rtt_inflated
            && delivered_kbps >= min_bw_cap
            && (saturated_delivery || (rtt_severe && delivered_kbps >= 6_000)))
            || (loss_ratio >= 0.02 && delivered_kbps >= min_bw_cap && loss_saturated_delivery)
        {
            Some(delivered_kbps)
        } else {
            None
        };

        // Prevent blind upward probing during idle or low-entropy text scrolling:
        // - Once a real congestion/policer soft ceiling is learned, require sustained (~1s)
        //   throughput >= 62% of that ceiling (rather than a 250ms burst peak) before probing up.
        //   62% still blocks idle (<15%) and light text (30-50%) while preventing starvation
        //   deadlock when pacer backpressure caps sustained delivery around 65-75% of a low ceiling.
        // - On clean WAN links above 16 Mbps with no learned ceiling, allow rapid scaling off
        //   active bursts >= 65% of current wire budget so fiber links ramp briskly.
        let sustained_rate_kbps = (self.delivered_1s_ema_kbps.round() as u32)
            .max(self.sustained_tx_kbps);
        let allow_probe_up = if let Some(ceiling) = self.abr.soft_ceiling_kbps() {
            sustained_rate_kbps >= (ceiling.saturating_mul(62)) / 100
        } else if !self.is_lan_direct && self.last_decision.bitrate_kbps >= 16_000 {
            active_rate_kbps >= (self.last_decision.bitrate_kbps.saturating_mul(65)) / 100
        } else {
            true
        };

        let next = self.abr.on_feedback_with_bandwidth_ex(
            loss_ratio,
            f64::from(effective_grad_us),
            bw_cap,
            allow_probe_up,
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
        && elapsed >= Duration::from_millis(250);
    // Recover upward promptly after a deep congestion dip once the link clears so encoder
    // target does not lag far behind ABR and cause pacer starvation.
    let fast_recovery = target_kbps > applied_kbps
        && u64::from(target_kbps) * 100 >= u64::from(applied_kbps) * 125
        && elapsed >= Duration::from_secs(1);
    let meaningful_delta =
        u64::from(diff) * 100 >= u64::from(applied_kbps) * 18 && elapsed >= Duration::from_secs(2);
    // Guarantee residual recovery/backoff drift (>= 5%) converges once the cooldown settles
    // instead of trapping the hardware encoder below ABR target indefinitely.
    let final_convergence =
        u64::from(diff) * 100 >= u64::from(applied_kbps) * 5 && elapsed >= Duration::from_secs(4);
    severe_drop || fast_recovery || meaningful_delta || final_convergence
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
