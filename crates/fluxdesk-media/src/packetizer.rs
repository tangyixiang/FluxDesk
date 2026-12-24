use std::collections::HashMap;

use anyhow::{Result, bail};
use fluxdesk_proto::{MEDIA_DATAGRAM_HEADER_LEN, MediaDatagramHeader, MediaDatagramType};

use crate::fec::{FecCodec, compute_parity_shards};

/// Conservative application-layer payload cap for EasyTier `--no-tun` tunnels (PMTU <= 1260 B).
/// Leaves headroom for 32B media header + 16B AEAD tag + 16B UDP routing envelope.
pub const EASYTIER_SAFE_PAYLOAD_BYTES: usize = 1040;

/// Application-layer payload cap for direct LAN UDP paths (PMTU <= 1452 B).
pub const LAN_SAFE_PAYLOAD_BYTES: usize = 1320;

/// Maximum data shards per independent RS-FEC block (`k <= 96`, `m <= 48`, `k+m <= 144 << 256`).
/// Allows arbitrarily large 2K/4K IDR keyframes (e.g. 400 KB = 400 shards) to enjoy full RS-FEC.
pub const MAX_BLOCK_DATA_SHARDS: usize = 96;

/// Fragments encoded video frames into multi-block RS-FEC UDP media datagrams (v4 32B header).
pub struct MediaPacketizer {
    max_payload_bytes: usize,
    session_epoch: u32,
    next_frame_id: u32,
    next_fec_group_id: u16,
    next_transport_seq: u32,
    fec: FecCodec,
}

impl MediaPacketizer {
    pub fn new(max_payload_bytes: usize) -> Self {
        Self {
            max_payload_bytes: max_payload_bytes.clamp(256, 1360),
            session_epoch: 0,
            next_frame_id: 1,
            next_fec_group_id: 1,
            next_transport_seq: 1,
            fec: FecCodec::new(),
        }
    }

    pub fn set_session_epoch(&mut self, epoch: u32) {
        self.session_epoch = epoch;
    }

    pub fn current_frame_id(&self) -> u32 {
        self.next_frame_id.wrapping_sub(1)
    }

    pub fn allocate_frame_id(&mut self) -> u32 {
        let fid = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.wrapping_add(1);
        fid
    }

    pub fn set_max_payload_bytes(&mut self, bytes: usize) {
        self.max_payload_bytes = bytes.clamp(256, 1360);
    }

    /// Fragment a video frame into one or more independent RS-FEC blocks of `VideoData` and `VideoFec`
    /// datagrams. Returns `(frame_id, datagrams)`.
    pub fn packetize_video_frame(
        &mut self,
        payload: &[u8],
        is_keyframe: bool,
        capture_ts_us: u32,
        loss_rate: f32,
        is_wan: bool,
    ) -> Result<(u32, Vec<Vec<u8>>)> {
        if payload.is_empty() {
            bail!("cannot packetize empty video frame");
        }
        let raw_chunks: Vec<&[u8]> = payload.chunks(self.max_payload_bytes).collect();
        let block_count_usize = raw_chunks.len().div_ceil(MAX_BLOCK_DATA_SHARDS);
        if block_count_usize > usize::from(u8::MAX) {
            bail!(
                "video frame too large: {} chunks exceeds {} FEC blocks",
                raw_chunks.len(),
                u8::MAX
            );
        }
        let block_count = block_count_usize as u8;
        let frame_id = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.wrapping_add(1);

        let mut datagrams = Vec::with_capacity(raw_chunks.len() + block_count_usize * 16);

        for (b_idx, block_chunks) in raw_chunks.chunks(MAX_BLOCK_DATA_SHARDS).enumerate() {
            let block_idx = b_idx as u8;
            let data_shards = block_chunks.len() as u16;
            let parity_shards =
                compute_parity_shards(data_shards, is_keyframe, loss_rate, is_wan);
            let fec_group_id = self.next_fec_group_id;
            self.next_fec_group_id = self.next_fec_group_id.wrapping_add(1);

            let shard_len = block_chunks.first().map(|c| c.len()).unwrap_or(0);
            let is_last_block = b_idx + 1 == block_count_usize;

            for (idx, chunk) in block_chunks.iter().enumerate() {
                let tseq = self.next_transport_seq;
                self.next_transport_seq = self.next_transport_seq.wrapping_add(1);
                let eof = is_last_block && idx + 1 == block_chunks.len() && parity_shards == 0;
                datagrams.push(build_datagram(
                    MediaDatagramType::VideoData,
                    is_keyframe,
                    eof,
                    block_idx,
                    block_count,
                    self.session_epoch,
                    frame_id,
                    idx as u16,
                    data_shards,
                    parity_shards,
                    capture_ts_us,
                    chunk.len() as u16,
                    fec_group_id,
                    tseq,
                    chunk,
                ));
            }

            if parity_shards > 0 {
                let owned_data: Vec<Vec<u8>> = block_chunks.iter().map(|c| c.to_vec()).collect();
                let parity =
                    self.fec
                        .encode_parity(&owned_data, usize::from(parity_shards), shard_len)?;
                let last_data_len = block_chunks.last().map(|c| c.len()).unwrap_or(shard_len);
                for (p_idx, p_buf) in parity.iter().enumerate() {
                    let tseq = self.next_transport_seq;
                    self.next_transport_seq = self.next_transport_seq.wrapping_add(1);
                    let idx = data_shards + p_idx as u16;
                    let eof = is_last_block && p_idx + 1 == parity.len();
                    datagrams.push(build_datagram(
                        MediaDatagramType::VideoFec,
                        is_keyframe,
                        eof,
                        block_idx,
                        block_count,
                        self.session_epoch,
                        frame_id,
                        idx,
                        data_shards,
                        parity_shards,
                        capture_ts_us,
                        last_data_len as u16,
                        fec_group_id,
                        tseq,
                        p_buf,
                    ));
                }
            }
        }

        Ok((frame_id, datagrams))
    }
}

