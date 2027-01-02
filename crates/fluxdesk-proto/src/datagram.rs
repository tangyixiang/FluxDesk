use anyhow::{Result, bail};

/// Fixed 32-byte little-endian header for native AEAD-encrypted UDP Media Datagrams (v4).
pub const MEDIA_DATAGRAM_HEADER_LEN: usize = 32;

/// Packet kind encoded in bits 0..=3 of `magic_flags`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MediaDatagramType {
    VideoData = 0,
    VideoFec = 1,
    Audio = 2,
    MouseRel = 3,
    MouseAbs = 4,
    MediaHello = 5,
    MediaHelloAck = 6,
    FastNack = 7,
    FastPli = 8,
    TwccFeedback = 9,
    MediaPing = 10,
    MediaPong = 11,
    MouseWheel = 12,
}

impl MediaDatagramType {
    pub fn from_u8(val: u8) -> Option<Self> {
        match val & 0x0F {
            0 => Some(Self::VideoData),
            1 => Some(Self::VideoFec),
            2 => Some(Self::Audio),
            3 => Some(Self::MouseRel),
            4 => Some(Self::MouseAbs),
            5 => Some(Self::MediaHello),
            6 => Some(Self::MediaHelloAck),
            7 => Some(Self::FastNack),
            8 => Some(Self::FastPli),
            9 => Some(Self::TwccFeedback),
            10 => Some(Self::MediaPing),
            11 => Some(Self::MediaPong),
            12 => Some(Self::MouseWheel),
            _ => None,
        }
    }
}

/// Zero-copy-friendly 32-byte fixed header for real-time frame-aware UDP media datagrams (v4).
///
/// Layout (little-endian):
/// - `magic_flags`: u8 (bit 0..3 type, bit 4 keyframe, bit 5 end_of_frame)
/// - `block_idx`: u8 (multi-block RS-FEC block index `0..block_count-1`)
/// - `block_count`: u8 (total FEC blocks in this frame, `>= 1`)
/// - `reserved`: u8 (0)
/// - `payload_len`: u16 (valid payload byte count excluding FEC zero padding)
/// - `fec_group_id`: u16 (FEC group identifier)
/// - `session_epoch`: u32 (monotonically increasing profile/renegotiation epoch)
/// - `frame_id`: u32 (monotonically increasing frame sequence number)
/// - `packet_idx`: u16 (`0..k-1` data shards, `k..k+m-1` parity shards within this block)
/// - `data_shards`: u16 (`k` in this block)
/// - `parity_shards`: u16 (`m` in this block)
/// - `reserved2`: u16 (wire-departure timestamp in 100 us ticks, `1..=65535`; `0` = unset/legacy)
/// - `capture_ts_us`: u32 (sender monotonic capture timestamp in microseconds)
/// - `transport_seq`: u32 (monotonic per-connection UDP transport sequence number for TWCC)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaDatagramHeader {
    pub magic_flags: u8,
    pub block_idx: u8,
    pub block_count: u8,
    pub reserved: u8,
    pub payload_len: u16,
    pub fec_group_id: u16,
    pub session_epoch: u32,
    pub frame_id: u32,
    pub packet_idx: u16,
    pub data_shards: u16,
    pub parity_shards: u16,
    pub reserved2: u16,
    pub capture_ts_us: u32,
    pub transport_seq: u32,
}

