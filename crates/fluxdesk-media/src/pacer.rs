use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Priority tier for frame-aware media pacing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacerPriority {
    /// Audio, FastNack, Ping/Pong, Mouse datagrams — sent immediately ahead of video.
    Urgent,
    /// Selective NACK retransmission shards — bypass normal video backlog.
    Retransmit,
    /// Normal encoded video frame shards (IDR & P-frames).
    Video,
}

/// Maximum remaining tail shards of an already-started P-frame preserved when a new IDR arrives,
/// preventing mid-frame amputation that triggers false high-loss bursts and secondary PLI storms.
const MAX_PRESERVED_IN_FLIGHT_TAIL_SHARDS: usize = 24;

struct QueuedVideoShard {
    frame_id: u32,
    is_keyframe: bool,
    bytes: Vec<u8>,
}

/// Frame-aware microsecond-smooth packet pacer preventing UDP microbursts from overflowing
/// Wi-Fi, router, or EasyTier tunnel queues.
pub struct MediaPacer {
    target_bitrate_kbps: u32,
    target_bytes_per_sec: f64,
    burst_budget_bytes: f64,
    max_burst_bytes: f64,
    bypass_pacing: bool,
    lan_smoothing: bool,
    wan_mode: bool,
    last_refill: Instant,
    urgent: VecDeque<Vec<u8>>,
    retransmit: VecDeque<Vec<u8>>,
    video: VecDeque<QueuedVideoShard>,
    in_flight_frame: Option<(u32, bool)>,
    queued_video_bytes: usize,
    max_video_packets: usize,
}

impl MediaPacer {
    pub fn new(initial_bitrate_kbps: u32, now: Instant) -> Self {
        let mut pacer = Self {
            target_bitrate_kbps: initial_bitrate_kbps.max(2_000),
            target_bytes_per_sec: 1.0,
            burst_budget_bytes: 0.0,
            max_burst_bytes: 16_000.0,
            bypass_pacing: false,
            lan_smoothing: false,
            wan_mode: false,
            last_refill: now,
            urgent: VecDeque::with_capacity(64),
            retransmit: VecDeque::with_capacity(128),
            video: VecDeque::with_capacity(512),
            in_flight_frame: None,
            queued_video_bytes: 0,
            max_video_packets: 2048,
        };
        pacer.set_target_bitrate_kbps(initial_bitrate_kbps);
        pacer.burst_budget_bytes = pacer.max_burst_bytes;
        pacer
    }

    /// Bypass artificial token-bucket sleeps on direct LAN links while preserving strict
    /// priority ordering (Urgent > Retransmit > Video) and frame-aware drop semantics.
    pub fn set_bypass_pacing(&mut self, bypass: bool) {
        self.bypass_pacing = bypass;
        if bypass {
            self.lan_smoothing = false;
        }
    }

    /// Enable high-throughput LAN anti-microburst smoothing: normal P-frames (<= 64 KB) emit
    /// immediately with 0 ms delay while huge 4K IDR keyframes (300-600 KB) drain smoothly at
    /// >= 200 Mbps instead of flooding switch/Wi-Fi/receiver queues in a <1 ms burst.
    pub fn set_lan_smoothing(&mut self, enabled: bool) {
        self.lan_smoothing = enabled;
        if enabled {
            self.bypass_pacing = false;
            self.wan_mode = false;
        }
        let kbps = self.target_bitrate_kbps;
        self.set_target_bitrate_kbps(kbps);
        if enabled {
            self.burst_budget_bytes = self.max_burst_bytes;
        } else {
            self.burst_budget_bytes = self.burst_budget_bytes.min(self.max_burst_bytes);
        }
    }

