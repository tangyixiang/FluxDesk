use std::collections::HashMap;

use anyhow::{Result, bail};
use fluxdesk_proto::{MEDIA_DATAGRAM_HEADER_LEN, MediaDatagramHeader, MediaDatagramType};

use crate::fec::{FecCodec, compute_parity_shards};

/// Conservative application-layer payload cap for EasyTier `--no-tun` tunnels (PMTU <= 1260 B).
/// Leaves headroom for the 20-byte media header and QUIC/AEAD framing even at initial 1200 B MTU.
pub const EASYTIER_SAFE_PAYLOAD_BYTES: usize = 1120;

/// Application-layer payload cap for direct LAN QUIC paths (PMTU <= 1452 B).
pub const LAN_SAFE_PAYLOAD_BYTES: usize = 1360;

/// Fragments encoded video frames into fixed-header QUIC media datagrams with optional FEC.
pub struct MediaPacketizer {
    max_payload_bytes: usize,
    stream_epoch: u8,
    next_frame_id: u32,
    next_fec_group_id: u16,
    fec: FecCodec,
}

impl MediaPacketizer {
    pub fn new(max_payload_bytes: usize) -> Self {
        Self {
            max_payload_bytes: max_payload_bytes.clamp(256, 1400),
            stream_epoch: 0,
            next_frame_id: 1,
            next_fec_group_id: 1,
            fec: FecCodec::new(),
        }
    }

    pub fn set_stream_epoch(&mut self, epoch: u32) {
        self.stream_epoch = (epoch & 0xff) as u8;
    }

    pub fn current_frame_id(&self) -> u32 {
        self.next_frame_id.wrapping_sub(1)
    }

    pub fn set_max_payload_bytes(&mut self, bytes: usize) {
        self.max_payload_bytes = bytes.clamp(256, 1400);
    }

    /// Fragment a video frame into `VideoData` and `VideoFec` datagrams carrying the 20-byte header.
    pub fn packetize_video_frame(
        &mut self,
        payload: &[u8],
        is_keyframe: bool,
        capture_ts_us: u32,
        loss_rate: f32,
    ) -> Result<Vec<Vec<u8>>> {
        if payload.is_empty() {
            bail!("cannot packetize empty video frame");
        }
        let raw_chunks: Vec<&[u8]> = payload.chunks(self.max_payload_bytes).collect();
        let data_shards = u16::try_from(raw_chunks.len())
            .map_err(|_| anyhow::anyhow!("video frame shard count exceeds u16::MAX"))?;

        // GF(2^8) RS supports k + m <= 256; attach parity up to 255 data shards (compute_parity_shards caps k + m <= 256).
        let parity_shards = if data_shards < 256 {
            compute_parity_shards(data_shards, is_keyframe, loss_rate)
        } else {
            0
        };

        let frame_id = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.wrapping_add(1);
        let fec_group_id = self.next_fec_group_id;
        self.next_fec_group_id = self.next_fec_group_id.wrapping_add(1);

        let shard_len = raw_chunks.first().map(|c| c.len()).unwrap_or(0);
        let mut datagrams =
            Vec::with_capacity(raw_chunks.len() + usize::from(parity_shards));

        for (idx, chunk) in raw_chunks.iter().enumerate() {
            datagrams.push(build_datagram(
                MediaDatagramType::VideoData,
                is_keyframe,
                idx + 1 == raw_chunks.len() && parity_shards == 0,
                self.stream_epoch,
                frame_id,
                idx as u16,
                data_shards,
                parity_shards,
                capture_ts_us,
                chunk.len() as u16,
                fec_group_id,
                chunk,
            ));
        }

        if parity_shards > 0 {
            let owned_data: Vec<Vec<u8>> = raw_chunks.iter().map(|c| c.to_vec()).collect();
            let parity =
                self.fec
                    .encode_parity(&owned_data, usize::from(parity_shards), shard_len)?;
            let last_data_len = raw_chunks.last().map(|c| c.len()).unwrap_or(shard_len);
            for (p_idx, p_buf) in parity.iter().enumerate() {
                let idx = data_shards + p_idx as u16;
                datagrams.push(build_datagram(
                    MediaDatagramType::VideoFec,
                    is_keyframe,
                    p_idx + 1 == parity.len(),
                    self.stream_epoch,
                    frame_id,
                    idx,
                    data_shards,
                    parity_shards,
                    capture_ts_us,
                    last_data_len as u16,
                    fec_group_id,
                    p_buf,
                ));
            }
        }

        Ok(datagrams)
    }
}

