use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fluxdesk_codec::{DecodedVideoFrame, MediaError, VideoDecoder};
use fluxdesk_media::{EASYTIER_SAFE_PAYLOAD_BYTES, LAN_SAFE_PAYLOAD_BYTES, MediaPacketizer};
use fluxdesk_proto::{
    ClipboardPayload, ControlMessage, FallbackReason, MediaBackend, NodeCapabilities, OsKind,
    StreamProfile, VideoCodec,
};
use tokio::sync::{mpsc, oneshot};

use crate::control::clipboard::ClipboardSink;
use crate::control::clipboard_tree::ClipboardOutbound;
use crate::transport::RouteKind;

use super::abr::{
    HostAbrAction, HostAbrState, should_apply_encoder_rate_update,
    should_recreate_encoder_for_rate,
};
use super::client::{HeartbeatAction, evaluate_client_heartbeat};
use super::client_decode::spawn_client_decode_worker;
use super::clipboard_bridge::spawn_dedicated_clipboard_channel_bridge;
use super::host::{CongestionFeedbackDeduper, MouseAbsReorderFilter, MouseWheelDedupFilter};
use super::host_capture::{
    match_encode_submit_time, record_pli_request, wan_recovery_idr_bitrate_kbps,
};
use super::types::{ClientDecodeCmd, ClientDecodeEvent};

use std::net::SocketAddr;

use fluxdesk_proto::{DeviceIdentity, MediaCapabilities, RuntimeVersions};
use tokio::sync::watch;

use super::*;
use crate::mux::{
    ClientMediaChannel, ControlServer, ControlSession, HostMediaChannel, HostMediaSender,
    MediaUdpServer, connect_control_session,
};

struct TestTransportRig {
    _srv: ControlServer,
    _media_srv: MediaUdpServer,
    _host_media: HostMediaChannel,
    host_media_tx: HostMediaSender,
    host_sess: ControlSession,
    client_sess: ControlSession,
    client_media: ClientMediaChannel,
}

fn dummy_caps(id: &str) -> NodeCapabilities {
    NodeCapabilities {
        device_id: id.to_string(),
        hostname: "fsm-test".to_string(),
        os: OsKind::current(),
        arch: std::env::consts::ARCH.to_string(),
        service_port: 0,
        host_enabled: true,
        virtual_display_supported: false,
        displays: Vec::new(),
        media: MediaCapabilities::default(),
        lan_addrs: vec!["127.0.0.1".to_string()],
        versions: RuntimeVersions::default(),
    }
}

fn tier_profile(
    tier_index: usize,
    codec: VideoCodec,
    host_backend: MediaBackend,
    client_backend: MediaBackend,
) -> StreamProfile {
    StreamProfile {
        tier_index,
        codec,
        host_backend,
        client_backend,
        capture_width: 1920,
        capture_height: 1080,
        encode_width: 1920,
        encode_height: 1080,
        fps: 60,
        bitrate_kbps: 20_000,
        hdr: false,
        yuv444: false,
        host_dpi_scale_pct: 100,
        audio_opus_frame_ms: 0,
        mtu: 1452,
    }
}

async fn setup_quic_rig() -> TestTransportRig {
    let host_id = DeviceIdentity::generate();
    let client_id = DeviceIdentity::generate();
    let host_caps = dummy_caps(host_id.device_id());
    let client_caps = dummy_caps(client_id.device_id());
    let (tx, rx) = oneshot::channel::<ControlSession>();
    let tx = Arc::new(Mutex::new(Some(tx)));
    let media_srv = MediaUdpServer::start(0).await.expect("start MediaUdpServer");
    let srv = ControlServer::start(
        &host_id,
        "fsm-host",
        0,
        "fsm-net".to_string(),
        "fsm-secret".to_string(),
        Arc::new(move || host_caps.clone()),
        Arc::new(move |sess| {
            if let Some(ch) = tx.lock().unwrap().take() {
                let _ = ch.send(sess);
            }
        }),
    )
    .await
    .expect("start ControlServer");
    let addr = SocketAddr::new("127.0.0.1".parse().unwrap(), srv.listen_addr().port());
    let client_sess = connect_control_session(
        &client_id,
        Some(host_id.device_id().to_string()),
        addr,
        false,
        client_caps,
        "fsm-net",
        "fsm-secret",
    )
    .await
    .expect("connect client session");
    let host_sess = rx.await.expect("accept host session");

    let token = 0x55AA_1234_5678_9000u64;
    let key = [0x66u8; 32];
    let host_media = media_srv.register_session(token, key).unwrap();
    let host_media_tx = host_media.sender();
    let client_media = ClientMediaChannel::connect(
        SocketAddr::new("127.0.0.1".parse().unwrap(), media_srv.listen_addr().port()),
        token,
        key,
    )
    .await
    .unwrap();
    client_media.handshake(Duration::from_secs(2)).await.unwrap();

    TestTransportRig {
        _srv: srv,
        _media_srv: media_srv,
        _host_media: host_media,
        host_media_tx,
        host_sess,
        client_sess,
        client_media,
    }
}

fn send_video_idr_datagrams(pkt: &mut MediaPacketizer, tx: &HostMediaSender, pts_us: u32) {
    let (_fid, shards) = pkt
        .packetize_video_frame(
            &[0x00, 0x00, 0x00, 0x01, 0x65, 0xAA],
            true,
            pts_us,
            0.0,
            false,
        )
        .expect("packetize test frame");
    for dg in shards {
        tx.try_send_datagram(&dg).expect("send video datagram");
    }
}

enum MockDecBehavior {
    OkFrame,
    EmptyOutput,
    FailDecode(String),
}

struct MockDecoder {
    id: usize,
    backend: MediaBackend,
    codec: VideoCodec,
    behavior: MockDecBehavior,
    lifecycle: Arc<Mutex<Vec<String>>>,
}

impl VideoDecoder for MockDecoder {
    fn backend(&self) -> MediaBackend {
        self.backend
    }

    fn codec(&self) -> VideoCodec {
        self.codec
    }

    fn decode(
        &mut self,
        _data: &[u8],
        pts_us: u64,
    ) -> std::result::Result<Option<DecodedVideoFrame>, MediaError> {
        match &self.behavior {
            MockDecBehavior::OkFrame => Ok(Some(DecodedVideoFrame::CpuNv12 {
                y_plane: vec![128; 16],
                uv_plane: vec![128; 8],
                y_stride: 4,
                uv_stride: 4,
                width: 4,
                height: 4,
                pts_us,
                is_full_range: true,
            })),
            MockDecBehavior::EmptyOutput => Ok(None),
            MockDecBehavior::FailDecode(msg) => Err(MediaError::RuntimeFailed {
                backend: self.backend,
                detail: msg.clone(),
            }),
        }
    }

    fn flush(&mut self) {
        self.lifecycle
            .lock()
            .unwrap()
            .push(format!("flush:{}", self.id));
    }
}

impl Drop for MockDecoder {
    fn drop(&mut self) {
        self.lifecycle.lock().unwrap().push(format!("drop:{}", self.id));
    }
}

async fn wait_for_phase(
    rx: &mut watch::Receiver<StreamUiState>,
    target: StreamPhase,
) -> StreamUiState {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let st = rx.borrow().clone();
            if st.phase == target {
                return st;
            }
            rx.changed().await.expect("ui_state watch closed");
        }
    })
    .await
    .expect("timed out waiting for target StreamPhase")
}

