use fluxdesk_platform::LOG_TRANSFER;
use fluxdesk_proto::{ControlMessage, read_frame, write_frame};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::control::clipboard::ClipboardSink;
use crate::control::clipboard_tree::{
    ClipboardOutbound, ClipboardStreamDest, ClipboardTreeReceiver, stream_clipboard_tree,
};
use crate::mux::ControlSession;

struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_outbound_clipboard(
    outbound: ClipboardOutbound,
    session_id: &str,
    label: &'static str,
    dedicated_tx: &mut Option<mpsc::Sender<ControlMessage>>,
    clip_sink: &ClipboardSink,
    chan_closed: bool,
    pending: &mut Option<ClipboardOutbound>,
    active_stream: &mut AbortOnDrop,
    active_stream_abort_info: &mut Option<(u64, ClipboardStreamDest)>,
    next_batch_id: &mut u64,
) {
    // Cancel any stale in-flight folder stream so the newest clipboard copy wins.
    if let Some(handle) = active_stream.0.take() {
        let unfinished = !handle.is_finished();
        handle.abort();
        if unfinished {
            if let Some((old_id, old_dest)) = active_stream_abort_info.take() {
                old_dest.try_send_abort(old_id);
            }
        } else {
            *active_stream_abort_info = None;
        }
    }

    let Some(tx) = dedicated_tx.as_ref().filter(|tx| !tx.is_closed()).cloned() else {
        *dedicated_tx = None;
        if !chan_closed {
            *pending = Some(outbound);
        } else {
            warn!(
                target: LOG_TRANSFER,
                "{label} dropping clipboard payload: dedicated clipboard channel unavailable"
            );
        }
        return;
    };

    match outbound {
        ClipboardOutbound::Legacy(payload) => {
            let msg = ControlMessage::ClipboardUpdate {
                session_id: session_id.to_string(),
                payload,
            };
            if let Err(send_err) = tx.send(msg).await {
                *dedicated_tx = None;
                if !chan_closed {
                    if let ControlMessage::ClipboardUpdate { payload, .. } = send_err.0 {
                        *pending = Some(ClipboardOutbound::Legacy(payload));
                    }
                } else {
                    warn!(
                        target: LOG_TRANSFER,
                        "{label} dropping clipboard payload: dedicated clipboard channel closed"
                    );
                }
            }
        }
        ClipboardOutbound::Tree(tree) => {
            let batch_id = *next_batch_id;
            *next_batch_id = next_batch_id.wrapping_add(1).max(1);
            let dest = ClipboardStreamDest::Dedicated(tx);
            let abort_dest = dest.clone();
            let sid = session_id.to_string();
            let shared_hash = clip_sink.shared_hash();
            *active_stream_abort_info = Some((batch_id, abort_dest));
            *active_stream = AbortOnDrop(Some(tokio::spawn(async move {
                match stream_clipboard_tree(sid, batch_id, tree, dest).await {
                    Ok(batch_hash) => {
                        if let Ok(mut g) = shared_hash.lock() {
                            *g = Some(batch_hash);
                        }
                    }
                    Err(err) => {
                        warn!(
                            target: LOG_TRANSFER,
                            "{label} clipboard tree stream failed: {err:#}"
                        );
                    }
                }
            })));
        }
    }
}

