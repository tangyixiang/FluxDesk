use std::collections::HashMap;

use anyhow::{Result, bail};
use reed_solomon_turbo::ReedSolomon;

/// Compute dynamic FEC parity shard count `m` for `k` data shards in a single RS block.
/// - Keyframes always attach parity (`>= 25%` default, or `15%` on clean low-RTT direct P2P).
/// - WAN paths (`is_wan == true`) always attach at least 1 parity shard even on 1-3 shard P-frames
///   so single random UDP packet drops recover in 0 ms without triggering an IDR storm.
/// - Clean LAN (`!is_wan && loss_rate < 0.2% && k < 24`) skips FEC on small P-frames for 0% overhead.
pub fn compute_parity_shards(
    data_shards: u16,
    is_keyframe: bool,
    loss_rate: f32,
    is_wan: bool,
) -> u16 {
    compute_parity_shards_for_rtt(data_shards, is_keyframe, loss_rate, is_wan, 0.0)
}

/// Compute the effective FEC parity overhead ratio (`parity / data`, in `0.0..=0.50`) for the
/// given link loss rate, route class, and RTT. Shared by both the packetizer and host bitrate
/// conservation so `wire_budget_kbps = enc_bitrate_kbps * (1 + fec_ratio)`.
pub fn compute_fec_overhead_ratio(
    is_keyframe: bool,
    loss_rate: f32,
    is_wan: bool,
    rtt_ms: f32,
) -> f32 {
    let clean_loss = loss_rate.clamp(0.0, 1.0);
    if !is_keyframe && !is_wan && clean_loss < 0.002 {
        return 0.0;
    }

    let clean_low_rtt_wan =
        is_wan && rtt_ms.is_finite() && rtt_ms > 0.0 && rtt_ms <= 30.0 && clean_loss < 0.005;
    let base_overhead = if clean_low_rtt_wan {
        0.06
    } else if is_wan {
        0.12
    } else {
        0.05
    };
    let mut ratio = (clean_loss * 2.2 + base_overhead).min(0.50);
    if is_keyframe {
        let idr_floor = if clean_low_rtt_wan { 0.15 } else { 0.25 };
        ratio = ratio.max(idr_floor);
    }
    ratio
}

/// Partition a total wire pacing budget into the video encoder target bitrate after accounting
/// for active Reed-Solomon FEC parity overhead, keeping `enc * (1 + fec_ratio) <= wire_budget`.
pub fn video_bitrate_for_wire_budget(
    wire_budget_kbps: u32,
    fec_ratio: f32,
    min_video_kbps: u32,
) -> u32 {
    let safe_ratio = fec_ratio.clamp(0.0, 0.50);
    let enc = ((wire_budget_kbps as f32) / (1.0 + safe_ratio)).round() as u32;
    let floor = min_video_kbps.min(wire_budget_kbps).max(1_000);
    enc.clamp(floor, wire_budget_kbps.max(1_000))
}

/// RTT-aware variant of [`compute_parity_shards`] that trims baseline WAN FEC overhead on
/// clean low-RTT direct P2P paths (`0 < rtt_ms <= 30`, `loss < 0.5%`) where selective NACK
/// recovers rare bursts in ~15 ms, reducing large-keyframe shard bursts and uplink overhead.
pub fn compute_parity_shards_for_rtt(
    data_shards: u16,
    is_keyframe: bool,
    loss_rate: f32,
    is_wan: bool,
    rtt_ms: f32,
) -> u16 {
    if data_shards == 0 {
        return 0;
    }
    let clean_loss = loss_rate.clamp(0.0, 1.0);
    if !is_keyframe && !is_wan && clean_loss < 0.002 && data_shards < 24 {
        return 0;
    }

    let ratio = if !is_keyframe && !is_wan && clean_loss < 0.002 {
        // Large LAN P-frames (>= 24 shards) keep minimal 5% safety parity.
        0.05
    } else {
        compute_fec_overhead_ratio(is_keyframe, clean_loss, is_wan, rtt_ms)
    };

    let mut desired = (f32::from(data_shards) * ratio).ceil() as u16;
    if is_wan || is_keyframe {
        desired = desired.max(1);
    }
    if is_keyframe && data_shards >= 2 {
        desired = desired.max(2);
    }
    let max_allowed = 256u16.saturating_sub(data_shards);
    desired.min(max_allowed)
}

/// Systematic Reed-Solomon GF(2^8) encoder/decoder cache for video frame FEC.
#[derive(Default)]
pub struct FecCodec {
    codecs: HashMap<(usize, usize), ReedSolomon>,
}

impl FecCodec {
    pub fn new() -> Self {
        Self::default()
    }

    fn get_or_create(&mut self, k: usize, m: usize) -> Result<&ReedSolomon> {
        if !self.codecs.contains_key(&(k, m)) {
            let rs = ReedSolomon::new(k, m)
                .map_err(|e| anyhow::anyhow!("invalid RS({k}, {m}) parameters: {e:?}"))?;
            self.codecs.insert((k, m), rs);
        }
        Ok(&self.codecs[&(k, m)])
    }

