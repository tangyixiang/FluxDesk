use anyhow::{Result, bail};

/// Fixed 24-byte little-endian header for QUIC Unreliable Media Datagrams (v3).
pub const MEDIA_DATAGRAM_HEADER_LEN: usize = 24;

/// Marker `fec_group_id` identifying high-frequency relative mouse motion datagrams
/// carried under `MediaDatagramType::Probe`.
pub const MOUSE_REL_DATAGRAM_GROUP_ID: u16 = 0x4D52;

/// Marker `fec_group_id` identifying coalesced absolute mouse motion datagrams
/// carried under `MediaDatagramType::Probe`.
pub const MOUSE_ABS_DATAGRAM_GROUP_ID: u16 = 0x4D41;

/// Decoded real-time Opus audio datagram received over QUIC Unreliable Datagrams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDatagram {
    pub session_epoch: u32,
    pub seq: u32,
    pub pts_us: u32,
    pub frame_ms: u8,
    pub opus_payload: Vec<u8>,
}

/// Encode an Opus audio frame into a QUIC Unreliable Datagram carrying the 24-byte header.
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

/// Decode an Opus audio datagram produced by `encode_audio_datagram`.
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

/// Encode high-frequency relative mouse deltas (`dx`, `dy`) into a 32-byte QUIC datagram
/// using the fixed 24-byte `MediaDatagramHeader` (`MediaDatagramType::Probe`).
pub fn encode_mouse_rel_datagram(session_epoch: u32, dx: i32, dy: i32, ts_us: u32) -> [u8; 32] {
    let hdr = MediaDatagramHeader::new(
        MediaDatagramType::Probe,
        false,
        true,
        session_epoch,
        0,
        0,
        1,
        0,
        ts_us,
        8,
        MOUSE_REL_DATAGRAM_GROUP_ID,
    );
    let mut out = [0u8; 32];
    let mut hdr_bytes = [0u8; MEDIA_DATAGRAM_HEADER_LEN];
    hdr.encode_into(&mut hdr_bytes);
    out[..MEDIA_DATAGRAM_HEADER_LEN].copy_from_slice(&hdr_bytes);
    out[MEDIA_DATAGRAM_HEADER_LEN..MEDIA_DATAGRAM_HEADER_LEN + 4]
        .copy_from_slice(&dx.to_le_bytes());
    out[MEDIA_DATAGRAM_HEADER_LEN + 4..32].copy_from_slice(&dy.to_le_bytes());
    out
}

/// Decode a high-frequency relative mouse datagram produced by `encode_mouse_rel_datagram`.
pub fn decode_mouse_rel_datagram(buf: &[u8]) -> Option<(i32, i32)> {
    if buf.len() < MEDIA_DATAGRAM_HEADER_LEN + 8 {
        return None;
    }
    let hdr = MediaDatagramHeader::decode(&buf[..MEDIA_DATAGRAM_HEADER_LEN]).ok()?;
    if hdr.packet_type() != Some(MediaDatagramType::Probe)
        || hdr.fec_group_id != MOUSE_REL_DATAGRAM_GROUP_ID
    {
        return None;
    }
    let dx = i32::from_le_bytes([
        buf[MEDIA_DATAGRAM_HEADER_LEN],
        buf[MEDIA_DATAGRAM_HEADER_LEN + 1],
        buf[MEDIA_DATAGRAM_HEADER_LEN + 2],
        buf[MEDIA_DATAGRAM_HEADER_LEN + 3],
    ]);
    let dy = i32::from_le_bytes([
        buf[MEDIA_DATAGRAM_HEADER_LEN + 4],
        buf[MEDIA_DATAGRAM_HEADER_LEN + 5],
        buf[MEDIA_DATAGRAM_HEADER_LEN + 6],
        buf[MEDIA_DATAGRAM_HEADER_LEN + 7],
    ]);
    Some((dx, dy))
}