#[allow(clippy::too_many_arguments)]
fn build_datagram(
    packet_type: MediaDatagramType,
    keyframe: bool,
    end_of_frame: bool,
    stream_epoch: u8,
    frame_id: u32,
    packet_idx: u16,
    data_shards: u16,
    parity_shards: u16,
    capture_ts_us: u32,
    payload_len: u16,
    fec_group_id: u16,
    body: &[u8],
) -> Vec<u8> {
    let hdr = MediaDatagramHeader::new(
        packet_type,
        keyframe,
        end_of_frame,
        stream_epoch,
        frame_id,
        packet_idx,
        data_shards,
        parity_shards,
        capture_ts_us,
        payload_len,
        fec_group_id,
    );
    let mut pkt = vec![0u8; MEDIA_DATAGRAM_HEADER_LEN + body.len()];
    let hdr_slice: &mut [u8; MEDIA_DATAGRAM_HEADER_LEN] =
        (&mut pkt[..MEDIA_DATAGRAM_HEADER_LEN]).try_into().unwrap();
    hdr.encode_into(hdr_slice);
    pkt[MEDIA_DATAGRAM_HEADER_LEN..].copy_from_slice(body);
    pkt
}

/// Reassembled video frame emitted by `FrameReassembler` using a 1-frame drain model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssembledFrame {
    pub stream_epoch: u8,
    pub frame_id: u32,
    pub is_keyframe: bool,
    pub capture_ts_us: u32,
    pub recovered_via_fec: bool,
    pub data: Vec<u8>,
}

struct PendingFrame {
    is_keyframe: bool,
    capture_ts_us: u32,
    data_shards: u16,
    parity_shards: u16,
    shard_len: usize,
    last_shard_len: usize,
    first_seen: std::time::Instant,
    shards: HashMap<u16, Vec<u8>>,
}

/// Snapshot of recent packet loss, FEC recovery ratio, arrival delay gradient, and received throughput.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReassemblerStats {
    pub loss_rate_pct: f32,
    pub fec_recovery_pct: f32,
    pub delay_gradient_us: f64,
    pub delivered_kbps: u32,
}

/// Sans-I/O video frame reassembler that filters stale `stream_epoch` datagrams,
/// supports instant RS-FEC reconstruction, and emits completed frames immediately.
pub struct FrameReassembler {
    active_epoch: u8,
    last_emitted_frame_id: Option<u32>,
    pending: HashMap<u32, PendingFrame>,
    max_pending_frames: usize,
    fec: FecCodec,
    window_started: std::time::Instant,
    window_received_bytes: u64,
    window_expected_shards: u64,
    window_missing_shards: u64,
    window_frames_total: u64,
    window_frames_fec_recovered: u64,
    last_frame_capture_ts_us: Option<u32>,
    last_frame_arrival: Option<std::time::Instant>,
    smoothed_gradient_us: f64,
}

impl FrameReassembler {
    pub fn new(active_epoch: u32) -> Self {
        Self {
            active_epoch: (active_epoch & 0xff) as u8,
            last_emitted_frame_id: None,
            pending: HashMap::new(),
            max_pending_frames: 8,
            fec: FecCodec::new(),
            window_started: std::time::Instant::now(),
            window_received_bytes: 0,
            window_expected_shards: 0,
            window_missing_shards: 0,
            window_frames_total: 0,
            window_frames_fec_recovered: 0,
            last_frame_capture_ts_us: None,
            last_frame_arrival: None,
            smoothed_gradient_us: 0.0,
        }
    }

