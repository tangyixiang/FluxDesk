use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Maximum RTT for selective NACK retransmission (150 ms covers LAN + EasyTier P2P + most WAN).
pub const MAX_NACK_RTT: Duration = Duration::from_millis(150);

/// Maximum NACK attempts for the same `(frame_id, block_idx, base_shard_idx)` window.
const MAX_NACK_ATTEMPTS: u8 = 2;

/// Action emitted by the latency-graded loss recovery scheduler:
/// Tier 1: Multi-block RS-FEC (0 ms local recovery in `FrameReassembler`)
/// Tier 2: Fast UDP selective NACK (`RTT <= 150 ms`, up to 2 attempts)
/// Tier 3: Throttled PLI / FIR (`>= max(350 ms, 3 * RTT)`)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryAction {
    SendNackBlock {
        session_epoch: u32,
        frame_id: u32,
        block_idx: u8,
        base_shard_idx: u16,
        missing_bitmap: u64,
    },
    RequestKeyFrame {
        session_epoch: u32,
        last_good_frame_id: Option<u32>,
    },
}

/// Schedules fast UDP NACK and throttled PLI requests without flooding congested links.
#[derive(Debug)]
pub struct RecoveryScheduler {
    last_pli: Option<Instant>,
    nack_history: HashMap<(u32, u8, u16), (u8, Instant)>,
}

impl Default for RecoveryScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl RecoveryScheduler {
    pub fn new() -> Self {
        Self {
            last_pli: None,
            nack_history: HashMap::new(),
        }
    }

    pub fn reset(&mut self) {
        self.last_pli = None;
        self.nack_history.clear();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_incomplete_block_range(
        &mut self,
        session_epoch: u32,
        frame_id: u32,
        block_idx: u8,
        base_shard_idx: u16,
        missing_bitmap: u64,
        last_good_frame_id: Option<u32>,
        rtt: Duration,
        now: Instant,
    ) -> Option<RecoveryAction> {
        if self.nack_history.len() > 128 {
            self.nack_history
                .retain(|_, (_, ts)| now.saturating_duration_since(*ts) < Duration::from_secs(1));
        }

        // Tier 2: Selective NACK up to 150 ms RTT, with up to 2 attempts spaced by >= max(12ms, 1.1*RTT).
        if rtt <= MAX_NACK_RTT && missing_bitmap != 0 {
            let key = (frame_id, block_idx, base_shard_idx);
            let retry_gap = Duration::from_millis(12).max(rtt + rtt / 10);
            match self.nack_history.get_mut(&key) {
                None => {
                    self.nack_history.insert(key, (1, now));
                    return Some(RecoveryAction::SendNackBlock {
                        session_epoch,
                        frame_id,
                        block_idx,
                        base_shard_idx,
                        missing_bitmap,
                    });
                }
                Some((attempts, last_at)) => {
                    if *attempts < MAX_NACK_ATTEMPTS
                        && now.saturating_duration_since(*last_at) >= retry_gap
                    {
                        *attempts += 1;
                        *last_at = now;
                        return Some(RecoveryAction::SendNackBlock {
                            session_epoch,
                            frame_id,
                            block_idx,
                            base_shard_idx,
                            missing_bitmap,
                        });
                    }
                    if *attempts < MAX_NACK_ATTEMPTS {
                        return None;
                    }
                }
            }
        }

        // Tier 3: Throttled PLI / FIR only after NACK budget is exhausted or RTT > 150 ms.
        let cooldown = Duration::from_millis(350)
            .max(rtt.saturating_mul(3))
            .min(Duration::from_millis(1200));
        let can_pli = self
            .last_pli
            .map(|prev| now.saturating_duration_since(prev) >= cooldown)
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
    fn nack_operates_up_to_150ms_rtt_before_falling_back_to_pli() {
        let t0 = Instant::now();
        let mut sched = RecoveryScheduler::new();

        // 80ms RTT WAN link -> first NACK fires immediately
        assert_eq!(
            sched.on_incomplete_block_range(
                1,
                10,
                0,
                0,
                0b101,
                Some(9),
                Duration::from_millis(80),
                t0
            ),
            Some(RecoveryAction::SendNackBlock {
                session_epoch: 1,
                frame_id: 10,
                block_idx: 0,
                base_shard_idx: 0,
                missing_bitmap: 0b101,
            })
        );

        // Second NACK after 1.1 * RTT (~95ms)
        assert_eq!(
            sched.on_incomplete_block_range(
                1,
                10,
                0,
                0,
                0b101,
                Some(9),
                Duration::from_millis(80),
                t0 + Duration::from_millis(100)
            ),
            Some(RecoveryAction::SendNackBlock {
                session_epoch: 1,
                frame_id: 10,
                block_idx: 0,
                base_shard_idx: 0,
                missing_bitmap: 0b101,
            })
        );

        // Third check escalates to PLI
        assert_eq!(
            sched.on_incomplete_block_range(
                1,
                10,
                0,
                0,
                0b101,
                Some(9),
                Duration::from_millis(80),
                t0 + Duration::from_millis(200)
            ),
            Some(RecoveryAction::RequestKeyFrame {
                session_epoch: 1,
                last_good_frame_id: Some(9),
            })
        );
    }
}
