use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use fluxdesk_platform::DisplaySessionGuard;
use fluxdesk_proto::{
    ControlMessage, DeviceIdentity, NodeCapabilities, SunshinePortSet, messages::PROTOCOL_VERSION,
    pick_non_conflicting_slot, read_frame, verify_auth_proof, write_frame,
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

pub type PinSubmitHandler =
    Arc<dyn Fn(String, String) -> oneshot::Receiver<Result<()>> + Send + Sync>;

pub type CapabilitiesProvider = Arc<dyn Fn() -> NodeCapabilities + Send + Sync>;

pub type TransferEventHandler = Arc<dyn Fn(TransferRecord) + Send + Sync>;

pub struct ControlServerHooks {
    pub network_name: String,
    pub network_secret: String,
    pub transfers_dir: PathBuf,
    pub origin_base_port: u16,
    pub port_stride: u16,
    pub max_slots: u16,
    pub auto_virtual_display: bool,
    pub capabilities: CapabilitiesProvider,
    pub on_pair_approval: PairApprovalHandler,
    pub on_submit_pin: PinSubmitHandler,
    pub on_transfer_event: TransferEventHandler,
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

        info!("FluxDesk Control Protocol v1 listening on {listen_addr}");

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
            ControlMessage::SlotSync {
                port_slot,
                sunshine_base_port,
            } => {
                let caps = (hooks.capabilities)();
                if port_slot == caps.port_slot || sunshine_base_port == caps.sunshine_base_port {
                    let suggested = pick_non_conflicting_slot(
                        port_slot.wrapping_add(1),
                        &[caps.port_slot],
                        hooks.max_slots,
                    )
                    .unwrap_or_else(|| port_slot.wrapping_add(1) % hooks.max_slots.max(1));
                    let suggested_base_port = SunshinePortSet::from_slot(
                        hooks.origin_base_port,
                        hooks.port_stride,
                        suggested,
                    )
                    .map(|p| p.base_port)
                    .unwrap_or(hooks.origin_base_port);

                    write_frame(
                        &mut tls,
                        &ControlMessage::SlotConflict {
                            suggested_slot: suggested,
                            suggested_base_port,
                        },
                    )
                    .await?;
                } else {
                    write_frame(
                        &mut tls,
                        &ControlMessage::SlotSync {
                            port_slot: caps.port_slot,
                            sunshine_base_port: caps.sunshine_base_port,
                        },
                    )
                    .await?;
                }
            }
            ControlMessage::PairRequest {
                request_id,
                controller_name,
                pin,
                ..
            } => {
                let decision_rx = (hooks.on_pair_approval)(
                    request_id.clone(),
                    controller_name.clone(),
                    pin.clone(),
                );
                let (approved, reason) = decision_rx
                    .await
                    .unwrap_or((false, Some("approval canceled".to_string())));

                write_frame(
                    &mut tls,
                    &ControlMessage::PairDecision {
                        request_id: request_id.clone(),
                        approved,
                        reason,
                    },
                )
                .await?;

                if approved {
                    let submit_res = (hooks.on_submit_pin)(pin, controller_name)
                        .await
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("PIN submission canceled")));
                    let (success, message) = match submit_res {
                        Ok(()) => (true, None),
                        Err(e) => (false, Some(e.to_string())),
                    };
                    write_frame(
                        &mut tls,
                        &ControlMessage::PairResult {
                            request_id,
                            success,
                            message,
                        },
                    )
                    .await?;
                }
            }
            ControlMessage::PrepareStream { session_id, spec } => {
                let caps = (hooks.capabilities)();
                if !caps.host_enabled || !caps.sunshine_running {
                    write_frame(
                        &mut tls,
                        &ControlMessage::StreamFailed {
                            session_id,
                            reason: "remote host Sunshine service is not running".to_string(),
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
                    write_frame(
                        &mut tls,
                        &ControlMessage::StreamReady {
                            session_id,
                            sunshine_base_port: caps.sunshine_base_port,
                            target_app: spec.target_app,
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
