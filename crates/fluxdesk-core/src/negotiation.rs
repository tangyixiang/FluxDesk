use std::collections::HashSet;

use fluxdesk_proto::{
    CodecCapability, MediaBackend, NodeCapabilities, StreamProfile, StreamRequestSpec, VideoCodec,
};

use crate::transport::RouteKind;

const TIER3_SW_DECODE_MAX_WIDTH: u32 = 3840;
const TIER3_SW_DECODE_MAX_HEIGHT: u32 = 2160;
const TIER4_MAX_WIDTH: u32 = 1920;
const TIER4_MAX_HEIGHT: u32 = 1080;
const TIER4_MAX_FPS: u16 = 30;
const TIER4_MAX_BITRATE_KBPS: u32 = 15_000;

/// Compute the proportionally fitted even-aligned dimensions bounded by `(max_w, max_h)`.
pub fn fit_within_bounds(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let min_w = 320u32;
    let min_h = 180u32;
    let bound_w = (max_w.max(min_w)) & !1;
    let bound_h = (max_h.max(min_h)) & !1;
    let src_w = (w.max(min_w) + 1) & !1;
    let src_h = (h.max(min_h) + 1) & !1;
    if src_w <= bound_w && src_h <= bound_h {
        return (src_w, src_h);
    }
    let scale = (f64::from(bound_w) / f64::from(src_w))
        .min(f64::from(bound_h) / f64::from(src_h));
    let out_w = (((f64::from(src_w) * scale).floor() as u32) & !1).clamp(min_w, bound_w);
    let out_h = (((f64::from(src_h) * scale).floor() as u32) & !1).clamp(min_h, bound_h);
    (out_w, out_h)
}

/// Resolve the effective max dimension when a decoder reports `0` (meaning: no fixed client
/// resolution cap, follow the remote host's native capture resolution up to encoder bounds).
fn effective_max_dim(enc_max: u32, dec_max: u32) -> u32 {
    match (enc_max, dec_max) {
        (0, 0) => u32::MAX,
        (e, 0) => e,
        (0, d) => d,
        (e, d) => e.min(d),
    }
}

fn effective_fps(req_fps: u16, enc_max_fps: u16, dec_max_fps: u16) -> u16 {
    let mut fps = req_fps;
    if enc_max_fps > 0 {
        fps = fps.min(enc_max_fps);
    }
    if dec_max_fps > 0 {
        fps = fps.min(dec_max_fps);
    }
    fps.max(15)
}

fn is_tier34_decoder(dec: &CodecCapability) -> bool {
    !dec.is_hardware
        || matches!(
            dec.backend,
            MediaBackend::MacosVt | MediaBackend::AndroidMediacodec | MediaBackend::IosVt
        )
}

/// Returns true only when host hardware encoder and client decoder share a YUV 4:4:4 capable codec.
pub fn supports_mutual_yuv444(
    host_caps: &NodeCapabilities,
    client_decoders: &[CodecCapability],
) -> bool {
    host_caps.media.encoders.iter().any(|enc| {
        enc.is_hardware
            && enc.supports_yuv444
            && client_decoders
                .iter()
                .any(|dec| dec.codec == enc.codec && dec.supports_yuv444)
    })
}

/// Returns true only when host hardware encoder and client hardware decoder share YUV 4:4:4.
pub fn supports_mutual_hw_yuv444(
    host_caps: &NodeCapabilities,
    client_decoders: &[CodecCapability],
) -> bool {
    host_caps.media.encoders.iter().any(|enc| {
        enc.is_hardware
            && enc.supports_yuv444
            && client_decoders
                .iter()
                .any(|dec| dec.is_hardware && dec.codec == enc.codec && dec.supports_yuv444)
    })
}

