use std::collections::{BTreeMap, HashMap};

use anyhow::{Result, bail};
use fluxdesk_proto::{
    MEDIA_DATAGRAM_HEADER_LEN, MediaDatagramHeader, MediaDatagramType, wire_send_ts_delta_us,
};

use crate::fec::{FecCodec, compute_parity_shards_for_rtt};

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
    rtt_ms: f32,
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
            rtt_ms: 0.0,
            fec: FecCodec::new(),
        }
    }

    pub fn set_rtt_ms(&mut self, rtt_ms: f32) {
        self.rtt_ms = if rtt_ms.is_finite() && rtt_ms > 0.0 {
            rtt_ms
        } else {
            0.0
        };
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
            let parity_shards = compute_parity_shards_for_rtt(
                data_shards,
                is_keyframe,
                loss_rate,
                is_wan,
                self.rtt_ms,
            );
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
    last_seen: std::time::Instant,
    highest_packet_idx: u16,
    shards: HashMap<u16, Vec<u8>>,
}

struct PendingFrame {
    is_keyframe: bool,
    capture_ts_us: u32,
    block_count: u8,
    first_seen: std::time::Instant,
    last_seen: std::time::Instant,
    highest_block_idx: u8,
    end_of_frame_seen: bool,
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

/// Network-layer tuning profile for [`FrameReassembler`].
/// Desktop wired/macOS NICs operate with tight reorder and 5 ms burst windows; mobile wireless
/// (Android/iOS Wi-Fi & 4G/5G) exhibits 15-45 ms radio ARQ/AMPDU batching that must not be
/// misclassified as hard congestion loss or queueing delay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReassemblerProfile {
    #[default]
    Desktop,
    MobileWireless,
}

/// Reorder margin in packets before an unreceived `transport_seq` matures as truly lost (Desktop).
const LOSS_REORDER_SEQ_MARGIN: u32 = 16;
/// Time margin before an unreceived `transport_seq` matures as lost on low-rate/static scenes (Desktop).
const LOSS_REORDER_TIME_MARGIN: std::time::Duration = std::time::Duration::from_millis(12);
/// Minimum matured packet count before settling a non-zero loss ratio (Desktop).
const LOSS_MIN_SAMPLE_PACKETS: u64 = 20;
const LOSS_MAX_ACCUM_AGE: std::time::Duration = std::time::Duration::from_secs(1);
/// Guard against malformed huge sequence jumps resetting tracker state.
const LOSS_MAX_SEQ_JUMP: u32 = 1024;
/// Send-time grouping window (microseconds) for GCC inter-arrival packet-group delay gradient (Desktop).
const WIRE_BURST_GROUP_US: u32 = 5_000;
/// Mobile wireless tuning constants calibrated for 802.11 AMPDU / cellular RLC ARQ batching.
const MOBILE_LOSS_REORDER_SEQ_MARGIN: u32 = 48;
const MOBILE_LOSS_REORDER_TIME_MARGIN: std::time::Duration = std::time::Duration::from_millis(45);
const MOBILE_LOSS_MIN_SAMPLE_PACKETS: u64 = 40;
const MOBILE_WIRE_BURST_GROUP_US: u32 = 20_000;
const MOBILE_WIRE_GRADIENT_DEADZONE_US: f64 = 4_000.0;
/// Maximum in-flight frame gap kept alive for 1-RTT NACK recovery before evicting older frames.
const IN_FLIGHT_NACK_FRAME_WINDOW: u32 = 16;

/// Tracks genuine UDP transport-layer packet loss from `transport_seq` after absorbing short
/// out-of-order arrivals so sub-millisecond UDP reordering on FEC-protected frames never registers
/// as false packet loss.
struct SeqLossTracker {
    reorder_seq_margin: u32,
    reorder_time_margin: std::time::Duration,
    min_sample_packets: u64,
    discount_fec_recovered: bool,
    initialized: bool,
    highest_seq: u32,
    matured_up_to: u32,
    missing: BTreeMap<u32, std::time::Instant>,
    fec_credits: std::collections::VecDeque<(std::time::Instant, u64)>,
    matured_expected: u64,
    matured_lost: u64,
    accum_started: std::time::Instant,
}

impl SeqLossTracker {
    fn new(profile: ReassemblerProfile, now: std::time::Instant) -> Self {
        let (reorder_seq_margin, reorder_time_margin, min_sample_packets, discount_fec_recovered) =
            match profile {
                ReassemblerProfile::Desktop => (
                    LOSS_REORDER_SEQ_MARGIN,
                    LOSS_REORDER_TIME_MARGIN,
                    LOSS_MIN_SAMPLE_PACKETS,
                    false,
                ),
                ReassemblerProfile::MobileWireless => (
                    MOBILE_LOSS_REORDER_SEQ_MARGIN,
                    MOBILE_LOSS_REORDER_TIME_MARGIN,
                    MOBILE_LOSS_MIN_SAMPLE_PACKETS,
                    true,
                ),
            };
        Self {
            reorder_seq_margin,
            reorder_time_margin,
            min_sample_packets,
            discount_fec_recovered,
            initialized: false,
            highest_seq: 0,
            matured_up_to: 0,
            missing: BTreeMap::new(),
            fec_credits: std::collections::VecDeque::new(),
            matured_expected: 0,
            matured_lost: 0,
            accum_started: now,
        }
    }

    fn reset(&mut self, now: std::time::Instant) {
        self.initialized = false;
        self.highest_seq = 0;
        self.matured_up_to = 0;
        self.missing.clear();
        self.fec_credits.clear();
        self.matured_expected = 0;
        self.matured_lost = 0;
        self.accum_started = now;
    }

    /// Record data shards transparently recovered in 0 ms via RS-FEC so wireless micro-drops
    /// absorbed without stalling or frame loss do not trigger false ABR congestion slashes.
    fn record_fec_recovered(&mut self, recovered_shards: u64, now: std::time::Instant) {
        if !self.discount_fec_recovered || recovered_shards == 0 {
            return;
        }
        self.fec_credits.push_back((now, recovered_shards));
    }

