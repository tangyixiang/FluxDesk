use std::collections::HashMap;

use anyhow::{Result, bail};
use reed_solomon_turbo::ReedSolomon;

/// Compute dynamic FEC parity shard count `m` for `k` data shards.
/// Matches the report's policy:
/// - Zero-loss LAN (`loss_rate < 0.2%`) skips FEC on regular P-frames (`m = 0`);
/// - Keyframes always attach at least 20% parity;
/// - General formula: `m = ceil(k * min(0.50, loss_rate * 2.0 + 0.05))`, capped to `k + m <= 256`.
pub fn compute_parity_shards(data_shards: u16, is_keyframe: bool, loss_rate: f32) -> u16 {
    if data_shards == 0 {
        return 0;
    }
    let clean_loss = loss_rate.clamp(0.0, 1.0);
    if !is_keyframe && clean_loss < 0.002 {
        return 0;
    }

    let mut ratio = (clean_loss * 2.0 + 0.05).min(0.50);
    if is_keyframe {
        ratio = ratio.max(0.20);
    }

    let desired = (f32::from(data_shards) * ratio).ceil() as u16;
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

    /// Generate `parity_shards` equal-length parity buffers for `data_shards`.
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

    /// Reconstruct all `k` data shards from any `>= k` received data + parity shards.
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
    fn fec_policy_zero_in_clean_lan_and_min_20pct_for_keyframes() {
        assert_eq!(compute_parity_shards(20, false, 0.001), 0);
        assert_eq!(compute_parity_shards(20, true, 0.0), 4);
        assert_eq!(compute_parity_shards(20, false, 0.05), 3);
    }

    #[test]
    fn fec_recovers_lost_data_and_parity_shards() {
        let mut fec = FecCodec::new();
        let data: Vec<Vec<u8>> = (0..6)
            .map(|i| vec![(i * 17 + 3) as u8; 128])
            .collect();
        let parity = fec.encode_parity(&data, 2, 128).unwrap();

        // Drop shards 1 and 4, provide shards 0,2,3,5 + parity 0(6), 1(7)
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
}