/// Generate the single authoritative ordered negotiation ladder (Tier 1..Tier 4)
/// from host encoder capabilities and client decoder capabilities.
pub fn build_profile_ladder(
    host_caps: &NodeCapabilities,
    client_caps: &NodeCapabilities,
    client_decoders: &[CodecCapability],
    spec: &StreamRequestSpec,
    route: RouteKind,
    prefer_compat_mode: bool,
) -> Vec<StreamProfile> {
    let effective_decoders = if client_decoders.is_empty() {
        &client_caps.media.decoders
    } else {
        client_decoders
    };

    let target_display = spec
        .display_id
        .as_deref()
        .and_then(|id| host_caps.displays.iter().find(|d| d.id.eq_ignore_ascii_case(id)))
        .or_else(|| host_caps.displays.iter().find(|d| d.is_primary))
        .or_else(|| host_caps.displays.first());
    let (Some(raw_cap_w), Some(raw_cap_h)) = (
        spec.width.or_else(|| target_display.map(|d| d.width)),
        spec.height.or_else(|| target_display.map(|d| d.height)),
    ) else {
        return Vec::new();
    };
    let host_dpi_scale_pct = target_display
        .map(|d| (d.scale_factor.clamp(0.5, 4.0) * 100.0).round() as u16)
        .unwrap_or(100);
    let capture_width = (raw_cap_w.max(320) + 1) & !1;
    let capture_height = (raw_cap_h.max(180) + 1) & !1;

    let display_max_fps = target_display
        .map(|d| d.refresh_hz)
        .filter(|&hz| hz >= 30)
        .and_then(|hz| u16::try_from(hz).ok())
        .unwrap_or(240);
    let req_fps = u16::try_from(spec.fps.unwrap_or(60))
        .unwrap_or(60)
        .min(display_max_fps)
        .clamp(15, 240);
    let wan_start_cap = if u64::from(capture_width) * u64::from(capture_height) >= 2560 * 1440 {
        16_000
    } else {
        12_000
    };
    let bitrate_kbps = match route {
        RouteKind::EasyTierRelay => spec.bitrate_kbps.clamp(1_000, 12_000),
        RouteKind::EasyTierP2p | RouteKind::DirectUdpP2p => {
            spec.bitrate_kbps.clamp(1_000, wan_start_cap)
        }
        _ => spec.bitrate_kbps.clamp(1_000, 150_000),
    };
    let hdr_supported = spec.hdr && host_caps.media.hdr_supported && client_caps.media.hdr_supported;
    let mtu = match route {
        RouteKind::LanDirect => 1452,
        RouteKind::DirectUdpP2p => 1400,
        RouteKind::EasyTierP2p | RouteKind::EasyTierRelay | RouteKind::Offline => 1260,
    };
    let audio_opus_frame_ms = if !spec.enable_audio {
        0
    } else if matches!(route, RouteKind::LanDirect) {
        5
    } else {
        10
    };

    let mut hw_encoders: Vec<&CodecCapability> = host_caps
        .media
        .encoders
        .iter()
        .filter(|e| e.is_hardware)
        .collect();
    hw_encoders.sort_by_key(|e| e.priority);

    let mut sw_encoders: Vec<&CodecCapability> = host_caps
        .media
        .encoders
        .iter()
        .filter(|e| !e.is_hardware)
        .collect();
    sw_encoders.sort_by_key(|e| (if e.codec == VideoCodec::H264 { 0u8 } else { 1u8 }, e.priority));

    let mut decs_sorted: Vec<&CodecCapability> = effective_decoders.iter().collect();
    decs_sorted.sort_by_key(|d| d.priority);

    let mut tiers = Vec::new();

    if !prefer_compat_mode {
        // Respect explicit user preference for HW codecs in Tier 1/2 order.
        let hw_codec_order: Vec<VideoCodec> = match spec.preferred_codec {
            Some(VideoCodec::H264) => vec![VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Vp9],
            Some(VideoCodec::Vp9) => vec![VideoCodec::Vp9, VideoCodec::Hevc, VideoCodec::H264],
            _ => vec![VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Vp9],
        };

        // Optional True Color YUV 4:4:4 tier when explicitly requested and mutually supported
        // (e.g., NVENC 4:4:4 -> FfmpegSw multi-threaded 4:4:4 decode).
        if spec.yuv444 {
            for codec in &hw_codec_order {
                for enc in hw_encoders
                    .iter()
                    .copied()
                    .filter(|e| e.codec == *codec && e.supports_yuv444)
                {
                    for dec in decs_sorted
                        .iter()
                        .copied()
                        .filter(|d| d.codec == *codec && d.supports_yuv444)
                    {
                        let (bound_w, bound_h) = (
                            effective_max_dim(enc.max_width, dec.max_width),
                            effective_max_dim(enc.max_height, dec.max_height),
                        );
                        let (encode_width, encode_height) =
                            fit_within_bounds(capture_width, capture_height, bound_w, bound_h);
                        let fps = effective_fps(req_fps, enc.max_fps, dec.max_fps);
                        tiers.push(StreamProfile {
                            tier_index: 0,
                            codec: *codec,
                            host_backend: enc.backend,
                            client_backend: dec.backend,
                            capture_width,
                            capture_height,
                            encode_width,
                            encode_height,
                            fps,
                            bitrate_kbps,
                            hdr: false,
                            yuv444: true,
                            host_dpi_scale_pct,
                            audio_opus_frame_ms,
                            mtu,
                        });
                    }
                }
            }
        }

        for codec in hw_codec_order {
            for enc in hw_encoders.iter().copied().filter(|e| e.codec == codec) {
                for dec in decs_sorted
                    .iter()
                    .copied()
                    .filter(|d| d.codec == codec && d.is_hardware)
                {
                    let (bound_w, bound_h) = (
                        effective_max_dim(enc.max_width, dec.max_width),
                        effective_max_dim(enc.max_height, dec.max_height),
                    );
                    let (encode_width, encode_height) =
                        fit_within_bounds(capture_width, capture_height, bound_w, bound_h);
                    let fps = effective_fps(req_fps, enc.max_fps, dec.max_fps);
                    tiers.push(StreamProfile {
                        tier_index: 0,
                        codec,
                        host_backend: enc.backend,
                        client_backend: dec.backend,
                        capture_width,
                        capture_height,
                        encode_width,
                        encode_height,
                        fps,
                        bitrate_kbps,
                        hdr: hdr_supported,
                        yuv444: false,
                        host_dpi_scale_pct,
                        audio_opus_frame_ms,
                        mtu,
                    });
                }
            }
        }
    }

    // Tier 3: Hardware encode -> Software decode (FfmpegSw), or mobile/macOS VT H.264/HEVC scaled step-down.
    // Order H.264 before HEVC here for maximum cross-device decode stability & lower CPU usage.
    for codec in [VideoCodec::H264, VideoCodec::Hevc] {
        for enc in hw_encoders.iter().copied().filter(|e| e.codec == codec) {
            for dec in decs_sorted
                .iter()
                .copied()
                .filter(|d| d.codec == codec && is_tier34_decoder(d))
            {
                let (encode_width, encode_height) = fit_within_bounds(
                    capture_width,
                    capture_height,
                    effective_max_dim(enc.max_width, dec.max_width).min(TIER3_SW_DECODE_MAX_WIDTH),
                    effective_max_dim(enc.max_height, dec.max_height)
                        .min(TIER3_SW_DECODE_MAX_HEIGHT),
                );
                let fps = effective_fps(req_fps, enc.max_fps, dec.max_fps);
                tiers.push(StreamProfile {
                    tier_index: 0,
                    codec,
                    host_backend: enc.backend,
                    client_backend: dec.backend,
                    capture_width,
                    capture_height,
                    encode_width,
                    encode_height,
                    fps,
                    bitrate_kbps: bitrate_kbps.min(40_000),
                    hdr: false,
                    yuv444: false,
                    host_dpi_scale_pct,
                    audio_opus_frame_ms,
                    mtu,
                });
            }
        }
    }

    // Tier 4: Software encode (OpenH264 first, then VP9) -> Software / mobile / macOS VT decode, capped to 1080p@30.
    for enc in sw_encoders {
        for dec in decs_sorted
            .iter()
            .copied()
            .filter(|d| d.codec == enc.codec && is_tier34_decoder(d))
        {
            let (encode_width, encode_height) = fit_within_bounds(
                capture_width,
                capture_height,
                effective_max_dim(enc.max_width, dec.max_width).min(TIER4_MAX_WIDTH),
                effective_max_dim(enc.max_height, dec.max_height).min(TIER4_MAX_HEIGHT),
            );
            let fps = effective_fps(req_fps, enc.max_fps, dec.max_fps)
                .min(TIER4_MAX_FPS)
                .max(15);
            tiers.push(StreamProfile {
                tier_index: 0,
                codec: enc.codec,
                host_backend: enc.backend,
                client_backend: dec.backend,
                capture_width,
                capture_height,
                encode_width,
                encode_height,
                fps,
                bitrate_kbps: bitrate_kbps.min(TIER4_MAX_BITRATE_KBPS),
                hdr: false,
                yuv444: false,
                host_dpi_scale_pct,
                audio_opus_frame_ms,
                mtu,
            });
        }
    }

    // Remove exact duplicate profiles while preserving priority order.
    let mut seen = HashSet::new();
    tiers.retain(|p| {
        seen.insert((
            p.codec,
            p.host_backend,
            p.client_backend,
            p.encode_width,
            p.encode_height,
            p.fps,
            p.hdr,
            p.yuv444,
        ))
    });

    for (idx, profile) in tiers.iter_mut().enumerate() {
        profile.tier_index = idx;
    }
    tiers
}