impl MediaDatagramHeader {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        packet_type: MediaDatagramType,
        keyframe: bool,
        end_of_frame: bool,
        session_epoch: u32,
        frame_id: u32,
        packet_idx: u16,
        data_shards: u16,
        parity_shards: u16,
        capture_ts_us: u32,
        payload_len: u16,
        fec_group_id: u16,
    ) -> Self {
        Self::new_block(
            packet_type,
            keyframe,
            end_of_frame,
            0,
            1,
            session_epoch,
            frame_id,
            packet_idx,
            data_shards,
            parity_shards,
            capture_ts_us,
            payload_len,
            fec_group_id,
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_block(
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
    ) -> Self {
        let mut magic_flags = (packet_type as u8) & 0x0F;
        if keyframe {
            magic_flags |= 1 << 4;
        }
        if end_of_frame {
            magic_flags |= 1 << 5;
        }
        Self {
            magic_flags,
            block_idx,
            block_count: block_count.max(1),
            reserved: 0,
            payload_len,
            fec_group_id,
            session_epoch,
            frame_id,
            packet_idx,
            data_shards,
            parity_shards,
            reserved2: 0,
            capture_ts_us,
            transport_seq,
        }
    }

    pub fn packet_type(&self) -> Option<MediaDatagramType> {
        MediaDatagramType::from_u8(self.magic_flags)
    }

    pub fn is_keyframe(&self) -> bool {
        (self.magic_flags & (1 << 4)) != 0
    }

    pub fn is_end_of_frame(&self) -> bool {
        (self.magic_flags & (1 << 5)) != 0
    }

    /// Wire-departure timestamp encoded in `reserved2` (`1..=65535` in 100 us ticks; `0` = unset).
    pub fn wire_send_ts(&self) -> u16 {
        self.reserved2
    }

    pub fn encode_into(&self, out: &mut [u8; MEDIA_DATAGRAM_HEADER_LEN]) {
        out[0] = self.magic_flags;
        out[1] = self.block_idx;
        out[2] = self.block_count;
        out[3] = self.reserved;
        out[4..6].copy_from_slice(&self.payload_len.to_le_bytes());
        out[6..8].copy_from_slice(&self.fec_group_id.to_le_bytes());
        out[8..12].copy_from_slice(&self.session_epoch.to_le_bytes());
        out[12..16].copy_from_slice(&self.frame_id.to_le_bytes());
        out[16..18].copy_from_slice(&self.packet_idx.to_le_bytes());
        out[18..20].copy_from_slice(&self.data_shards.to_le_bytes());
        out[20..22].copy_from_slice(&self.parity_shards.to_le_bytes());
        out[22..24].copy_from_slice(&self.reserved2.to_le_bytes());
        out[24..28].copy_from_slice(&self.capture_ts_us.to_le_bytes());
        out[28..32].copy_from_slice(&self.transport_seq.to_le_bytes());
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() < MEDIA_DATAGRAM_HEADER_LEN {
            bail!(
                "media datagram header too short: {} < {}",
                buf.len(),
                MEDIA_DATAGRAM_HEADER_LEN
            );
        }
        Ok(Self {
            magic_flags: buf[0],
            block_idx: buf[1],
            block_count: buf[2].max(1),
            reserved: buf[3],
            payload_len: u16::from_le_bytes([buf[4], buf[5]]),
            fec_group_id: u16::from_le_bytes([buf[6], buf[7]]),
            session_epoch: u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
            frame_id: u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]),
            packet_idx: u16::from_le_bytes([buf[16], buf[17]]),
            data_shards: u16::from_le_bytes([buf[18], buf[19]]),
            parity_shards: u16::from_le_bytes([buf[20], buf[21]]),
            reserved2: u16::from_le_bytes([buf[22], buf[23]]),
            capture_ts_us: u32::from_le_bytes([buf[24], buf[25], buf[26], buf[27]]),
            transport_seq: u32::from_le_bytes([buf[28], buf[29], buf[30], buf[31]]),
        })
    }
}

/// Tick granularity (microseconds) for the 16-bit wire-departure timestamp stored in `reserved2`.
pub const WIRE_SEND_TS_TICK_US: u64 = 100;
const WIRE_SEND_TS_MODULUS: u32 = 65_535;

/// Encode sender monotonic elapsed microseconds into a non-zero 16-bit wire-departure timestamp
/// (`1..=65535`, 100 us ticks, wrapping cleanly every 6.5535 s; `0` is reserved for unset/legacy).
pub fn encode_wire_send_ts(elapsed_us: u64) -> u16 {
    ((elapsed_us / WIRE_SEND_TS_TICK_US) % u64::from(WIRE_SEND_TS_MODULUS)) as u16 + 1
}