    pub fn encode_parity(
        &mut self,
        data_shards: &[Vec<u8>],
        parity_shards: usize,
        shard_len: usize,
    ) -> Result<Vec<Vec<u8>>> {
        if parity_shards == 0 {
            return Ok(Vec::new());
        }
        let k = data_shards.len();
        if k == 0 || k + parity_shards > 256 {
            bail!("FEC shard count out of GF(2^8) range: k={k}, m={parity_shards}");
        }

        let mut shards = Vec::with_capacity(k + parity_shards);
        for d in data_shards {
            let mut padded = vec![0u8; shard_len];
            let copy_len = d.len().min(shard_len);
            padded[..copy_len].copy_from_slice(&d[..copy_len]);
            shards.push(padded);
        }
        for _ in 0..parity_shards {
            shards.push(vec![0u8; shard_len]);
        }

        let rs = self.get_or_create(k, parity_shards)?;
        rs.encode(&mut shards)
            .map_err(|e| anyhow::anyhow!("FEC encode failed: {e:?}"))?;
        Ok(shards.split_off(k))
    }

    pub fn reconstruct_data(
        &mut self,
        k: usize,
        m: usize,
        shard_len: usize,
        received: &[(u16, Vec<u8>)],
    ) -> Result<Vec<Vec<u8>>> {
        if k == 0 || m == 0 || k + m > 256 {
            bail!("FEC reconstruct invalid parameters: k={k}, m={m}");
        }
        let mut slots: Vec<(Vec<u8>, bool)> = (0..(k + m))
            .map(|_| (vec![0u8; shard_len], false))
            .collect();

        for (idx, bytes) in received {
            let i = *idx as usize;
            if i < k + m {
                let copy_len = bytes.len().min(shard_len);
                slots[i].0[..copy_len].copy_from_slice(&bytes[..copy_len]);
                slots[i].1 = true;
            }
        }

        let rs = self.get_or_create(k, m)?;
        rs.reconstruct(&mut slots)
            .map_err(|e| anyhow::anyhow!("FEC reconstruct failed: {e:?}"))?;
        Ok(slots.into_iter().take(k).map(|(buf, _)| buf).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fec_policy_protects_small_wan_frames_and_keyframes() {
        assert_eq!(compute_parity_shards(20, false, 0.001, false), 0);
        assert!(compute_parity_shards(2, false, 0.0, true) >= 1);
        assert!(compute_parity_shards(20, true, 0.0, false) >= 5);
        assert!(compute_parity_shards(20, false, 0.05, true) >= 5);

        // Clean low-RTT direct P2P trims steady-state WAN overhead while keeping single-drop parity.
        let clean_p = compute_parity_shards_for_rtt(96, false, 0.0, true, 14.0);
        let default_p = compute_parity_shards(96, false, 0.0, true);
        assert!(clean_p >= 1 && clean_p < default_p);
        let clean_idr = compute_parity_shards_for_rtt(96, true, 0.0, true, 14.0);
        let default_idr = compute_parity_shards(96, true, 0.0, true);
        assert!(clean_idr >= 12 && clean_idr < default_idr);
        // Any real loss immediately restores full WAN protection.
        assert_eq!(
            compute_parity_shards_for_rtt(96, false, 0.02, true, 14.0),
            compute_parity_shards(96, false, 0.02, true)
        );
    }

    #[test]
    fn fec_recovers_lost_data_and_parity_shards() {
        let mut fec = FecCodec::new();
        let data: Vec<Vec<u8>> = (0..6)
            .map(|i| vec![(i * 17 + 3) as u8; 128])
            .collect();
        let parity = fec.encode_parity(&data, 2, 128).unwrap();

        let received = vec![
            (0u16, data[0].clone()),
            (2u16, data[2].clone()),
            (3u16, data[3].clone()),
            (5u16, data[5].clone()),
            (6u16, parity[0].clone()),
            (7u16, parity[1].clone()),
        ];
        let recovered = fec.reconstruct_data(6, 2, 128, &received).unwrap();
        assert_eq!(recovered, data);
    }

    #[test]
    fn fec_overhead_ratio_and_wire_budget_conservation() {
        assert_eq!(compute_fec_overhead_ratio(false, 0.0, false, 1.0), 0.0);
        let wan_clean = compute_fec_overhead_ratio(false, 0.0, true, 14.0);
        assert!((wan_clean - 0.06).abs() < 1e-4);
        let wan_15 = compute_fec_overhead_ratio(false, 0.15, true, 14.0);
        assert!((wan_15 - 0.45).abs() < 1e-4);

        let wire = 10_000u32;
        let enc = video_bitrate_for_wire_budget(wire, wan_15, 2_000);
        let total_wire = ((enc as f32) * (1.0 + wan_15)).round() as u32;
        assert!(
            total_wire <= wire + 20,
            "enc({enc}) * (1 + {wan_15}) = {total_wire} exceeded wire budget {wire}"
        );
        assert_eq!(video_bitrate_for_wire_budget(12_000, 0.0, 2_000), 12_000);
    }
}
