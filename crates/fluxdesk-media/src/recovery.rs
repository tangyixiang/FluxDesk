use std::time::{Duration, Instant};

/// Action emitted by the 4-tier latency-graded loss recovery scheduler:
/// Tier 1: RS-FEC (handled directly in `FrameReassembler`)
/// Tier 2: Single-shot NACK (`RTT < 35 ms`)
/// Tier 3: RPSI (Reference Picture Selection Indication when encoder supports LTR)
/// Tier 4: Throttled PLI / FIR (`>= max(200 ms, 3 * RTT)`)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryAction {
    /// Request single retransmission of missing shards (only when RTT < 35 ms).
    SendNack {
        session_epoch: u32,
        frame_id: u32,
        missing_bitmap: u64,
    },
    /// Request single retransmission of missing shards starting at `base_shard_idx` (> 0).
    SendNackRange {
        session_epoch: u32,
        frame_id: u32,
        base_shard_idx: u16,
        missing_bitmap: u64,
    },
    /// Anchor prediction to the latest intact decoded reference frame without emitting an IDR spike.
    SendRpsi {
        session_epoch: u32,
        reference_frame_id: u32,
    },
    /// Request throttled IDR keyframe (PLI/FIR).
    RequestKeyFrame {
        session_epoch: u32,
        last_good_frame_id: Option<u32>,
    },
}

/// Schedules NACK, RPSI, and PLI requests without flooding congested links.
#[derive(Debug)]
pub struct RecoveryScheduler {
    encoder_supports_ltr: bool,
    last_rpsi: Option<Instant>,
    last_pli: Option<Instant>,
    last_nacked: Option<(u32, u16)>,
}

impl Default for RecoveryScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl RecoveryScheduler {
    pub fn new() -> Self {
        Self {
            encoder_supports_ltr: false,
            last_rpsi: None,
            last_pli: None,
            last_nacked: None,
        }
    }

    pub fn with_ltr_support(mut self, enabled: bool) -> Self {
        self.encoder_supports_ltr = enabled;
        self
    }

    pub fn set_ltr_support(&mut self, enabled: bool) {
        self.encoder_supports_ltr = enabled;
    }

    pub fn on_incomplete_frame(
        &mut self,
        session_epoch: u32,
        frame_id: u32,
        missing_bitmap: u64,
        last_good_frame_id: Option<u32>,
        rtt: Duration,
        now: Instant,
    ) -> Option<RecoveryAction> {
        self.on_incomplete_frame_range(
            session_epoch,
            frame_id,
            0,
            missing_bitmap,
            last_good_frame_id,
            rtt,
            now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_incomplete_frame_range(
        &mut self,
        session_epoch: u32,
        frame_id: u32,
        base_shard_idx: u16,
        missing_bitmap: u64,
        last_good_frame_id: Option<u32>,
        rtt: Duration,
        now: Instant,
    ) -> Option<RecoveryAction> {
        // Tier 2: Single-shot NACK per 64-shard window when RTT < 35 ms and bitmap is known.
        if rtt < Duration::from_millis(35)
            && missing_bitmap != 0
            && self.last_nacked != Some((frame_id, base_shard_idx))
        {
            self.last_nacked = Some((frame_id, base_shard_idx));
            if base_shard_idx == 0 {
                return Some(RecoveryAction::SendNack {
                    session_epoch,
                    frame_id,
                    missing_bitmap,
                });
            }
            return Some(RecoveryAction::SendNackRange {
                session_epoch,
                frame_id,
                base_shard_idx,
                missing_bitmap,
            });
        }

        // Tier 3: RPSI anchoring when encoder supports LTR and a good reference exists.
        if self.encoder_supports_ltr {
            if let Some(ref_fid) = last_good_frame_id {
                let rpsi_cooldown = Duration::from_millis(60).max(rtt.saturating_mul(2));
                let can_rpsi = self
                    .last_rpsi
                    .map(|prev| now.duration_since(prev) >= rpsi_cooldown)
                    .unwrap_or(true);
                if can_rpsi {
                    self.last_rpsi = Some(now);
                    return Some(RecoveryAction::SendRpsi {
                        session_epoch,
                        reference_frame_id: ref_fid,
                    });
                }
            }
        }

        // Tier 4: Throttled PLI / FIR with cooldown >= max(200 ms, 3 * RTT).
        let cooldown = Duration::from_millis(200).max(rtt.saturating_mul(3));
        let can_pli = self
            .last_pli
            .map(|prev| now.duration_since(prev) >= cooldown)
            .unwrap_or(true);
        if can_pli {
            self.last_pli = Some(now);
            return Some(RecoveryAction::RequestKeyFrame {
                session_epoch,
                last_good_frame_id,
            });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_follows_four_tier_latency_ladder() {
        let t0 = Instant::now();
        let mut sched = RecoveryScheduler::new().with_ltr_support(true);

        // Low RTT (< 35ms) -> Tier 2 NACK first
        assert_eq!(
            sched.on_incomplete_frame(1, 10, 0b101, Some(9), Duration::from_millis(12), t0),
            Some(RecoveryAction::SendNack {
                session_epoch: 1,
                frame_id: 10,
                missing_bitmap: 0b101,
            })
        );

        // High RTT (40ms >= 35ms) with LTR -> Tier 3 RPSI instead of giant IDR
        assert_eq!(
            sched.on_incomplete_frame(
                1,
                11,
                0b10,
                Some(9),
                Duration::from_millis(40),
                t0 + Duration::from_millis(50),
            ),
            Some(RecoveryAction::SendRpsi {
                session_epoch: 1,
                reference_frame_id: 9,
            })
        );

        // Without LTR -> Tier 4 throttled PLI
        sched.set_ltr_support(false);
        assert_eq!(
            sched.on_incomplete_frame(
                1,
                12,
                0b10,
                Some(9),
                Duration::from_millis(40),
                t0 + Duration::from_millis(100),
            ),
            Some(RecoveryAction::RequestKeyFrame {
                session_epoch: 1,
                last_good_frame_id: Some(9),
            })
        );
        // Second PLI within 200 ms cooldown is suppressed
        assert_eq!(
            sched.on_incomplete_frame(
                1,
                13,
                0b10,
                Some(9),
                Duration::from_millis(40),
                t0 + Duration::from_millis(200),
            ),
            None
        );

        // NACK range above shard 64 emits SendNackRange
        assert_eq!(
            sched.on_incomplete_frame_range(
                1,
                20,
                64,
                0b100,
                Some(19),
                Duration::from_millis(3),
                t0 + Duration::from_millis(250),
            ),
            Some(RecoveryAction::SendNackRange {
                session_epoch: 1,
                frame_id: 20,
                base_shard_idx: 64,
                missing_bitmap: 0b100,
            })
        );
    }
}