/// Compute forward elapsed microseconds between two non-zero wire-departure timestamps.
/// Returns `None` if either value is unset (`0`) or the delta appears backwards (> 3.27 s).
pub fn wire_send_ts_delta_us(prev: u16, cur: u16) -> Option<u32> {
    if prev == 0 || cur == 0 {
        return None;
    }
    let p = u32::from(prev - 1);
    let c = u32::from(cur - 1);
    let diff_ticks = if c >= p {
        c - p
    } else {
        WIRE_SEND_TS_MODULUS - p + c
    };
    if diff_ticks > WIRE_SEND_TS_MODULUS / 2 {
        return None;
    }
    Some(diff_ticks * (WIRE_SEND_TS_TICK_US as u32))
}

/// Stamp a non-zero wire-departure timestamp into bytes `22..24` (`reserved2`) of an encoded
/// `VideoData` or `VideoFec` datagram right before socket transmission.
pub fn stamp_wire_send_ts(datagram: &mut [u8], wire_ts: u16) {
    if datagram.len() >= MEDIA_DATAGRAM_HEADER_LEN
        && matches!(
            MediaDatagramType::from_u8(datagram[0]),
            Some(MediaDatagramType::VideoData | MediaDatagramType::VideoFec)
        )
    {
        datagram[22..24].copy_from_slice(&wire_ts.to_le_bytes());
    }
}

/// Stamp a wire-order transport sequence number into bytes `28..32` (`transport_seq`) of an
/// encoded `VideoData` or `VideoFec` datagram right before socket transmission (`0` marks a
/// retransmit/untracked packet that `SeqLossTracker` ignores).
pub fn stamp_transport_seq(datagram: &mut [u8], transport_seq: u32) {
    if datagram.len() >= MEDIA_DATAGRAM_HEADER_LEN
        && matches!(
            MediaDatagramType::from_u8(datagram[0]),
            Some(MediaDatagramType::VideoData | MediaDatagramType::VideoFec)
        )
    {
        datagram[28..32].copy_from_slice(&transport_seq.to_le_bytes());
    }
}

/// Decoded real-time Opus audio datagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDatagram {
    pub session_epoch: u32,
    pub seq: u32,
    pub pts_us: u32,
    pub frame_ms: u8,
    pub opus_payload: Vec<u8>,
}

/// Decoded fast UDP selective NACK request for a single FEC block range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FastNackDatagram {
    pub session_epoch: u32,
    pub frame_id: u32,
    pub block_idx: u8,
    pub base_shard_idx: u16,
    pub missing_bitmap: u64,
}

/// Decoded fast UDP keyframe (PLI) request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FastPliDatagram {
    pub session_epoch: u32,
    pub last_good_frame_id: Option<u32>,
}

/// Decoded receiver TWCC/GCC congestion + client decode-pressure feedback datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TwccFeedbackDatagram {
    pub session_epoch: u32,
    pub loss_rate_bps: u16,
    pub fec_recovery_bps: u16,
    pub delay_gradient_us: i32,
    pub delivered_kbps: u32,
    pub highest_transport_seq: u32,
    pub rtt_us: u32,
    pub decode_p50_us: u32,
    pub render_p50_us: u32,
}

pub fn encode_audio_datagram(
    session_epoch: u32,
    seq: u32,
    pts_us: u32,
    frame_ms: u8,
    opus_payload: &[u8],
) -> Vec<u8> {
    let payload_len = opus_payload.len().min(u16::MAX as usize) as u16;
    let hdr = MediaDatagramHeader::new(
        MediaDatagramType::Audio,
        false,
        true,
        session_epoch,
        seq,
        0,
        u16::from(frame_ms),
        0,
        pts_us,
        payload_len,
        0,
    );
    let mut out = vec![0u8; MEDIA_DATAGRAM_HEADER_LEN + usize::from(payload_len)];
    let hdr_slice: &mut [u8; MEDIA_DATAGRAM_HEADER_LEN] =
        (&mut out[..MEDIA_DATAGRAM_HEADER_LEN]).try_into().unwrap();
    hdr.encode_into(hdr_slice);
    out[MEDIA_DATAGRAM_HEADER_LEN..].copy_from_slice(&opus_payload[..usize::from(payload_len)]);
    out
}