#[cfg(test)]
mod tests {
    use fluxdesk_proto::{DisplayInfo, MediaCapabilities, OsKind, RuntimeVersions};

    use super::*;

    fn cap(
        codec: VideoCodec,
        backend: MediaBackend,
        is_hardware: bool,
        max_width: u32,
        max_height: u32,
        max_fps: u16,
        priority: u8,
    ) -> CodecCapability {
        CodecCapability {
            codec,
            backend,
            is_hardware,
            max_width,
            max_height,
            max_fps,
            priority,
            supports_yuv444: false,
        }
    }

    fn node(
        encoders: Vec<CodecCapability>,
        decoders: Vec<CodecCapability>,
        display: Option<(u32, u32)>,
    ) -> NodeCapabilities {
        NodeCapabilities {
            device_id: "node".to_string(),
            hostname: "node".to_string(),
            os: OsKind::Windows,
            arch: "x86_64".to_string(),
            service_port: 17900,
            host_enabled: true,
            virtual_display_supported: false,
            displays: display
                .map(|(w, h)| {
                    vec![DisplayInfo {
                        id: "0".to_string(),
                        name: "Primary".to_string(),
                        width: w,
                        height: h,
                        refresh_hz: 60,
                        scale_factor: 1.0,
                        is_primary: true,
                        is_virtual: false,
                    }]
                })
                .unwrap_or_default(),
            media: MediaCapabilities {
                encoders,
                decoders,
                hdr_supported: false,
                audio_opus_frame_ms: 5,
                take_over_if_busy: true,
            },
            lan_addrs: Vec::new(),
            versions: RuntimeVersions::default(),
        }
    }