    /// Tighten pacing headroom and burst window on WAN / EasyTier tunnel paths so large
    /// high-bitrate IDR keyframes do not overflow intermediate UDP queues.
    pub fn set_wan_mode(&mut self, is_wan: bool) {
        self.wan_mode = is_wan;
        if is_wan {
            self.lan_smoothing = false;
        }
        let kbps = self.target_bitrate_kbps;
        self.set_target_bitrate_kbps(kbps);
        self.burst_budget_bytes = self.burst_budget_bytes.min(self.max_burst_bytes);
    }

    /// Update pacing rate with WebRTC-style burst smoothing so keyframes drain briskly
    /// without stalling subsequent frames or flooding WAN/EasyTier tunnel queues.
    pub fn set_target_bitrate_kbps(&mut self, bitrate_kbps: u32) {
        let clamped_kbps = bitrate_kbps.max(2_000);
        self.target_bitrate_kbps = clamped_kbps;
        let kbps = f64::from(clamped_kbps);
        if self.lan_smoothing {
            let lan_kbps = (kbps * 4.0).max(200_000.0);
            self.target_bytes_per_sec = lan_kbps * 1000.0 / 8.0;
            self.max_burst_bytes = 64_000.0;
        } else {
            let headroom = if self.wan_mode {
                // Tight CBR frames stay compact without large pacer overshoot; keeping WAN
                // headroom to 1.06-1.12x prevents tripping residential ISP upload policers.
                if clamped_kbps >= 16_000 { 1.06 } else { 1.12 }
            } else {
                1.8
            };
            self.target_bytes_per_sec = (kbps * 1000.0 / 8.0) * headroom;
            self.max_burst_bytes = if self.wan_mode {
                (self.target_bytes_per_sec * 0.004).clamp(12_000.0, 16_000.0)
            } else {
                (self.target_bytes_per_sec * 0.005).clamp(16_000.0, 64_000.0)
            };
        }
    }

    pub fn push_urgent(&mut self, packet: Vec<u8>) {
        if self.urgent.len() >= 256 {
            self.urgent.pop_front();
        }
        self.urgent.push_back(packet);
    }

    pub fn push_retransmit(&mut self, packet: Vec<u8>) {
        if self.retransmit.len() >= 256 {
            self.retransmit.pop_front();
        }
        self.retransmit.push_back(packet);
    }

    /// Enqueue a complete encoded video frame's shards.
    /// Frame-aware queue management:
    /// - A new keyframe atomically replaces any queued stale frames (including an unfinished older
    ///   keyframe) so PLI-triggered IDRs never pile up back-to-back and congest WAN tunnels.
    /// - Never drops an already-encoded P-frame out of an active GOP (which would break the
    ///   reference chain of every subsequent P-frame and trigger an IDR storm). Backpressure is
    ///   enforced before encoding via `estimated_video_drain_ms()`.
    ///
    /// Returns the number of video packets dropped or evicted (stale queue clear + cap overflow).
    pub fn push_video_frame(
        &mut self,
        frame_id: u32,
        is_keyframe: bool,
        shards: Vec<Vec<u8>>,
    ) -> usize {
        let mut dropped = 0usize;
        if is_keyframe {
            let preserve_count = match self.in_flight_frame {
                Some((in_flight_fid, false)) => {
                    let tail = self
                        .video
                        .iter()
                        .take_while(|s| s.frame_id == in_flight_fid)
                        .count();
                    if tail > 0 && tail <= MAX_PRESERVED_IN_FLIGHT_TAIL_SHARDS {
                        tail
                    } else {
                        0
                    }
                }
                _ => 0,
            };
            if preserve_count > 0 {
                dropped = dropped.saturating_add(self.video.len().saturating_sub(preserve_count));
                while self.video.len() > preserve_count {
                    if let Some(evicted) = self.video.pop_back() {
                        self.queued_video_bytes =
                            self.queued_video_bytes.saturating_sub(evicted.bytes.len());
                    }
                }
            } else {
                dropped = dropped.saturating_add(self.video.len());
                self.video.clear();
                self.queued_video_bytes = 0;
                self.in_flight_frame = None;
            }
        }
        for bytes in shards {
            if self.video.len() >= self.max_video_packets {
                dropped = dropped.saturating_add(1);
                continue;
            }
            self.queued_video_bytes = self.queued_video_bytes.saturating_add(bytes.len());
            self.video.push_back(QueuedVideoShard {
                frame_id,
                is_keyframe,
                bytes,
            });
        }
        dropped
    }