/// Bridge local outgoing and remote incoming clipboard payloads exclusively over the dedicated
/// secondary mTLS-TCP `ControlSession` so clipboard traffic never contends with primary control
/// signaling. Payloads generated before the channel attaches wait in a single keep-latest slot.
pub(super) fn spawn_dedicated_clipboard_channel_bridge(
    session_id: String,
    mut clip_rx: mpsc::UnboundedReceiver<ClipboardOutbound>,
    clip_sink: ClipboardSink,
    mut channel_rx: Option<mpsc::UnboundedReceiver<ControlSession>>,
    label: &'static str,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut chan_closed = channel_rx.is_none();
        let mut clip_rx_closed = false;
        let mut dedicated_tx: Option<mpsc::Sender<ControlMessage>> = None;
        let mut dedicated_reader = AbortOnDrop(None);
        let mut dedicated_writer = AbortOnDrop(None);
        let mut active_stream = AbortOnDrop(None);
        let mut active_stream_abort_info: Option<(u64, ClipboardStreamDest)> = None;
        let mut pending: Option<ClipboardOutbound> = None;
        let mut next_batch_id: u64 = 1;

        let attach_session = |sess: ControlSession,
                              dedicated_tx: &mut Option<mpsc::Sender<ControlMessage>>,
                              dedicated_reader: &mut AbortOnDrop,
                              dedicated_writer: &mut AbortOnDrop| {
            let (mut rd, mut wr, _, _, _, _) = sess.into_split();
            // Bounded capacity (16 x 256 KB = 4 MB max in-flight) enforces TCP backpressure.
            let (w_tx, mut w_rx) = mpsc::channel::<ControlMessage>(16);
            let sink_rd = clip_sink.clone();
            let sid_log = session_id.clone();
            info!(
                target: LOG_TRANSFER,
                "{label} attached dedicated clipboard mTLS-TCP channel (session_id={sid_log})"
            );
            *dedicated_reader = AbortOnDrop(Some(tokio::spawn(async move {
                let mut tree_rx = ClipboardTreeReceiver::new(sink_rd.clone());
                loop {
                    match read_frame(&mut rd).await {
                        Ok(ControlMessage::ClipboardUpdate { payload, .. }) => {
                            sink_rd.apply_in_background(payload);
                        }
                        Ok(other) => {
                            let _ = tree_rx.handle_message(other).await;
                        }
                        Err(err) => {
                            debug!(
                                target: LOG_TRANSFER,
                                "{label} dedicated clipboard channel read ended: {err:#}"
                            );
                            break;
                        }
                    }
                }
            })));
            *dedicated_writer = AbortOnDrop(Some(tokio::spawn(async move {
                while let Some(msg) = w_rx.recv().await {
                    if let Err(err) = write_frame(&mut wr, &msg).await {
                        warn!(
                            target: LOG_TRANSFER,
                            "{label} dedicated clipboard channel write failed: {err:#}"
                        );
                        break;
                    }
                }
            })));
            *dedicated_tx = Some(w_tx);
        };

        loop {
            tokio::select! {
                maybe_sess = async {
                    match channel_rx.as_mut() {
                        Some(rx) if !chan_closed => rx.recv().await,
                        _ => std::future::pending().await,
                    }
                } => {
                    match maybe_sess {
                        Some(sess) => {
                            attach_session(
                                sess,
                                &mut dedicated_tx,
                                &mut dedicated_reader,
                                &mut dedicated_writer,
                            );
                            if let Some(queued) = pending.take() {
                                dispatch_outbound_clipboard(
                                    queued,
                                    &session_id,
                                    label,
                                    &mut dedicated_tx,
                                    &clip_sink,
                                    chan_closed,
                                    &mut pending,
                                    &mut active_stream,
                                    &mut active_stream_abort_info,
                                    &mut next_batch_id,
                                )
                                .await;
                            }
                        }
                        None => {
                            chan_closed = true;
                            if pending.take().is_some() {
                                warn!(
                                    target: LOG_TRANSFER,
                                    "{label} discarding queued clipboard payload: dedicated channel closed"
                                );
                            }
                            if clip_rx_closed && dedicated_reader.0.is_none() {
                                break;
                            }
                        }
                    }
                }
                maybe_outbound = async {
                    if clip_rx_closed {
                        std::future::pending().await
                    } else {
                        clip_rx.recv().await
                    }
                } => {
                    let Some(outbound) = maybe_outbound else {
                        clip_rx_closed = true;
                        if chan_closed && dedicated_reader.0.is_none() {
                            break;
                        }
                        continue;
                    };
                    dispatch_outbound_clipboard(
                        outbound,
                        &session_id,
                        label,
                        &mut dedicated_tx,
                        &clip_sink,
                        chan_closed,
                        &mut pending,
                        &mut active_stream,
                        &mut active_stream_abort_info,
                        &mut next_batch_id,
                    )
                    .await;
                }
            }
        }
    })
}