    fn default_spec() -> StreamRequestSpec {
        StreamRequestSpec {
            display_id: None,
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: 25_000,
            preferred_codec: None,
            hdr: false,
            yuv444: false,
            game_mode: false,
            use_virtual_display: false,
            enable_clipboard_sync: true,
            enable_audio: true,
            match_client_resolution: false,
            client_viewport_width: None,
            client_viewport_height: None,
        }
    }

    #[test]
    fn builds_four_tier_ladder_with_h264_scaling_for_3200x2000() {
        let host = node(
            vec![
                cap(VideoCodec::Hevc, MediaBackend::FfmpegAmf, true, 3200, 2000, 60, 10),
                cap(VideoCodec::H264, MediaBackend::FfmpegAmf, true, 3200, 2000, 60, 20),
                cap(VideoCodec::H264, MediaBackend::FfmpegOpenH264, false, 1920, 1080, 60, 80),
                cap(VideoCodec::Vp9, MediaBackend::FfmpegVpx, false, 1920, 1080, 30, 90),
            ],
            Vec::new(),
            Some((3200, 2000)),
        );
        let client = node(
            Vec::new(),
            vec![
                cap(VideoCodec::Hevc, MediaBackend::FfmpegD3d11va, true, 3840, 2160, 60, 10),
                cap(VideoCodec::H264, MediaBackend::FfmpegD3d11va, true, 3840, 2160, 60, 20),
                cap(VideoCodec::H264, MediaBackend::FfmpegSw, false, 3840, 2160, 60, 80),
                cap(VideoCodec::Hevc, MediaBackend::FfmpegSw, false, 3840, 2160, 60, 85),
                cap(VideoCodec::Vp9, MediaBackend::FfmpegSw, false, 3840, 2160, 60, 90),
            ],
            None,
        );

        let ladder = build_profile_ladder(
            &host,
            &client,
            &client.media.decoders,
            &default_spec(),
            RouteKind::LanDirect,
            false,
        );

        assert!(ladder.len() >= 5);
        // Tier 1: HEVC HW at native 3200x2000
        assert_eq!(ladder[0].codec, VideoCodec::Hevc);
        assert_eq!(ladder[0].host_backend, MediaBackend::FfmpegAmf);
        assert_eq!(ladder[0].client_backend, MediaBackend::FfmpegD3d11va);
        assert_eq!((ladder[0].capture_width, ladder[0].capture_height), (3200, 2000));
        assert_eq!((ladder[0].encode_width, ladder[0].encode_height), (3200, 2000));

        // Tier 2: H.264 HW negotiates full native intersection (3200x2000) when both ends support it
        assert_eq!(ladder[1].codec, VideoCodec::H264);
        assert_eq!(ladder[1].client_backend, MediaBackend::FfmpegD3d11va);
        assert_eq!((ladder[1].capture_width, ladder[1].capture_height), (3200, 2000));
        assert_eq!((ladder[1].encode_width, ladder[1].encode_height), (3200, 2000));

        // Tier 3: HW encode -> FfmpegSw decode
        assert!(ladder[2].client_backend == MediaBackend::FfmpegSw);

        // Tier 4: OpenH264 & VP9 software fallback capped at <= 1920x1080@30
        let openh264 = ladder
            .iter()
            .find(|p| p.host_backend == MediaBackend::FfmpegOpenH264)
            .expect("OpenH264 tier present");
        assert!(openh264.encode_width <= 1920 && openh264.encode_height <= 1080);
        assert!(openh264.fps <= 30);
    }

