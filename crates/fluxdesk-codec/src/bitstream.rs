use fluxdesk_proto::VideoCodec;

/// Embedded single-frame Annex-B smoke clips (< 20 KB total) used by decoder probing.
pub const PROBE_CLIP_H264_1080P: &[u8] = include_bytes!("../assets/probe_clips/h264_1080p.bin");
pub const PROBE_CLIP_HEVC_1080P: &[u8] = include_bytes!("../assets/probe_clips/hevc_1080p.bin");
pub const PROBE_CLIP_HEVC_4K: &[u8] = include_bytes!("../assets/probe_clips/hevc_4k.bin");

/// Split an Annex-B byte stream into individual NAL unit payloads (excluding start codes).
pub fn split_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut offsets = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if i + 4 <= data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            offsets.push((i, i + 4));
            i += 4;
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            offsets.push((i, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }

    let mut nals = Vec::with_capacity(offsets.len());
    for idx in 0..offsets.len() {
        let start = offsets[idx].1;
        let end = offsets
            .get(idx + 1)
            .map(|(sc_start, _)| *sc_start)
            .unwrap_or(data.len());
        if start < end {
            nals.push(&data[start..end]);
        }
    }
    nals
}

/// Returns true if the buffer begins with a valid 3-byte or 4-byte Annex-B start code.
pub fn starts_with_annex_b_start_code(data: &[u8]) -> bool {
    data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1])
}

/// Validate that an encoded access unit is a self-contained keyframe:
/// - H.264: starts with Annex-B start code and contains SPS (7) + PPS (8) + IDR (5)
/// - HEVC: starts with Annex-B start code and contains VPS (32) + SPS (33) + PPS (34) + IRAP (16..=21)
/// - VP9: valid uncompressed VP9 keyframe header (frame_marker == 2, show_existing_frame == 0, frame_type == 0)
pub fn validate_keyframe_bitstream(codec: VideoCodec, data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    match codec {
        VideoCodec::H264 => {
            if !starts_with_annex_b_start_code(data) {
                return false;
            }
            let mut has_sps = false;
            let mut has_pps = false;
            let mut has_idr = false;
            for nal in split_annex_b_nals(data) {
                let nal_type = nal[0] & 0x1F;
                match nal_type {
                    7 => has_sps = true,
                    8 => has_pps = true,
                    5 => has_idr = true,
                    _ => {}
                }
            }
            has_sps && has_pps && has_idr
        }
        VideoCodec::Hevc => {
            if !starts_with_annex_b_start_code(data) {
                return false;
            }
            let mut has_vps = false;
            let mut has_sps = false;
            let mut has_pps = false;
            let mut has_irap = false;
            for nal in split_annex_b_nals(data) {
                let nal_type = (nal[0] >> 1) & 0x3F;
                match nal_type {
                    32 => has_vps = true,
                    33 => has_sps = true,
                    34 => has_pps = true,
                    16..=21 => has_irap = true,
                    _ => {}
                }
            }
            has_vps && has_sps && has_pps && has_irap
        }
        VideoCodec::Vp9 => is_vp9_keyframe(data),
    }
}

/// Returns true if an encoded frame contains an IDR/IRAP/keyframe NAL or header.
pub fn contains_idr(codec: VideoCodec, data: &[u8]) -> bool {
    match codec {
        VideoCodec::H264 => split_annex_b_nals(data)
            .into_iter()
            .any(|nal| (nal[0] & 0x1F) == 5),
        VideoCodec::Hevc => split_annex_b_nals(data)
            .into_iter()
            .any(|nal| (16..=21).contains(&((nal[0] >> 1) & 0x3F))),
        VideoCodec::Vp9 => is_vp9_keyframe(data),
    }
}

fn is_vp9_keyframe(data: &[u8]) -> bool {
    let Some(&b0) = data.first() else {
        return false;
    };
    // VP9 uncompressed header: bits 7..6 must be frame_marker == 0b10.
    if (b0 & 0b1100_0000) != 0b1000_0000 {
        return false;
    }
    let profile_low = (b0 >> 5) & 1;
    let profile_high = (b0 >> 4) & 1;
    let profile = (profile_high << 1) | profile_low;
    if profile == 3 {
        let show_existing_frame = (b0 & 0b0000_0100) != 0;
        let frame_type = (b0 >> 1) & 1;
        !show_existing_frame && frame_type == 0
    } else {
        let show_existing_frame = (b0 & 0b0000_1000) != 0;
        let frame_type = (b0 >> 2) & 1;
        !show_existing_frame && frame_type == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annex_b_validation_checks_parameter_sets_and_idr() {
        let h264_full = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E, // SPS
            0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80, // PPS
            0, 0, 0, 1, 0x65, 0x88, // IDR
        ];
        let h264_no_sps = [0, 0, 0, 1, 0x68, 0xCE, 0, 0, 0, 1, 0x65, 0x88];
        let h264_p = [0, 0, 0, 1, 0x41, 0x9A];

        assert!(validate_keyframe_bitstream(VideoCodec::H264, &h264_full));
        assert!(!validate_keyframe_bitstream(VideoCodec::H264, &h264_no_sps));
        assert!(!validate_keyframe_bitstream(VideoCodec::H264, &h264_p));
        assert!(contains_idr(VideoCodec::H264, &h264_no_sps));
        assert!(!contains_idr(VideoCodec::H264, &h264_p));

        let hevc_full = [
            0, 0, 0, 1, 0x40, 0x01, // VPS (32 << 1)
            0, 0, 0, 1, 0x42, 0x01, // SPS (33 << 1)
            0, 0, 0, 1, 0x44, 0x01, // PPS (34 << 1)
            0, 0, 0, 1, 0x26, 0x01, // IDR_W_RADL (19 << 1)
        ];
        let hevc_p = [0, 0, 0, 1, 0x02, 0x01];
        assert!(validate_keyframe_bitstream(VideoCodec::Hevc, &hevc_full));
        assert!(!validate_keyframe_bitstream(VideoCodec::Hevc, &hevc_p));
        assert!(contains_idr(VideoCodec::Hevc, &hevc_full));
        assert!(!contains_idr(VideoCodec::Hevc, &hevc_p));
    }

    #[test]
    fn embedded_probe_clips_are_valid_annex_b_keyframes() {
        assert!(validate_keyframe_bitstream(
            VideoCodec::H264,
            PROBE_CLIP_H264_1080P
        ));
        assert!(validate_keyframe_bitstream(
            VideoCodec::Hevc,
            PROBE_CLIP_HEVC_1080P
        ));
        assert!(validate_keyframe_bitstream(
            VideoCodec::Hevc,
            PROBE_CLIP_HEVC_4K
        ));
    }
}