    fn consume_fec_credit(&mut self, now: std::time::Instant) -> bool {
        if !self.discount_fec_recovered {
            return false;
        }
        let max_age = self.reorder_time_margin + std::time::Duration::from_millis(150);
        while let Some(&(ts, _)) = self.fec_credits.front() {
            if now.saturating_duration_since(ts) > max_age {
                self.fec_credits.pop_front();
            } else {
                break;
            }
        }
        if let Some(front) = self.fec_credits.front_mut() {
            front.1 = front.1.saturating_sub(1);
            if front.1 == 0 {
                self.fec_credits.pop_front();
            }
            return true;
        }
        false
    }

    /// Observe an incoming packet's `transport_seq`. Returns `true` if `seq` strictly advanced
    /// `highest_seq` (original forward-ordered transmission, not a reorder or NACK retransmit).
    fn observe(&mut self, seq: u32, now: std::time::Instant) -> bool {
        if seq == 0 {
            return false;
        }
        if !self.initialized {
            self.initialized = true;
            self.highest_seq = seq;
            self.matured_up_to = seq;
            self.matured_expected = self.matured_expected.saturating_add(1);
            return true;
        }
        let delta = seq.wrapping_sub(self.highest_seq) as i32;
        if delta > 0 {
            let gap = delta as u32;
            if gap > LOSS_MAX_SEQ_JUMP {
                self.missing.clear();
                self.highest_seq = seq;
                self.matured_up_to = seq;
                self.matured_expected = self.matured_expected.saturating_add(1);
                return true;
            }
            for step in 1..gap {
                self.missing.insert(self.highest_seq.wrapping_add(step), now);
            }
            self.highest_seq = seq;
            self.mature(now);
            return true;
        }
        if self.missing.remove(&seq).is_some() {
            self.mature(now);
        }
        false
    }

    fn mature(&mut self, now: std::time::Instant) {
        if !self.initialized {
            return;
        }
        while self.matured_up_to != self.highest_seq {
            let next = self.matured_up_to.wrapping_add(1);
            let behind = self.highest_seq.wrapping_sub(next);
            if let Some(&gap_at) = self.missing.get(&next) {
                if behind >= self.reorder_seq_margin
                    || now.saturating_duration_since(gap_at) >= self.reorder_time_margin
                {
                    self.missing.remove(&next);
                    self.matured_expected = self.matured_expected.saturating_add(1);
                    if !self.consume_fec_credit(now) {
                        self.matured_lost = self.matured_lost.saturating_add(1);
                    }
                    self.matured_up_to = next;
                } else {
                    break;
                }
            } else {
                self.matured_expected = self.matured_expected.saturating_add(1);
                self.matured_up_to = next;
            }
        }
    }

    fn take_loss_rate_pct(&mut self, now: std::time::Instant) -> f32 {
        self.mature(now);
        let age = now.saturating_duration_since(self.accum_started);
        if self.matured_expected == 0 {
            if age >= LOSS_MAX_ACCUM_AGE {
                self.accum_started = now;
            }
            return 0.0;
        }
        if self.matured_expected >= self.min_sample_packets || age >= LOSS_MAX_ACCUM_AGE {
            let pct = ((self.matured_lost as f32 / self.matured_expected as f32) * 100.0)
                .clamp(0.0, 100.0);
            self.matured_expected = 0;
            self.matured_lost = 0;
            self.accum_started = now;
            pct
        } else {
            0.0
        }
    }
}

#[derive(Clone, Copy)]
struct WirePacketGroup {
    first_send_ts: u16,
    last_send_ts: u16,
    last_recv_at: std::time::Instant,
}

/// WebRTC GCC-style inter-arrival packet-group delay gradient computed strictly from wire-departure
/// timestamps (`reserved2`, stamped right before UDP socket transmission in `MediaPacer`).
/// Strips out encoder latency and large-frame pacing span so jumping from 2 KB static frames to
/// 90 KB scrolling frames does not trigger false queueing overuse.
struct WireDelayGradient {
    burst_group_us: u32,
    ema_alpha: f64,
    deadzone_us: f64,
    use_median3: bool,
    recent_grads: [f64; 3],
    recent_idx: usize,
    prev_group: Option<WirePacketGroup>,
    cur_group: Option<WirePacketGroup>,
    smoothed_gradient_us: f64,
    samples_in_window: u32,
}

impl WireDelayGradient {
    fn new(profile: ReassemblerProfile) -> Self {
        let (burst_group_us, ema_alpha, deadzone_us, use_median3) = match profile {
            ReassemblerProfile::Desktop => (WIRE_BURST_GROUP_US, 0.2, 0.0, false),
            ReassemblerProfile::MobileWireless => (
                MOBILE_WIRE_BURST_GROUP_US,
                0.15,
                MOBILE_WIRE_GRADIENT_DEADZONE_US,
                true,
            ),
        };
        Self {
            burst_group_us,
            ema_alpha,
            deadzone_us,
            use_median3,
            recent_grads: [0.0; 3],
            recent_idx: 0,
            prev_group: None,
            cur_group: None,
            smoothed_gradient_us: 0.0,
            samples_in_window: 0,
        }
    }

    fn reset(&mut self) {
        self.recent_grads = [0.0; 3];
        self.recent_idx = 0;
        self.prev_group = None;
        self.cur_group = None;
        self.smoothed_gradient_us = 0.0;
        self.samples_in_window = 0;
    }