    #[test]
    fn compat_mode_skips_hardware_decode_tiers() {
        let host = node(
            vec![
                cap(VideoCodec::Hevc, MediaBackend::FfmpegNvenc, true, 3840, 2160, 60, 10),
                cap(VideoCodec::H264, MediaBackend::FfmpegNvenc, true, 3840, 2160, 60, 20),
                cap(VideoCodec::H264, MediaBackend::FfmpegOpenH264, false, 1920, 1080, 30, 80),
            ],
            Vec::new(),
            Some((1920, 1080)),
        );
        let client = node(
            Vec::new(),
            vec![
                cap(VideoCodec::Hevc, MediaBackend::FfmpegD3d11va, true, 3840, 2160, 60, 10),
                cap(VideoCodec::H264, MediaBackend::FfmpegD3d11va, true, 3840, 2160, 60, 20),
                cap(VideoCodec::H264, MediaBackend::FfmpegSw, false, 3840, 2160, 60, 80),
            ],
            None,
        );

        let ladder = build_profile_ladder(
            &host,
            &client,
            &client.media.decoders,
            &default_spec(),
            RouteKind::LanDirect,
            true,
        );
        assert!(!ladder.is_empty());
        assert!(
            ladder
                .iter()
                .all(|p| p.client_backend != MediaBackend::FfmpegD3d11va)
        );
        assert_eq!(ladder[0].client_backend, MediaBackend::FfmpegSw);
    }

    #[test]
    fn negotiates_intersection_and_avoids_undecodable_hevc() {
        let host = node(
            vec![
                cap(VideoCodec::Hevc, MediaBackend::FfmpegNvenc, true, 3840, 2160, 60, 10),
                cap(VideoCodec::H264, MediaBackend::FfmpegNvenc, true, 3840, 2160, 60, 20),
            ],
            Vec::new(),
            Some((1920, 1080)),
        );
        let client = node(
            Vec::new(),
            vec![cap(VideoCodec::H264, MediaBackend::FfmpegD3d11va, true, 3840, 2160, 60, 20)],
            None,
        );
        let ladder = build_profile_ladder(
            &host,
            &client,
            &client.media.decoders,
            &default_spec(),
            RouteKind::EasyTierP2p,
            false,
        );
        assert_eq!(ladder[0].codec, VideoCodec::H264);

        let headless_host = node(host.media.encoders.clone(), Vec::new(), None);
        let empty = build_profile_ladder(
            &headless_host,
            &client,
            &client.media.decoders,
            &default_spec(),
            RouteKind::EasyTierP2p,
            false,
        );
        assert!(empty.is_empty());
    }