#[allow(clippy::too_many_arguments)]
fn build_datagram(
    packet_type: MediaDatagramType,
    keyframe: bool,
    end_of_frame: bool,
    block_idx: u8,
    block_count: u8,
    session_epoch: u32,
    frame_id: u32,
    packet_idx: u16,
    data_shards: u16,
    parity_shards: u16,
    capture_ts_us: u32,
    payload_len: u16,
    fec_group_id: u16,
    transport_seq: u32,
    body: &[u8],
) -> Vec<u8> {
    let hdr = MediaDatagramHeader::new_block(
        packet_type,
        keyframe,
        end_of_frame,
        block_idx,
        block_count,
        session_epoch,
        frame_id,
        packet_idx,
        data_shards,
        parity_shards,
        capture_ts_us,
        payload_len,
        fec_group_id,
        transport_seq,
    );
    let mut pkt = vec![0u8; MEDIA_DATAGRAM_HEADER_LEN + body.len()];
    let hdr_slice: &mut [u8; MEDIA_DATAGRAM_HEADER_LEN] =
        (&mut pkt[..MEDIA_DATAGRAM_HEADER_LEN]).try_into().unwrap();
    hdr.encode_into(hdr_slice);
    pkt[MEDIA_DATAGRAM_HEADER_LEN..].copy_from_slice(body);
    pkt
}

/// Reassembled video frame emitted by `FrameReassembler`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssembledFrame {
    pub session_epoch: u32,
    pub frame_id: u32,
    pub is_keyframe: bool,
    pub capture_ts_us: u32,
    pub recovered_via_fec: bool,
    pub data: Vec<u8>,
}

struct PendingBlock {
    data_shards: u16,
    parity_shards: u16,
    shard_len: usize,
    last_shard_len: usize,
    first_seen: std::time::Instant,
    shards: HashMap<u16, Vec<u8>>,
}

struct PendingFrame {
    is_keyframe: bool,
    capture_ts_us: u32,
    block_count: u8,
    first_seen: std::time::Instant,
    blocks: HashMap<u8, PendingBlock>,
    completed_blocks: HashMap<u8, Vec<u8>>,
    any_fec_recovered: bool,
}

/// Snapshot of recent packet loss, FEC recovery ratio, arrival delay gradient, and received throughput.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReassemblerStats {
    pub loss_rate_pct: f32,
    pub fec_recovery_pct: f32,
    pub delay_gradient_us: f64,
    pub delivered_kbps: u32,
    pub highest_transport_seq: u32,
}