    fn observe(&mut self, wire_ts: u16, now: std::time::Instant) {
        if wire_ts == 0 {
            return;
        }
        let Some(mut cur) = self.cur_group else {
            self.cur_group = Some(WirePacketGroup {
                first_send_ts: wire_ts,
                last_send_ts: wire_ts,
                last_recv_at: now,
            });
            return;
        };

        let Some(since_first_us) = wire_send_ts_delta_us(cur.first_send_ts, wire_ts) else {
            // Large idle wrap or backwards jump: start a fresh group without injecting noise.
            self.prev_group = None;
            self.cur_group = Some(WirePacketGroup {
                first_send_ts: wire_ts,
                last_send_ts: wire_ts,
                last_recv_at: now,
            });
            return;
        };

        if since_first_us < self.burst_group_us {
            cur.last_send_ts = wire_ts;
            cur.last_recv_at = now;
            self.cur_group = Some(cur);
            return;
        }

        if let Some(prev) = self.prev_group {
            if let Some(send_delta_us) = wire_send_ts_delta_us(prev.last_send_ts, cur.last_send_ts)
            {
                let recv_delta_us = cur
                    .last_recv_at
                    .saturating_duration_since(prev.last_recv_at)
                    .as_micros() as i64;
                if send_delta_us <= 500_000 && recv_delta_us <= 1_000_000 {
                    let raw_grad = (recv_delta_us - i64::from(send_delta_us))
                        .clamp(-50_000, 100_000) as f64;
                    let filtered = if self.use_median3 {
                        self.recent_grads[self.recent_idx] = raw_grad;
                        self.recent_idx = (self.recent_idx + 1) % 3;
                        let mut sorted = self.recent_grads;
                        sorted.sort_by(|a, b| a.total_cmp(b));
                        sorted[1]
                    } else {
                        raw_grad
                    };
                    self.smoothed_gradient_us =
                        self.smoothed_gradient_us * (1.0 - self.ema_alpha)
                            + filtered * self.ema_alpha;
                    self.samples_in_window = self.samples_in_window.saturating_add(1);
                }
            }
        }

        self.prev_group = Some(cur);
        self.cur_group = Some(WirePacketGroup {
            first_send_ts: wire_ts,
            last_send_ts: wire_ts,
            last_recv_at: now,
        });
    }

    fn take_window_gradient_us(&mut self) -> f64 {
        if self.samples_in_window == 0 {
            self.smoothed_gradient_us *= 0.5;
            if self.smoothed_gradient_us.abs() < 50.0 {
                self.smoothed_gradient_us = 0.0;
            }
        }
        self.samples_in_window = 0;
        if self.deadzone_us > 0.0 {
            let abs = self.smoothed_gradient_us.abs();
            if abs <= self.deadzone_us {
                0.0
            } else {
                self.smoothed_gradient_us.signum() * (abs - self.deadzone_us)
            }
        } else {
            self.smoothed_gradient_us
        }
    }
}

/// Multi-block RS-FEC frame reassembler with true `transport_seq` loss and wire-departure GCC gradient.
pub struct FrameReassembler {
    profile: ReassemblerProfile,
    active_epoch: u32,
    last_emitted_frame_id: Option<u32>,
    emitted_recent: std::collections::VecDeque<u32>,
    pending: HashMap<u32, PendingFrame>,
    max_pending_frames: usize,
    fec: FecCodec,
    window_started: std::time::Instant,
    window_received_bytes: u64,
    window_frames_total: u64,
    window_frames_fec_recovered: u64,
    highest_transport_seq: u32,
    highest_frame_id_seen: u32,
    seq_loss: SeqLossTracker,
    wire_gradient: WireDelayGradient,
}

impl FrameReassembler {
    pub fn new(active_epoch: u32) -> Self {
        Self::with_profile(active_epoch, ReassemblerProfile::Desktop)
    }

    pub fn with_profile(active_epoch: u32, profile: ReassemblerProfile) -> Self {
        let now = std::time::Instant::now();
        Self {
            profile,
            active_epoch,
            last_emitted_frame_id: None,
            emitted_recent: std::collections::VecDeque::with_capacity(32),
            pending: HashMap::new(),
            max_pending_frames: 32,
            fec: FecCodec::new(),
            window_started: now,
            window_received_bytes: 0,
            window_frames_total: 0,
            window_frames_fec_recovered: 0,
            highest_transport_seq: 0,
            highest_frame_id_seen: 0,
            seq_loss: SeqLossTracker::new(profile, now),
            wire_gradient: WireDelayGradient::new(profile),
        }
    }

