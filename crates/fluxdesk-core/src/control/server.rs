use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use fluxdesk_platform::DisplaySessionGuard;
use fluxdesk_proto::{
    ChromaSubsampling, ControlMessage, DeviceIdentity, MediaCapabilityAnswer, NodeCapabilities,
    StreamRequestSpec, VideoCodec, VideoCodecCap, messages::PROTOCOL_VERSION, read_frame,
    verify_auth_proof, write_frame,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio_rustls::TlsAcceptor;
use tracing::{info, warn};

use crate::control::clipboard::ClipboardSink;
use crate::control::tls::build_tls_acceptor;
use crate::control::transfer::{TransferReceiver, TransferRecord};

pub type PairApprovalHandler = Arc<
    dyn Fn(String, String, String) -> oneshot::Receiver<(bool, Option<String>)> + Send + Sync,
>;

pub type CapabilitiesProvider = Arc<dyn Fn() -> NodeCapabilities + Send + Sync>;

pub type TransferEventHandler = Arc<dyn Fn(TransferRecord) + Send + Sync>;

pub type StreamPreparedHandler =
    Arc<dyn Fn(String, MediaCapabilityAnswer) + Send + Sync>;

pub struct ControlServerHooks {
    pub network_name: String,
    pub network_secret: String,
    pub transfers_dir: PathBuf,
    pub auto_virtual_display: bool,
    pub capabilities: CapabilitiesProvider,
    pub on_pair_approval: PairApprovalHandler,
    pub on_transfer_event: TransferEventHandler,
    pub on_stream_prepared: StreamPreparedHandler,
}

pub struct ControlServer {
    listen_addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    accept_task: Option<tokio::task::JoinHandle<()>>,
}

impl ControlServer {
    pub async fn start(
        identity: &DeviceIdentity,
        hostname: &str,
        port: u16,
        hooks: Arc<ControlServerHooks>,
    ) -> Result<Self> {
        let acceptor = build_tls_acceptor(identity, hostname)?;
        let listener = TcpListener::bind(("0.0.0.0", port))
            .await
            .with_context(|| format!("failed to bind FluxDesk control port {port}"))?;
        let listen_addr = listener.local_addr()?;
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        info!("FluxDesk Control Protocol v{PROTOCOL_VERSION} listening on {listen_addr}");

        let accept_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => {
                        let Ok((stream, peer_addr)) = accepted else {
                            continue;
                        };
                        let acceptor = acceptor.clone();
                        let hooks = Arc::clone(&hooks);
                        tokio::spawn(async move {
                            if let Err(err) = handle_connection(stream, acceptor, hooks).await {
                                warn!("control connection from {peer_addr} ended: {err}");
                            }
                        });
                    }
                }
            }
        });

        Ok(Self {
            listen_addr,
            shutdown_tx: Some(shutdown_tx),
            accept_task: Some(accept_task),
        })
    }

    pub fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.accept_task.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