pub fn decode_audio_datagram(buf: &[u8]) -> Option<AudioDatagram> {
    if buf.len() < MEDIA_DATAGRAM_HEADER_LEN {
        return None;
    }
    let hdr = MediaDatagramHeader::decode(&buf[..MEDIA_DATAGRAM_HEADER_LEN]).ok()?;
    if hdr.packet_type() != Some(MediaDatagramType::Audio) {
        return None;
    }
    let body = &buf[MEDIA_DATAGRAM_HEADER_LEN..];
    let valid_len = usize::from(hdr.payload_len).min(body.len());
    Some(AudioDatagram {
        session_epoch: hdr.session_epoch,
        seq: hdr.frame_id,
        pts_us: hdr.capture_ts_us,
        frame_ms: (hdr.data_shards.min(u16::from(u8::MAX))) as u8,
        opus_payload: body[..valid_len].to_vec(),
    })
}

pub fn encode_mouse_rel_datagram(
    session_epoch: u32,
    dx: i32,
    dy: i32,
    ts_us: u32,
) -> [u8; MEDIA_DATAGRAM_HEADER_LEN + 8] {
    let hdr = MediaDatagramHeader::new(
        MediaDatagramType::MouseRel,
        false,
        true,
        session_epoch,
        0,
        0,
        1,
        0,
        ts_us,
        8,
        0,
    );
    let mut out = [0u8; MEDIA_DATAGRAM_HEADER_LEN + 8];
    let mut hdr_bytes = [0u8; MEDIA_DATAGRAM_HEADER_LEN];
    hdr.encode_into(&mut hdr_bytes);
    out[..MEDIA_DATAGRAM_HEADER_LEN].copy_from_slice(&hdr_bytes);
    out[MEDIA_DATAGRAM_HEADER_LEN..MEDIA_DATAGRAM_HEADER_LEN + 4]
        .copy_from_slice(&dx.to_le_bytes());
    out[MEDIA_DATAGRAM_HEADER_LEN + 4..MEDIA_DATAGRAM_HEADER_LEN + 8]
        .copy_from_slice(&dy.to_le_bytes());
    out
}

pub fn decode_mouse_rel_datagram(buf: &[u8]) -> Option<(i32, i32)> {
    if buf.len() < MEDIA_DATAGRAM_HEADER_LEN + 8 {
        return None;
    }
    let hdr = MediaDatagramHeader::decode(&buf[..MEDIA_DATAGRAM_HEADER_LEN]).ok()?;
    if hdr.packet_type() != Some(MediaDatagramType::MouseRel) {
        return None;
    }
    let b = &buf[MEDIA_DATAGRAM_HEADER_LEN..];
    let dx = i32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let dy = i32::from_le_bytes([b[4], b[5], b[6], b[7]]);
    Some((dx, dy))
}

pub fn encode_mouse_abs_datagram(
    session_epoch: u32,
    display_id: u32,
    x: u16,
    y: u16,
    ts_us: u32,
) -> [u8; MEDIA_DATAGRAM_HEADER_LEN + 8] {
    let hdr = MediaDatagramHeader::new(
        MediaDatagramType::MouseAbs,
        false,
        true,
        session_epoch,
        0,
        0,
        1,
        0,
        ts_us,
        8,
        0,
    );
    let mut out = [0u8; MEDIA_DATAGRAM_HEADER_LEN + 8];
    let mut hdr_bytes = [0u8; MEDIA_DATAGRAM_HEADER_LEN];
    hdr.encode_into(&mut hdr_bytes);
    out[..MEDIA_DATAGRAM_HEADER_LEN].copy_from_slice(&hdr_bytes);
    out[MEDIA_DATAGRAM_HEADER_LEN..MEDIA_DATAGRAM_HEADER_LEN + 4]
        .copy_from_slice(&display_id.to_le_bytes());
    out[MEDIA_DATAGRAM_HEADER_LEN + 4..MEDIA_DATAGRAM_HEADER_LEN + 6]
        .copy_from_slice(&x.to_le_bytes());
    out[MEDIA_DATAGRAM_HEADER_LEN + 6..MEDIA_DATAGRAM_HEADER_LEN + 8]
        .copy_from_slice(&y.to_le_bytes());
    out
}