/// Encode coalesced absolute mouse coordinates (`display_id`, `x`, `y`) into a 32-byte QUIC
/// datagram using `MediaDatagramHeader` (`MediaDatagramType::Probe`).
pub fn encode_mouse_abs_datagram(
    session_epoch: u32,
    display_id: u32,
    x: u16,
    y: u16,
    ts_us: u32,
) -> [u8; 32] {
    let hdr = MediaDatagramHeader::new(
        MediaDatagramType::Probe,
        false,
        true,
        session_epoch,
        0,
        0,
        1,
        0,
        ts_us,
        8,
        MOUSE_ABS_DATAGRAM_GROUP_ID,
    );
    let mut out = [0u8; 32];
    let mut hdr_bytes = [0u8; MEDIA_DATAGRAM_HEADER_LEN];
    hdr.encode_into(&mut hdr_bytes);
    out[..MEDIA_DATAGRAM_HEADER_LEN].copy_from_slice(&hdr_bytes);
    out[MEDIA_DATAGRAM_HEADER_LEN..MEDIA_DATAGRAM_HEADER_LEN + 4]
        .copy_from_slice(&display_id.to_le_bytes());
    out[MEDIA_DATAGRAM_HEADER_LEN + 4..MEDIA_DATAGRAM_HEADER_LEN + 6]
        .copy_from_slice(&x.to_le_bytes());
    out[MEDIA_DATAGRAM_HEADER_LEN + 6..32].copy_from_slice(&y.to_le_bytes());
    out
}

/// Decode a coalesced absolute mouse datagram produced by `encode_mouse_abs_datagram`.
pub fn decode_mouse_abs_datagram(buf: &[u8]) -> Option<(u32, u16, u16)> {
    if buf.len() < MEDIA_DATAGRAM_HEADER_LEN + 8 {
        return None;
    }
    let hdr = MediaDatagramHeader::decode(&buf[..MEDIA_DATAGRAM_HEADER_LEN]).ok()?;
    if hdr.packet_type() != Some(MediaDatagramType::Probe)
        || hdr.fec_group_id != MOUSE_ABS_DATAGRAM_GROUP_ID
    {
        return None;
    }
    let display_id = u32::from_le_bytes([
        buf[MEDIA_DATAGRAM_HEADER_LEN],
        buf[MEDIA_DATAGRAM_HEADER_LEN + 1],
        buf[MEDIA_DATAGRAM_HEADER_LEN + 2],
        buf[MEDIA_DATAGRAM_HEADER_LEN + 3],
    ]);
    let x = u16::from_le_bytes([
        buf[MEDIA_DATAGRAM_HEADER_LEN + 4],
        buf[MEDIA_DATAGRAM_HEADER_LEN + 5],
    ]);
    let y = u16::from_le_bytes([
        buf[MEDIA_DATAGRAM_HEADER_LEN + 6],
        buf[MEDIA_DATAGRAM_HEADER_LEN + 7],
    ]);
    Some((display_id, x, y))
}

/// Packet kind encoded in bits 0..=1 of `magic_flags`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MediaDatagramType {
    VideoData = 0,
    VideoFec = 1,
    Audio = 2,
    Probe = 3,
}

impl MediaDatagramType {
    pub fn from_u8(val: u8) -> Option<Self> {
        match val & 0b11 {
            0 => Some(Self::VideoData),
            1 => Some(Self::VideoFec),
            2 => Some(Self::Audio),
            3 => Some(Self::Probe),
            _ => None,
        }
    }
}