    /// Return the oldest incomplete frame older than `min_age` along with its 64-bit
    /// missing data-shard bitmap for targeted NACK retransmission.
    pub fn oldest_incomplete_frame(
        &self,
        min_age: std::time::Duration,
        now: std::time::Instant,
    ) -> Option<(u32, u64)> {
        self.pending
            .iter()
            .filter(|(_, p)| now.duration_since(p.first_seen) >= min_age)
            .min_by_key(|&(fid, _)| *fid)
            .map(|(fid, p)| {
                let mut bitmap = 0u64;
                let limit = p.data_shards.min(64);
                for idx in 0..limit {
                    if !p.shards.contains_key(&idx) {
                        bitmap |= 1u64 << idx;
                    }
                }
                (*fid, bitmap)
            })
    }

    /// Drain window loss / FEC / delay-gradient metrics for periodic receiver feedback.
    pub fn take_window_stats(&mut self) -> ReassemblerStats {
        let loss_rate_pct = if self.window_expected_shards > 0 {
            ((self.window_missing_shards as f32 / self.window_expected_shards as f32) * 100.0)
                .clamp(0.0, 100.0)
        } else {
            0.0
        };
        let fec_recovery_pct = if self.window_frames_total > 0 {
            ((self.window_frames_fec_recovered as f32 / self.window_frames_total as f32) * 100.0)
                .clamp(0.0, 100.0)
        } else {
            0.0
        };
        let elapsed_secs = self.window_started.elapsed().as_secs_f64().max(0.05);
        let delivered_kbps = (((self.window_received_bytes as f64) * 8.0) / (elapsed_secs * 1000.0)) as u32;
        let stats = ReassemblerStats {
            loss_rate_pct,
            fec_recovery_pct,
            delay_gradient_us: self.smoothed_gradient_us,
            delivered_kbps,
        };
        self.window_started = std::time::Instant::now();
        self.window_received_bytes = 0;
        self.window_expected_shards = 0;
        self.window_missing_shards = 0;
        self.window_frames_total = 0;
        self.window_frames_fec_recovered = 0;
        stats
    }

    pub fn set_active_epoch(&mut self, epoch: u32) {
        let next = (epoch & 0xff) as u8;
        if next != self.active_epoch {
            self.active_epoch = next;
            self.pending.clear();
            self.last_emitted_frame_id = None;
        }
    }

    pub fn last_emitted_frame_id(&self) -> Option<u32> {
        self.last_emitted_frame_id
    }