pub fn decode_mouse_abs_datagram(buf: &[u8]) -> Option<(u32, u16, u16)> {
    let (_, display_id, x, y, _) = decode_mouse_abs_datagram_stamped(buf)?;
    Some((display_id, x, y))
}

/// Decode an absolute mouse move datagram along with its `session_epoch` and sender `capture_ts_us`.
pub fn decode_mouse_abs_datagram_stamped(buf: &[u8]) -> Option<(u32, u32, u16, u16, u32)> {
    if buf.len() < MEDIA_DATAGRAM_HEADER_LEN + 8 {
        return None;
    }
    let hdr = MediaDatagramHeader::decode(&buf[..MEDIA_DATAGRAM_HEADER_LEN]).ok()?;
    if hdr.packet_type() != Some(MediaDatagramType::MouseAbs) {
        return None;
    }
    let b = &buf[MEDIA_DATAGRAM_HEADER_LEN..];
    let display_id = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let x = u16::from_le_bytes([b[4], b[5]]);
    let y = u16::from_le_bytes([b[6], b[7]]);
    Some((hdr.session_epoch, display_id, x, y, hdr.capture_ts_us))
}

pub fn encode_mouse_wheel_datagram(
    session_epoch: u32,
    seq: u32,
    dx: i16,
    dy: i16,
    ts_us: u32,
) -> [u8; MEDIA_DATAGRAM_HEADER_LEN + 4] {
    let hdr = MediaDatagramHeader::new(
        MediaDatagramType::MouseWheel,
        false,
        true,
        session_epoch,
        seq,
        0,
        1,
        0,
        ts_us,
        4,
        0,
    );
    let mut out = [0u8; MEDIA_DATAGRAM_HEADER_LEN + 4];
    let mut hdr_bytes = [0u8; MEDIA_DATAGRAM_HEADER_LEN];
    hdr.encode_into(&mut hdr_bytes);
    out[..MEDIA_DATAGRAM_HEADER_LEN].copy_from_slice(&hdr_bytes);
    out[MEDIA_DATAGRAM_HEADER_LEN..MEDIA_DATAGRAM_HEADER_LEN + 2]
        .copy_from_slice(&dx.to_le_bytes());
    out[MEDIA_DATAGRAM_HEADER_LEN + 2..MEDIA_DATAGRAM_HEADER_LEN + 4]
        .copy_from_slice(&dy.to_le_bytes());
    out
}

/// Decode a mouse wheel datagram returning `(session_epoch, seq, dx, dy, ts_us)`.
pub fn decode_mouse_wheel_datagram(buf: &[u8]) -> Option<(u32, u32, i16, i16, u32)> {
    if buf.len() < MEDIA_DATAGRAM_HEADER_LEN + 4 {
        return None;
    }
    let hdr = MediaDatagramHeader::decode(&buf[..MEDIA_DATAGRAM_HEADER_LEN]).ok()?;
    if hdr.packet_type() != Some(MediaDatagramType::MouseWheel) {
        return None;
    }
    let b = &buf[MEDIA_DATAGRAM_HEADER_LEN..];
    let dx = i16::from_le_bytes([b[0], b[1]]);
    let dy = i16::from_le_bytes([b[2], b[3]]);
    Some((hdr.session_epoch, hdr.frame_id, dx, dy, hdr.capture_ts_us))
}

pub fn encode_media_hello(session_epoch: u32, nonce: u32) -> [u8; MEDIA_DATAGRAM_HEADER_LEN] {
    let hdr = MediaDatagramHeader::new(
        MediaDatagramType::MediaHello,
        false,
        true,
        session_epoch,
        nonce,
        0,
        0,
        0,
        0,
        0,
        0,
    );
    let mut out = [0u8; MEDIA_DATAGRAM_HEADER_LEN];
    hdr.encode_into(&mut out);
    out
}

pub fn encode_media_hello_ack(session_epoch: u32, nonce: u32) -> [u8; MEDIA_DATAGRAM_HEADER_LEN] {
    let hdr = MediaDatagramHeader::new(
        MediaDatagramType::MediaHelloAck,
        false,
        true,
        session_epoch,
        nonce,
        0,
        0,
        0,
        0,
        0,
        0,
    );
    let mut out = [0u8; MEDIA_DATAGRAM_HEADER_LEN];
    hdr.encode_into(&mut out);
    out
}

