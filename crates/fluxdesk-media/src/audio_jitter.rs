use std::collections::BTreeMap;

use fluxdesk_proto::AudioDatagram;

/// Target audio micro-buffer depth in milliseconds for LAN (10-15 ms).
pub const LAN_AUDIO_JITTER_TARGET_MS: u32 = 12;

/// Target audio micro-buffer depth in milliseconds for WAN / EasyTier (20-40 ms).
pub const WAN_AUDIO_JITTER_TARGET_MS: u32 = 30;

/// Maximum allowable audio lag behind video before gentle 1.03x catch-up activates (30 ms).
pub const AV_SYNC_CATCHUP_THRESHOLD_US: i64 = 30_000;

/// Hysteresis release threshold once audio has caught back up to video (12 ms).
pub const AV_SYNC_RELEASE_THRESHOLD_US: i64 = 12_000;

/// Severe audio staleness threshold above which late frames are discarded (120 ms).
pub const AV_SYNC_DROP_THRESHOLD_US: i64 = 120_000;

/// Upper sanity bound for A/V clock delta (500 ms). Deltas above this indicate
/// video capture stall or clock epoch mismatch, not real audio lag, so audio
/// continues playing rather than dropping 100% of frames.
pub const AV_SYNC_MAX_SANE_LAG_US: i64 = 500_000;

/// Subtle playback speed ratio used during audio catch-up (video is never delayed).
pub const AV_SYNC_CATCHUP_RATE: f32 = 1.03;

/// Output of popping the next audio slot from `AudioJitterBuffer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioPop {
    /// Deliver the next in-order Opus packet.
    Packet(AudioDatagram),
    /// Expected sequence was lost; invoke Opus Packet Loss Concealment (PLC).
    Plc,
    /// Buffer is still priming or empty; output silence without advancing sequence.
    Hold,
}

/// Sans-I/O audio jitter buffer with video-master A/V sync drift tracking.
/// Video frames are strictly never delayed; audio maintains a tiny 10-15 ms (LAN) or
/// 20-40 ms (WAN) micro-buffer and accelerates slightly (1.03x) if lagging video > 30 ms.
#[derive(Debug)]
pub struct AudioJitterBuffer {
    target_ms: u32,
    frame_ms: u8,
    primed: bool,
    next_seq: Option<u32>,
    queue: BTreeMap<u32, AudioDatagram>,
    max_packets: usize,
    last_video_pts_us: Option<u32>,
    last_audio_pts_us: Option<u32>,
    video_stale: bool,
    catching_up: bool,
    plc_count: u64,
    dropped_late: u64,
}

impl AudioJitterBuffer {
    pub fn new(is_wan: bool, frame_ms: u8) -> Self {
        let frame_ms = frame_ms.clamp(2, 20);
        let target_ms = if is_wan {
            WAN_AUDIO_JITTER_TARGET_MS
        } else {
            LAN_AUDIO_JITTER_TARGET_MS
        };
        Self {
            target_ms,
            frame_ms,
            primed: false,
            next_seq: None,
            queue: BTreeMap::new(),
            max_packets: 64,
            last_video_pts_us: None,
            last_audio_pts_us: None,
            video_stale: false,
            catching_up: false,
            plc_count: 0,
            dropped_late: 0,
        }
    }

    pub fn set_wan_mode(&mut self, is_wan: bool) {
        self.target_ms = if is_wan {
            WAN_AUDIO_JITTER_TARGET_MS
        } else {
            LAN_AUDIO_JITTER_TARGET_MS
        };
    }

    pub fn target_packets(&self) -> usize {
        ((self.target_ms + u32::from(self.frame_ms) - 1) / u32::from(self.frame_ms)).max(2) as usize
    }

    pub fn buffered_packets(&self) -> usize {
        self.queue.len()
    }

    pub fn plc_count(&self) -> u64 {
        self.plc_count
    }

    pub fn dropped_late(&self) -> u64 {
        self.dropped_late
    }

    /// Update the master video clock timestamp (sender monotonic microseconds).
    pub fn update_video_pts(&mut self, video_pts_us: u32) {
        self.last_video_pts_us = Some(video_pts_us);
        self.video_stale = false;
        self.recompute_catchup();
    }