    /// Push a raw media datagram (`VideoData` or `VideoFec`). Returns `Some(AssembledFrame)`
    /// immediately once at least `data_shards` distinct shards of a frame arrive.
    pub fn push_datagram(&mut self, datagram: &[u8]) -> Result<Option<AssembledFrame>> {
        if datagram.len() < MEDIA_DATAGRAM_HEADER_LEN {
            bail!("datagram shorter than MediaDatagramHeader");
        }
        let hdr = MediaDatagramHeader::decode(&datagram[..MEDIA_DATAGRAM_HEADER_LEN])?;
        if hdr.stream_epoch != self.active_epoch {
            return Ok(None);
        }
        let Some(pkt_type) = hdr.packet_type() else {
            return Ok(None);
        };
        if !matches!(
            pkt_type,
            MediaDatagramType::VideoData | MediaDatagramType::VideoFec
        ) {
            return Ok(None);
        }

        let body = &datagram[MEDIA_DATAGRAM_HEADER_LEN..];
        self.window_received_bytes = self.window_received_bytes.saturating_add(datagram.len() as u64);
        let total_shards = hdr.data_shards.saturating_add(hdr.parity_shards);
        if hdr.data_shards == 0 || hdr.packet_idx >= total_shards {
            return Ok(None);
        }

        if let Some(last_id) = self.last_emitted_frame_id {
            if hdr.frame_id <= last_id {
                return Ok(None);
            }
        }

        let now = std::time::Instant::now();
        let entry = self.pending.entry(hdr.frame_id).or_insert_with(|| PendingFrame {
            is_keyframe: hdr.is_keyframe(),
            capture_ts_us: hdr.capture_ts_us,
            data_shards: hdr.data_shards,
            parity_shards: hdr.parity_shards,
            shard_len: body.len(),
            last_shard_len: body.len(),
            first_seen: now,
            shards: HashMap::new(),
        });

        if pkt_type == MediaDatagramType::VideoData {
            if hdr.packet_idx == 0 || body.len() > entry.shard_len {
                entry.shard_len = entry.shard_len.max(body.len());
            }
            if hdr.packet_idx + 1 == hdr.data_shards {
                entry.last_shard_len = hdr.payload_len as usize;
            }
        } else {
            entry.shard_len = entry.shard_len.max(body.len());
            entry.last_shard_len = hdr.payload_len as usize;
        }

        entry.shards.entry(hdr.packet_idx).or_insert_with(|| body.to_vec());

        if entry.shards.len() >= entry.data_shards as usize {
            let completed = self.pending.remove(&hdr.frame_id).unwrap();
            let k = completed.data_shards as usize;
            let all_data_present = (0..completed.data_shards).all(|i| completed.shards.contains_key(&i));

            let missing_data = (0..completed.data_shards)
                .filter(|i| !completed.shards.contains_key(i))
                .count() as u64;
            let (data, recovered_via_fec) = if all_data_present {
                let total_len: usize = (0..completed.data_shards)
                    .map(|i| completed.shards[&i].len())
                    .sum();
                let mut out = Vec::with_capacity(total_len);
                for i in 0..completed.data_shards {
                    out.extend_from_slice(&completed.shards[&i]);
                }
                (out, false)
            } else {
                let received: Vec<(u16, Vec<u8>)> = completed.shards.into_iter().collect();
                let recovered_shards = self.fec.reconstruct_data(
                    k,
                    usize::from(completed.parity_shards),
                    completed.shard_len,
                    &received,
                )?;
                let mut out = Vec::with_capacity(k * completed.shard_len);
                for (idx, shard) in recovered_shards.into_iter().enumerate() {
                    if idx + 1 == k {
                        let valid = completed.last_shard_len.min(shard.len());
                        out.extend_from_slice(&shard[..valid]);
                    } else {
                        out.extend_from_slice(&shard);
                    }
                }
                (out, true)
            };

            self.window_expected_shards += u64::from(completed.data_shards);
            self.window_missing_shards += missing_data;
            self.window_frames_total += 1;
            if recovered_via_fec {
                self.window_frames_fec_recovered += 1;
            }
            if let (Some(prev_ts), Some(prev_arr)) =
                (self.last_frame_capture_ts_us, self.last_frame_arrival)
            {
                let send_delta = completed.capture_ts_us.wrapping_sub(prev_ts) as f64;
                let recv_delta = now.duration_since(prev_arr).as_micros() as f64;
                if send_delta < 500_000.0 {
                    let grad = recv_delta - send_delta;
                    self.smoothed_gradient_us = self.smoothed_gradient_us * 0.8 + grad * 0.2;
                }
            }
            self.last_frame_capture_ts_us = Some(completed.capture_ts_us);
            self.last_frame_arrival = Some(now);

            self.last_emitted_frame_id = Some(hdr.frame_id);
            let dropped_older: u64 = self
                .pending
                .iter()
                .filter(|&(id, _)| *id < hdr.frame_id)
                .map(|(_, p)| u64::from(p.data_shards))
                .sum();
            if dropped_older > 0 {
                self.window_expected_shards += dropped_older;
                self.window_missing_shards += dropped_older;
            }
            self.pending.retain(|&id, _| id > hdr.frame_id);
            return Ok(Some(AssembledFrame {
                stream_epoch: hdr.stream_epoch,
                frame_id: hdr.frame_id,
                is_keyframe: completed.is_keyframe,
                capture_ts_us: completed.capture_ts_us,
                recovered_via_fec,
                data,
            }));
        }

        if self.pending.len() > self.max_pending_frames {
            if let Some(&oldest) = self.pending.keys().min() {
                self.pending.remove(&oldest);
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packetizer_and_reassembler_handle_out_of_order_fec_and_epoch_filter() {
        let mut pkt = MediaPacketizer::new(300);
        pkt.set_stream_epoch(2);
        let payload: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
        // Keyframe attaches >= 20% parity: 4 data shards -> 1 parity shard
        let mut datagrams = pkt.packetize_video_frame(&payload, true, 123_456, 0.0).unwrap();
        assert_eq!(datagrams.len(), 5);

        let mut rx = FrameReassembler::new(2);
        // Drop data shard #1 and deliver remaining 3 data shards + 1 parity shard in reverse
        datagrams.remove(1);
        datagrams.reverse();
        assert!(rx.push_datagram(&datagrams[0]).unwrap().is_none());
        assert!(rx.push_datagram(&datagrams[1]).unwrap().is_none());
        assert!(rx.push_datagram(&datagrams[2]).unwrap().is_none());
        let frame = rx
            .push_datagram(&datagrams[3])
            .unwrap()
            .expect("frame recovered via FEC");
        assert!(frame.recovered_via_fec);
        assert_eq!(frame.data, payload);
        assert!(frame.is_keyframe);
        assert_eq!(frame.capture_ts_us, 123_456);

        // Stale epoch packets are silently dropped
        pkt.set_stream_epoch(1);
        let stale = pkt.packetize_video_frame(&payload, false, 999, 0.0).unwrap();
        assert!(rx.push_datagram(&stale[0]).unwrap().is_none());
    }

    #[test]
    fn phase2_wan_5pct_loss_40ms_rtt_simulation_recovers_frames_without_stutter() {
        // Deterministic pseudo-random 5% packet loss under EasyTier MTU (1120 B) across 120 frames (2s @ 60fps).
        let mut pkt = MediaPacketizer::new(EASYTIER_SAFE_PAYLOAD_BYTES);
        pkt.set_stream_epoch(1);
        let mut rx = FrameReassembler::new(1);

        let mut rng_state: u64 = 0x5EED_F10C_CAFE_BABE;
        let mut next_u32 = || -> u32 {
            rng_state = rng_state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (rng_state >> 32) as u32
        };

        let mut delivered = 0usize;
        let mut fec_recovered = 0usize;
        let observed_loss = 0.05f32;

        for frame_idx in 0..120u32 {
            let is_key = frame_idx == 0 || frame_idx == 60;
            let frame_len = if is_key { 48_000 } else { 18_000 };
            let payload: Vec<u8> = (0..frame_len)
                .map(|i| ((i as u32 + frame_idx * 13) % 251) as u8)
                .collect();
            let dgs = pkt
                .packetize_video_frame(&payload, is_key, frame_idx * 16_667, observed_loss)
                .unwrap();
            assert!(dgs.iter().all(|d| d.len() <= EASYTIER_SAFE_PAYLOAD_BYTES + MEDIA_DATAGRAM_HEADER_LEN));

            let mut assembled = None;
            for dg in dgs {
                // Drop ~5% of datagrams uniformly at random
                if (next_u32() % 100) < 5 {
                    continue;
                }
                if let Some(frame) = rx.push_datagram(&dg).unwrap() {
                    assembled = Some(frame);
                }
            }
            if let Some(f) = assembled {
                assert_eq!(f.data, payload);
                delivered += 1;
                if f.recovered_via_fec {
                    fec_recovered += 1;
                }
            }
        }

        // With 15% dynamic RS-FEC at 5% random loss, nearly all 120 frames must assemble cleanly without stall.
        assert!(
            delivered >= 114,
            "expected >= 95% frame continuity under 5% loss, delivered {delivered}/120"
        );
        assert!(fec_recovered > 0, "FEC should actively recover lost shards");
    }
}