pub fn encode_fast_nack_datagram(nack: FastNackDatagram) -> [u8; MEDIA_DATAGRAM_HEADER_LEN + 8] {
    let hdr = MediaDatagramHeader::new_block(
        MediaDatagramType::FastNack,
        false,
        true,
        nack.block_idx,
        1,
        nack.session_epoch,
        nack.frame_id,
        nack.base_shard_idx,
        0,
        0,
        0,
        8,
        0,
        0,
    );
    let mut out = [0u8; MEDIA_DATAGRAM_HEADER_LEN + 8];
    let mut hdr_bytes = [0u8; MEDIA_DATAGRAM_HEADER_LEN];
    hdr.encode_into(&mut hdr_bytes);
    out[..MEDIA_DATAGRAM_HEADER_LEN].copy_from_slice(&hdr_bytes);
    out[MEDIA_DATAGRAM_HEADER_LEN..MEDIA_DATAGRAM_HEADER_LEN + 8]
        .copy_from_slice(&nack.missing_bitmap.to_le_bytes());
    out
}

pub fn decode_fast_nack_datagram(buf: &[u8]) -> Option<FastNackDatagram> {
    if buf.len() < MEDIA_DATAGRAM_HEADER_LEN + 8 {
        return None;
    }
    let hdr = MediaDatagramHeader::decode(&buf[..MEDIA_DATAGRAM_HEADER_LEN]).ok()?;
    if hdr.packet_type() != Some(MediaDatagramType::FastNack) {
        return None;
    }
    let b = &buf[MEDIA_DATAGRAM_HEADER_LEN..];
    let missing_bitmap = u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
    Some(FastNackDatagram {
        session_epoch: hdr.session_epoch,
        frame_id: hdr.frame_id,
        block_idx: hdr.block_idx,
        base_shard_idx: hdr.packet_idx,
        missing_bitmap,
    })
}

pub fn encode_fast_pli_datagram(pli: FastPliDatagram) -> [u8; MEDIA_DATAGRAM_HEADER_LEN] {
    let has_last = pli.last_good_frame_id.is_some();
    let hdr = MediaDatagramHeader::new(
        MediaDatagramType::FastPli,
        has_last,
        true,
        pli.session_epoch,
        pli.last_good_frame_id.unwrap_or(0),
        0,
        0,
        0,
        0,
        0,
        0,
    );
    let mut out = [0u8; MEDIA_DATAGRAM_HEADER_LEN];
    hdr.encode_into(&mut out);
    out
}

pub fn decode_fast_pli_datagram(buf: &[u8]) -> Option<FastPliDatagram> {
    let hdr = MediaDatagramHeader::decode(buf).ok()?;
    if hdr.packet_type() != Some(MediaDatagramType::FastPli) {
        return None;
    }
    Some(FastPliDatagram {
        session_epoch: hdr.session_epoch,
        last_good_frame_id: if hdr.is_keyframe() {
            Some(hdr.frame_id)
        } else {
            None
        },
    })
}

pub fn encode_twcc_feedback_datagram(
    fb: TwccFeedbackDatagram,
) -> [u8; MEDIA_DATAGRAM_HEADER_LEN + 12] {
    let decode_ticks_100us = (fb.decode_p50_us / 100).min(u32::from(u16::MAX)) as u16;
    let render_ticks_100us = (fb.render_p50_us / 100).min(u32::from(u16::MAX)) as u16;
    let hdr = MediaDatagramHeader::new_block(
        MediaDatagramType::TwccFeedback,
        false,
        true,
        0,
        1,
        fb.session_epoch,
        fb.highest_transport_seq,
        fb.loss_rate_bps,
        fb.fec_recovery_bps,
        decode_ticks_100us,
        fb.rtt_us,
        12,
        render_ticks_100us,
        0,
    );
    let mut out = [0u8; MEDIA_DATAGRAM_HEADER_LEN + 12];
    let mut hdr_bytes = [0u8; MEDIA_DATAGRAM_HEADER_LEN];
    hdr.encode_into(&mut hdr_bytes);
    out[..MEDIA_DATAGRAM_HEADER_LEN].copy_from_slice(&hdr_bytes);
    out[MEDIA_DATAGRAM_HEADER_LEN..MEDIA_DATAGRAM_HEADER_LEN + 4]
        .copy_from_slice(&fb.delay_gradient_us.to_le_bytes());
    out[MEDIA_DATAGRAM_HEADER_LEN + 4..MEDIA_DATAGRAM_HEADER_LEN + 8]
        .copy_from_slice(&fb.delivered_kbps.to_le_bytes());
    out[MEDIA_DATAGRAM_HEADER_LEN + 8..MEDIA_DATAGRAM_HEADER_LEN + 12]
        .copy_from_slice(&fb.highest_transport_seq.to_le_bytes());
    out
}