    #[test]
    fn targets_requested_display_id_dimensions() {
        let mut host = node(
            vec![cap(VideoCodec::Hevc, MediaBackend::FfmpegNvenc, true, 3840, 2160, 60, 10)],
            Vec::new(),
            Some((1920, 1080)),
        );
        host.displays.push(DisplayInfo {
            id: "\\\\.\\DISPLAY2".to_string(),
            name: "Secondary 4K".to_string(),
            width: 3840,
            height: 2160,
            refresh_hz: 60,
            scale_factor: 1.0,
            is_primary: false,
            is_virtual: false,
        });
        let client = node(
            Vec::new(),
            vec![cap(VideoCodec::Hevc, MediaBackend::FfmpegD3d11va, true, 3840, 2160, 60, 10)],
            None,
        );
        let mut spec = default_spec();
        spec.display_id = Some("\\\\.\\DISPLAY2".to_string());
        let ladder = build_profile_ladder(
            &host,
            &client,
            &client.media.decoders,
            &spec,
            RouteKind::LanDirect,
            false,
        );
        assert_eq!((ladder[0].capture_width, ladder[0].capture_height), (3840, 2160));
        assert_eq!((ladder[0].encode_width, ladder[0].encode_height), (3840, 2160));
    }

    #[test]
    fn mobile_backends_and_unbounded_ios_preserve_remote_resolution() {
        let host = node(
            vec![
                cap(VideoCodec::Hevc, MediaBackend::FfmpegNvenc, true, 3840, 2160, 60, 10),
                cap(VideoCodec::H264, MediaBackend::FfmpegOpenH264, false, 1920, 1080, 30, 80),
            ],
            Vec::new(),
            Some((2560, 1440)),
        );
        let ios_client = node(
            Vec::new(),
            vec![
                cap(VideoCodec::Hevc, MediaBackend::IosVt, true, 0, 0, 120, 10),
                cap(VideoCodec::H264, MediaBackend::IosVt, true, 0, 0, 120, 20),
            ],
            None,
        );
        let ladder = build_profile_ladder(
            &host,
            &ios_client,
            &ios_client.media.decoders,
            &default_spec(),
            RouteKind::LanDirect,
            false,
        );
        assert_eq!(ladder[0].client_backend, MediaBackend::IosVt);
        assert_eq!((ladder[0].encode_width, ladder[0].encode_height), (2560, 1440));
        assert!(ladder.iter().any(|p| p.host_backend == MediaBackend::FfmpegOpenH264));

        let android_client = node(
            Vec::new(),
            vec![cap(VideoCodec::Hevc, MediaBackend::AndroidMediacodec, true, 4096, 2160, 60, 10)],
            None,
        );
        let android_ladder = build_profile_ladder(
            &host,
            &android_client,
            &android_client.media.decoders,
            &default_spec(),
            RouteKind::EasyTierP2p,
            false,
        );
        assert_eq!(android_ladder[0].client_backend, MediaBackend::AndroidMediacodec);
        assert_eq!((android_ladder[0].encode_width, android_ladder[0].encode_height), (2560, 1440));
        assert_eq!(fit_within_bounds(3840, 2160, 2560, 2560), (2560, 1440));
        assert_eq!(fit_within_bounds(3024, 1964, 2560, 2560), (2560, 1662));
        assert_eq!(fit_within_bounds(2160, 3840, 2560, 2560), (1440, 2560));
        assert_eq!(fit_within_bounds(1920, 1080, 2560, 2560), (1920, 1080));
    }

    #[test]
    fn build_profile_ladder_clamps_fps_to_target_display_refresh_hz() {
        let host_60 = node(
            vec![cap(VideoCodec::Hevc, MediaBackend::FfmpegNvenc, true, 3840, 2160, 120, 10)],
            Vec::new(),
            Some((2560, 1440)),
        );
        let client = node(
            Vec::new(),
            vec![cap(VideoCodec::Hevc, MediaBackend::FfmpegD3d11va, true, 3840, 2160, 120, 10)],
            None,
        );
        let mut spec = default_spec();
        spec.fps = Some(120);

        let ladder_60 = build_profile_ladder(
            &host_60,
            &client,
            &client.media.decoders,
            &spec,
            RouteKind::DirectUdpP2p,
            false,
        );
        assert_eq!(ladder_60[0].fps, 60);

        let mut host_144 = host_60;
        host_144.displays[0].refresh_hz = 144;
        let ladder_144 = build_profile_ladder(
            &host_144,
            &client,
            &client.media.decoders,
            &spec,
            RouteKind::DirectUdpP2p,
            false,
        );
        assert_eq!(ladder_144[0].fps, 120);
    }
}
