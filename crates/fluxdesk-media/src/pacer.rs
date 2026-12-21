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

#[derive(Debug, Clone)]
struct QueuedVideoPacket {
    is_keyframe: bool,
    bytes: Vec<u8>,
}

/// Frame-aware microsecond-smooth packet pacer preventing UDP microbursts from overflowing
/// Wi-Fi, router, or EasyTier tunnel queues.
pub struct MediaPacer {
    target_bytes_per_sec: f64,
    burst_budget_bytes: f64,
    max_burst_bytes: f64,
    bypass_pacing: bool,
    last_refill: Instant,
    urgent: VecDeque<Vec<u8>>,
    retransmit: VecDeque<Vec<u8>>,
    video: VecDeque<QueuedVideoPacket>,
    queued_video_bytes: usize,
    max_video_packets: usize,
}

impl MediaPacer {
    pub fn new(initial_bitrate_kbps: u32, now: Instant) -> Self {
        let mut pacer = Self {
            target_bytes_per_sec: 1.0,
            burst_budget_bytes: 0.0,
            max_burst_bytes: 16_000.0,
            bypass_pacing: false,
            last_refill: now,
            urgent: VecDeque::with_capacity(64),
            retransmit: VecDeque::with_capacity(128),
            video: VecDeque::with_capacity(512),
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
    }

    /// Update pacing rate with 1.8x pacing headroom (WebRTC-style burst smoothing) so 2K
    /// keyframes drain briskly without stalling subsequent frames or flooding WAN queues.
    pub fn set_target_bitrate_kbps(&mut self, bitrate_kbps: u32) {
        let kbps = f64::from(bitrate_kbps.max(2_000));
        self.target_bytes_per_sec = (kbps * 1000.0 / 8.0) * 1.8;
        // 5ms pacing window (~16-64 KB) avoids Windows timer quantization stalls
        // while still smoothing large WAN/EasyTier keyframes across multiple bursts.
        self.max_burst_bytes = (self.target_bytes_per_sec * 0.005).clamp(16_000.0, 64_000.0);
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
    /// - A new keyframe atomically drops any queued stale P-frames so the IDR is never stuck behind them.
    /// - Never drops an already-encoded P-frame out of an active GOP (which would break the
    ///   reference chain of every subsequent P-frame and trigger an IDR storm). Backpressure is
    ///   enforced before encoding via `estimated_video_drain_ms()`.
    pub fn push_video_frame(&mut self, _frame_id: u32, is_keyframe: bool, shards: Vec<Vec<u8>>) {
        if is_keyframe {
            self.video.retain(|p| p.is_keyframe);
            self.queued_video_bytes = self.video.iter().map(|p| p.bytes.len()).sum();
        }
        for bytes in shards {
            if self.video.len() >= self.max_video_packets {
                break;
            }
            self.queued_video_bytes = self.queued_video_bytes.saturating_add(bytes.len());
            self.video.push_back(QueuedVideoPacket {
                is_keyframe,
                bytes,
            });
        }
    }

    pub fn clear_video(&mut self) {
        self.video.clear();
        self.queued_video_bytes = 0;
        self.retransmit.clear();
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
            if let Some(pkt) = self.video.pop_front() {
                self.queued_video_bytes = self.queued_video_bytes.saturating_sub(pkt.bytes.len());
                if !self.bypass_pacing {
                    self.burst_budget_bytes -= pkt.bytes.len() as f64;
                }
                return Some(pkt.bytes);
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
}