async fn handle_connection(
    stream: TcpStream,
    acceptor: TlsAcceptor,
    hooks: Arc<ControlServerHooks>,
) -> Result<()> {
    let mut tls = acceptor.accept(stream).await?;
    let ControlMessage::Hello {
        protocol_version,
        auth_proof,
        capabilities,
    } = read_frame(&mut tls).await?
    else {
        bail!("expected Hello as first control frame");
    };

    let peer_device_id = capabilities.device_id.clone();
    let peer_hostname = capabilities.hostname.clone();
    let authed = protocol_version == PROTOCOL_VERSION
        && (hooks.network_secret.is_empty()
            || verify_auth_proof(
                &auth_proof,
                &capabilities.device_id,
                &hooks.network_name,
                &hooks.network_secret,
            ));

    write_frame(
        &mut tls,
        &ControlMessage::HelloAck {
            protocol_version: PROTOCOL_VERSION,
            accepted: authed,
            reason: if authed {
                None
            } else {
                Some("network authentication failed or protocol mismatch".to_string())
            },
            capabilities: (hooks.capabilities)(),
        },
    )
    .await?;

    if !authed {
        bail!("rejected unauthenticated control peer {}", capabilities.device_id);
    }

    let mut transfers = TransferReceiver::new(hooks.transfers_dir.clone());
    let mut active_displays: HashMap<String, DisplaySessionGuard> = HashMap::new();
    let clipboard = ClipboardSink::default();
    let mut session_active = false;
    let has_network_secret = !hooks.network_secret.is_empty();

    while let Ok(msg) = read_frame(&mut tls).await {
        match msg {
            ControlMessage::Ping { nonce, sent_at_ms } => {
                write_frame(&mut tls, &ControlMessage::Pong { nonce, sent_at_ms }).await?;
            }
            ControlMessage::PairRequest {
                request_id,
                controller_name,
                verification_code,
                ..
            } => {
                let decision_rx = (hooks.on_pair_approval)(
                    request_id.clone(),
                    controller_name,
                    verification_code,
                );
                let (approved, reason) = decision_rx
                    .await
                    .unwrap_or((false, Some("approval canceled".to_string())));

                write_frame(
                    &mut tls,
                    &ControlMessage::PairDecision {
                        request_id,
                        approved,
                        reason,
                    },
                )
                .await?;
            }
            ControlMessage::PrepareStream { session_id, spec } => {
                let caps = (hooks.capabilities)();
                if !caps.host_enabled {
                    write_frame(
                        &mut tls,
                        &ControlMessage::StreamFailed {
                            session_id,
                            reason: "remote host mode is disabled".to_string(),
                        },
                    )
                    .await?;
                } else {
                    session_active = true;
                    let allow_vdisp = spec.use_virtual_display && hooks.auto_virtual_display;
                    let virtual_display_id = match DisplaySessionGuard::prepare(
                        spec.width,
                        spec.height,
                        spec.fps,
                        allow_vdisp,
                    ) {
                        Ok(guard) => {
                            let id = guard.virtual_display_id.clone();
                            active_displays.insert(session_id.clone(), guard);
                            id
                        }
                        Err(err) => {
                            warn!("display preparation fallback to physical display: {err}");
                            None
                        }
                    };
                    let negotiated = negotiate_media(&caps, &spec);
                    (hooks.on_stream_prepared)(peer_device_id.clone(), negotiated.clone());
                    write_frame(
                        &mut tls,
                        &ControlMessage::StreamReady {
                            session_id,
                            quic_port: caps.quic_port,
                            negotiated,
                            virtual_display_id,
                        },
                    )
                    .await?;
                }
            }
            ControlMessage::EndStream { session_id } => {
                active_displays.remove(&session_id);
                session_active = !active_displays.is_empty();
                info!("peer ended stream session {session_id}");
            }
            ControlMessage::ClipboardUpdate { payload, .. } => {
                if !has_network_secret && !session_active {
                    warn!("ignoring ClipboardUpdate without authenticated network or active session");
                    continue;
                }
                clipboard.apply(payload);
            }
            ControlMessage::FileOffer {
                transfer_id,
                file_name,
                total_bytes,
                sha256,
            } => {
                if !has_network_secret && !session_active {
                    write_frame(
                        &mut tls,
                        &ControlMessage::FileAccept {
                            transfer_id,
                            accepted: false,
                            reason: Some(
                                "file transfer requires authenticated network or active session"
                                    .to_string(),
                            ),
                        },
                    )
                    .await?;
                    continue;
                }
                let (accepted, reason) = match transfers.begin(
                    transfer_id.clone(),
                    peer_hostname.clone(),
                    &file_name,
                    total_bytes,
                    sha256,
                ) {
                    Ok(rec) => {
                        (hooks.on_transfer_event)(rec);
                        (true, None)
                    }
                    Err(e) => (false, Some(e.to_string())),
                };
                write_frame(
                    &mut tls,
                    &ControlMessage::FileAccept {
                        transfer_id,
                        accepted,
                        reason,
                    },
                )
                .await?;
            }
            ControlMessage::FileChunk {
                transfer_id, data, ..
            } => {
                if let Some(rec) = transfers.write_chunk(&transfer_id, &data)? {
                    (hooks.on_transfer_event)(rec);
                }
            }
            ControlMessage::FileComplete { transfer_id, .. } => {
                if let Some((verified, error, rec)) = transfers.finish(&transfer_id) {
                    (hooks.on_transfer_event)(rec);
                    write_frame(
                        &mut tls,
                        &ControlMessage::FileComplete {
                            transfer_id,
                            verified,
                            error,
                        },
                    )
                    .await?;
                }
            }
            _ => {}
        }
    }

    Ok(())
}

fn negotiate_media(caps: &NodeCapabilities, spec: &StreamRequestSpec) -> MediaCapabilityAnswer {
    let primary = caps.displays.iter().find(|d| d.is_primary).or_else(|| caps.displays.first());
    let width = spec
        .width
        .unwrap_or_else(|| primary.map(|d| d.width).unwrap_or(1920))
        .min(caps.media.max_width);
    let height = spec
        .height
        .unwrap_or_else(|| primary.map(|d| d.height).unwrap_or(1080))
        .min(caps.media.max_height);
    let fps = spec
        .fps
        .unwrap_or(60)
        .min(u32::from(caps.media.max_fps)) as u16;

    let want_chroma = if spec.yuv444 {
        ChromaSubsampling::Yuv444
    } else {
        ChromaSubsampling::Yuv420
    };
    let selected_codec = caps
        .media
        .supported_codecs
        .iter()
        .find(|c| {
            spec.preferred_codec.map(|p| c.codec == p).unwrap_or(true) && c.chroma == want_chroma
        })
        .or_else(|| {
            caps.media
                .supported_codecs
                .iter()
                .find(|c| spec.preferred_codec.map(|p| c.codec == p).unwrap_or(true))
        })
        .or_else(|| caps.media.supported_codecs.first())
        .cloned()
        .unwrap_or(VideoCodecCap {
            codec: VideoCodec::H264,
            bit_depth: 8,
            chroma: ChromaSubsampling::Yuv420,
            hardware: true,
        });

    MediaCapabilityAnswer {
        selected_codec,
        width,
        height,
        fps,
        bitrate_kbps: spec.bitrate_kbps,
        hdr: spec.hdr && caps.media.hdr_supported,
        audio_opus_frame_ms: caps.media.audio_opus_frame_ms,
        mtu: caps.media.initial_mtu_hint,
    }
}