/// Multi-block RS-FEC frame reassembler with TWCC-style arrival gradient tracking.
pub struct FrameReassembler {
    active_epoch: u32,
    last_emitted_frame_id: Option<u32>,
    emitted_recent: std::collections::VecDeque<u32>,
    pending: HashMap<u32, PendingFrame>,
    max_pending_frames: usize,
    fec: FecCodec,
    window_started: std::time::Instant,
    window_received_bytes: u64,
    window_expected_shards: u64,
    window_missing_shards: u64,
    window_frames_total: u64,
    window_frames_fec_recovered: u64,
    highest_transport_seq: u32,
    last_frame_capture_ts_us: Option<u32>,
    last_frame_arrival: Option<std::time::Instant>,
    smoothed_gradient_us: f64,
}

impl FrameReassembler {
    pub fn new(active_epoch: u32) -> Self {
        Self {
            active_epoch,
            last_emitted_frame_id: None,
            emitted_recent: std::collections::VecDeque::with_capacity(32),
            pending: HashMap::new(),
            max_pending_frames: 24,
            fec: FecCodec::new(),
            window_started: std::time::Instant::now(),
            window_received_bytes: 0,
            window_expected_shards: 0,
            window_missing_shards: 0,
            window_frames_total: 0,
            window_frames_fec_recovered: 0,
            highest_transport_seq: 0,
            last_frame_capture_ts_us: None,
            last_frame_arrival: None,
            smoothed_gradient_us: 0.0,
        }
    }

    /// Return the oldest incomplete block older than `min_age` as
    /// `(frame_id, block_idx, base_shard_idx, missing_bitmap)` for selective UDP NACK.
    pub fn oldest_incomplete_block_range(
        &self,
        min_age: std::time::Duration,
        now: std::time::Instant,
    ) -> Option<(u32, u8, u16, u64)> {
        self.incomplete_block_ranges(min_age, now, 1).into_iter().next()
    }

    /// Return up to `max_count` incomplete 64-shard block windows older than `min_age`, ordered
    /// oldest frame first, so multi-block keyframes and concurrent 60/120fps frames recover in 1 RTT.
    pub fn incomplete_block_ranges(
        &self,
        min_age: std::time::Duration,
        now: std::time::Instant,
        max_count: usize,
    ) -> Vec<(u32, u8, u16, u64)> {
        if max_count == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(max_count);
        let mut frame_ids: Vec<u32> = self
            .pending
            .iter()
            .filter(|(_, p)| now.duration_since(p.first_seen) >= min_age)
            .map(|(&fid, _)| fid)
            .collect();
        frame_ids.sort_unstable();

        for fid in frame_ids {
            let frame = &self.pending[&fid];
            let mut block_ids: Vec<u8> = frame.blocks.keys().copied().collect();
            block_ids.sort_unstable();
            for b_idx in block_ids {
                let blk = &frame.blocks[&b_idx];
                if now.duration_since(blk.first_seen) < min_age {
                    continue;
                }
                let mut base = 0u16;
                while base < blk.data_shards {
                    let end = base.saturating_add(64).min(blk.data_shards);
                    let mut bitmap = 0u64;
                    for idx in base..end {
                        if !blk.shards.contains_key(&idx) {
                            bitmap |= 1u64 << (idx - base);
                        }
                    }
                    if bitmap != 0 {
                        out.push((fid, b_idx, base, bitmap));
                        if out.len() >= max_count {
                            return out;
                        }
                    }
                    base = base.saturating_add(64);
                }
            }

            // If an entire block of a multi-block frame never arrived, request its first shard window.
            for b_idx in 0..frame.block_count {
                if !frame.completed_blocks.contains_key(&b_idx) && !frame.blocks.contains_key(&b_idx)
                {
                    out.push((fid, b_idx, 0, u64::MAX));
                    if out.len() >= max_count {
                        return out;
                    }
                }
            }
        }
        out
    }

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
        let delivered_kbps =
            (((self.window_received_bytes as f64) * 8.0) / (elapsed_secs * 1000.0)) as u32;
        let stats = ReassemblerStats {
            loss_rate_pct,
            fec_recovery_pct,
            delay_gradient_us: self.smoothed_gradient_us,
            delivered_kbps,
            highest_transport_seq: self.highest_transport_seq,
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
        if epoch != self.active_epoch {
            self.active_epoch = epoch;
            self.pending.clear();
            self.last_emitted_frame_id = None;
            self.emitted_recent.clear();
        }
    }

    pub fn last_emitted_frame_id(&self) -> Option<u32> {
        self.last_emitted_frame_id
    }