    pub fn clear_video(&mut self) {
        self.video.clear();
        self.queued_video_bytes = 0;
        self.in_flight_frame = None;
        self.retransmit.clear();
    }

    fn pop_next_video_shard(&mut self) -> Option<Vec<u8>> {
        let shard = self.video.pop_front()?;
        self.queued_video_bytes = self.queued_video_bytes.saturating_sub(shard.bytes.len());
        if self
            .video
            .front()
            .is_some_and(|next| next.frame_id == shard.frame_id)
        {
            self.in_flight_frame = Some((shard.frame_id, shard.is_keyframe));
        } else {
            self.in_flight_frame = None;
        }
        Some(shard.bytes)
    }

    /// Estimated milliseconds required to finish draining currently queued video bytes.
    /// Used by the host encoder loop to apply clean pre-encode backpressure instead of
    /// encoding P-frames that would pile up behind an in-flight keyframe.
    pub fn estimated_video_drain_ms(&self) -> u64 {
        if self.bypass_pacing || self.queued_video_bytes == 0 {
            return 0;
        }
        ((self.queued_video_bytes as f64 / self.target_bytes_per_sec) * 1000.0).ceil() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.urgent.is_empty() && self.retransmit.is_empty() && self.video.is_empty()
    }

    pub fn video_queue_len(&self) -> usize {
        self.video.len()
    }