    /// Mark whether the video stream has stopped delivering fresh frames (e.g. static desktop).
    /// When stale, audio sync pauses catch-up and late-drop checks so audio plays cleanly.
    pub fn set_video_stale(&mut self, stale: bool) {
        self.video_stale = stale;
        if stale {
            self.catching_up = false;
        }
    }

    /// Clear video reference timestamp across stream epoch / profile switches.
    pub fn on_epoch_change(&mut self) {
        self.last_video_pts_us = None;
        self.video_stale = false;
        self.catching_up = false;
    }

    /// Current playback rate multiplier (`1.0` nominal, `1.03` when catching up > 30 ms lag).
    pub fn playback_rate(&self) -> f32 {
        if self.catching_up {
            AV_SYNC_CATCHUP_RATE
        } else {
            1.0
        }
    }

    /// Estimated audio lag behind video in microseconds (`> 0` means audio is behind video).
    pub fn av_lag_us(&self) -> i64 {
        match (self.last_video_pts_us, self.last_audio_pts_us) {
            (Some(v), Some(a)) => i64::from(v.wrapping_sub(a) as i32),
            _ => 0,
        }
    }

    /// Enqueue an incoming Opus audio datagram in sequence order.
    pub fn push(&mut self, pkt: AudioDatagram) {
        if pkt.frame_ms > 0 {
            self.frame_ms = pkt.frame_ms.clamp(2, 20);
        }
        if let Some(expected) = self.next_seq {
            if seq_before(pkt.seq, expected) {
                self.dropped_late += 1;
                return;
            }
        } else {
            self.next_seq = Some(pkt.seq);
        }

        // Discard genuinely stale audio packets (120 ms .. 500 ms behind active video clock).
        // Larger deltas (> 500 ms) indicate clock skew or stalled video; keep playing audio.
        if !self.video_stale {
            if let Some(v_pts) = self.last_video_pts_us {
                let lag = i64::from(v_pts.wrapping_sub(pkt.pts_us) as i32);
                if lag > AV_SYNC_DROP_THRESHOLD_US && lag < AV_SYNC_MAX_SANE_LAG_US {
                    self.dropped_late += 1;
                    if let Some(expected) = self.next_seq {
                        if !seq_before(pkt.seq, expected) {
                            self.next_seq = Some(pkt.seq.wrapping_add(1));
                        }
                    }
                    return;
                }
            }
        }

        self.queue.insert(pkt.seq, pkt);

        // Trim overflow from the front to cap buffering latency strictly.
        let cap = self.target_packets().saturating_mul(3).min(self.max_packets).max(6);
        while self.queue.len() > cap {
            if let Some((&oldest_seq, _)) = self.queue.iter().next() {
                self.queue.remove(&oldest_seq);
                self.next_seq = Some(oldest_seq.wrapping_add(1));
                self.dropped_late += 1;
            }
        }

        if !self.primed && self.queue.len() >= self.target_packets() {
            self.primed = true;
        }
    }

    /// Pop the next scheduled audio frame for playback, triggering PLC on lost gaps.
    pub fn pop_next(&mut self) -> AudioPop {
        if !self.primed {
            return AudioPop::Hold;
        }
        let Some(expected) = self.next_seq else {
            return AudioPop::Hold;
        };

        if let Some(pkt) = self.queue.remove(&expected) {
            self.next_seq = Some(expected.wrapping_add(1));
            self.last_audio_pts_us = Some(pkt.pts_us);
            self.recompute_catchup();
            return AudioPop::Packet(pkt);
        }

        // If a newer packet is already waiting in the queue, declare `expected` lost and invoke PLC.
        if let Some(&first_available) = self.queue.keys().next() {
            let gap = first_available.wrapping_sub(expected);
            if gap <= 8 {
                self.next_seq = Some(expected.wrapping_add(1));
                self.plc_count += 1;
                return AudioPop::Plc;
            }
            // Large discontinuity (e.g. DTX silence pause): resynchronize sequence cleanly.
            self.next_seq = Some(first_available);
            if let Some(pkt) = self.queue.remove(&first_available) {
                self.next_seq = Some(first_available.wrapping_add(1));
                self.last_audio_pts_us = Some(pkt.pts_us);
                self.recompute_catchup();
                return AudioPop::Packet(pkt);
            }
        }

        // Underrun: fall back to re-priming after emitting silence.
        self.primed = false;
        AudioPop::Hold
    }