    pub fn profile(&self) -> ReassemblerProfile {
        self.profile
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

    /// Return up to `max_count` genuinely missing 64-shard block windows, ordered oldest frame
    /// first. Uses sequence-hole and tail-stall detection instead of naive `first_seen` age so
    /// shards still queued in the sender's `MediaPacer` are never falsely NACKed.
    pub fn incomplete_block_ranges(
        &self,
        min_age: std::time::Duration,
        now: std::time::Instant,
        max_count: usize,
    ) -> Vec<(u32, u8, u16, u64)> {
        if max_count == 0 {
            return Vec::new();
        }
        let (tail_stall, reorder_grace, active_hole_margin) = match self.profile {
            ReassemblerProfile::Desktop => (
                (min_age * 2).clamp(
                    std::time::Duration::from_millis(12),
                    std::time::Duration::from_millis(22),
                ),
                ((min_age * 2) / 3).clamp(
                    std::time::Duration::from_millis(6),
                    std::time::Duration::from_millis(16),
                ),
                4u16,
            ),
            ReassemblerProfile::MobileWireless => (
                min_age.max(std::time::Duration::from_millis(30)),
                ((min_age * 2) / 3).clamp(
                    std::time::Duration::from_millis(14),
                    std::time::Duration::from_millis(28),
                ),
                8u16,
            ),
        };

        let mut out = Vec::with_capacity(max_count);
        let mut frame_ids: Vec<u32> = self.pending.keys().copied().collect();
        frame_ids.sort_unstable();

        for fid in frame_ids {
            let frame = &self.pending[&fid];
            let frame_stalled = now.saturating_duration_since(frame.last_seen) >= tail_stall;
            let frame_superseded = self.highest_frame_id_seen > fid || frame.end_of_frame_seen;

            let mut block_ids: Vec<u8> = frame.blocks.keys().copied().collect();
            block_ids.sort_unstable();
            for b_idx in block_ids {
                let blk = &frame.blocks[&b_idx];
                let block_superseded = frame_superseded || frame.highest_block_idx > b_idx;
                let block_stalled = now.saturating_duration_since(blk.last_seen) >= tail_stall;

                let scan_end = if block_stalled
                    || (block_superseded
                        && now.saturating_duration_since(blk.last_seen) >= reorder_grace)
                {
                    // All shards of this block have been sent (or transmission stalled).
                    blk.data_shards
                } else {
                    // Block is actively receiving paced shards: only consider confirmed out-of-order
                    // holes strictly below `highest_packet_idx - active_hole_margin`, and skip NACK
                    // when remaining RS-FEC parity shards can still recover those holes in 0 ms.
                    let confirmed_end = blk
                        .highest_packet_idx
                        .saturating_sub(active_hole_margin)
                        .min(blk.data_shards);
                    if confirmed_end == 0 {
                        continue;
                    }
                    let missing_confirmed = (0..confirmed_end)
                        .filter(|idx| !blk.shards.contains_key(idx))
                        .count() as u16;
                    if missing_confirmed <= blk.parity_shards {
                        continue;
                    }
                    confirmed_end
                };

                let mut base = 0u16;
                while base < scan_end {
                    let end = base.saturating_add(64).min(scan_end);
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

            // Only report completely unreceived blocks once a later block/frame arrived or the
            // frame stalled, never while an earlier block is still actively being paced.
            if frame_superseded || frame_stalled || frame.highest_block_idx > 0 {
                for b_idx in 0..frame.block_count {
                    if !frame.completed_blocks.contains_key(&b_idx)
                        && !frame.blocks.contains_key(&b_idx)
                        && (frame_stalled || frame_superseded || b_idx < frame.highest_block_idx)
                    {
                        out.push((fid, b_idx, 0, u64::MAX));
                        if out.len() >= max_count {
                            return out;
                        }
                    }
                }
            }
        }
        out
    }

    pub fn take_window_stats(&mut self) -> ReassemblerStats {
        self.take_window_stats_at(std::time::Instant::now())
    }

    pub fn take_window_stats_at(&mut self, now: std::time::Instant) -> ReassemblerStats {
        let loss_rate_pct = self.seq_loss.take_loss_rate_pct(now);
        let fec_recovery_pct = if self.window_frames_total > 0 {
            ((self.window_frames_fec_recovered as f32 / self.window_frames_total as f32) * 100.0)
                .clamp(0.0, 100.0)
        } else {
            0.0
        };
        let elapsed_secs = now
            .saturating_duration_since(self.window_started)
            .as_secs_f64()
            .max(0.05);
        let delivered_kbps =
            (((self.window_received_bytes as f64) * 8.0) / (elapsed_secs * 1000.0)) as u32;
        let delay_gradient_us = self.wire_gradient.take_window_gradient_us();
        let stats = ReassemblerStats {
            loss_rate_pct,
            fec_recovery_pct,
            delay_gradient_us,
            delivered_kbps,
            highest_transport_seq: self.highest_transport_seq,
        };
        self.window_started = now;
        self.window_received_bytes = 0;
        self.window_frames_total = 0;
        self.window_frames_fec_recovered = 0;
        stats
    }

    pub fn set_active_epoch(&mut self, epoch: u32) {
        if epoch != self.active_epoch {
            let now = std::time::Instant::now();
            self.active_epoch = epoch;
            self.pending.clear();
            self.last_emitted_frame_id = None;
            self.emitted_recent.clear();
            self.highest_frame_id_seen = 0;
            self.highest_transport_seq = 0;
            self.seq_loss.reset(now);
            self.wire_gradient.reset();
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
        self.push_datagram_at(datagram, std::time::Instant::now())
    }

    pub fn push_datagram_at(
        &mut self,
        datagram: &[u8],
        now: std::time::Instant,
    ) -> Result<Option<AssembledFrame>> {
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
        // Observe transport_seq BEFORE emitted_recent / completed_blocks early returns so
        // late-arriving out-of-order shards on FEC-completed frames are counted as received.
        let seq_advanced = self.seq_loss.observe(hdr.transport_seq, now);
        if seq_advanced {
            self.highest_transport_seq = hdr.transport_seq;
            self.wire_gradient.observe(hdr.wire_send_ts(), now);
        } else if hdr.transport_seq > self.highest_transport_seq {
            self.highest_transport_seq = hdr.transport_seq;
        }
        if hdr.frame_id > self.highest_frame_id_seen {
            self.highest_frame_id_seen = hdr.frame_id;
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

        let frame_entry = self.pending.entry(hdr.frame_id).or_insert_with(|| PendingFrame {
            is_keyframe: hdr.is_keyframe(),
            capture_ts_us: hdr.capture_ts_us,
            block_count: hdr.block_count,
            first_seen: now,
            last_seen: now,
            highest_block_idx: hdr.block_idx,
            end_of_frame_seen: hdr.is_end_of_frame(),
            blocks: HashMap::new(),
            completed_blocks: HashMap::new(),
            any_fec_recovered: false,
        });
        frame_entry.last_seen = now;
        frame_entry.highest_block_idx = frame_entry.highest_block_idx.max(hdr.block_idx);
        if hdr.is_end_of_frame() {
            frame_entry.end_of_frame_seen = true;
        }

        if frame_entry.completed_blocks.contains_key(&hdr.block_idx) {
            return Ok(None);
        }

        let blk = frame_entry.blocks.entry(hdr.block_idx).or_insert_with(|| PendingBlock {
            data_shards: hdr.data_shards,
            parity_shards: hdr.parity_shards,
            shard_len: body.len(),
            last_shard_len: body.len(),
            last_seen: now,
            highest_packet_idx: hdr.packet_idx,
            shards: HashMap::new(),
        });
        blk.last_seen = now;
        blk.highest_packet_idx = blk.highest_packet_idx.max(hdr.packet_idx);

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

            let (block_bytes, recovered, fec_recovered_shards) = if all_data_present {
                let total_len: usize = (0..completed_blk.data_shards)
                    .map(|i| completed_blk.shards[&i].len())
                    .sum();
                let mut out = Vec::with_capacity(total_len);
                for i in 0..completed_blk.data_shards {
                    out.extend_from_slice(&completed_blk.shards[&i]);
                }
                (out, false, 0u64)
            } else {
                let missing_data = (0..completed_blk.data_shards)
                    .filter(|i| !completed_blk.shards.contains_key(i))
                    .count() as u64;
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
                (out, true, missing_data)
            };

            if recovered {
                frame_entry.any_fec_recovered = true;
                self.seq_loss.record_fec_recovered(fec_recovered_shards, now);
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

                self.last_emitted_frame_id = Some(
                    self.last_emitted_frame_id
                        .map_or(hdr.frame_id, |prev| prev.max(hdr.frame_id)),
                );
                if self.emitted_recent.len() >= 32 {
                    self.emitted_recent.pop_front();
                }
                self.emitted_recent.push_back(hdr.frame_id);

                self.pending.retain(|&id, p| {
                    let keep_recent_keyframe = !completed_frame.is_keyframe
                        && p.is_keyframe
                        && now.duration_since(p.first_seen) < std::time::Duration::from_millis(800);
                    let keep_recent_in_flight = !completed_frame.is_keyframe
                        && hdr.frame_id.saturating_sub(id) <= IN_FLIGHT_NACK_FRAME_WINDOW;
                    id > hdr.frame_id || keep_recent_keyframe || keep_recent_in_flight
                });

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

    #[test]
    fn actively_paced_frame_emits_zero_false_nacks_and_only_nacks_real_burst_holes() {
        let mut pkt = MediaPacketizer::new(EASYTIER_SAFE_PAYLOAD_BYTES);
        pkt.set_session_epoch(5);
        // 80 KB P-frame (~77 data shards + ~10 parity shards)
        let payload: Vec<u8> = (0..80_000).map(|i| (i % 251) as u8).collect();
        let (fid, dgs) = pkt
            .packetize_video_frame(&payload, false, 33_333, 0.0, true)
            .unwrap();
        let mut rx = FrameReassembler::new(5);

        // Feed first 15 shards smoothly in order (simulating active MediaPacer emission).
        for dg in &dgs[..15] {
            assert!(rx.push_datagram(dg).unwrap().is_none());
        }
        // Even if checked 8ms later (within 20ms tail_stall), ZERO false NACKs for shards 15..77!
        let during_pacing = std::time::Instant::now() + std::time::Duration::from_millis(8);
        assert!(
            rx.incomplete_block_ranges(std::time::Duration::from_millis(6), during_pacing, 4)
                .is_empty(),
            "actively paced in-order shards must not trigger false NACKs"
        );

        // Now simulate a real burst loss of 15 shards (15..30) exceeding FEC parity, followed by shards 30..35.
        for dg in &dgs[30..35] {
            assert!(rx.push_datagram(dg).unwrap().is_none());
        }
        let ranges = rx.incomplete_block_ranges(
            std::time::Duration::from_millis(6),
            std::time::Instant::now() + std::time::Duration::from_millis(1),
            4,
        );
        assert_eq!(ranges.len(), 1);
        assert_eq!((ranges[0].0, ranges[0].1, ranges[0].2), (fid, 0, 0));
        // Bitmap must cover ONLY confirmed missing shards 15..30, NEVER future unpaced shards >= 35.
        let expected_bitmap: u64 = ((1u64 << 15) - 1) << 15;
        assert_eq!(ranges[0].3, expected_bitmap);
    }

    #[test]
    fn reordered_fec_recovered_small_frames_report_zero_loss_rate() {
        let mut pkt = MediaPacketizer::new(EASYTIER_SAFE_PAYLOAD_BYTES);
        pkt.set_session_epoch(6);
        let payload: Vec<u8> = (0..600).map(|i| (i % 239) as u8).collect();
        let mut rx = FrameReassembler::new(6);
        let t0 = std::time::Instant::now();

        // Simulate 15 small 1+1 WAN P-frames where parity arrives 0.2 ms before data.
        // FEC reconstructs each frame immediately, then the data shard arrives 0.2 ms later.
        for i in 0..15u32 {
            let (_, dgs) = pkt
                .packetize_video_frame(&payload, false, i * 16_667, 0.0, true)
                .unwrap();
            assert_eq!(dgs.len(), 2, "expected 1 data + 1 parity shard");
            let base_t = t0 + std::time::Duration::from_millis(u64::from(i) * 16);
            let frame = rx
                .push_datagram_at(&dgs[1], base_t)
                .unwrap()
                .expect("parity shard recovers 1+1 frame immediately");
            assert!(frame.recovered_via_fec);
            assert_eq!(frame.data, payload);
            assert!(
                rx.push_datagram_at(&dgs[0], base_t + std::time::Duration::from_micros(200))
                    .unwrap()
                    .is_none()
            );
        }

        let stats = rx.take_window_stats_at(t0 + std::time::Duration::from_millis(300));
        assert!(
            stats.fec_recovery_pct > 90.0,
            "FEC recovery ratio must still be reported honestly, got {}",
            stats.fec_recovery_pct
        );
        assert_eq!(
            stats.loss_rate_pct, 0.0,
            "sub-millisecond reordered packets must report 0% true loss, got {}",
            stats.loss_rate_pct
        );
    }

    #[test]
    fn genuine_dropped_packets_report_accurate_loss_and_guard_tiny_samples() {
        let mut pkt = MediaPacketizer::new(EASYTIER_SAFE_PAYLOAD_BYTES);
        pkt.set_session_epoch(7);
        let payload: Vec<u8> = (0..600).map(|i| (i % 239) as u8).collect();
        let mut rx = FrameReassembler::new(7);
        let t0 = std::time::Instant::now();

        // First 3 frames (6 packets): frame 0 initializes seq tracking, frame 1 drops shard 0
        // (1 real drop out of 6 packets). With sample count < 20 and age < 1s, loss must NOT
        // spike to 16.7% on a tiny 200 ms sample.
        for i in 0..3u32 {
            let (_, dgs) = pkt
                .packetize_video_frame(&payload, false, i * 16_667, 0.0, true)
                .unwrap();
            let ts = t0 + std::time::Duration::from_millis(u64::from(i) * 16);
            if i == 1 {
                // Drop shard 0 of frame 1; only shard 1 arrives.
                let _ = rx.push_datagram_at(&dgs[1], ts).unwrap();
            } else {
                for dg in &dgs {
                    let _ = rx.push_datagram_at(dg, ts).unwrap();
                }
            }
        }
        let early = rx.take_window_stats_at(t0 + std::time::Duration::from_millis(200));
        assert_eq!(
            early.loss_rate_pct, 0.0,
            "tiny 6-packet window must accumulate >=20 packets instead of spiking to 16.7%"
        );

        // Send 12 more frames (24 packets -> total 30 packets, with 2 more real drops = 3/30 = 10%).
        for i in 3..15u32 {
            let (_, dgs) = pkt
                .packetize_video_frame(&payload, false, i * 16_667, 0.0, true)
                .unwrap();
            let ts = t0 + std::time::Duration::from_millis(200 + u64::from(i) * 16);
            if i == 6 || i == 10 {
                let _ = rx.push_datagram_at(&dgs[1], ts).unwrap();
            } else {
                for dg in &dgs {
                    let _ = rx.push_datagram_at(dg, ts).unwrap();
                }
            }
        }
        let settled = rx.take_window_stats_at(t0 + std::time::Duration::from_millis(500));
        assert!(
            (9.5..=10.5).contains(&settled.loss_rate_pct),
            "expected 10.0% true transport_seq loss across 30 packets (3/30), got {}",
            settled.loss_rate_pct
        );

        // An idle window immediately after a loss burst must not replay stale historical loss.
        let idle = rx.take_window_stats_at(t0 + std::time::Duration::from_millis(700));
        assert_eq!(idle.loss_rate_pct, 0.0);
    }

    #[test]
    fn wire_departure_delay_gradient_ignores_pacing_span_jump_and_detects_real_queueing() {
        use fluxdesk_proto::{encode_wire_send_ts, stamp_wire_send_ts};

        let mut pkt = MediaPacketizer::new(EASYTIER_SAFE_PAYLOAD_BYTES);
        pkt.set_session_epoch(8);
        let mut rx = FrameReassembler::new(8);
        let t0 = std::time::Instant::now();
        let net_delay = std::time::Duration::from_millis(12);

        // 3 tiny static 2 KB frames paced in 0.5 ms each, followed by a 90 KB scrolling frame
        // paced evenly over 35 ms on a clean 12 ms P2P link.
        let small = vec![0x11u8; 2_000];
        let mut send_clock_us: u64 = 10_000;
        for f in 0..3u32 {
            let (_, mut dgs) = pkt
                .packetize_video_frame(&small, false, f * 16_667, 0.0, true)
                .unwrap();
            for dg in &mut dgs {
                stamp_wire_send_ts(dg, encode_wire_send_ts(send_clock_us));
                let recv_at = t0 + std::time::Duration::from_micros(send_clock_us) + net_delay;
                let _ = rx.push_datagram_at(dg, recv_at).unwrap();
                send_clock_us += 200;
            }
            send_clock_us += 16_000;
        }

        let large = vec![0x22u8; 90_000];
        let (_, mut large_dgs) = pkt
            .packetize_video_frame(&large, false, 3 * 16_667, 0.0, true)
            .unwrap();
        let step_us = 35_000 / (large_dgs.len().max(1) as u64);
        for dg in &mut large_dgs {
            stamp_wire_send_ts(dg, encode_wire_send_ts(send_clock_us));
            let recv_at = t0 + std::time::Duration::from_micros(send_clock_us) + net_delay;
            let _ = rx.push_datagram_at(dg, recv_at).unwrap();
            send_clock_us += step_us;
        }

        let clean = rx.take_window_stats_at(t0 + std::time::Duration::from_micros(send_clock_us) + net_delay);
        assert!(
            clean.delay_gradient_us.abs() < 500.0,
            "35 ms large-frame pacing span must not create fake queueing gradient, got {} us",
            clean.delay_gradient_us
        );

        // Now inject genuine queueing delay growing by +8 ms per 6 ms burst across 8 bursts.
        let mut queue_us: u64 = 0;
        for b in 0..8u32 {
            let (_, mut dgs) = pkt
                .packetize_video_frame(&small, false, (4 + b) * 16_667, 0.0, true)
                .unwrap();
            queue_us += 8_000;
            for dg in &mut dgs {
                stamp_wire_send_ts(dg, encode_wire_send_ts(send_clock_us));
                let recv_at = t0
                    + std::time::Duration::from_micros(send_clock_us + queue_us)
                    + net_delay;
                let _ = rx.push_datagram_at(dg, recv_at).unwrap();
                send_clock_us += 200;
            }
            send_clock_us += 6_000;
        }

        let congested = rx.take_window_stats_at(
            t0 + std::time::Duration::from_micros(send_clock_us + queue_us) + net_delay,
        );
        assert!(
            congested.delay_gradient_us > 5_000.0,
            "genuine network queueing delay must drive positive gradient >5000 us, got {} us",
            congested.delay_gradient_us
        );
    }

    #[test]
    fn in_flight_nack_window_retains_incomplete_frame_across_12_subsequent_frames() {
        let mut pkt = MediaPacketizer::new(EASYTIER_SAFE_PAYLOAD_BYTES);
        pkt.set_session_epoch(9);
        let payload: Vec<u8> = (0..5_000).map(|i| (i % 251) as u8).collect();
        let mut rx = FrameReassembler::new(9);

        // Frame 1 misses too many shards for FEC (deliver only shard 0, hold remaining shards for NACK).
        let (f1, f1_dgs) = pkt
            .packetize_video_frame(&payload, false, 16_667, 0.0, false)
            .unwrap();
        assert!(rx.push_datagram(&f1_dgs[0]).unwrap().is_none());

        // Complete 12 subsequent P-frames (frames 2..=13).
        for i in 2..=13u32 {
            let (_, dgs) = pkt
                .packetize_video_frame(&payload, false, i * 16_667, 0.0, false)
                .unwrap();
            let mut emitted = None;
            for dg in dgs {
                if let Some(f) = rx.push_datagram(&dg).unwrap() {
                    emitted = Some(f);
                }
            }
            assert_eq!(emitted.expect("subsequent frame emitted").frame_id, i);
        }

        // Now deliver the NACK-recovered shards for frame 1: it must still be alive in `pending`.
        let mut recovered_f1 = None;
        for dg in &f1_dgs[1..] {
            if let Some(f) = rx.push_datagram(dg).unwrap() {
                recovered_f1 = Some(f);
            }
        }
        let f1_frame = recovered_f1.expect("frame 1 must survive 12 frames in-flight for NACK recovery");
        assert_eq!(f1_frame.frame_id, f1);
        assert_eq!(f1_frame.data, payload);
    }

    #[test]
    fn wire_stamped_transport_seq_after_pacer_clear_reports_zero_false_loss() {
        use crate::pacer::{MediaPacer, PacerPriority};
        use fluxdesk_proto::stamp_transport_seq;

        let t0 = std::time::Instant::now();
        let mut pkt = MediaPacketizer::new(EASYTIER_SAFE_PAYLOAD_BYTES);
        pkt.set_session_epoch(5);
        let mut pacer = MediaPacer::new(40_000, t0);
        pacer.set_wan_mode(true);
        let mut rx = FrameReassembler::new(5);

        let p_payload: Vec<u8> = (0..40_000).map(|i| (i % 251) as u8).collect();
        let idr_payload: Vec<u8> = (0..60_000).map(|i| ((i * 7 + 3) % 251) as u8).collect();

        // Queue two P-frames into the pacer, then preempt them with a PLI-triggered IDR.
        let (_, p1) = pkt.packetize_video_frame(&p_payload, false, 16_667, 0.0, true).unwrap();
        let (_, p2) = pkt.packetize_video_frame(&p_payload, false, 33_334, 0.0, true).unwrap();
        let (_, idr) = pkt.packetize_video_frame(&idr_payload, true, 50_000, 0.0, true).unwrap();
        let retransmit_sample = idr[0].clone();

        assert_eq!(pacer.push_video_frame(1, false, p1), 0);
        assert_eq!(pacer.push_video_frame(2, false, p2), 0);
        let dropped = pacer.push_video_frame(3, true, idr);
        assert!(dropped > 60, "expected stale P-frame shards cleared on IDR, got {dropped}");
        pacer.push_retransmit(retransmit_sample);

        // Drain pacer stamping wire-order transport_seq for Video and 0 for Retransmit.
        let mut wire_seq: u32 = 1;
        let mut now = t0;
        let mut batch = Vec::new();
        for _ in 0..100 {
            pacer.pop_due_batch_prioritized(now, 32, &mut batch);
            if batch.is_empty() {
                if let Some(wake) = pacer.next_wakeup(now) {
                    now = wake;
                    continue;
                }
                break;
            }
            for (prio, mut dg) in batch.drain(..) {
                match prio {
                    PacerPriority::Video => {
                        stamp_transport_seq(&mut dg, wire_seq);
                        wire_seq = wire_seq.wrapping_add(1).max(1);
                    }
                    PacerPriority::Retransmit => {
                        stamp_transport_seq(&mut dg, 0);
                    }
                    PacerPriority::Urgent => {}
                }
                let _ = rx.push_datagram_at(&dg, now).unwrap();
            }
        }

        let stats = rx.take_window_stats_at(now + std::time::Duration::from_millis(20));
        assert_eq!(
            stats.loss_rate_pct, 0.0,
            "clearing queued P-frames in MediaPacer must never register as wire packet loss"
        );
    }

    #[test]
    fn wan_jitter_short_reordering_does_not_trigger_false_nack() {
        let mut pkt = MediaPacketizer::new(EASYTIER_SAFE_PAYLOAD_BYTES);
        pkt.set_session_epoch(11);
        let payload: Vec<u8> = (0..12_000).map(|i| (i % 251) as u8).collect();
        let (_, f1) = pkt
            .packetize_video_frame(&payload, false, 16_667, 0.0, true)
            .unwrap();
        let (_, f2) = pkt
            .packetize_video_frame(&payload, false, 33_334, 0.0, true)
            .unwrap();
        let mut rx = FrameReassembler::new(11);
        let t0 = std::time::Instant::now();

        // Deliver frame 1 with last 3 shards delayed by 8 ms (while frame 2 shard 0 arrives early).
        for dg in &f1[..f1.len() - 3] {
            assert!(rx.push_datagram_at(dg, t0).unwrap().is_none());
        }
        assert!(rx.push_datagram_at(&f2[0], t0 + std::time::Duration::from_millis(5)).unwrap().is_none());

        // Under 30 ms WAN RTT (min_age = 15 ms -> reorder_grace = 10 ms), a 7 ms reorder must NOT fire NACK.
        let ranges = rx.incomplete_block_ranges(
            std::time::Duration::from_millis(15),
            t0 + std::time::Duration::from_millis(7),
            4,
        );
        assert!(
            ranges.is_empty(),
            "7 ms WAN reordering under 30 ms RTT must not emit false NACKs, got {ranges:?}"
        );
    }

    #[test]
    fn mobile_wireless_profile_absorbs_wifi_jitter_and_fec_drops_without_false_loss() {
        let mut pkt = MediaPacketizer::new(EASYTIER_SAFE_PAYLOAD_BYTES);
        pkt.set_session_epoch(12);
        let payload: Vec<u8> = (0..45_000).map(|i| (i % 251) as u8).collect();
        let mut rx = FrameReassembler::with_profile(12, ReassemblerProfile::MobileWireless);
        let t0 = std::time::Instant::now();

        // Frame 1: drop 2 data shards (recovered in 0 ms via RS-FEC) and delay 2 shards by 25 ms
        // (simulating 802.11 AMPDU retransmission). Must report 0% congestion loss.
        let (_, f1) = pkt
            .packetize_video_frame(&payload, false, 16_667, 0.0, true)
            .unwrap();
        let mut delayed = Vec::new();
        for (i, dg) in f1.iter().enumerate() {
            if i == 3 || i == 7 {
                continue;
            }
            if i == 11 || i == 12 {
                delayed.push(dg.clone());
                continue;
            }
            let _ = rx
                .push_datagram_at(dg, t0 + std::time::Duration::from_micros((i as u64) * 200))
                .unwrap();
        }
        for (j, dg) in delayed.iter().enumerate() {
            let _ = rx
                .push_datagram_at(
                    dg,
                    t0 + std::time::Duration::from_millis(25 + j as u64),
                )
                .unwrap();
        }
        // Frame 2 completes cleanly so enough packets mature past the 45 ms reorder window.
        let (_, f2) = pkt
            .packetize_video_frame(&payload, false, 33_334, 0.0, true)
            .unwrap();
        for (i, dg) in f2.iter().enumerate() {
            let _ = rx
                .push_datagram_at(
                    dg,
                    t0 + std::time::Duration::from_millis(60)
                        + std::time::Duration::from_micros((i as u64) * 200),
                )
                .unwrap();
        }
        let stats = rx.take_window_stats_at(t0 + std::time::Duration::from_millis(120));
        assert_eq!(
            stats.loss_rate_pct, 0.0,
            "FEC-recovered micro-drops and 25 ms Wi-Fi reorder must report 0% congestion loss, got {}",
            stats.loss_rate_pct
        );
    }

    #[test]
    fn mobile_wireless_profile_reports_real_unrecovered_congestion_loss() {
        let mut pkt = MediaPacketizer::new(EASYTIER_SAFE_PAYLOAD_BYTES);
        pkt.set_session_epoch(13);
        let payload: Vec<u8> = (0..50_000).map(|i| (i % 241) as u8).collect();
        let mut rx = FrameReassembler::with_profile(13, ReassemblerProfile::MobileWireless);
        let t0 = std::time::Instant::now();

        // Drop 30% of shards across two frames (far exceeding RS-FEC parity): must report genuine loss.
        for frame_idx in 0..2u32 {
            let (_, dgs) = pkt
                .packetize_video_frame(&payload, false, (frame_idx + 1) * 16_667, 0.0, true)
                .unwrap();
            for (i, dg) in dgs.iter().enumerate() {
                if i % 3 == 1 {
                    continue;
                }
                let _ = rx
                    .push_datagram_at(
                        dg,
                        t0 + std::time::Duration::from_millis(u64::from(frame_idx) * 20)
                            + std::time::Duration::from_micros((i as u64) * 100),
                    )
                    .unwrap();
            }
        }
        let stats = rx.take_window_stats_at(t0 + std::time::Duration::from_millis(120));
        assert!(
            stats.loss_rate_pct >= 20.0,
            "30% unrecovered packet loss must still report >= 20% loss, got {}",
            stats.loss_rate_pct
        );
    }

    #[test]
    fn mobile_wireless_delay_gradient_rejects_ampdu_clumping_but_detects_sustained_queueing() {
        use fluxdesk_proto::{encode_wire_send_ts, stamp_wire_send_ts};

        let mut pkt = MediaPacketizer::new(EASYTIER_SAFE_PAYLOAD_BYTES);
        pkt.set_session_epoch(14);
        let payload: Vec<u8> = (0..60_000).map(|i| (i % 239) as u8).collect();
        let (_, mut dgs) = pkt
            .packetize_video_frame(&payload, false, 16_667, 0.0, true)
            .unwrap();
        let mut rx = FrameReassembler::with_profile(14, ReassemblerProfile::MobileWireless);
        let t0 = std::time::Instant::now();

        // Simulate 802.11 AMPDU radio batching: sender emits every 2 ms, radio delivers in
        // alternating delayed/catch-up bursts (+16 ms then -16 ms) with zero real queue buildup.
        for (i, dg) in dgs.iter_mut().take(30).enumerate() {
            let send_us = (i as u64) * 2_000 + 1_000;
            stamp_wire_send_ts(dg, encode_wire_send_ts(send_us));
            let jitter_us: u64 = if (i / 10) % 2 == 1 { 16_000 } else { 0 };
            let _ = rx
                .push_datagram_at(dg, t0 + std::time::Duration::from_micros(send_us + jitter_us))
                .unwrap();
        }
        let jitter_stats = rx.take_window_stats_at(t0 + std::time::Duration::from_millis(100));
        assert!(
            jitter_stats.delay_gradient_us < 5_000.0,
            "zero-queue AMPDU burst jitter must stay below 5 ms overuse threshold, got {} us",
            jitter_stats.delay_gradient_us
        );

        // Now simulate true sustained queueing: every 22 ms group takes 42 ms to arrive (+20 ms/group).
        let mut rx_q = FrameReassembler::with_profile(14, ReassemblerProfile::MobileWireless);
        let mut recv_us = 1_000u64;
        for (i, dg) in dgs.iter_mut().take(12).enumerate() {
            let send_us = (i as u64) * 22_000 + 1_000;
            stamp_wire_send_ts(dg, encode_wire_send_ts(send_us));
            if i > 0 {
                recv_us += 42_000;
            }
            let _ = rx_q
                .push_datagram_at(dg, t0 + std::time::Duration::from_micros(recv_us))
                .unwrap();
        }
        let queue_stats = rx_q.take_window_stats_at(t0 + std::time::Duration::from_millis(600));
        assert!(
            queue_stats.delay_gradient_us >= 8_000.0,
            "sustained +20 ms/group queueing must exceed 8 ms gradient, got {} us",
            queue_stats.delay_gradient_us
        );
    }
}