pub fn decode_twcc_feedback_datagram(buf: &[u8]) -> Option<TwccFeedbackDatagram> {
    if buf.len() < MEDIA_DATAGRAM_HEADER_LEN + 12 {
        return None;
    }
    let hdr = MediaDatagramHeader::decode(&buf[..MEDIA_DATAGRAM_HEADER_LEN]).ok()?;
    if hdr.packet_type() != Some(MediaDatagramType::TwccFeedback) {
        return None;
    }
    let b = &buf[MEDIA_DATAGRAM_HEADER_LEN..];
    Some(TwccFeedbackDatagram {
        session_epoch: hdr.session_epoch,
        loss_rate_bps: hdr.packet_idx,
        fec_recovery_bps: hdr.data_shards,
        delay_gradient_us: i32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        delivered_kbps: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
        highest_transport_seq: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
        rtt_us: hdr.capture_ts_us,
        decode_p50_us: u32::from(hdr.parity_shards) * 100,
        render_p50_us: u32::from(hdr.fec_group_id) * 100,
    })
}

pub fn encode_media_ping(session_epoch: u32, seq: u32, sent_us: u32) -> [u8; MEDIA_DATAGRAM_HEADER_LEN] {
    let hdr = MediaDatagramHeader::new(
        MediaDatagramType::MediaPing,
        false,
        true,
        session_epoch,
        seq,
        0,
        0,
        0,
        sent_us,
        0,
        0,
    );
    let mut out = [0u8; MEDIA_DATAGRAM_HEADER_LEN];
    hdr.encode_into(&mut out);
    out
}