    pub fn reset(&mut self) {
        self.primed = false;
        self.next_seq = None;
        self.queue.clear();
        self.catching_up = false;
    }

    fn recompute_catchup(&mut self) {
        if self.video_stale {
            self.catching_up = false;
            return;
        }
        let lag = self.av_lag_us();
        if lag > AV_SYNC_CATCHUP_THRESHOLD_US && lag < AV_SYNC_MAX_SANE_LAG_US {
            self.catching_up = true;
        } else if lag <= AV_SYNC_RELEASE_THRESHOLD_US || lag >= AV_SYNC_MAX_SANE_LAG_US {
            self.catching_up = false;
        }
    }
}

fn seq_before(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_pkt(seq: u32, pts_us: u32, frame_ms: u8) -> AudioDatagram {
        AudioDatagram {
            session_epoch: 1,
            seq,
            pts_us,
            frame_ms,
            opus_payload: vec![seq as u8; 40],
        }
    }

    #[test]
    fn reorders_out_of_order_packets_and_invokes_plc_on_loss() {
        let mut jb = AudioJitterBuffer::new(false, 5);
        // LAN target = 12 ms -> 3 packets at 5 ms
        jb.push(mk_pkt(1, 5_000, 5));
        jb.push(mk_pkt(3, 15_000, 5)); // seq 2 missing
        jb.push(mk_pkt(4, 20_000, 5));

        assert!(matches!(jb.pop_next(), AudioPop::Packet(p) if p.seq == 1));
        assert_eq!(jb.pop_next(), AudioPop::Plc);
        assert_eq!(jb.plc_count(), 1);
        assert!(matches!(jb.pop_next(), AudioPop::Packet(p) if p.seq == 3));
        assert!(matches!(jb.pop_next(), AudioPop::Packet(p) if p.seq == 4));
    }

    #[test]
    fn triggers_catchup_rate_when_audio_lags_video_over_30ms() {
        let mut jb = AudioJitterBuffer::new(true, 10);
        for i in 1..=4 {
            jb.push(mk_pkt(i, i * 10_000, 10));
        }
        // Video is at 60 ms, audio pops at 10 ms -> 50 ms lag (> 30 ms)
        jb.update_video_pts(60_000);
        let _ = jb.pop_next();
        assert!((jb.playback_rate() - AV_SYNC_CATCHUP_RATE).abs() < 1e-4);

        // Once audio catches up to within 12 ms of video, rate returns to 1.0
        jb.update_video_pts(45_000);
        let _ = jb.pop_next(); // 20ms
        let _ = jb.pop_next(); // 30ms
        let _ = jb.pop_next(); // 40ms -> lag = 5 ms <= 12 ms
        assert!((jb.playback_rate() - 1.0).abs() < 1e-4);
    }

    #[test]
    fn clock_mismatch_and_stale_video_never_drop_all_audio() {
        let mut jb = AudioJitterBuffer::new(false, 5);
        // Video PTS ahead by 600 ms (> AV_SYNC_MAX_SANE_LAG_US) -> must not drop audio
        jb.update_video_pts(650_000);
        for i in 1..=4 {
            jb.push(mk_pkt(i, i * 5_000, 5));
        }
        assert_eq!(jb.dropped_late(), 0);
        assert!(matches!(jb.pop_next(), AudioPop::Packet(p) if p.seq == 1));
        assert!((jb.playback_rate() - 1.0).abs() < 1e-4);

        // Stale video with 200 ms lag also must not drop audio
        jb.update_video_pts(230_000);
        jb.set_video_stale(true);
        jb.push(mk_pkt(5, 25_000, 5));
        assert_eq!(jb.dropped_late(), 0);
        assert!((jb.playback_rate() - 1.0).abs() < 1e-4);

        // Epoch change clears video PTS reference
        jb.on_epoch_change();
        assert_eq!(jb.av_lag_us(), 0);
    }
}