    /// Diagnostic snapshot: `(pending_frame_count, oldest_pending_keyframe(frame_id, blocks_done, block_count))`.
    pub fn pending_summary(&self) -> (usize, Option<(u32, usize, u8)>) {
        let key = self
            .pending
            .iter()
            .filter(|(_, p)| p.is_keyframe)
            .min_by_key(|&(&id, _)| id)
            .map(|(&id, p)| (id, p.completed_blocks.len(), p.block_count));
        (self.pending.len(), key)
    }

    pub fn push_datagram(&mut self, datagram: &[u8]) -> Result<Option<AssembledFrame>> {
        if datagram.len() < MEDIA_DATAGRAM_HEADER_LEN {
            bail!("datagram shorter than MediaDatagramHeader");
        }
        let hdr = MediaDatagramHeader::decode(&datagram[..MEDIA_DATAGRAM_HEADER_LEN])?;
        if hdr.session_epoch != self.active_epoch {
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
        self.window_received_bytes = self
            .window_received_bytes
            .saturating_add(datagram.len() as u64);
        if hdr.transport_seq > self.highest_transport_seq {
            self.highest_transport_seq = hdr.transport_seq;
        }
        let total_shards = hdr.data_shards.saturating_add(hdr.parity_shards);
        if hdr.data_shards == 0
            || hdr.packet_idx >= total_shards
            || hdr.block_idx >= hdr.block_count
        {
            return Ok(None);
        }

        if self.emitted_recent.contains(&hdr.frame_id) {
            return Ok(None);
        }
        let in_pending = self.pending.contains_key(&hdr.frame_id);
        if !in_pending {
            if let Some(last_id) = self.last_emitted_frame_id {
                if hdr.frame_id < last_id && last_id.saturating_sub(hdr.frame_id) > 16 {
                    return Ok(None);
                }
            }
        }

        let now = std::time::Instant::now();
        let frame_entry = self.pending.entry(hdr.frame_id).or_insert_with(|| PendingFrame {
            is_keyframe: hdr.is_keyframe(),
            capture_ts_us: hdr.capture_ts_us,
            block_count: hdr.block_count,
            first_seen: now,
            blocks: HashMap::new(),
            completed_blocks: HashMap::new(),
            any_fec_recovered: false,
        });

        if frame_entry.completed_blocks.contains_key(&hdr.block_idx) {
            return Ok(None);
        }

        let blk = frame_entry.blocks.entry(hdr.block_idx).or_insert_with(|| PendingBlock {
            data_shards: hdr.data_shards,
            parity_shards: hdr.parity_shards,
            shard_len: body.len(),
            last_shard_len: body.len(),
            first_seen: now,
            shards: HashMap::new(),
        });

        if pkt_type == MediaDatagramType::VideoData {
            if hdr.packet_idx == 0 || body.len() > blk.shard_len {
                blk.shard_len = blk.shard_len.max(body.len());
            }
            if hdr.packet_idx + 1 == hdr.data_shards {
                blk.last_shard_len = hdr.payload_len as usize;
            }
        } else {
            blk.shard_len = blk.shard_len.max(body.len());
            blk.last_shard_len = hdr.payload_len as usize;
        }

        blk.shards
            .entry(hdr.packet_idx)
            .or_insert_with(|| body.to_vec());

        if blk.shards.len() >= blk.data_shards as usize {
            let completed_blk = frame_entry.blocks.remove(&hdr.block_idx).unwrap();
            let k = completed_blk.data_shards as usize;
            let all_data_present =
                (0..completed_blk.data_shards).all(|i| completed_blk.shards.contains_key(&i));
            let missing_data = (0..completed_blk.data_shards)
                .filter(|i| !completed_blk.shards.contains_key(i))
                .count() as u64;

            let (block_bytes, recovered) = if all_data_present {
                let total_len: usize = (0..completed_blk.data_shards)
                    .map(|i| completed_blk.shards[&i].len())
                    .sum();
                let mut out = Vec::with_capacity(total_len);
                for i in 0..completed_blk.data_shards {
                    out.extend_from_slice(&completed_blk.shards[&i]);
                }
                (out, false)
            } else {
                let received: Vec<(u16, Vec<u8>)> = completed_blk.shards.into_iter().collect();
                let recovered_shards = self.fec.reconstruct_data(
                    k,
                    usize::from(completed_blk.parity_shards),
                    completed_blk.shard_len,
                    &received,
                )?;
                let mut out = Vec::with_capacity(k * completed_blk.shard_len);
                for (idx, shard) in recovered_shards.into_iter().enumerate() {
                    if idx + 1 == k {
                        let valid = completed_blk.last_shard_len.min(shard.len());
                        out.extend_from_slice(&shard[..valid]);
                    } else {
                        out.extend_from_slice(&shard);
                    }
                }
                (out, true)
            };

            self.window_expected_shards += u64::from(completed_blk.data_shards);
            self.window_missing_shards += missing_data;
            if recovered {
                frame_entry.any_fec_recovered = true;
            }
            frame_entry
                .completed_blocks
                .insert(hdr.block_idx, block_bytes);

            if frame_entry.completed_blocks.len() == usize::from(frame_entry.block_count) {
                let mut completed_frame = self.pending.remove(&hdr.frame_id).unwrap();
                let total_len: usize = completed_frame
                    .completed_blocks
                    .values()
                    .map(Vec::len)
                    .sum();
                let mut data = Vec::with_capacity(total_len);
                for b_idx in 0..completed_frame.block_count {
                    if let Some(chunk) = completed_frame.completed_blocks.remove(&b_idx) {
                        data.extend_from_slice(&chunk);
                    }
                }

                self.window_frames_total += 1;
                if completed_frame.any_fec_recovered {
                    self.window_frames_fec_recovered += 1;
                }
                if let (Some(prev_ts), Some(prev_arr)) =
                    (self.last_frame_capture_ts_us, self.last_frame_arrival)
                {
                    let send_delta = completed_frame.capture_ts_us.wrapping_sub(prev_ts) as f64;
                    let recv_delta = now.duration_since(prev_arr).as_micros() as f64;
                    if send_delta < 500_000.0 {
                        let grad = recv_delta - send_delta;
                        self.smoothed_gradient_us = self.smoothed_gradient_us * 0.8 + grad * 0.2;
                    }
                }
                self.last_frame_capture_ts_us = Some(completed_frame.capture_ts_us);
                self.last_frame_arrival = Some(now);

                self.last_emitted_frame_id = Some(
                    self.last_emitted_frame_id
                        .map_or(hdr.frame_id, |prev| prev.max(hdr.frame_id)),
                );
                if self.emitted_recent.len() >= 32 {
                    self.emitted_recent.pop_front();
                }
                self.emitted_recent.push_back(hdr.frame_id);

                let mut dropped_older: u64 = 0;
                self.pending.retain(|&id, p| {
                    let keep_recent_keyframe = !completed_frame.is_keyframe
                        && p.is_keyframe
                        && now.duration_since(p.first_seen) < std::time::Duration::from_millis(800);
                    let keep_recent_in_flight = !completed_frame.is_keyframe
                        && hdr.frame_id.saturating_sub(id) <= 8;
                    if id > hdr.frame_id || keep_recent_keyframe || keep_recent_in_flight {
                        true
                    } else {
                        for b in p.blocks.values() {
                            dropped_older += u64::from(b.data_shards);
                        }
                        false
                    }
                });
                if dropped_older > 0 {
                    self.window_expected_shards += dropped_older;
                    self.window_missing_shards += dropped_older;
                }

                return Ok(Some(AssembledFrame {
                    session_epoch: hdr.session_epoch,
                    frame_id: hdr.frame_id,
                    is_keyframe: completed_frame.is_keyframe,
                    capture_ts_us: completed_frame.capture_ts_us,
                    recovered_via_fec: completed_frame.any_fec_recovered,
                    data,
                }));
            }
        }

        if self.pending.len() > self.max_pending_frames {
            let evict_id = self
                .pending
                .iter()
                .filter(|&(&id, p)| id != hdr.frame_id && !p.is_keyframe)
                .map(|(&id, _)| id)
                .min()
                .or_else(|| self.pending.keys().copied().min());
            if let Some(oldest) = evict_id {
                if let Some(evicted) = self.pending.remove(&oldest) {
                    for b in evicted.blocks.values() {
                        let expected = u64::from(b.data_shards);
                        let missing =
                            u64::from(b.data_shards.saturating_sub(b.shards.len() as u16)).max(1);
                        self.window_expected_shards += expected;
                        self.window_missing_shards += missing;
                    }
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_block_rs_fec_recovers_400kb_4k_idr_under_10pct_loss() {
        let mut pkt = MediaPacketizer::new(EASYTIER_SAFE_PAYLOAD_BYTES);
        pkt.set_session_epoch(1);
        let payload: Vec<u8> = (0..400_000).map(|i| ((i * 31 + 7) % 251) as u8).collect();
        let (fid, dgs) = pkt
            .packetize_video_frame(&payload, true, 100_000, 0.10, true)
            .unwrap();
        assert_eq!(fid, 1);
        assert!(dgs.len() > 400);

        let mut rx = FrameReassembler::new(1);
        let mut assembled = None;
        for (idx, dg) in dgs.into_iter().enumerate() {
            // Drop every 10th packet (10% uniform loss across all blocks)
            if idx % 10 == 3 {
                continue;
            }
            if let Some(f) = rx.push_datagram(&dg).unwrap() {
                assembled = Some(f);
                break;
            }
        }
        let frame = assembled.expect("400KB multi-block IDR must recover via RS-FEC");
        assert!(frame.is_keyframe);
        assert!(frame.recovered_via_fec);
        assert_eq!(frame.data, payload);
    }

    #[test]
    fn small_wan_p_frame_recovers_single_packet_loss_in_zero_rtt() {
        let mut pkt = MediaPacketizer::new(EASYTIER_SAFE_PAYLOAD_BYTES);
        pkt.set_session_epoch(2);
        let payload: Vec<u8> = (0..1800).map(|i| (i % 241) as u8).collect();
        let (_, mut dgs) = pkt
            .packetize_video_frame(&payload, false, 16_667, 0.0, true)
            .unwrap();
        assert!(dgs.len() >= 3, "2-shard WAN P-frame must have >= 1 FEC shard");
        dgs.remove(0);

        let mut rx = FrameReassembler::new(2);
        let mut out = None;
        for dg in dgs {
            if let Some(f) = rx.push_datagram(&dg).unwrap() {
                out = Some(f);
                break;
            }
        }
        let frame = out.expect("small WAN P-frame recovered via baseline FEC");
        assert!(frame.recovered_via_fec);
        assert_eq!(frame.data, payload);
    }

    #[test]
    fn incomplete_block_ranges_reports_multiple_missing_blocks_in_one_batch() {
        let mut pkt = MediaPacketizer::new(EASYTIER_SAFE_PAYLOAD_BYTES);
        pkt.set_session_epoch(3);
        let payload: Vec<u8> = (0..220_000).map(|i| (i % 251) as u8).collect();
        let (fid, dgs) = pkt
            .packetize_video_frame(&payload, true, 50_000, 0.0, true)
            .unwrap();

        let mut rx = FrameReassembler::new(3);
        // Feed only the first packet of block 0 so block 0 is partially missing and blocks 1.. are completely missing.
        assert!(rx.push_datagram(&dgs[0]).unwrap().is_none());

        let later = std::time::Instant::now() + std::time::Duration::from_millis(25);
        let ranges = rx.incomplete_block_ranges(std::time::Duration::from_millis(10), later, 4);
        assert_eq!(ranges.len(), 4, "expected 4 missing windows in one batch, got {ranges:?}");
        assert_eq!((ranges[0].0, ranges[0].1, ranges[0].2), (fid, 0, 0));
        assert_eq!((ranges[1].0, ranges[1].1, ranges[1].2), (fid, 0, 64));
        assert_eq!((ranges[2].0, ranges[2].1, ranges[2].2), (fid, 1, 0));
        assert_eq!((ranges[3].0, ranges[3].1, ranges[3].2), (fid, 2, 0));
    }

    #[test]
    fn evicted_incomplete_frames_count_toward_window_loss_rate() {
        let mut pkt = MediaPacketizer::new(EASYTIER_SAFE_PAYLOAD_BYTES);
        pkt.set_session_epoch(4);
        let payload: Vec<u8> = (0..4_000).map(|i| (i % 241) as u8).collect();
        let mut rx = FrameReassembler::new(4);

        // Push 26 incomplete frames (each with only shard 0) so oldest incomplete frames get evicted.
        for i in 0..26u32 {
            let (_, dgs) = pkt
                .packetize_video_frame(&payload, false, i * 16_667, 0.0, true)
                .unwrap();
            assert!(rx.push_datagram(&dgs[0]).unwrap().is_none());
        }
        let stats = rx.take_window_stats();
        assert!(
            stats.loss_rate_pct > 0.0,
            "evicted incomplete frames must report non-zero loss_rate_pct, got {}",
            stats.loss_rate_pct
        );
    }
}