/// Zero-copy-friendly 24-byte fixed header for real-time media datagrams.
///
/// Layout (little-endian):
/// - `magic_flags`: u8 (bit 0..1 type, bit 2 keyframe, bit 3 end_of_frame)
/// - `reserved`: u8 (must be 0)
/// - `payload_len`: u16 (valid payload byte count excluding FEC zero padding)
/// - `session_epoch`: u32 (monotonically increasing profile/renegotiation epoch)
/// - `frame_id`: u32 (monotonically increasing frame sequence number)
/// - `packet_idx`: u16 (`0..k-1` data shards, `k..k+m-1` parity shards)
/// - `data_shards`: u16 (`k`)
/// - `parity_shards`: u16 (`m`)
/// - `fec_group_id`: u16 (FEC group identifier)
/// - `capture_ts_us`: u32 (sender monotonic capture timestamp in microseconds)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaDatagramHeader {
    pub magic_flags: u8,
    pub reserved: u8,
    pub payload_len: u16,
    pub session_epoch: u32,
    pub frame_id: u32,
    pub packet_idx: u16,
    pub data_shards: u16,
    pub parity_shards: u16,
    pub fec_group_id: u16,
    pub capture_ts_us: u32,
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
        let mut magic_flags = (packet_type as u8) & 0b11;
        if keyframe {
            magic_flags |= 1 << 2;
        }
        if end_of_frame {
            magic_flags |= 1 << 3;
        }
        Self {
            magic_flags,
            reserved: 0,
            payload_len,
            session_epoch,
            frame_id,
            packet_idx,
            data_shards,
            parity_shards,
            fec_group_id,
            capture_ts_us,
        }
    }

    pub fn packet_type(&self) -> Option<MediaDatagramType> {
        MediaDatagramType::from_u8(self.magic_flags)
    }

    pub fn is_keyframe(&self) -> bool {
        (self.magic_flags & (1 << 2)) != 0
    }

    pub fn is_end_of_frame(&self) -> bool {
        (self.magic_flags & (1 << 3)) != 0
    }

    pub fn encode_into(&self, out: &mut [u8; MEDIA_DATAGRAM_HEADER_LEN]) {
        out[0] = self.magic_flags;
        out[1] = self.reserved;
        out[2..4].copy_from_slice(&self.payload_len.to_le_bytes());
        out[4..8].copy_from_slice(&self.session_epoch.to_le_bytes());
        out[8..12].copy_from_slice(&self.frame_id.to_le_bytes());
        out[12..14].copy_from_slice(&self.packet_idx.to_le_bytes());
        out[14..16].copy_from_slice(&self.data_shards.to_le_bytes());
        out[16..18].copy_from_slice(&self.parity_shards.to_le_bytes());
        out[18..20].copy_from_slice(&self.fec_group_id.to_le_bytes());
        out[20..24].copy_from_slice(&self.capture_ts_us.to_le_bytes());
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
            reserved: buf[1],
            payload_len: u16::from_le_bytes([buf[2], buf[3]]),
            session_epoch: u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]),
            frame_id: u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
            packet_idx: u16::from_le_bytes([buf[12], buf[13]]),
            data_shards: u16::from_le_bytes([buf[14], buf[15]]),
            parity_shards: u16::from_le_bytes([buf[16], buf[17]]),
            fec_group_id: u16::from_le_bytes([buf[18], buf[19]]),
            capture_ts_us: u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_datagram_header_roundtrip() {
        let hdr = MediaDatagramHeader::new(
            MediaDatagramType::VideoData,
            true,
            true,
            0x0102_0307,
            0x1234_5678,
            12,
            64,
            16,
            987_654_321,
            1180,
            42,
        );
        let mut buf = [0u8; MEDIA_DATAGRAM_HEADER_LEN];
        hdr.encode_into(&mut buf);
        let decoded = MediaDatagramHeader::decode(&buf).unwrap();
        assert_eq!(decoded, hdr);
        assert_eq!(decoded.packet_type(), Some(MediaDatagramType::VideoData));
        assert!(decoded.is_keyframe());
        assert!(decoded.is_end_of_frame());
        assert_eq!(decoded.session_epoch, 0x0102_0307);
    }

    #[test]
    fn audio_and_mouse_datagram_roundtrip() {
        let opus = vec![0xAA, 0xBB, 0xCC, 0xDD, 0xEE];
        let raw = encode_audio_datagram(300, 42, 123_456, 5, &opus);
        let decoded = decode_audio_datagram(&raw).expect("valid audio datagram");
        assert_eq!(decoded.session_epoch, 300);
        assert_eq!(decoded.seq, 42);
        assert_eq!(decoded.pts_us, 123_456);
        assert_eq!(decoded.frame_ms, 5);
        assert_eq!(decoded.opus_payload, opus);

        let mouse = encode_mouse_rel_datagram(512, -17, 42, 999);
        assert_eq!(decode_mouse_rel_datagram(&mouse), Some((-17, 42)));

        let mouse_abs = encode_mouse_abs_datagram(512, 2, 12345, 54321, 999);
        assert_eq!(decode_mouse_abs_datagram(&mouse_abs), Some((2, 12345, 54321)));
    }
}