    fn refill(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.last_refill).as_secs_f64();
        if dt > 0.0 {
            self.last_refill = now;
            self.burst_budget_bytes =
                (self.burst_budget_bytes + dt * self.target_bytes_per_sec).min(self.max_burst_bytes);
        }
    }

    /// Pop up to `max_packets` packets eligible for transmission at `now` with their priority tier.
    pub fn pop_due_batch_prioritized(
        &mut self,
        now: Instant,
        max_packets: usize,
        out: &mut Vec<(PacerPriority, Vec<u8>)>,
    ) {
        out.clear();
        self.refill(now);
        while out.len() < max_packets {
            if let Some(pkt) = self.urgent.pop_front() {
                out.push((PacerPriority::Urgent, pkt));
                continue;
            }
            if let Some(pkt) = self.retransmit.pop_front() {
                self.burst_budget_bytes =
                    (self.burst_budget_bytes - pkt.len() as f64).max(-self.max_burst_bytes);
                out.push((PacerPriority::Retransmit, pkt));
                continue;
            }
            if self.bypass_pacing || self.burst_budget_bytes >= 0.0 {
                if let Some(bytes) = self.pop_next_video_shard() {
                    if !self.bypass_pacing {
                        self.burst_budget_bytes -= bytes.len() as f64;
                    }
                    out.push((PacerPriority::Video, bytes));
                    continue;
                }
            }
            break;
        }
    }

    /// Pop up to `max_packets` packets eligible for transmission at `now` under a single lock.
    pub fn pop_due_batch(&mut self, now: Instant, max_packets: usize, out: &mut Vec<Vec<u8>>) {
        out.clear();
        self.refill(now);
        while out.len() < max_packets {
            if let Some(pkt) = self.urgent.pop_front() {
                out.push(pkt);
                continue;
            }
            if let Some(pkt) = self.retransmit.pop_front() {
                self.burst_budget_bytes =
                    (self.burst_budget_bytes - pkt.len() as f64).max(-self.max_burst_bytes);
                out.push(pkt);
                continue;
            }
            if self.bypass_pacing || self.burst_budget_bytes >= 0.0 {
                if let Some(bytes) = self.pop_next_video_shard() {
                    if !self.bypass_pacing {
                        self.burst_budget_bytes -= bytes.len() as f64;
                    }
                    out.push(bytes);
                    continue;
                }
            }
            break;
        }
    }

    /// Pop the next packet eligible for transmission at `now`.
    pub fn pop_due(&mut self, now: Instant) -> Option<Vec<u8>> {
        self.refill(now);
        if let Some(pkt) = self.urgent.pop_front() {
            return Some(pkt);
        }
        if let Some(pkt) = self.retransmit.pop_front() {
            self.burst_budget_bytes = (self.burst_budget_bytes - pkt.len() as f64).max(-self.max_burst_bytes);
            return Some(pkt);
        }
        if self.bypass_pacing || self.burst_budget_bytes >= 0.0 {
            if let Some(bytes) = self.pop_next_video_shard() {
                if !self.bypass_pacing {
                    self.burst_budget_bytes -= bytes.len() as f64;
                }
                return Some(bytes);
            }
        }
        None
    }

    /// Earliest instant when the next queued packet becomes due.
    pub fn next_wakeup(&mut self, now: Instant) -> Option<Instant> {
        self.refill(now);
        if !self.urgent.is_empty() || !self.retransmit.is_empty() {
            return Some(now);
        }
        if self.video.is_empty() {
            return None;
        }
        if self.bypass_pacing || self.burst_budget_bytes >= 0.0 {
            return Some(now);
        }
        let deficit = -self.burst_budget_bytes;
        let wait_secs = (deficit / self.target_bytes_per_sec).clamp(0.0001, 0.05);
        Some(now + Duration::from_secs_f64(wait_secs))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacer_prioritizes_urgent_and_drops_stale_p_frames_on_keyframe() {
        let t0 = Instant::now();
        let mut pacer = MediaPacer::new(20_000, t0);
        pacer.push_video_frame(1, false, vec![vec![1u8; 1000]; 4]);
        pacer.push_video_frame(2, true, vec![vec![2u8; 1000]; 2]);
        pacer.push_urgent(vec![9u8; 64]);

        assert_eq!(pacer.video_queue_len(), 2);
        let first = pacer.pop_due(t0).unwrap();
        assert_eq!(first[0], 9);
        let second = pacer.pop_due(t0).unwrap();
        assert_eq!(second[0], 2);
    }

    #[test]
    fn pacer_never_breaks_gop_by_dropping_middle_p_frames_and_reports_drain_ms() {
        let t0 = Instant::now();
        let mut pacer = MediaPacer::new(6_000, t0);
        // Queue a ~150KB IDR followed by 4 consecutive P-frames.
        pacer.push_video_frame(10, true, vec![vec![10u8; 1000]; 150]);
        for fid in 11..=14 {
            pacer.push_video_frame(fid, false, vec![vec![fid as u8; 1000]; 2]);
        }
        // All 150 + 8 packets must remain intact (zero middle P-frame amputations).
        assert_eq!(pacer.video_queue_len(), 158);
        assert!(pacer.estimated_video_drain_ms() > 50);
    }

    #[test]
    fn pacer_replaces_stale_keyframe_and_caps_wan_burst() {
        let t0 = Instant::now();
        let mut pacer = MediaPacer::new(45_000, t0);
        pacer.set_wan_mode(true);
        assert!(pacer.max_burst_bytes <= 16_000.0);

        pacer.push_video_frame(1, true, vec![vec![1u8; 1000]; 300]);
        assert_eq!(pacer.video_queue_len(), 300);

        pacer.push_video_frame(2, true, vec![vec![2u8; 1000]; 120]);
        assert_eq!(pacer.video_queue_len(), 120);
        let first = pacer.pop_due(t0).unwrap();
        assert_eq!(first[0], 2);
    }

    #[test]
    fn lan_smoothing_emits_normal_p_frame_immediately_and_paces_huge_idr_in_batches() {
        let t0 = Instant::now();
        let mut pacer = MediaPacer::new(25_000, t0);
        pacer.set_lan_smoothing(true);

        // Normal 30 KB P-frame should burst out immediately in one batch (0 ms delay).
        pacer.push_video_frame(1, false, vec![vec![1u8; 1000]; 30]);
        let mut batch = Vec::new();
        pacer.pop_due_batch(t0, 32, &mut batch);
        assert_eq!(batch.len(), 30);
        assert_eq!(pacer.video_queue_len(), 0);

        // Huge 450 KB 4K IDR should pace smoothly instead of dumping all 450 packets at t0,
        // while staying well under the 40 ms pre-encode backpressure ceiling.
        let t1 = t0 + Duration::from_millis(16);
        pacer.push_video_frame(2, true, vec![vec![2u8; 1000]; 450]);
        assert!(pacer.estimated_video_drain_ms() < 40);
        let mut emitted_at_t1 = 0usize;
        loop {
            pacer.pop_due_batch(t1, 32, &mut batch);
            if batch.is_empty() {
                break;
            }
            emitted_at_t1 += batch.len();
        }
        assert!(emitted_at_t1 >= 60 && emitted_at_t1 < 100);
        assert!(pacer.video_queue_len() > 350);
    }

    #[test]
    fn pacer_reports_dropped_packets_and_tags_prioritized_batch() {
        let t0 = Instant::now();
        let mut pacer = MediaPacer::new(20_000, t0);
        assert_eq!(pacer.push_video_frame(1, false, vec![vec![1u8; 1000]; 4]), 0);
        // Keyframe evicts the 4 queued stale P-frame packets.
        assert_eq!(pacer.push_video_frame(2, true, vec![vec![2u8; 1000]; 2]), 4);
        pacer.push_retransmit(vec![7u8; 1000]);
        pacer.push_urgent(vec![9u8; 64]);

        let mut batch = Vec::new();
        pacer.pop_due_batch_prioritized(t0, 8, &mut batch);
        assert_eq!(batch.len(), 4);
        assert_eq!(batch[0].0, PacerPriority::Urgent);
        assert_eq!(batch[1].0, PacerPriority::Retransmit);
        assert_eq!(batch[2].0, PacerPriority::Video);
        assert_eq!(batch[3].0, PacerPriority::Video);
    }

    #[test]
    fn pacer_preserves_short_in_flight_p_frame_tail_when_idr_arrives_and_drops_unstarted_frames() {
        let t0 = Instant::now();
        let mut pacer = MediaPacer::new(20_000, t0);
        pacer.set_wan_mode(true);
        // Frame 1 (12 shards) begins sending (first 4 shards popped -> 8 tail shards left <= 24).
        // Frame 2 (10 shards) is queued behind Frame 1 and has NOT started sending.
        pacer.push_video_frame(1, false, vec![vec![1u8; 1000]; 12]);
        pacer.push_video_frame(2, false, vec![vec![2u8; 1000]; 10]);

        for _ in 0..4 {
            let pkt = pacer.pop_due(t0).unwrap();
            assert_eq!(pkt[0], 1);
        }
        // New IDR (Frame 3, 6 shards) arrives: must preserve Frame 1's 8 remaining tail shards,
        // evict Frame 2's 10 unstarted shards, and append Frame 3 behind Frame 1's tail.
        let dropped = pacer.push_video_frame(3, true, vec![vec![3u8; 1000]; 6]);
        assert_eq!(dropped, 10);
        assert_eq!(pacer.video_queue_len(), 14);

        let mut t = t0;
        let mut order = Vec::new();
        while !pacer.is_empty() {
            if let Some(pkt) = pacer.pop_due(t) {
                order.push(pkt[0]);
            } else {
                t += Duration::from_millis(2);
            }
        }
        assert_eq!(order, vec![1, 1, 1, 1, 1, 1, 1, 1, 3, 3, 3, 3, 3, 3]);
    }
}