pub fn encode_media_pong(
    session_epoch: u32,
    seq: u32,
    echoed_sent_us: u32,
) -> [u8; MEDIA_DATAGRAM_HEADER_LEN] {
    let hdr = MediaDatagramHeader::new(
        MediaDatagramType::MediaPong,
        false,
        true,
        session_epoch,
        seq,
        0,
        0,
        0,
        echoed_sent_us,
        0,
        0,
    );
    let mut out = [0u8; MEDIA_DATAGRAM_HEADER_LEN];
    hdr.encode_into(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_datagram_header_v4_roundtrip() {
        let hdr = MediaDatagramHeader::new_block(
            MediaDatagramType::VideoData,
            true,
            true,
            2,
            4,
            0x0102_0307,
            0x1234_5678,
            12,
            96,
            24,
            987_654_321,
            1180,
            42,
            999_001,
        );
        let mut buf = [0u8; MEDIA_DATAGRAM_HEADER_LEN];
        hdr.encode_into(&mut buf);
        let decoded = MediaDatagramHeader::decode(&buf).unwrap();
        assert_eq!(decoded, hdr);
        assert_eq!(decoded.packet_type(), Some(MediaDatagramType::VideoData));
        assert!(decoded.is_keyframe());
        assert!(decoded.is_end_of_frame());
        assert_eq!(decoded.block_idx, 2);
        assert_eq!(decoded.block_count, 4);
        assert_eq!(decoded.transport_seq, 999_001);
    }

    #[test]
    fn audio_mouse_nack_twcc_datagram_roundtrip() {
        let opus = vec![0xAA, 0xBB, 0xCC, 0xDD, 0xEE];
        let raw = encode_audio_datagram(300, 42, 123_456, 5, &opus);
        let decoded = decode_audio_datagram(&raw).expect("valid audio datagram");
        assert_eq!(decoded.session_epoch, 300);
        assert_eq!(decoded.seq, 42);
        assert_eq!(decoded.opus_payload, opus);

        let mouse = encode_mouse_rel_datagram(512, -17, 42, 999);
        assert_eq!(decode_mouse_rel_datagram(&mouse), Some((-17, 42)));

        let mouse_abs = encode_mouse_abs_datagram(512, 2, 12345, 54321, 999);
        assert_eq!(decode_mouse_abs_datagram(&mouse_abs), Some((2, 12345, 54321)));
        assert_eq!(
            decode_mouse_abs_datagram_stamped(&mouse_abs),
            Some((512, 2, 12345, 54321, 999))
        );

        let wheel = encode_mouse_wheel_datagram(7, 42, -120, 240, 88_123);
        assert_eq!(
            decode_mouse_wheel_datagram(&wheel),
            Some((7, 42, -120, 240, 88_123))
        );

        let pong = encode_media_pong(5, 2, 777);
        let hdr_pong = MediaDatagramHeader::decode(&pong).unwrap();
        assert_eq!(hdr_pong.packet_type(), Some(MediaDatagramType::MediaPong));
        assert_eq!(hdr_pong.session_epoch, 5);

        let nack = FastNackDatagram {
            session_epoch: 7,
            frame_id: 88,
            block_idx: 1,
            base_shard_idx: 64,
            missing_bitmap: 0x00FF_0001,
        };
        assert_eq!(
            decode_fast_nack_datagram(&encode_fast_nack_datagram(nack)),
            Some(nack)
        );

        let fb = TwccFeedbackDatagram {
            session_epoch: 7,
            loss_rate_bps: 250,
            fec_recovery_bps: 9800,
            delay_gradient_us: -1200,
            delivered_kbps: 24_500,
            highest_transport_seq: 42_000,
            rtt_us: 19_200,
            decode_p50_us: 14_300,
            render_p50_us: 700,
        };
        assert_eq!(
            decode_twcc_feedback_datagram(&encode_twcc_feedback_datagram(fb)),
            Some(fb)
        );
    }

    #[test]
    fn wire_send_ts_wraps_cleanly_and_stamps_video_datagrams_only() {
        assert_eq!(encode_wire_send_ts(0), 1);
        let before_wrap = encode_wire_send_ts(6_553_400);
        let after_wrap = encode_wire_send_ts(6_553_500);
        assert_eq!(before_wrap, 65_535);
        assert_eq!(after_wrap, 1);
        assert_eq!(wire_send_ts_delta_us(before_wrap, after_wrap), Some(100));
        assert_eq!(wire_send_ts_delta_us(0, after_wrap), None);
        assert_eq!(wire_send_ts_delta_us(200, 195), None);

        let hdr = MediaDatagramHeader::new(
            MediaDatagramType::VideoData,
            false,
            true,
            1,
            10,
            0,
            1,
            1,
            500,
            4,
            1,
        );
        let mut video_pkt = [0u8; MEDIA_DATAGRAM_HEADER_LEN + 4];
        let hdr_slice: &mut [u8; MEDIA_DATAGRAM_HEADER_LEN] =
            (&mut video_pkt[..MEDIA_DATAGRAM_HEADER_LEN]).try_into().unwrap();
        hdr.encode_into(hdr_slice);
        stamp_wire_send_ts(&mut video_pkt, 12_345);
        stamp_transport_seq(&mut video_pkt, 77_889);
        let decoded = MediaDatagramHeader::decode(&video_pkt).unwrap();
        assert_eq!(decoded.wire_send_ts(), 12_345);
        assert_eq!(decoded.transport_seq, 77_889);

        let mut audio_pkt = encode_audio_datagram(1, 1, 100, 10, &[1, 2, 3]);
        stamp_wire_send_ts(&mut audio_pkt, 12_345);
        stamp_transport_seq(&mut audio_pkt, 77_889);
        let decoded_audio = MediaDatagramHeader::decode(&audio_pkt).unwrap();
        assert_eq!(decoded_audio.wire_send_ts(), 0);
        assert_eq!(decoded_audio.transport_seq, 0);
    }
}