#[tokio::test]
async fn fsm_decoder_init_failure_triggers_fallback_and_recovers() {
    let mut rig = setup_quic_rig().await;
    let tier0 = tier_profile(0, VideoCodec::Hevc, MediaBackend::FfmpegNvenc, MediaBackend::FfmpegD3d11va);
    let tier1 = tier_profile(1, VideoCodec::H264, MediaBackend::FfmpegOpenH264, MediaBackend::FfmpegSw);
    let lifecycle = Arc::new(Mutex::new(Vec::new()));
    let lifecycle_dec = Arc::clone(&lifecycle);

    let factory: DecoderFactory = Arc::new(move |cfg| {
        if cfg.backend == MediaBackend::FfmpegD3d11va {
            Err(MediaError::InitFailed {
                backend: cfg.backend,
                detail: "simulated d3d11va init error".to_string(),
            })
        } else {
            lifecycle_dec.lock().unwrap().push("create:1".to_string());
            Ok(Box::new(MockDecoder {
                id: 1,
                backend: cfg.backend,
                codec: cfg.codec,
                behavior: MockDecBehavior::OkFrame,
                lifecycle: Arc::clone(&lifecycle_dec),
            }))
        }
    });

    let (_in_tx, in_rx) = mpsc::unbounded_channel();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
    let ended = Arc::new(AtomicBool::new(false));
    let preempted = Arc::new(AtomicBool::new(false));
    let (ui_tx, mut ui_rx) =
        watch::channel(StreamUiState::initial(StreamPhase::Negotiating, 1, 4, &tier0));

    let mut params = ClientPipelineParams::new(
        tier0,
        1,
        4,
        RouteKind::LanDirect,
        "fsm-init-fail".to_string(),
        Arc::new(|_| Ok(())),
        Arc::new(|_| {}),
        Arc::new(Mutex::new(LiveStreamHudStats::default())),
        Arc::new(AtomicBool::new(false)),
        Arc::clone(&ended),
        Arc::clone(&preempted),
        ui_tx,
    );
    params.decoder_factory = factory;

    let handle = spawn_client_media_pipeline(rig.client_sess, rig.client_media, params, in_rx, cmd_rx, clip_rx);

    let msg = rig.host_sess.recv_control().await.expect("recv FallbackRequest");
    assert!(matches!(
        msg,
        ControlMessage::FallbackRequest {
            session_epoch: 1,
            failed_tier: 0,
            reason: FallbackReason::DecoderInitFailed(_),
        }
    ));

    rig.host_sess
        .send_control(&ControlMessage::HostSelectProfile {
            session_epoch: 2,
            profile: tier1,
        })
        .await
        .unwrap();
    let mut pkt2 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
    pkt2.set_session_epoch(2);
    wait_for_phase(&mut ui_rx, StreamPhase::ProbingFirstFrame).await;
    send_video_idr_datagrams(&mut pkt2, &rig.host_media_tx, 100);

    let streaming = wait_for_phase(&mut ui_rx, StreamPhase::Streaming).await;
    assert_eq!(streaming.session_epoch, 2);
    assert_eq!(streaming.tier_index, 1);

    let _ = cmd_tx.send(ControlMessage::EndStream {
        session_id: "fsm-init-fail".to_string(),
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

#[tokio::test]
async fn fsm_first_frame_timeout_triggers_fallback_and_sync_drop() {
    assert_eq!(DEFAULT_FIRST_FRAME_TIMEOUT, Duration::from_secs(3));
    let mut rig = setup_quic_rig().await;
    let tier0 = tier_profile(0, VideoCodec::Hevc, MediaBackend::FfmpegNvenc, MediaBackend::FfmpegD3d11va);
    let tier1 = tier_profile(1, VideoCodec::H264, MediaBackend::FfmpegOpenH264, MediaBackend::FfmpegSw);
    let lifecycle = Arc::new(Mutex::new(Vec::new()));
    let lifecycle_dec = Arc::clone(&lifecycle);

    let factory: DecoderFactory = Arc::new(move |cfg| {
        let id = if cfg.backend == MediaBackend::FfmpegD3d11va { 0 } else { 1 };
        lifecycle_dec.lock().unwrap().push(format!("create:{id}"));
        Ok(Box::new(MockDecoder {
            id,
            backend: cfg.backend,
            codec: cfg.codec,
            behavior: MockDecBehavior::OkFrame,
            lifecycle: Arc::clone(&lifecycle_dec),
        }))
    });

    let (_in_tx, in_rx) = mpsc::unbounded_channel();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
    let (ui_tx, mut ui_rx) =
        watch::channel(StreamUiState::initial(StreamPhase::Negotiating, 1, 4, &tier0));

    let mut params = ClientPipelineParams::new(
        tier0,
        1,
        4,
        RouteKind::LanDirect,
        "fsm-ff-timeout".to_string(),
        Arc::new(|_| Ok(())),
        Arc::new(|_| {}),
        Arc::new(Mutex::new(LiveStreamHudStats::default())),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        ui_tx,
    );
    params.decoder_factory = factory;
    params.first_frame_timeout = Duration::from_millis(120);

    let handle = spawn_client_media_pipeline(rig.client_sess, rig.client_media, params, in_rx, cmd_rx, clip_rx);

    // Expect RequestKeyFrame first, then FirstFrameTimeout FallbackRequest without sending frames.
    let mut got_timeout = false;
    for _ in 0..4 {
        match rig.host_sess.recv_control().await.expect("recv host ctrl") {
            ControlMessage::FallbackRequest {
                session_epoch: 1,
                failed_tier: 0,
                reason: FallbackReason::FirstFrameTimeout,
            } => {
                got_timeout = true;
                break;
            }
            ControlMessage::RequestKeyFrame { .. } => continue,
            other => panic!("unexpected ctrl msg: {other:?}"),
        }
    }
    assert!(got_timeout, "expected FirstFrameTimeout FallbackRequest");

    rig.host_sess
        .send_control(&ControlMessage::HostSelectProfile {
            session_epoch: 2,
            profile: tier1,
        })
        .await
        .unwrap();
    wait_for_phase(&mut ui_rx, StreamPhase::ProbingFirstFrame).await;
    assert_eq!(*lifecycle.lock().unwrap(), vec!["create:0", "drop:0", "create:1"]);

    let mut pkt2 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
    pkt2.set_session_epoch(2);
    send_video_idr_datagrams(&mut pkt2, &rig.host_media_tx, 200);
    let st = wait_for_phase(&mut ui_rx, StreamPhase::Streaming).await;
    assert_eq!(st.session_epoch, 2);

    let _ = cmd_tx.send(ControlMessage::EndStream {
        session_id: "fsm-ff-timeout".to_string(),
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

#[tokio::test]
async fn fsm_five_consecutive_decode_errors_trigger_fallback() {
    let mut rig = setup_quic_rig().await;
    let tier0 = tier_profile(0, VideoCodec::Hevc, MediaBackend::FfmpegNvenc, MediaBackend::FfmpegD3d11va);
    let tier1 = tier_profile(1, VideoCodec::H264, MediaBackend::FfmpegOpenH264, MediaBackend::FfmpegSw);
    let lifecycle = Arc::new(Mutex::new(Vec::new()));
    let lifecycle_dec = Arc::clone(&lifecycle);

    let factory: DecoderFactory = Arc::new(move |cfg| {
        let (id, behavior) = if cfg.backend == MediaBackend::FfmpegD3d11va {
            (0, MockDecBehavior::FailDecode("corrupt slice".to_string()))
        } else {
            (1, MockDecBehavior::OkFrame)
        };
        Ok(Box::new(MockDecoder {
            id,
            backend: cfg.backend,
            codec: cfg.codec,
            behavior,
            lifecycle: Arc::clone(&lifecycle_dec),
        }))
    });

    let (_in_tx, in_rx) = mpsc::unbounded_channel();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
    let (ui_tx, mut ui_rx) =
        watch::channel(StreamUiState::initial(StreamPhase::Negotiating, 1, 4, &tier0));

    let mut params = ClientPipelineParams::new(
        tier0,
        1,
        4,
        RouteKind::LanDirect,
        "fsm-dec-err".to_string(),
        Arc::new(|_| Ok(())),
        Arc::new(|_| {}),
        Arc::new(Mutex::new(LiveStreamHudStats::default())),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        ui_tx,
    );
    params.decoder_factory = factory;

    let handle = spawn_client_media_pipeline(rig.client_sess, rig.client_media, params, in_rx, cmd_rx, clip_rx);
    wait_for_phase(&mut ui_rx, StreamPhase::ProbingFirstFrame).await;

    let mut pkt1 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
    pkt1.set_session_epoch(1);
    for i in 1..=5u32 {
        send_video_idr_datagrams(&mut pkt1, &rig.host_media_tx, i * 10);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let mut got_fallback = false;
    for _ in 0..8 {
        match rig.host_sess.recv_control().await.expect("recv ctrl") {
            ControlMessage::FallbackRequest {
                session_epoch: 1,
                failed_tier: 0,
                reason: FallbackReason::ConsecutiveDecodeErrors { count: 5, .. },
            } => {
                got_fallback = true;
                break;
            }
            ControlMessage::RequestKeyFrame { .. } => continue,
            other => panic!("unexpected ctrl msg: {other:?}"),
        }
    }
    assert!(got_fallback, "expected 5-error ConsecutiveDecodeErrors FallbackRequest");

    rig.host_sess
        .send_control(&ControlMessage::HostSelectProfile {
            session_epoch: 2,
            profile: tier1,
        })
        .await
        .unwrap();
    wait_for_phase(&mut ui_rx, StreamPhase::ProbingFirstFrame).await;
    let mut pkt2 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
    pkt2.set_session_epoch(2);
    send_video_idr_datagrams(&mut pkt2, &rig.host_media_tx, 500);
    let st = wait_for_phase(&mut ui_rx, StreamPhase::Streaming).await;
    assert_eq!(st.session_epoch, 2);

    let _ = cmd_tx.send(ControlMessage::EndStream {
        session_id: "fsm-dec-err".to_string(),
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

#[tokio::test]
async fn fsm_five_consecutive_render_errors_trigger_fallback_and_stale_epoch_dropped() {
    let mut rig = setup_quic_rig().await;
    let tier0 = tier_profile(0, VideoCodec::Hevc, MediaBackend::FfmpegNvenc, MediaBackend::FfmpegD3d11va);
    let tier1 = tier_profile(1, VideoCodec::H264, MediaBackend::FfmpegOpenH264, MediaBackend::FfmpegSw);
    let lifecycle = Arc::new(Mutex::new(Vec::new()));
    let lifecycle_dec = Arc::clone(&lifecycle);

    let factory: DecoderFactory = Arc::new(move |cfg| {
        Ok(Box::new(MockDecoder {
            id: if cfg.backend == MediaBackend::FfmpegD3d11va { 0 } else { 1 },
            backend: cfg.backend,
            codec: cfg.codec,
            behavior: MockDecBehavior::OkFrame,
            lifecycle: Arc::clone(&lifecycle_dec),
        }))
    });

    let allow_render = Arc::new(AtomicBool::new(false));
    let allow_render_sink = Arc::clone(&allow_render);
    let rendered_pts = Arc::new(Mutex::new(Vec::new()));
    let rendered_pts_sink = Arc::clone(&rendered_pts);

    let (_in_tx, in_rx) = mpsc::unbounded_channel();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
    let (ui_tx, mut ui_rx) =
        watch::channel(StreamUiState::initial(StreamPhase::Negotiating, 1, 4, &tier0));

    let mut params = ClientPipelineParams::new(
        tier0,
        1,
        4,
        RouteKind::LanDirect,
        "fsm-ren-err".to_string(),
        Arc::new(move |frame| {
            if allow_render_sink.load(Ordering::Relaxed) {
                let pts = match frame {
                    DecodedVideoFrame::CpuNv12 { pts_us, .. }
                | DecodedVideoFrame::CpuYuv444 { pts_us, .. } => pts_us,
                    #[cfg(target_os = "macos")]
                    DecodedVideoFrame::CvPixelBuffer { pts_us, .. } => pts_us,
                    #[cfg(target_os = "windows")]
                    DecodedVideoFrame::D3D11(f) => f.pts_us,
                };
                rendered_pts_sink.lock().unwrap().push(pts);
                Ok(())
            } else {
                anyhow::bail!("simulated render surface failure")
            }
        }),
        Arc::new(|_| {}),
        Arc::new(Mutex::new(LiveStreamHudStats::default())),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        ui_tx,
    );
    params.decoder_factory = factory;

    let handle = spawn_client_media_pipeline(rig.client_sess, rig.client_media, params, in_rx, cmd_rx, clip_rx);
    wait_for_phase(&mut ui_rx, StreamPhase::ProbingFirstFrame).await;

    let mut pkt1 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
    pkt1.set_session_epoch(1);
    for i in 1..=5u32 {
        send_video_idr_datagrams(&mut pkt1, &rig.host_media_tx, i * 10);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_ne!(ui_rx.borrow().phase, StreamPhase::Streaming);

    let mut got_fallback = false;
    for _ in 0..8 {
        match rig.host_sess.recv_control().await.expect("recv ctrl") {
            ControlMessage::FallbackRequest {
                session_epoch: 1,
                failed_tier: 0,
                reason: FallbackReason::ConsecutiveRenderErrors { count: 5, .. },
            } => {
                got_fallback = true;
                break;
            }
            ControlMessage::RequestKeyFrame { .. } => continue,
            other => panic!("unexpected ctrl msg: {other:?}"),
        }
    }
    assert!(got_fallback, "expected ConsecutiveRenderErrors FallbackRequest");

    allow_render.store(true, Ordering::Relaxed);
    rig.host_sess
        .send_control(&ControlMessage::HostSelectProfile {
            session_epoch: 2,
            profile: tier1,
        })
        .await
        .unwrap();
    wait_for_phase(&mut ui_rx, StreamPhase::ProbingFirstFrame).await;

    // Send stale epoch=1 datagrams after upgrading to epoch=2: must be dropped cleanly.
    send_video_idr_datagrams(&mut pkt1, &rig.host_media_tx, 101);
    send_video_idr_datagrams(&mut pkt1, &rig.host_media_tx, 102);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(rendered_pts.lock().unwrap().is_empty());

    // Now send genuine epoch=2 IDR frame.
    let mut pkt2 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
    pkt2.set_session_epoch(2);
    send_video_idr_datagrams(&mut pkt2, &rig.host_media_tx, 200);
    let st = wait_for_phase(&mut ui_rx, StreamPhase::Streaming).await;
    assert_eq!(st.session_epoch, 2);
    assert_eq!(*rendered_pts.lock().unwrap(), vec![200]);

    let _ = cmd_tx.send(ControlMessage::EndStream {
        session_id: "fsm-ren-err".to_string(),
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

#[tokio::test]
async fn fsm_tier_exhaustion_enters_error_state() {
    let mut rig = setup_quic_rig().await;
    let tier_last =
        tier_profile(3, VideoCodec::Vp9, MediaBackend::FfmpegVpx, MediaBackend::FfmpegSw);

    let factory: DecoderFactory = Arc::new(|cfg| {
        Err(MediaError::InitFailed {
            backend: cfg.backend,
            detail: "simulated tier4 decode init failure".to_string(),
        })
    });

    let (_in_tx, in_rx) = mpsc::unbounded_channel();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
    let ended = Arc::new(AtomicBool::new(false));
    let (ui_tx, mut ui_rx) = watch::channel(StreamUiState::initial(
        StreamPhase::Negotiating,
        4,
        4,
        &tier_last,
    ));

    let mut params = ClientPipelineParams::new(
        tier_last,
        4,
        4,
        RouteKind::LanDirect,
        "fsm-exhaust".to_string(),
        Arc::new(|_| Ok(())),
        Arc::new(|_| {}),
        Arc::new(Mutex::new(LiveStreamHudStats::default())),
        Arc::new(AtomicBool::new(false)),
        Arc::clone(&ended),
        Arc::new(AtomicBool::new(false)),
        ui_tx,
    );
    params.decoder_factory = factory;

    let handle = spawn_client_media_pipeline(rig.client_sess, rig.client_media, params, in_rx, cmd_rx, clip_rx);

    let msg = rig.host_sess.recv_control().await.expect("recv FallbackRequest");
    assert!(matches!(
        msg,
        ControlMessage::FallbackRequest {
            session_epoch: 4,
            failed_tier: 3,
            reason: FallbackReason::DecoderInitFailed(_),
        }
    ));

    rig.host_sess
        .send_control(&ControlMessage::StreamFailed {
            session_id: "fsm-exhaust".to_string(),
            reason: "all 4 negotiated tiers exhausted".to_string(),
        })
        .await
        .unwrap();

    let err_state = wait_for_phase(&mut ui_rx, StreamPhase::Error).await;
    assert_eq!(
        err_state.last_error.as_deref(),
        Some("all 4 negotiated tiers exhausted")
    );
    assert!(
        !ended.load(Ordering::Relaxed),
        "pipeline should remain in Error state for diagnostic UI instead of exiting silently"
    );

    let _ = cmd_tx.send(ControlMessage::EndStream {
        session_id: "fsm-exhaust".to_string(),
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

#[tokio::test]
async fn fsm_manual_switch_compat_mode_transitions_and_recovers() {
    let mut rig = setup_quic_rig().await;
    let hw_tier =
        tier_profile(0, VideoCodec::Hevc, MediaBackend::FfmpegNvenc, MediaBackend::FfmpegD3d11va);
    let mut compat_tier =
        tier_profile(0, VideoCodec::H264, MediaBackend::FfmpegOpenH264, MediaBackend::FfmpegSw);
    compat_tier.encode_width = 1920;
    compat_tier.encode_height = 1080;
    compat_tier.fps = 60;

    let lifecycle = Arc::new(Mutex::new(Vec::new()));
    let lifecycle_dec = Arc::clone(&lifecycle);
    let next_id = Arc::new(std::sync::atomic::AtomicUsize::new(1));
    let next_id_dec = Arc::clone(&next_id);

    let factory: DecoderFactory = Arc::new(move |cfg| {
        let id = next_id_dec.fetch_add(1, Ordering::Relaxed);
        lifecycle_dec.lock().unwrap().push(format!("create:{id}:{:?}", cfg.backend));
        Ok(Box::new(MockDecoder {
            id,
            backend: cfg.backend,
            codec: cfg.codec,
            behavior: MockDecBehavior::OkFrame,
            lifecycle: Arc::clone(&lifecycle_dec),
        }))
    });

    let (_in_tx, in_rx) = mpsc::unbounded_channel();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
    let rendered_pts = Arc::new(Mutex::new(Vec::new()));
    let rendered_pts_sink = Arc::clone(&rendered_pts);
    let (ui_tx, mut ui_rx) = watch::channel(StreamUiState::initial(
        StreamPhase::Negotiating,
        1,
        2,
        &hw_tier,
    ));

    let mut params = ClientPipelineParams::new(
        hw_tier.clone(),
        1,
        2,
        RouteKind::LanDirect,
        "fsm-compat".to_string(),
        Arc::new(move |frame| {
            let pts = match frame {
                DecodedVideoFrame::CpuNv12 { pts_us, .. }
                | DecodedVideoFrame::CpuYuv444 { pts_us, .. } => pts_us,
                #[cfg(target_os = "macos")]
                DecodedVideoFrame::CvPixelBuffer { pts_us, .. } => pts_us,
                #[cfg(target_os = "windows")]
                DecodedVideoFrame::D3D11(f) => f.pts_us,
            };
            rendered_pts_sink.lock().unwrap().push(pts);
            Ok(())
        }),
        Arc::new(|_| {}),
        Arc::new(Mutex::new(LiveStreamHudStats::default())),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        ui_tx,
    );
    params.decoder_factory = factory;

    let handle = spawn_client_media_pipeline(rig.client_sess, rig.client_media, params, in_rx, cmd_rx, clip_rx);

    // Drain initial epoch=1 keyframe request, render initial HW frame.
    let kf1 = rig.host_sess.recv_control().await.expect("recv initial RequestKeyFrame");
    assert!(matches!(kf1, ControlMessage::RequestKeyFrame { session_epoch: 1, .. }));
    let mut pkt1 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
    pkt1.set_session_epoch(1);
    send_video_idr_datagrams(&mut pkt1, &rig.host_media_tx, 100);
    let st1 = wait_for_phase(&mut ui_rx, StreamPhase::Streaming).await;
    assert_eq!(st1.client_backend, MediaBackend::FfmpegD3d11va);

    // Trigger manual SwitchCompatMode(enable=true): client enters Reconfiguring and destroys decoder 1.
    cmd_tx
        .send(ControlMessage::SwitchCompatMode { enable: true })
        .unwrap();
    let sw = rig.host_sess.recv_control().await.expect("recv SwitchCompatMode");
    assert!(matches!(sw, ControlMessage::SwitchCompatMode { enable: true }));
    let reconf = wait_for_phase(&mut ui_rx, StreamPhase::Reconfiguring).await;
    assert_eq!(reconf.session_epoch, 1);

    // Host replies with compat profile on epoch=2 and sends epoch=2 IDR.
    rig.host_sess
        .send_control(&ControlMessage::HostSelectProfile {
            session_epoch: 2,
            profile: compat_tier,
        })
        .await
        .unwrap();
    let kf2 = rig.host_sess.recv_control().await.expect("recv epoch=2 RequestKeyFrame");
    assert!(matches!(kf2, ControlMessage::RequestKeyFrame { session_epoch: 2, .. }));

    let mut pkt2 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
    pkt2.set_session_epoch(2);
    send_video_idr_datagrams(&mut pkt2, &rig.host_media_tx, 200);
    let st2 = wait_for_phase(&mut ui_rx, StreamPhase::Streaming).await;
    assert_eq!(st2.session_epoch, 2);
    assert_eq!(st2.codec, VideoCodec::H264);
    assert_eq!(st2.host_backend, MediaBackend::FfmpegOpenH264);
    assert_eq!(st2.client_backend, MediaBackend::FfmpegSw);
    assert_eq!(st2.encode_size, (1920, 1080));
    assert_eq!(st2.fps, 60);

    let events = lifecycle.lock().unwrap().clone();
    assert_eq!(
        events,
        vec![
            "create:1:FfmpegD3d11va",
            "drop:1",
            "create:2:FfmpegSw",
        ]
    );
    assert_eq!(*rendered_pts.lock().unwrap(), vec![100, 200]);

    let _ = cmd_tx.send(ControlMessage::EndStream {
        session_id: "fsm-compat".to_string(),
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

#[tokio::test]
async fn fsm_resolution_reconfig_updates_epoch_and_dimensions() {
    let mut rig = setup_quic_rig().await;
    let tier_native =
        tier_profile(0, VideoCodec::Hevc, MediaBackend::FfmpegNvenc, MediaBackend::FfmpegD3d11va);
    let mut tier_720p = tier_native.clone();
    tier_720p.encode_width = 1280;
    tier_720p.encode_height = 720;
    tier_720p.fps = 120;

    let factory: DecoderFactory = Arc::new(|cfg| {
        Ok(Box::new(MockDecoder {
            id: 1,
            backend: cfg.backend,
            codec: cfg.codec,
            behavior: MockDecBehavior::OkFrame,
            lifecycle: Arc::new(Mutex::new(Vec::new())),
        }))
    });

    let (_in_tx, in_rx) = mpsc::unbounded_channel();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
    let rendered_pts = Arc::new(Mutex::new(Vec::new()));
    let rendered_pts_sink = Arc::clone(&rendered_pts);
    let (ui_tx, mut ui_rx) = watch::channel(StreamUiState::initial(
        StreamPhase::Negotiating,
        1,
        2,
        &tier_native,
    ));

    let mut params = ClientPipelineParams::new(
        tier_native,
        1,
        2,
        RouteKind::LanDirect,
        "fsm-res".to_string(),
        Arc::new(move |frame| {
            let pts = match frame {
                DecodedVideoFrame::CpuNv12 { pts_us, .. }
                | DecodedVideoFrame::CpuYuv444 { pts_us, .. } => pts_us,
                #[cfg(target_os = "macos")]
                DecodedVideoFrame::CvPixelBuffer { pts_us, .. } => pts_us,
                #[cfg(target_os = "windows")]
                DecodedVideoFrame::D3D11(f) => f.pts_us,
            };
            rendered_pts_sink.lock().unwrap().push(pts);
            Ok(())
        }),
        Arc::new(|_| {}),
        Arc::new(Mutex::new(LiveStreamHudStats::default())),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        ui_tx,
    );
    params.decoder_factory = factory;

    let handle = spawn_client_media_pipeline(rig.client_sess, rig.client_media, params, in_rx, cmd_rx, clip_rx);
    let _ = rig.host_sess.recv_control().await.expect("initial RequestKeyFrame");

    let mut pkt1 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
    pkt1.set_session_epoch(1);
    send_video_idr_datagrams(&mut pkt1, &rig.host_media_tx, 10);
    let st1 = wait_for_phase(&mut ui_rx, StreamPhase::Streaming).await;
    assert_eq!(st1.encode_size, (1920, 1080));
    assert_eq!(st1.fps, 60);

    cmd_tx
        .send(ControlMessage::RequestStreamReconfig {
            width: 1280,
            height: 720,
            fps: 120,
            bitrate_kbps: 8000,
        })
        .unwrap();
    let req = rig.host_sess.recv_control().await.expect("recv RequestStreamReconfig");
    assert!(matches!(
        req,
        ControlMessage::RequestStreamReconfig {
            width: 1280,
            height: 720,
            fps: 120,
            bitrate_kbps: 8000,
        }
    ));

    rig.host_sess
        .send_control(&ControlMessage::HostSelectProfile {
            session_epoch: 2,
            profile: tier_720p,
        })
        .await
        .unwrap();
    let kf2 = rig.host_sess.recv_control().await.expect("recv epoch=2 RequestKeyFrame");
    assert!(matches!(kf2, ControlMessage::RequestKeyFrame { session_epoch: 2, .. }));

    let mut pkt2 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
    pkt2.set_session_epoch(2);
    send_video_idr_datagrams(&mut pkt2, &rig.host_media_tx, 20);
    let st2 = wait_for_phase(&mut ui_rx, StreamPhase::Streaming).await;
    assert_eq!(st2.session_epoch, 2);
    assert_eq!(st2.encode_size, (1280, 720));
    assert_eq!(st2.fps, 120);
    assert_eq!(*rendered_pts.lock().unwrap(), vec![10, 20]);

    let _ = cmd_tx.send(ControlMessage::EndStream {
        session_id: "fsm-res".to_string(),
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

#[test]
fn host_abr_holds_resolution_during_epoch_warmup_and_resets_on_profile_switch() {
    let mut p1080 = tier_profile(
        0,
        VideoCodec::H264,
        MediaBackend::FfmpegOpenH264,
        MediaBackend::FfmpegSw,
    );
    p1080.encode_width = 1920;
    p1080.encode_height = 1080;
    p1080.fps = 30;
    p1080.bitrate_kbps = 10_000;

    let t0 = Instant::now();
    let mut abr = HostAbrState::new(&p1080, RouteKind::EasyTierP2p, t0);

    // Heavy packet loss during first 3.5s (< ABR_EPOCH_WARMUP) must not mutate ABR
    // or churn epochs while waiting for first frame.
    for step in 1..=5 {
        let now = t0 + Duration::from_millis(step * 650);
        assert_eq!(abr.on_feedback(12.0, 10_000, 2_000, false, now), None);
    }

    // Once warmup elapses (>= 4s), bitrate and fps back off while keeping native 1080p crisp
    // (resolution downscale is disabled by default so text stays sharp).
    let mut saw_rate_change = false;
    for step in 0..8 {
        let now = t0 + Duration::from_secs(4) + Duration::from_millis(step * 650);
        match abr.on_feedback(12.0, 10_000, 2_000, false, now) {
            Some(HostAbrAction::Rate { .. }) => saw_rate_change = true,
            Some(other) => panic!("unexpected resolution downscale by default: {other:?}"),
            None => {}
        }
    }
    assert!(saw_rate_change);

    // Switching mode / tier resets ABR back to 100% scale and a fresh warmup window.
    let reset_at = t0 + Duration::from_secs(10);
    abr.reset(&p1080, reset_at);
    assert_eq!(abr.last_decision.resolution_scale_pct, 100);
    assert_eq!(abr.last_decision.bitrate_kbps, p1080.bitrate_kbps);
    assert_eq!(
        abr.on_feedback(12.0, 10_000, 2_000, false, reset_at + Duration::from_millis(650)),
        None
    );
}

#[test]
fn host_abr_backs_off_bitrate_on_rtt_inflation_even_with_manual_override_and_zero_loss() {
    let mut p1440 = tier_profile(
        0,
        VideoCodec::Hevc,
        MediaBackend::FfmpegAmf,
        MediaBackend::FfmpegD3d11va,
    );
    p1440.encode_width = 2560;
    p1440.encode_height = 1440;
    p1440.fps = 60;
    p1440.bitrate_kbps = 45_000;

    let t0 = Instant::now();
    let mut abr = HostAbrState::new(&p1440, RouteKind::EasyTierP2p, t0);

    // Establish ~13 ms baseline RTT during early feedback ticks.
    let _ = abr.on_feedback_with_rtt(
        0.0,
        0,
        12_000,
        13.0,
        true,
        t0 + Duration::from_secs(4),
    );

    // Simulate bufferbloat (RTT inflates from 13 ms to 150 ms) with ZERO packet loss
    // and manual_override = true: ABR must cut bitrate without changing resolution.
    let mut backed_off_kbps = p1440.bitrate_kbps;
    for step in 1..=6 {
        let now = t0 + Duration::from_secs(4) + Duration::from_millis(step * 250);
        if let Some(action) =
            abr.on_feedback_with_rtt(0.0, 0, 10_000, 150.0, true, now)
        {
            match action {
                HostAbrAction::Rate { bitrate_kbps, .. } => {
                    backed_off_kbps = backed_off_kbps.min(bitrate_kbps);
                }
                HostAbrAction::Resolution { .. } => {
                    panic!("manual override should protect resolution under pure RTT inflation");
                }
            }
        }
    }
    assert!(
        backed_off_kbps <= 12_000,
        "expected RTT inflation to throttle bitrate below tunnel capacity, got {backed_off_kbps}"
    );
}

#[test]
fn host_abr_does_not_collapse_to_floor_on_sparse_desktop_traffic_and_filters_small_enc_reconfigs() {
    let mut p1440 = tier_profile(
        0,
        VideoCodec::Hevc,
        MediaBackend::FfmpegNvenc,
        MediaBackend::FfmpegD3d11va,
    );
    p1440.encode_width = 2560;
    p1440.encode_height = 1440;
    p1440.fps = 60;
    p1440.bitrate_kbps = 25_000;

    let t0 = Instant::now();
    let mut abr = HostAbrState::new(&p1440, RouteKind::EasyTierP2p, t0);
    // Normal ~15ms RTT, sparse desktop sending 2.8 Mbps with a brief 2.5% isolated loss:
    // FEC + fast NACK absorbs mild loss without cutting target bitrate or FPS.
    assert!(
        abr.on_feedback_with_rtt(2.5, 0, 2_800, 15.0, false, t0 + Duration::from_secs(4))
            .is_none(),
        "mild isolated 2.5% loss should not slash bitrate on sparse desktop traffic"
    );
    // Sustained/heavier 4.5% loss on sparse desktop traffic applies a gentle rate step without
    // collapsing target bitrate to the 2.8 Mbps sparse delivery figure.
    let act = abr.on_feedback_with_rtt(4.5, 0, 2_800, 15.0, false, t0 + Duration::from_secs(5));
    match act {
        Some(HostAbrAction::Rate { bitrate_kbps, .. }) => {
            assert!(
                bitrate_kbps >= 20_000,
                "sparse desktop traffic must not collapse target bitrate to floor, got {bitrate_kbps}"
            );
        }
        other => panic!("expected gentle rate step, got {other:?}"),
    }

    // Small ABR step (< 18%) or rapid update (< 2s) must not trigger encoder reconfiguration,
    // while sustained residual drift (>= 5% after 4s) must converge to exact ABR target.
    assert!(!should_apply_encoder_rate_update(25_000, 22_500, Duration::from_secs(3)));
    assert!(should_apply_encoder_rate_update(25_000, 22_500, Duration::from_secs(4)));
    assert!(should_apply_encoder_rate_update(16_501, 20_000, Duration::from_secs(2)));
    assert!(!should_apply_encoder_rate_update(25_000, 19_000, Duration::from_millis(900)));
    assert!(should_apply_encoder_rate_update(25_000, 19_000, Duration::from_secs(2)));
    // Severe drop (>= 30% cut) responds quickly after 800ms.
    assert!(should_apply_encoder_rate_update(25_000, 17_000, Duration::from_millis(850)));

    // Non-dynamic-rate backends (e.g. AMF) only recreate on coarse steps with long cooldowns
    // and never tear down the encoder to raise bitrate on idle desktops.
    assert!(!should_recreate_encoder_for_rate(25_000, 21_000, 18_000, Duration::from_secs(10)));
    assert!(!should_recreate_encoder_for_rate(25_000, 16_000, 18_000, Duration::from_secs(5)));
    assert!(should_recreate_encoder_for_rate(25_000, 16_000, 18_000, Duration::from_secs(8)));
    // Idle desktop (77 kbps actual) must not recreate AMF to raise 15 Mbps -> 25 Mbps.
    assert!(!should_recreate_encoder_for_rate(15_000, 25_000, 77, Duration::from_secs(20)));
    // Active stream saturating >=55% of applied bitrate can recover after 15s and >=40% delta.
    assert!(!should_recreate_encoder_for_rate(15_000, 22_000, 10_000, Duration::from_secs(10)));
    assert!(should_recreate_encoder_for_rate(15_000, 22_000, 10_000, Duration::from_secs(15)));
    // Emergency low cap (< 8 Mbps) can still recover after 15s even on sparse traffic.
    assert!(should_recreate_encoder_for_rate(4_000, 8_000, 500, Duration::from_secs(15)));

    // PLI storm backoff must sync AbrController and prevent immediate snap-back to 25 Mbps.
    let t_pli = t0 + Duration::from_secs(10);
    abr.on_pli_storm_backoff(15_000, t_pli);
    assert_eq!(abr.last_decision.bitrate_kbps, 15_000);
    assert!(
        abr.on_feedback_with_rtt(0.0, 0, 10_000, 12.0, false, t_pli + Duration::from_secs(5))
            .is_none(),
        "ABR must hold PLI backoff ceiling during settle window instead of sawtoothing"
    );
}

#[test]
fn host_abr_absorbs_transient_wifi_rtt_spike_after_direct_lan_upgrade() {
    let mut p1440 = tier_profile(
        0,
        VideoCodec::Hevc,
        MediaBackend::MacosVt,
        MediaBackend::AndroidMediacodec,
    );
    p1440.encode_width = 2560;
    p1440.encode_height = 1440;
    p1440.fps = 60;
    p1440.bitrate_kbps = 20_000;

    let t0 = Instant::now();
    let mut abr = HostAbrState::new(&p1440, RouteKind::EasyTierP2p, t0);
    abr.set_lan_direct(true);

    // Establish ~5 ms Wi-Fi LAN baseline RTT.
    assert!(
        abr.on_feedback_with_rtt(0.0, 0, 5_000, 5.0, false, t0 + Duration::from_secs(4))
            .is_none()
    );

    // A single 1s Wi-Fi scan RTT spike (95 ms across 4 x 250 ms TWCC ticks) with 0% loss
    // must not slash target bitrate from 20 Mbps down to 4 Mbps.
    for step in 1..=4 {
        let now = t0 + Duration::from_secs(4) + Duration::from_millis(step * 250);
        assert!(
            abr.on_feedback_with_rtt(0.0, 0, 4_500, 95.0, false, now).is_none(),
            "transient Wi-Fi RTT spike tick {step} should not trigger ABR backoff on direct LAN"
        );
    }

    // Next ping returns to normal 5 ms RTT, resetting the debounce window cleanly.
    assert!(
        abr.on_feedback_with_rtt(0.0, 0, 6_000, 5.0, false, t0 + Duration::from_millis(5250))
            .is_none()
    );
}

#[test]
fn host_abr_ramps_up_bitrate_after_hot_upgrade_from_easytier_to_direct_lan() {
    let mut p1440 = tier_profile(
        0,
        VideoCodec::Hevc,
        MediaBackend::MacosVt,
        MediaBackend::AndroidMediacodec,
    );
    p1440.encode_width = 2560;
    p1440.encode_height = 1440;
    p1440.fps = 60;
    p1440.bitrate_kbps = 8_000;

    let t0 = Instant::now();
    let mut abr = HostAbrState::new(&p1440, RouteKind::EasyTierP2p, t0);
    abr.set_lan_direct(true);

    let mut peak_kbps = p1440.bitrate_kbps;
    for step in 0..8 {
        let now = t0 + Duration::from_secs(4) + Duration::from_secs(step);
        if let Some(HostAbrAction::Rate { bitrate_kbps, .. }) =
            abr.on_feedback_with_rtt(0.0, 0, 8_000, 5.0, false, now)
        {
            peak_kbps = peak_kbps.max(bitrate_kbps);
        }
    }
    assert!(
        peak_kbps >= 15_000,
        "expected direct LAN hot-upgrade to ramp 2K bitrate up from 8 Mbps toward 20 Mbps, got {peak_kbps}"
    );
}

#[tokio::test]
async fn client_accepts_multiblock_udp_keyframe_and_drains_buffered_p_frames_without_gap() {
    let mut rig = setup_quic_rig().await;
    let tier = tier_profile(
        0,
        VideoCodec::Hevc,
        MediaBackend::FfmpegAmf,
        MediaBackend::FfmpegD3d11va,
    );
    let factory: DecoderFactory = Arc::new(|cfg| {
        Ok(Box::new(MockDecoder {
            id: 1,
            backend: cfg.backend,
            codec: cfg.codec,
            behavior: MockDecBehavior::OkFrame,
            lifecycle: Arc::new(Mutex::new(Vec::new())),
        }))
    });

    let (_in_tx, in_rx) = mpsc::unbounded_channel();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
    let rendered_pts = Arc::new(Mutex::new(Vec::<u64>::new()));
    let rendered_cb = Arc::clone(&rendered_pts);
    let (ui_tx, mut ui_rx) = watch::channel(StreamUiState::initial(
        StreamPhase::Negotiating,
        1,
        1,
        &tier,
    ));
    let mut params = ClientPipelineParams::new(
        tier,
        1,
        1,
        RouteKind::EasyTierP2p,
        "fsm-udp-kf".to_string(),
        Arc::new(move |frame| {
            let pts = match frame {
                DecodedVideoFrame::CpuNv12 { pts_us, .. }
                | DecodedVideoFrame::CpuYuv444 { pts_us, .. } => pts_us,
                #[cfg(target_os = "macos")]
                DecodedVideoFrame::CvPixelBuffer { pts_us, .. } => pts_us,
                #[cfg(target_os = "windows")]
                DecodedVideoFrame::D3D11(f) => f.pts_us,
            };
            rendered_cb.lock().unwrap().push(pts);
            Ok(())
        }),
        Arc::new(|_| {}),
        Arc::new(Mutex::new(LiveStreamHudStats::default())),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        ui_tx,
    );
    params.decoder_factory = factory;
    let handle = spawn_client_media_pipeline(
        rig.client_sess,
        rig.client_media,
        params,
        in_rx,
        cmd_rx,
        clip_rx,
    );

    let kf_req = rig.host_sess.recv_control().await.expect("initial RequestKeyFrame");
    assert!(matches!(
        kf_req,
        ControlMessage::RequestKeyFrame {
            session_epoch: 1,
            ..
        }
    ));

    // Packetize a 200 KB multi-block RS-FEC keyframe #1 and P-frames #2/#3, delivering #2 before #1.
    let mut pkt = MediaPacketizer::new(EASYTIER_SAFE_PAYLOAD_BYTES);
    pkt.set_session_epoch(1);
    let large_idr = vec![0x42u8; 200 * 1024];
    let (_f1, idr_dgs) = pkt
        .packetize_video_frame(&large_idr, true, 100, 0.05, true)
        .unwrap();
    let (_f2, p2_dgs) = pkt
        .packetize_video_frame(&[0x00, 0x00, 0x00, 0x01, 0x02, 0xAA], false, 200, 0.0, true)
        .unwrap();
    let (_f3, p3_dgs) = pkt
        .packetize_video_frame(&[0x00, 0x00, 0x00, 0x01, 0x02, 0xBB], false, 300, 0.0, true)
        .unwrap();

    for dg in p2_dgs {
        rig.host_media_tx.send_datagram(&dg).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Deliver IDR #1 across native UDP (dropping 1 shard to prove RS-FEC recovers it in 0 ms!).
    for (idx, dg) in idr_dgs.iter().enumerate() {
        if idx == 3 {
            continue;
        }
        rig.host_media_tx.send_datagram(dg).await.unwrap();
    }

    tokio::time::sleep(Duration::from_millis(20)).await;
    for dg in p3_dgs {
        rig.host_media_tx.send_datagram(&dg).await.unwrap();
    }

    let st = wait_for_phase(&mut ui_rx, StreamPhase::Streaming).await;
    assert_eq!(st.session_epoch, 1);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if rendered_pts.lock().unwrap().len() >= 3 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for [100, 200, 300], got {:?}",
            *rendered_pts.lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(*rendered_pts.lock().unwrap(), vec![100, 200, 300]);

    let _ = cmd_tx.send(ControlMessage::EndStream {
        session_id: "fsm-udp-kf".to_string(),
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

#[test]
fn pli_storm_window_deduplicates_paired_tcp_and_udp_requests() {
    let mut window: VecDeque<Instant> = VecDeque::new();
    let t0 = Instant::now();

    // Client PLI #1 arrives via UDP then TCP 15 ms later -> counts as 1 event.
    assert!(record_pli_request(&mut window, t0));
    assert!(!record_pli_request(&mut window, t0 + Duration::from_millis(15)));
    assert_eq!(window.len(), 1);

    // Client PLI #2 arrives 500 ms later via UDP + TCP 20 ms apart -> counts as 2 total (not 4).
    assert!(record_pli_request(&mut window, t0 + Duration::from_millis(500)));
    assert!(!record_pli_request(&mut window, t0 + Duration::from_millis(520)));
    assert_eq!(window.len(), 2);

    // Distinct PLI #3 at 1100 ms reaches storm threshold of 3.
    assert!(record_pli_request(&mut window, t0 + Duration::from_millis(1100)));
    assert_eq!(window.len(), 3);

    // PLI #4 at 2400 ms prunes PLI #1 (older than 2 s) while retaining #2 (500 ms) and #3 (1100 ms).
    assert!(record_pli_request(&mut window, t0 + Duration::from_millis(2400)));
    assert_eq!(window.len(), 3);
}

#[test]
fn host_abr_wan_ignores_single_rtt_spike_and_sparse_bw_cap() {
    let mut p4k = tier_profile(
        0,
        VideoCodec::Hevc,
        MediaBackend::FfmpegAmf,
        MediaBackend::MacosVt,
    );
    p4k.capture_width = 3840;
    p4k.capture_height = 2160;
    p4k.encode_width = 3840;
    p4k.encode_height = 2160;
    p4k.fps = 60;
    p4k.bitrate_kbps = 16_000;
    let t0 = Instant::now();
    let mut abr = HostAbrState::new(&p4k, RouteKind::EasyTierP2p, t0);

    // Establish ~13 ms WAN P2P baseline RTT.
    assert!(
        abr.on_feedback_with_rtt(0.0, 0, 3_000, 13.0, false, t0 + Duration::from_secs(4))
            .is_none()
    );

    // A single 600 ms WAN ping spike (3 x 200 ms TWCC ticks at 76 ms with 0% loss) must NOT
    // slash bitrate down to floor on sparse desktop traffic.
    for step in 1..=3 {
        let now = t0 + Duration::from_secs(4) + Duration::from_millis(step * 200);
        assert!(
            abr.on_feedback_with_rtt(0.0, 0, 2_000, 76.0, false, now).is_none(),
            "transient single-ping WAN spike tick {step} should not trigger ABR cliff"
        );
    }

    // Even if RTT stays inflated > 1s while desktop traffic is sparse (2 Mbps << 16 Mbps),
    // ABR must apply at most a gentle backoff instead of collapsing to 6 Mbps floor.
    let mut lowest_kbps = 16_000u32;
    for step in 4..=6 {
        let now = t0 + Duration::from_secs(4) + Duration::from_millis(step * 200);
        if let Some(HostAbrAction::Rate { bitrate_kbps, .. }) =
            abr.on_feedback_with_rtt(0.0, 0, 2_000, 76.0, false, now)
        {
            lowest_kbps = lowest_kbps.min(bitrate_kbps);
        }
    }
    assert!(
        lowest_kbps >= 12_000,
        "sparse WAN desktop traffic must not collapse target bitrate to 6 Mbps floor, got {lowest_kbps}"
    );
}

#[test]
fn host_abr_zero_loss_mobile_wifi_scrolling_does_not_self_cannibalize_bitrate() {
    let mut p2k = tier_profile(
        0,
        VideoCodec::Hevc,
        MediaBackend::FfmpegAmf,
        MediaBackend::AndroidMediacodec,
    );
    p2k.capture_width = 3840;
    p2k.capture_height = 2160;
    p2k.encode_width = 2560;
    p2k.encode_height = 1440;
    p2k.fps = 60;
    p2k.bitrate_kbps = 14_000;
    let t0 = Instant::now();
    let mut abr = HostAbrState::new(&p2k, RouteKind::EasyTierP2p, t0);

    // Establish ~20 ms mobile Wi-Fi + WAN baseline RTT.
    assert!(
        abr.on_feedback_with_rtt(0.0, 0, 1_500, 20.0, false, t0 + Duration::from_secs(4))
            .is_none()
    );

    // Simulate 6 seconds of active scrolling (~55% of target) over mobile Wi-Fi with
    // 0% loss and 60-85 ms RTT jitter. Must NOT trigger a self-amplifying cliff to 4 Mbps.
    let mut lowest_kbps = 14_000u32;
    for step in 1..=24 {
        let now = t0 + Duration::from_secs(4) + Duration::from_millis(step * 250);
        let rtt = if step % 3 == 0 { 82.0 } else { 62.0 };
        let delivered = (abr.last_decision.bitrate_kbps * 55) / 100;
        if let Some(HostAbrAction::Rate { bitrate_kbps, .. }) =
            abr.on_feedback_with_rtt(0.0, 0, delivered, rtt, false, now)
        {
            lowest_kbps = lowest_kbps.min(bitrate_kbps);
        }
    }
    assert!(
        lowest_kbps >= 10_000,
        "0%-loss mobile Wi-Fi scrolling must not collapse 2K bitrate below 10 Mbps, got {lowest_kbps}"
    );
}

#[test]
fn host_abr_tunnel_bootstrap_restores_full_bitrate_and_clears_relay_ceiling_on_direct_p2p() {
    let mut p4k = tier_profile(
        0,
        VideoCodec::Hevc,
        MediaBackend::FfmpegAmf,
        MediaBackend::MacosVt,
    );
    p4k.capture_width = 3840;
    p4k.capture_height = 2160;
    p4k.encode_width = 3840;
    p4k.encode_height = 2160;
    p4k.fps = 60;
    p4k.bitrate_kbps = 16_000;

    let t0 = Instant::now();
    let mut abr = HostAbrState::new_with_initial_bitrate(
        &p4k,
        RouteKind::EasyTierP2p,
        WAN_TUNNEL_BOOTSTRAP_BITRATE_KBPS,
        t0,
    );
    assert_eq!(abr.last_decision.bitrate_kbps, WAN_TUNNEL_BOOTSTRAP_BITRATE_KBPS);
    assert_eq!(abr.applied_enc_bitrate_kbps(), WAN_TUNNEL_BOOTSTRAP_BITRATE_KBPS);
    assert_eq!(abr.abr.max_bitrate_kbps(), 16_000);

    // Simulate a relay PLI storm anchoring a low soft ceiling before direct UDP upgrades.
    abr.on_pli_storm_backoff(4_500, t0 + Duration::from_secs(1));
    assert_eq!(abr.abr.soft_ceiling_kbps(), Some(4_500));

    // Hot-upgrading to direct UDP P2P clears the relay soft ceiling and restores 16 Mbps.
    let t_up = t0 + Duration::from_secs(2);
    let restored = abr.on_direct_udp_promoted(false, p4k.bitrate_kbps, t_up);
    assert_eq!(restored, 16_000);
    assert_eq!(abr.last_decision.bitrate_kbps, 16_000);
    assert_eq!(abr.abr.soft_ceiling_kbps(), None);

    // Separate tunnel-only fallback case: if direct UDP never connects on clean EasyTierP2p,
    // ABR still ramps naturally from 4.5 Mbps up to the 16 Mbps negotiated ceiling.
    let mut tunnel_only = HostAbrState::new_with_initial_bitrate(
        &p4k,
        RouteKind::EasyTierP2p,
        WAN_TUNNEL_BOOTSTRAP_BITRATE_KBPS,
        t0,
    );
    let mut t = t0 + Duration::from_secs(4);
    for _ in 0..20 {
        t += Duration::from_millis(700);
        let _ = tunnel_only.on_feedback_with_rtt(0.0, 0, 3_000, 18.0, false, t);
    }
    assert_eq!(
        tunnel_only.last_decision.bitrate_kbps, 16_000,
        "clean non-upgraded EasyTierP2p must still ramp back to 16 Mbps ceiling"
    );
}

#[tokio::test]
async fn client_deduplicates_identical_host_select_profile_during_reconfiguring() {
    let mut rig = setup_quic_rig().await;
    let tier1 = tier_profile(
        0,
        VideoCodec::Hevc,
        MediaBackend::FfmpegAmf,
        MediaBackend::MacosVt,
    );
    let mut tier2 = tier1.clone();
    tier2.encode_width = 2560;
    tier2.encode_height = 1440;
    tier2.bitrate_kbps = 16_000;

    let create_count = Arc::new(AtomicU32::new(0));
    let create_count_cb = Arc::clone(&create_count);
    let factory: DecoderFactory = Arc::new(move |cfg| {
        let id = create_count_cb.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(Box::new(MockDecoder {
            id: id as usize,
            backend: cfg.backend,
            codec: cfg.codec,
            behavior: MockDecBehavior::OkFrame,
            lifecycle: Arc::new(Mutex::new(Vec::new())),
        }))
    });

    let (_in_tx, in_rx) = mpsc::unbounded_channel();
    let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
    let (ui_tx, _ui_rx) = watch::channel(StreamUiState::initial(
        StreamPhase::Negotiating,
        1,
        1,
        &tier1,
    ));
    let mut params = ClientPipelineParams::new(
        tier1,
        1,
        1,
        RouteKind::EasyTierP2p,
        "fsm-dedup-profile".to_string(),
        Arc::new(|_| Ok(())),
        Arc::new(|_| {}),
        Arc::new(Mutex::new(LiveStreamHudStats::default())),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        ui_tx,
    );
    params.decoder_factory = factory;
    let handle = spawn_client_media_pipeline(
        rig.client_sess,
        rig.client_media,
        params,
        in_rx,
        cmd_rx,
        clip_rx,
    );

    let _ = rig.host_sess.recv_control().await.expect("initial RequestKeyFrame");
    assert_eq!(create_count.load(Ordering::SeqCst), 1);

    // Send two back-to-back HostSelectProfile epoch=2 messages (matching RequestDisplayMatch
    // followed by a bitrate hot-update while the client is still Reconfiguring).
    let mut tier2_hot = tier2.clone();
    tier2_hot.bitrate_kbps = 25_000;
    rig.host_sess
        .send_control(&ControlMessage::HostSelectProfile {
            session_epoch: 2,
            profile: tier2,
        })
        .await
        .unwrap();
    rig.host_sess
        .send_control(&ControlMessage::HostSelectProfile {
            session_epoch: 2,
            profile: tier2_hot,
        })
        .await
        .unwrap();

    let kf2 = rig.host_sess.recv_control().await.expect("epoch=2 RequestKeyFrame");
    assert!(matches!(kf2, ControlMessage::RequestKeyFrame { session_epoch: 2, .. }));
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        create_count.load(Ordering::SeqCst),
        2,
        "duplicate/hot-bitrate HostSelectProfile for active epoch must not recreate decoder twice"
    );

    handle.abort();
    let _ = handle.await;
}

#[test]
fn match_encode_submit_time_aligns_by_pts_after_encoder_drops() {
    let base = Instant::now();
    let t1 = base - Duration::from_millis(300);
    let t2 = base - Duration::from_millis(200);
    let t3 = base - Duration::from_millis(12);
    let t4 = base - Duration::from_millis(2);
    let mut q = VecDeque::from([(1000, t1), (2000, t2), (3000, t3), (4000, t4)]);

    // Encoder silently dropped pts=1000 and pts=2000, returning pts=3000 first.
    let matched = match_encode_submit_time(&mut q, 3000, base);
    assert_eq!(matched, t3);
    assert_eq!(q.len(), 1);
    assert_eq!(q.front().map(|(pts, _)| *pts), Some(4000));

    // Next packet matches pts=4000 cleanly.
    let matched_next = match_encode_submit_time(&mut q, 4000, base);
    assert_eq!(matched_next, t4);
    assert!(q.is_empty());
}

#[tokio::test]
async fn dedicated_clipboard_channel_offloads_bulk_files_off_primary_control_stream() {
    let mut rig = setup_quic_rig().await;
    let (clip_tx, clip_rx) = mpsc::unbounded_channel();
    let (chan_tx, chan_rx) = mpsc::unbounded_channel();
    let sink = ClipboardSink::with_enabled(Arc::new(AtomicBool::new(false)));

    let bridge = spawn_dedicated_clipboard_channel_bridge(
        "sess-dedicated-clip".to_string(),
        clip_rx,
        sink,
        Some(chan_rx),
        "test-client",
    );

    // Attach the dedicated mTLS-TCP channel before sending a large clipboard file batch.
    chan_tx.send(rig.client_sess).unwrap();
    let bulk_bytes = vec![0x5Au8; 512 * 1024];
    clip_tx
        .send(ClipboardOutbound::Legacy(ClipboardPayload::Files {
            files: vec![fluxdesk_proto::ClipboardFileEntry {
                file_name: "bulk.bin".to_string(),
                bytes: bulk_bytes.clone(),
                sha256: "deadbeef".to_string(),
            }],
            sha256: "batch-sha".to_string(),
            origin_device_id: "mac".to_string(),
        }))
        .unwrap();

    let received = tokio::time::timeout(Duration::from_secs(3), rig.host_sess.recv_control())
        .await
        .expect("dedicated clipboard channel delivery")
        .expect("decode ClipboardUpdate");
    match received {
        ControlMessage::ClipboardUpdate {
            session_id,
            payload: ClipboardPayload::Files { files, .. },
        } => {
            assert_eq!(session_id, "sess-dedicated-clip");
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].file_name, "bulk.bin");
            assert_eq!(files[0].bytes.len(), bulk_bytes.len());
        }
        other => panic!("expected ClipboardUpdate::Files on dedicated channel, got {other:?}"),
    }

    bridge.abort();
    let _ = bridge.await;
}

#[tokio::test]
async fn dedicated_clipboard_channel_queues_until_attach_and_keeps_latest() {
    let mut rig = setup_quic_rig().await;
    let (clip_tx, clip_rx) = mpsc::unbounded_channel();
    let (chan_tx, chan_rx) = mpsc::unbounded_channel();
    let sink = ClipboardSink::with_enabled(Arc::new(AtomicBool::new(false)));

    let bridge = spawn_dedicated_clipboard_channel_bridge(
        "sess-late-attach-clip".to_string(),
        clip_rx,
        sink,
        Some(chan_rx),
        "test-late-attach",
    );

    // Send two items before the dedicated channel attaches; only the latest should drain on attach.
    clip_tx
        .send(ClipboardOutbound::Legacy(ClipboardPayload::Text {
            content: "stale".to_string(),
            sha256: "sha1".to_string(),
            origin_device_id: "mac".to_string(),
        }))
        .unwrap();
    clip_tx
        .send(ClipboardOutbound::Legacy(ClipboardPayload::Text {
            content: "latest".to_string(),
            sha256: "sha2".to_string(),
            origin_device_id: "mac".to_string(),
        }))
        .unwrap();

    tokio::time::sleep(Duration::from_millis(50)).await;
    chan_tx.send(rig.client_sess).unwrap();

    let received = tokio::time::timeout(Duration::from_secs(3), rig.host_sess.recv_control())
        .await
        .expect("late-attached dedicated channel delivery")
        .expect("decode ClipboardUpdate");
    assert!(matches!(
        received,
        ControlMessage::ClipboardUpdate {
            payload: ClipboardPayload::Text { ref content, .. },
            ..
        } if content == "latest"
    ));

    bridge.abort();
    let _ = bridge.await;
}

#[test]
fn mouse_abs_reorder_filter_drops_stale_and_handles_wrap_and_idle_reset() {
    let t0 = Instant::now();
    let mut f = MouseAbsReorderFilter::default();

    assert!(f.accept(1, 1_000, t0));
    assert!(f.accept(1, 4_000, t0 + Duration::from_millis(3)));
    // Out-of-order stale packet dropped.
    assert!(!f.accept(1, 2_500, t0 + Duration::from_millis(4)));
    // Same timestamp allowed.
    assert!(f.accept(1, 4_000, t0 + Duration::from_millis(5)));
    // Idle reset (> 2s) accepts any new timestamp.
    assert!(f.accept(1, 5, t0 + Duration::from_secs(3)));
    // Epoch change resets filter.
    assert!(f.accept(2, 1, t0 + Duration::from_secs(3) + Duration::from_millis(5)));
    // Legacy zero timestamp always passes without corrupting state.
    assert!(f.accept(2, 0, t0 + Duration::from_secs(3) + Duration::from_millis(6)));

    // u32 wraparound across 0 boundary.
    let mut f_wrap = MouseAbsReorderFilter::default();
    assert!(f_wrap.accept(1, u32::MAX - 10, t0));
    assert!(f_wrap.accept(1, 20, t0 + Duration::from_millis(3)));
    assert!(!f_wrap.accept(1, u32::MAX - 5, t0 + Duration::from_millis(4)));
}

fn ok_mock_decoder_factory() -> DecoderFactory {
    let lifecycle = Arc::new(Mutex::new(Vec::new()));
    Arc::new(move |cfg| {
        Ok(Box::new(MockDecoder {
            id: 1,
            backend: cfg.backend,
            codec: cfg.codec,
            behavior: MockDecBehavior::OkFrame,
            lifecycle: Arc::clone(&lifecycle),
        }))
    })
}

#[tokio::test]
async fn client_pipeline_exits_with_peer_ended_on_host_end_stream() {
    let mut rig = setup_quic_rig().await;
    let tier0 = tier_profile(
        0,
        VideoCodec::H264,
        MediaBackend::FfmpegOpenH264,
        MediaBackend::FfmpegSw,
    );
    let (_in_tx, in_rx) = mpsc::unbounded_channel();
    let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
    let ended = Arc::new(AtomicBool::new(false));
    let preempted = Arc::new(AtomicBool::new(false));
    let exit_reason = Arc::new(AtomicU8::new(StreamExitReason::Running.as_u8()));
    let (ui_tx, _ui_rx) =
        watch::channel(StreamUiState::initial(StreamPhase::Negotiating, 1, 1, &tier0));
    let mut params = ClientPipelineParams::new(
        tier0,
        1,
        1,
        RouteKind::LanDirect,
        "sess-peer-ended".to_string(),
        Arc::new(|_| Ok(())),
        Arc::new(|_| {}),
        Arc::new(Mutex::new(LiveStreamHudStats::default())),
        Arc::new(AtomicBool::new(false)),
        Arc::clone(&ended),
        Arc::clone(&preempted),
        ui_tx,
    );
    params.exit_reason = Arc::clone(&exit_reason);
    params.decoder_factory = ok_mock_decoder_factory();

    let task = spawn_client_media_pipeline(
        rig.client_sess,
        rig.client_media,
        params,
        in_rx,
        cmd_rx,
        clip_rx,
    );

    rig.host_sess
        .send_control(&ControlMessage::EndStream {
            session_id: "sess-peer-ended".to_string(),
        })
        .await
        .expect("host send EndStream");

    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("client pipeline exits promptly on host EndStream")
        .expect("client task join");
    assert!(ended.load(Ordering::Relaxed));
    assert_eq!(
        StreamExitReason::from_u8(exit_reason.load(Ordering::Acquire)),
        StreamExitReason::PeerEnded
    );
}

#[tokio::test]
async fn client_pipeline_sends_heartbeat_ping_and_detects_heartbeat_timeout() {
    let mut rig = setup_quic_rig().await;
    let tier0 = tier_profile(
        0,
        VideoCodec::H264,
        MediaBackend::FfmpegOpenH264,
        MediaBackend::FfmpegSw,
    );
    let (_in_tx, in_rx) = mpsc::unbounded_channel();
    let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
    let ended = Arc::new(AtomicBool::new(false));
    let preempted = Arc::new(AtomicBool::new(false));
    let exit_reason = Arc::new(AtomicU8::new(StreamExitReason::Running.as_u8()));
    let (ui_tx, ui_rx) =
        watch::channel(StreamUiState::initial(StreamPhase::Negotiating, 1, 1, &tier0));
    let mut params = ClientPipelineParams::new(
        tier0,
        1,
        1,
        RouteKind::LanDirect,
        "sess-hb-timeout".to_string(),
        Arc::new(|_| Ok(())),
        Arc::new(|_| {}),
        Arc::new(Mutex::new(LiveStreamHudStats::default())),
        Arc::new(AtomicBool::new(false)),
        Arc::clone(&ended),
        Arc::clone(&preempted),
        ui_tx,
    );
    params.exit_reason = Arc::clone(&exit_reason);
    params.decoder_factory = ok_mock_decoder_factory();
    params.heartbeat_interval = Duration::from_millis(80);
    params.heartbeat_timeout = Duration::from_millis(260);
    params.first_frame_timeout = Duration::from_secs(5);

    let task = spawn_client_media_pipeline(
        rig.client_sess,
        rig.client_media,
        params,
        in_rx,
        cmd_rx,
        clip_rx,
    );

    let mut saw_ping = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(400), rig.host_sess.recv_control())
            .await
        {
            Ok(Ok(ControlMessage::Ping { nonce, .. })) if nonce >= 1 => {
                saw_ping = true;
                break;
            }
            Ok(Ok(_)) => continue,
            _ => break,
        }
    }
    assert!(saw_ping, "client must emit ControlMessage::Ping at heartbeat_interval");

    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("client pipeline must exit on heartbeat timeout")
        .expect("client task join");
    assert!(ended.load(Ordering::Relaxed));
    assert_eq!(
        StreamExitReason::from_u8(exit_reason.load(Ordering::Acquire)),
        StreamExitReason::NetworkLost
    );
    assert_eq!(ui_rx.borrow().phase, StreamPhase::Reconnecting);
}

#[tokio::test]
async fn client_pipeline_exits_with_network_lost_when_control_tcp_drops() {
    let rig = setup_quic_rig().await;
    let tier0 = tier_profile(
        0,
        VideoCodec::H264,
        MediaBackend::FfmpegOpenH264,
        MediaBackend::FfmpegSw,
    );
    let (_in_tx, in_rx) = mpsc::unbounded_channel();
    let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
    let ended = Arc::new(AtomicBool::new(false));
    let preempted = Arc::new(AtomicBool::new(false));
    let exit_reason = Arc::new(AtomicU8::new(StreamExitReason::Running.as_u8()));
    let (ui_tx, ui_rx) =
        watch::channel(StreamUiState::initial(StreamPhase::Negotiating, 1, 1, &tier0));
    let mut params = ClientPipelineParams::new(
        tier0,
        1,
        1,
        RouteKind::LanDirect,
        "sess-tcp-drop".to_string(),
        Arc::new(|_| Ok(())),
        Arc::new(|_| {}),
        Arc::new(Mutex::new(LiveStreamHudStats::default())),
        Arc::new(AtomicBool::new(false)),
        Arc::clone(&ended),
        Arc::clone(&preempted),
        ui_tx,
    );
    params.exit_reason = Arc::clone(&exit_reason);
    params.decoder_factory = ok_mock_decoder_factory();

    let task = spawn_client_media_pipeline(
        rig.client_sess,
        rig.client_media,
        params,
        in_rx,
        cmd_rx,
        clip_rx,
    );

    drop(rig.host_sess);

    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("client pipeline must exit when control TCP drops")
        .expect("client task join");
    assert!(ended.load(Ordering::Relaxed));
    assert_eq!(
        StreamExitReason::from_u8(exit_reason.load(Ordering::Acquire)),
        StreamExitReason::NetworkLost
    );
    assert_eq!(ui_rx.borrow().phase, StreamPhase::Reconnecting);
}

#[tokio::test]
async fn client_pipeline_replies_pong_to_host_ping() {
    let mut rig = setup_quic_rig().await;
    let tier0 = tier_profile(
        0,
        VideoCodec::H264,
        MediaBackend::FfmpegOpenH264,
        MediaBackend::FfmpegSw,
    );
    let (_in_tx, in_rx) = mpsc::unbounded_channel();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
    let ended = Arc::new(AtomicBool::new(false));
    let preempted = Arc::new(AtomicBool::new(false));
    let (ui_tx, _ui_rx) =
        watch::channel(StreamUiState::initial(StreamPhase::Negotiating, 1, 1, &tier0));
    let mut params = ClientPipelineParams::new(
        tier0,
        1,
        1,
        RouteKind::LanDirect,
        "sess-pong".to_string(),
        Arc::new(|_| Ok(())),
        Arc::new(|_| {}),
        Arc::new(Mutex::new(LiveStreamHudStats::default())),
        Arc::new(AtomicBool::new(false)),
        Arc::clone(&ended),
        Arc::clone(&preempted),
        ui_tx,
    );
    params.decoder_factory = ok_mock_decoder_factory();

    let task = spawn_client_media_pipeline(
        rig.client_sess,
        rig.client_media,
        params,
        in_rx,
        cmd_rx,
        clip_rx,
    );

    rig.host_sess
        .send_control(&ControlMessage::Ping {
            nonce: 42,
            sent_at_ms: 1234,
        })
        .await
        .expect("host send Ping");

    let mut got_pong = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(500), rig.host_sess.recv_control())
            .await
        {
            Ok(Ok(ControlMessage::Pong {
                nonce: 42,
                sent_at_ms: 1234,
            })) => {
                got_pong = true;
                break;
            }
            Ok(Ok(_)) => continue,
            _ => break,
        }
    }
    assert!(got_pong, "client must reply Pong with matching nonce and sent_at_ms");

    let _ = cmd_tx.send(ControlMessage::EndStream {
        session_id: "sess-pong".to_string(),
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
}

#[test]
fn mouse_wheel_dedup_filter_allows_reordered_unique_and_drops_duplicates() {
    let t0 = Instant::now();
    let mut f = MouseWheelDedupFilter::default();

    assert!(f.accept(1, 10, t0));
    assert!(f.accept(1, 12, t0 + Duration::from_millis(5)));
    // Reordered unique seq 11 still accepted (additive wheel delta).
    assert!(f.accept(1, 11, t0 + Duration::from_millis(8)));
    // Exact duplicates dropped.
    assert!(!f.accept(1, 11, t0 + Duration::from_millis(9)));
    assert!(!f.accept(1, 12, t0 + Duration::from_millis(10)));
    // Epoch switch resets sequence window.
    assert!(f.accept(2, 10, t0 + Duration::from_millis(12)));
    // Idle > 2s resets window.
    assert!(f.accept(2, 10, t0 + Duration::from_secs(3)));
}

#[test]
fn client_heartbeat_probes_tcp_when_udp_alive_and_times_out_when_both_silent() {
    let timeout = Duration::from_secs(16);

    // Healthy when recent activity on both channels.
    assert_eq!(
        evaluate_client_heartbeat(
            StreamPhase::Streaming,
            Duration::from_secs(0),
            Duration::from_secs(4),
            true,
            timeout,
        ),
        HeartbeatAction::Healthy
    );

    // Live UDP streaming with stalled TCP triggers proactive ProbeControl instead of killing at 16s.
    assert_eq!(
        evaluate_client_heartbeat(
            StreamPhase::Streaming,
            Duration::from_secs(0),
            Duration::from_secs(9),
            true,
            timeout,
        ),
        HeartbeatAction::ProbeControl
    );
    assert_eq!(
        evaluate_client_heartbeat(
            StreamPhase::Streaming,
            Duration::from_secs(0),
            Duration::from_secs(20),
            true,
            timeout,
        ),
        HeartbeatAction::ProbeControl
    );

    // Extended 2x ctrl_silence (32s) still times out cleanly even if UDP keeps arriving.
    assert_eq!(
        evaluate_client_heartbeat(
            StreamPhase::Streaming,
            Duration::from_secs(0),
            Duration::from_secs(32),
            true,
            timeout,
        ),
        HeartbeatAction::TimedOut
    );

    // Both channels silent times out promptly at 1x heartbeat_timeout.
    assert_eq!(
        evaluate_client_heartbeat(
            StreamPhase::Streaming,
            Duration::from_secs(16),
            Duration::from_secs(16),
            false,
            timeout,
        ),
        HeartbeatAction::TimedOut
    );
}

#[test]
fn host_abr_direct_p2p_lifts_ceiling_above_12ms_and_conserves_fec_wire_budget() {
    let mut p4k = tier_profile(
        0,
        VideoCodec::Hevc,
        MediaBackend::FfmpegNvenc,
        MediaBackend::FfmpegD3d11va,
    );
    p4k.capture_width = 3840;
    p4k.capture_height = 2160;
    p4k.encode_width = 3840;
    p4k.encode_height = 2160;
    p4k.fps = 60;
    p4k.bitrate_kbps = 12_000;

    let t0 = Instant::now();
    let mut abr = HostAbrState::new(&p4k, RouteKind::EasyTierP2p, t0);
    let _ = abr.on_direct_udp_promoted(false, 12_000, t0);
    assert_eq!(abr.abr.max_bitrate_kbps(), 12_000);

    // Warmup + sustained clean 14.5ms RTT (above old 12ms gate) for >= 3s unlocks 28 Mbps 4K ceiling.
    let mut t = t0 + Duration::from_secs(4);
    let _ = abr.on_feedback_with_rtt(0.0, 0, 8_000, 14.5, false, t);
    assert_eq!(abr.abr.max_bitrate_kbps(), 12_000);
    for _ in 0..16 {
        t += Duration::from_millis(250);
        let _ = abr.on_feedback_with_rtt(0.0, 0, 8_000, 14.5, false, t);
    }
    assert_eq!(abr.abr.max_bitrate_kbps(), 28_000);

    // Under sustained 15% WAN loss, video encoder budget shrinks to reserve FEC parity headroom.
    let enc_clean = abr.encoder_bitrate_for_wire_budget(16_000, true, 14.5);
    assert!(enc_clean <= 15_200 && enc_clean >= 14_900, "got {enc_clean}");
    for _ in 0..6 {
        t += Duration::from_millis(200);
        let _ = abr.on_feedback_with_rtt(15.0, 0, 8_000, 14.5, false, t);
    }
    let enc_lossy = abr.encoder_bitrate_for_wire_budget(10_000, true, 14.5);
    assert!(
        enc_lossy <= 7_200 && enc_lossy >= 6_500,
        "expected FEC-conserved encoder bitrate ~6.9 Mbps for 10 Mbps wire at 15% loss, got {enc_lossy}"
    );
}

#[test]
fn stage_c_decode_overload_downscales_4k_to_2k_and_sharp_mode_restores_native() {
    use fluxdesk_proto::StreamQualityMode;

    let mut p4k = tier_profile(
        0,
        VideoCodec::Hevc,
        MediaBackend::FfmpegNvenc,
        MediaBackend::FfmpegSw,
    );
    p4k.capture_width = 3840;
    p4k.capture_height = 2160;
    p4k.encode_width = 3840;
    p4k.encode_height = 2160;
    p4k.fps = 60;
    p4k.bitrate_kbps = 20_000;

    let t0 = Instant::now();
    let mut abr = HostAbrState::new(&p4k, RouteKind::LanDirect, t0);
    assert_eq!(abr.active_scale_pct(), 100);

    // Even on clean 0% loss LAN, sustained 45ms client SW decode (> 12ms budget at 60fps)
    // must trigger a smooth step-down from 4K -> 2K within ~1.6s.
    let mut t = t0 + Duration::from_secs(5);
    let mut scaled = None;
    for _ in 0..10 {
        t += Duration::from_millis(250);
        if let Some(HostAbrAction::Resolution { width, height, .. }) =
            abr.on_feedback_with_telemetry(0.0, 0, 14_000, 2.0, 45_000, 600, false, t)
        {
            scaled = Some((width, height));
            break;
        }
    }
    assert_eq!(scaled, Some((2560, 1440)));
    assert_eq!(abr.active_scale_pct(), 67);

    // Switching to Sharp mode immediately restores native 4K resolution and blocks downscale.
    let restore = abr.set_quality_mode(StreamQualityMode::Sharp, t + Duration::from_secs(1));
    assert!(matches!(
        restore,
        Some(HostAbrAction::Resolution {
            width: 3840,
            height: 2160,
            ..
        })
    ));
    assert_eq!(abr.active_scale_pct(), 100);
    for _ in 0..12 {
        t += Duration::from_millis(300);
        assert!(!matches!(
            abr.on_feedback_with_telemetry(0.0, 0, 14_000, 2.0, 45_000, 600, false, t),
            Some(HostAbrAction::Resolution { .. })
        ));
    }
}

#[test]
fn stage_c_auto_downscaled_resolution_recovers_once_decode_and_network_clear() {
    let mut p4k = tier_profile(
        0,
        VideoCodec::Hevc,
        MediaBackend::FfmpegNvenc,
        MediaBackend::FfmpegD3d11va,
    );
    p4k.capture_width = 3840;
    p4k.capture_height = 2160;
    p4k.encode_width = 3840;
    p4k.encode_height = 2160;
    p4k.fps = 60;
    p4k.bitrate_kbps = 16_000;

    let t0 = Instant::now();
    let mut abr = HostAbrState::new(&p4k, RouteKind::DirectUdpP2p, t0);
    let mut t = t0 + Duration::from_secs(5);

    // Trigger 4K -> 2K downscale via sustained 24ms client decode pressure.
    let mut stepped_down = false;
    for _ in 0..10 {
        t += Duration::from_millis(250);
        if matches!(
            abr.on_feedback_with_telemetry(0.0, 0, 12_000, 14.0, 24_000, 500, false, t),
            Some(HostAbrAction::Resolution {
                width: 2560,
                height: 1440,
                ..
            })
        ) {
            stepped_down = true;
            break;
        }
    }
    assert!(stepped_down);

    // Once decode drops to 1.2ms on a clean 16 Mbps link for >= 8s, resolution recovers to 4K.
    let mut recovered = false;
    for _ in 0..45 {
        t += Duration::from_millis(250);
        if matches!(
            abr.on_feedback_with_telemetry(0.0, 0, 14_000, 14.0, 1_200, 500, false, t),
            Some(HostAbrAction::Resolution {
                width: 3840,
                height: 2160,
                ..
            })
        ) {
            recovered = true;
            break;
        }
    }
    assert!(recovered, "expected clean low-decode feedback to recover 2K -> 4K");
    assert_eq!(abr.active_scale_pct(), 100);
}

#[test]
fn host_abr_fast_upward_recovery_and_fiber_p2p_ceiling_keep_smooth_native_resolution() {
    use fluxdesk_proto::StreamQualityMode;

    // Fast upward encoder recovery (>= +25% after 1s) prevents encoder starvation after dips.
    assert!(should_apply_encoder_rate_update(
        12_000,
        15_500,
        Duration::from_secs(1)
    ));
    assert!(!should_apply_encoder_rate_update(
        12_000,
        14_000,
        Duration::from_secs(1)
    ));

    let mut p2k = tier_profile(
        0,
        VideoCodec::Hevc,
        MediaBackend::FfmpegNvenc,
        MediaBackend::FfmpegD3d11va,
    );
    p2k.capture_width = 2560;
    p2k.capture_height = 1440;
    p2k.encode_width = 2560;
    p2k.encode_height = 1440;
    p2k.fps = 60;
    p2k.bitrate_kbps = 16_000;

    let t0 = Instant::now();
    let mut abr = HostAbrState::new(&p2k, RouteKind::EasyTierP2p, t0);
    let _ = abr.on_direct_udp_promoted(false, 16_000, t0);
    assert!(abr.set_quality_mode(StreamQualityMode::Smooth, t0).is_none());
    assert_eq!(abr.quality_mode(), StreamQualityMode::Smooth);

    // After >= 3s clean 12ms direct P2P -> 2K ceiling lifts to 26 Mbps while staying native 1440p.
    let mut t = t0 + Duration::from_secs(4);
    for _ in 0..16 {
        t += Duration::from_millis(250);
        let act = abr.on_feedback_with_telemetry(0.0, 0, 12_000, 12.0, 400, 300, false, t);
        assert!(
            !matches!(act, Some(HostAbrAction::Resolution { .. })),
            "Smooth mode must keep native resolution on healthy hardware and network"
        );
    }
    assert_eq!(abr.abr.max_bitrate_kbps(), 26_000);
    assert_eq!(abr.active_scale_pct(), 100);

    // Sustained >= 8s clean low-RTT fiber P2P unlocks 30 Mbps ceiling for 2K.
    for _ in 0..24 {
        t += Duration::from_millis(250);
        let _ = abr.on_feedback_with_telemetry(0.0, 0, 18_000, 12.0, 400, 300, false, t);
    }
    assert_eq!(abr.abr.max_bitrate_kbps(), 30_000);
    assert_eq!(abr.active_scale_pct(), 100);
}

#[test]
fn host_abr_learns_isp_policer_wall_from_tx_rate_and_blocks_blind_idle_probing() {
    let mut p2k = tier_profile(
        0,
        VideoCodec::Hevc,
        MediaBackend::FfmpegNvenc,
        MediaBackend::FfmpegD3d11va,
    );
    p2k.capture_width = 2560;
    p2k.capture_height = 1440;
    p2k.encode_width = 2560;
    p2k.encode_height = 1440;
    p2k.fps = 60;
    p2k.bitrate_kbps = 30_000;

    let t0 = Instant::now();
    let mut abr = HostAbrState::new(&p2k, RouteKind::DirectUdpP2p, t0);
    let _ = abr.on_direct_udp_promoted(false, 16_000, t0);

    // On idle WAN desktop (350 kbps actual), ABR must not blindly pre-inflate past 16 Mbps.
    let mut t = t0 + Duration::from_secs(4);
    abr.note_tx_bitrate_kbps(350);
    for _ in 0..20 {
        t += Duration::from_millis(500);
        let _ = abr.on_feedback_with_rtt(0.0, 0, 350, 13.5, false, t);
    }
    assert_eq!(
        abr.last_decision.bitrate_kbps, 16_000,
        "idle WAN traffic must not pre-inflate bitrate past 16 Mbps"
    );

    // Active scrolling saturating >= 65% of current wire ramps smoothly upward.
    for _ in 0..10 {
        t += Duration::from_millis(700);
        let tx = (abr.last_decision.bitrate_kbps * 80) / 100;
        abr.note_tx_bitrate_kbps(tx);
        let _ = abr.on_feedback_with_rtt(0.0, 0, tx, 13.5, false, t);
    }
    assert!(
        abr.last_decision.bitrate_kbps >= 22_000,
        "saturated clean WAN traffic should climb above 22 Mbps, got {}",
        abr.last_decision.bitrate_kbps
    );

    // Sudden 82% ISP upload policer blackhole at 19.8 Mbps tx (client delivered collapses to 3.5 Mbps)
    // must immediately anchor soft_ceiling near 19.8 * 0.85 (~16.8 Mbps) on tick 1.
    t += Duration::from_millis(200);
    abr.note_tx_bitrate_kbps(19_800);
    let act = abr.on_feedback_with_rtt(82.8, 0, 3_500, 14.0, false, t);
    match act {
        Some(HostAbrAction::Rate { bitrate_kbps, .. }) => {
            assert!(
                bitrate_kbps <= 17_200 && bitrate_kbps >= 15_500,
                "expected immediate backoff below 20 Mbps policer (~16.8 Mbps), got {bitrate_kbps}"
            );
        }
        other => panic!("expected immediate policer backoff action, got {other:?}"),
    }
    let learned_ceiling = abr
        .abr
        .soft_ceiling_kbps()
        .expect("ISP policer blackhole must anchor soft_ceiling_kbps");
    assert!(learned_ceiling <= 17_200, "got ceiling {learned_ceiling}");

    // Subsequent text-page scrolling (8 Mbps, well below 78% of ceiling) with 0% loss for 20s
    // must NOT blindly probe above the learned policer ceiling.
    abr.note_tx_bitrate_kbps(8_000);
    for _ in 0..40 {
        t += Duration::from_millis(500);
        let _ = abr.on_feedback_with_rtt(0.0, 0, 8_000, 13.5, false, t);
    }
    assert!(
        abr.last_decision.bitrate_kbps <= learned_ceiling,
        "low-entropy text scrolling must not blindly probe above learned ceiling {learned_ceiling}, got {}",
        abr.last_decision.bitrate_kbps
    );
}

#[test]
fn congestion_feedback_deduper_delivers_tcp_when_udp_dropped_without_double_counting() {
    let mut dedup = CongestionFeedbackDeduper::default();

    // Healthy UDP tick at t=200ms suppresses matching healthy TCP tick (< 1000ms UDP silence).
    assert!(dedup.accept_udp(200, 0, 0, 12_000));
    assert!(!dedup.accept_tcp(220, 0, 0, 12_000));

    // At t=400ms a 41.27% loss burst drops the UDP TWCC packet itself; TCP must pass through
    // immediately even though healthy UDP arrived only 220ms earlier.
    assert!(dedup.accept_tcp(420, 4_127, 0, 8_400));

    // If a delayed UDP copy of that same TCP-delivered tick arrives 40ms later, deduplicate it.
    assert!(!dedup.accept_udp(460, 4_127, 0, 8_400));

    // Normal congested tick where UDP arrives first and TCP arrives 350ms late: deduplicate TCP.
    assert!(dedup.accept_udp(600, 1_850, 4_200, 11_200));
    assert!(!dedup.accept_tcp(950, 1_850, 4_200, 11_200));

    // Two consecutive identical 100%-loss blackhole ticks on UDP are each forwarded once,
    // and both matching TCP copies are consumed cleanly without double-counting.
    assert!(dedup.accept_udp(1_000, 10_000, 0, 0));
    assert!(dedup.accept_udp(1_200, 10_000, 0, 0));
    assert!(!dedup.accept_tcp(1_050, 10_000, 0, 0));
    assert!(!dedup.accept_tcp(1_250, 10_000, 0, 0));

    // If UDP goes completely silent >= 1000ms, healthy TCP fallback activates again.
    assert!(dedup.accept_tcp(2_250, 0, 0, 10_000));
}

#[test]
fn host_abr_preserves_learned_ceiling_across_max_cap_lift_and_gates_probe_on_sustained_load() {
    let mut p2k = tier_profile(
        0,
        VideoCodec::Hevc,
        MediaBackend::FfmpegNvenc,
        MediaBackend::FfmpegD3d11va,
    );
    p2k.capture_width = 2560;
    p2k.capture_height = 1440;
    p2k.encode_width = 2560;
    p2k.encode_height = 1440;
    p2k.fps = 60;
    p2k.bitrate_kbps = 20_000;

    let t0 = Instant::now();
    let mut abr = HostAbrState::new(&p2k, RouteKind::EasyTierP2p, t0);
    let _ = abr.on_direct_udp_promoted(false, 20_000, t0);

    // Reach the 3s direct P2P tier (26 Mbps max_bitrate_kbps).
    let mut t = t0 + Duration::from_secs(4);
    for _ in 0..16 {
        t += Duration::from_millis(250);
        let _ = abr.on_feedback_with_rtt(0.0, 0, 8_000, 12.0, false, t);
    }
    assert_eq!(abr.abr.max_bitrate_kbps(), 26_000);

    // Hit a 20 Mbps ISP policer wall -> anchors soft_ceiling around 16.8 Mbps.
    t += Duration::from_millis(200);
    abr.note_tx_bitrate_kbps(19_800);
    let _ = abr.on_feedback_with_rtt(41.0, 0, 6_000, 12.5, false, t);
    let learned_ceiling = abr
        .abr
        .soft_ceiling_kbps()
        .expect("policer hit must anchor soft_ceiling");
    assert!(learned_ceiling <= 17_200, "got {learned_ceiling}");

    // Sit idle cleanly for 10s so the 8s ultra-clean direct P2P cap raises max_bitrate_kbps
    // from 26 -> 30 Mbps. The already-learned soft_ceiling must NOT be wiped!
    abr.note_tx_bitrate_kbps(300);
    abr.note_sustained_tx_bitrate_kbps(300);
    for _ in 0..40 {
        t += Duration::from_millis(250);
        let _ = abr.on_feedback_with_rtt(0.0, 0, 300, 12.0, false, t);
    }
    assert_eq!(abr.abr.max_bitrate_kbps(), 30_000);
    assert_eq!(
        abr.abr.soft_ceiling_kbps(),
        Some(learned_ceiling),
        "raising theoretical max_bitrate_kbps must preserve learned soft_ceiling"
    );

    // A single 200ms burst spike must NOT probe above learned_ceiling when sustained load is low.
    t += Duration::from_secs(1);
    abr.note_tx_bitrate_kbps(19_000);
    abr.note_sustained_tx_bitrate_kbps(4_000);
    let _ = abr.on_feedback_with_rtt(0.0, 0, 19_000, 12.0, false, t);
    assert!(
        abr.last_decision.bitrate_kbps <= learned_ceiling,
        "200ms micro-spike must not probe above learned ceiling {learned_ceiling}, got {}",
        abr.last_decision.bitrate_kbps
    );

    // Sustained 1s heavy load saturating >= 62% of ceiling DOES allow clean upward probing.
    abr.note_sustained_tx_bitrate_kbps(15_500);
    for _ in 0..5 {
        t += Duration::from_millis(250);
        let _ = abr.on_feedback_with_rtt(0.0, 0, 15_500, 12.0, false, t);
    }
    assert!(
        abr.last_decision.bitrate_kbps > learned_ceiling,
        "sustained 1s saturation should probe above ceiling {learned_ceiling}, got {}",
        abr.last_decision.bitrate_kbps
    );
}

#[test]
fn host_abr_sustained_62pct_load_escapes_low_ceiling_while_light_text_stays_capped() {
    let mut p4k = tier_profile(
        0,
        VideoCodec::Hevc,
        MediaBackend::MacosVt,
        MediaBackend::FfmpegD3d11va,
    );
    p4k.capture_width = 3840;
    p4k.capture_height = 2160;
    p4k.encode_width = 3840;
    p4k.encode_height = 2160;
    p4k.fps = 60;
    p4k.bitrate_kbps = 26_000;

    let t0 = Instant::now();
    let mut abr = HostAbrState::new(&p4k, RouteKind::DirectUdpP2p, t0);
    let _ = abr.on_direct_udp_promoted(false, 16_000, t0);

    // Anchor a low ~8.5 Mbps post-congestion soft ceiling (simulating a dip during 4K scroll).
    let mut t = t0 + Duration::from_secs(4);
    abr.note_tx_bitrate_kbps(10_000);
    abr.note_sustained_tx_bitrate_kbps(10_000);
    let _ = abr.on_feedback_with_rtt(35.0, 0, 4_000, 14.0, false, t);
    let low_ceiling = abr
        .abr
        .soft_ceiling_kbps()
        .expect("congestion burst must anchor low ceiling");
    assert!(low_ceiling <= 8_800, "got {low_ceiling}");

    // Light text (~48% of ceiling) must NOT blindly probe upward even after 10s.
    let light_kbps = (low_ceiling * 48) / 100;
    abr.note_tx_bitrate_kbps(light_kbps);
    abr.note_sustained_tx_bitrate_kbps(light_kbps);
    for _ in 0..20 {
        t += Duration::from_millis(500);
        let _ = abr.on_feedback_with_rtt(0.0, 0, light_kbps, 14.0, false, t);
    }
    assert_eq!(
        abr.last_decision.bitrate_kbps, low_ceiling,
        "48% light load must remain capped at {low_ceiling}"
    );

    // Active 4K scroll under pacer backpressure (~66% of low ceiling) DOES escape starvation.
    let active_kbps = (low_ceiling * 66) / 100;
    abr.note_tx_bitrate_kbps(active_kbps);
    abr.note_sustained_tx_bitrate_kbps(active_kbps);
    for _ in 0..4 {
        t += Duration::from_millis(500);
        let _ = abr.on_feedback_with_rtt(0.0, 0, active_kbps, 14.0, false, t);
    }
    assert!(
        abr.last_decision.bitrate_kbps > low_ceiling,
        "66% sustained load must escape low ceiling {low_ceiling}, got {}",
        abr.last_decision.bitrate_kbps
    );
}

#[test]
fn wan_recovery_idr_bitrate_caps_normal_and_severe_wan_plis() {
    // Normal mid-stream WAN PLI (0% live loss, single PLI): 2/3 of target clamped to [4000, 8000].
    assert_eq!(wan_recovery_idr_bitrate_kbps(18_000, 0, 1), 8_000);
    assert_eq!(wan_recovery_idr_bitrate_kbps(9_000, 0, 1), 6_000);
    assert_eq!(wan_recovery_idr_bitrate_kbps(5_000, 0, 1), 4_000);
    assert_eq!(wan_recovery_idr_bitrate_kbps(3_000, 0, 1), 3_000);

    // Severe recovery (>= 8% live loss or >= 2 PLIs in 2s window): 1/2 clamped to [2500, 6000].
    assert_eq!(wan_recovery_idr_bitrate_kbps(18_000, 1_200, 1), 6_000);
    assert_eq!(wan_recovery_idr_bitrate_kbps(18_000, 0, 2), 6_000);
    assert_eq!(wan_recovery_idr_bitrate_kbps(9_000, 900, 1), 4_500);
    assert_eq!(wan_recovery_idr_bitrate_kbps(2_000, 1_500, 3), 2_000);
}

#[test]
fn client_decode_empty_output_watchdog_flushes_requests_idr_and_falls_back() {
    let lifecycle = Arc::new(Mutex::new(Vec::new()));
    let lifecycle_dec = Arc::clone(&lifecycle);
    let factory: DecoderFactory = Arc::new(move |cfg| {
        Ok(Box::new(MockDecoder {
            id: 7,
            backend: cfg.backend,
            codec: cfg.codec,
            behavior: MockDecBehavior::EmptyOutput,
            lifecycle: Arc::clone(&lifecycle_dec),
        }))
    });

    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let worker = spawn_client_decode_worker(
        RouteKind::DirectUdpP2p,
        Arc::new(AtomicU32::new(14_000)),
        Arc::new(AtomicU32::new(0)),
        Arc::new(Mutex::new(LiveStreamHudStats::default())),
        Arc::new(|_| Ok(())),
        factory,
        cmd_rx,
        ev_tx,
    );

    let profile = tier_profile(
        0,
        VideoCodec::Hevc,
        MediaBackend::MacosVt,
        MediaBackend::FfmpegD3d11va,
    );
    cmd_tx
        .send(ClientDecodeCmd::Reconfig { epoch: 1, profile })
        .unwrap();
    let init_ev = ev_rx.blocking_recv().expect("DecoderInitialized");
    assert!(matches!(
        init_ev,
        ClientDecodeEvent::DecoderInitialized {
            epoch: 1,
            tier_index: 0,
            result: Ok(()),
        }
    ));

    // Helper: feed 1 IDR + 7 sequential P-frames (8 consecutive Ok(None) frames).
    let mut next_fid = 1u32;
    let mut send_empty_cycle = |cmd_tx: &std::sync::mpsc::Sender<ClientDecodeCmd>| {
        for i in 0..8u32 {
            let fid = next_fid;
            next_fid += 1;
            cmd_tx
                .send(ClientDecodeCmd::Frame {
                    epoch: 1,
                    frame_id: fid,
                    is_keyframe: i == 0,
                    capture_ts_us: fid * 16_000,
                    data: vec![0x00, 0x00, 0x00, 0x01, if i == 0 { 0x65 } else { 0x41 }],
                })
                .unwrap();
        }
    };

    // Cycle 1 & 2: flush + RequestKeyFrame.
    send_empty_cycle(&cmd_tx);
    assert!(matches!(
        ev_rx.blocking_recv().expect("1st RequestKeyFrame"),
        ClientDecodeEvent::RequestKeyFrame { epoch: 1 }
    ));

    send_empty_cycle(&cmd_tx);
    assert!(matches!(
        ev_rx.blocking_recv().expect("2nd RequestKeyFrame"),
        ClientDecodeEvent::RequestKeyFrame { epoch: 1 }
    ));

    // Cycle 3: escalates to FallbackTriggered so client never freezes permanently.
    send_empty_cycle(&cmd_tx);
    assert!(matches!(
        ev_rx.blocking_recv().expect("FallbackTriggered"),
        ClientDecodeEvent::FallbackTriggered {
            epoch: 1,
            failed_tier: 0,
            reason: FallbackReason::ConsecutiveDecodeErrors { count: 3, .. },
        }
    ));

    drop(cmd_tx);
    worker.join().unwrap();

    let events = lifecycle.lock().unwrap().clone();
    let flush_count = events.iter().filter(|e| e.as_str() == "flush:7").count();
    assert_eq!(flush_count, 3, "expected 3 decoder flushes, got {events:?}");
}

#[test]
fn host_abr_pli_storm_guard_suppresses_only_recent_deep_live_backoff() {
    let p4k = tier_profile(
        0,
        VideoCodec::Hevc,
        MediaBackend::MacosVt,
        MediaBackend::FfmpegD3d11va,
    );
    let t0 = Instant::now();
    let mut abr = HostAbrState::new(&p4k, RouteKind::DirectUdpP2p, t0);

    // Deep live backoff (20_625 -> 9_598, -53.5% >= 30%) within 2s suppresses redundant 0.75x cut.
    abr.note_live_wire_backoff(20_625, t0);
    // Fixed-rate encoder (AMF) is NEVER suppressed.
    assert!(!abr.should_suppress_pli_storm_backoff(false, 9_598, t0 + Duration::from_millis(400)));
    // Dynamic-rate encoder IS suppressed once, then cleared so subsequent storms can still act.
    assert!(abr.should_suppress_pli_storm_backoff(true, 9_598, t0 + Duration::from_millis(500)));
    assert!(!abr.should_suppress_pli_storm_backoff(true, 9_598, t0 + Duration::from_millis(800)));

    // Mild drop (-18.75% < 30%) must NOT suppress PLI storm protection.
    abr.note_live_wire_backoff(16_000, t0 + Duration::from_secs(1));
    assert!(!abr.should_suppress_pli_storm_backoff(true, 13_000, t0 + Duration::from_millis(1_500)));

    // Deep drop older than 2s window expires and no longer suppresses.
    abr.note_live_wire_backoff(20_000, t0 + Duration::from_secs(2));
    assert!(!abr.should_suppress_pli_storm_backoff(true, 10_000, t0 + Duration::from_millis(4_500)));
}
