use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fluxdesk_codec::{DecoderConfig, VideoDecoder};
use fluxdesk_proto::FallbackReason;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::transport::RouteKind;

use super::types::{
    ClientDecodeCmd, ClientDecodeEvent, DecodedFrameSink, DecoderFactory, LiveStreamHudStats,
};
use super::{CONSECUTIVE_ERROR_FALLBACK_THRESHOLD, smooth_rtt_ms};

const EMPTY_DECODE_FLUSH_THRESHOLD: u32 = 8;
const EMPTY_DECODE_FALLBACK_THRESHOLD: u32 = 3;

pub(super) fn spawn_client_decode_worker(
    route: RouteKind,
    shared_rtt_us: Arc<AtomicU32>,
    shared_decode_us: Arc<AtomicU32>,
    decode_hud: Arc<Mutex<LiveStreamHudStats>>,
    decode_frame_sink: DecodedFrameSink,
    decoder_factory: DecoderFactory,
    decode_rx: std::sync::mpsc::Receiver<ClientDecodeCmd>,
    decode_ev_tx: mpsc::UnboundedSender<ClientDecodeEvent>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("fluxdesk-video-decode".to_string())
        .spawn(move || {
            let mut decoder: Option<Box<dyn VideoDecoder>> = None;
            let mut worker_epoch = 0u32;
            let mut worker_tier = 0usize;
            let mut awaiting_keyframe = true;
            let mut last_decoded_frame_id: Option<u32> = None;
            let mut highest_keyframe_id: Option<u32> = None;
            let mut consecutive_decode_errors = 0u32;
            let mut consecutive_empty_decodes = 0u32;
            let mut consecutive_empty_flushes = 0u32;
            let mut consecutive_render_errors = 0u32;
            let mut fallback_emitted_for_epoch = false;
            let mut last_gap_idr_at = Instant::now();
            let mut gap_started_at: Option<Instant> = None;
            // Reorder buffer for out-of-order P-frames arriving via datagram while a uni-stream
            // keyframe or NACK-recovered multi-shard frame is still in flight.
            const REORDER_MAX_FRAMES: usize = 32;
            let mut reorder_buf: BTreeMap<u32, (u32, Vec<u8>)> = BTreeMap::new();

            let decode_one = |dec: &mut dyn VideoDecoder,
                              frame_id: u32,
                              capture_ts_us: u32,
                              data: &[u8],
                              worker_epoch: u32,
                              worker_tier: usize,
                              awaiting_keyframe: &mut bool,
                              last_decoded_frame_id: &mut Option<u32>,
                              consecutive_decode_errors: &mut u32,
                              consecutive_empty_decodes: &mut u32,
                              consecutive_empty_flushes: &mut u32,
                              consecutive_render_errors: &mut u32,
                              fallback_emitted_for_epoch: &mut bool|
             -> bool {
                let t0 = Instant::now();
                match dec.decode(data, u64::from(capture_ts_us)) {
                    Ok(Some(decoded)) => {
                        *consecutive_decode_errors = 0;
                        *consecutive_empty_decodes = 0;
                        *consecutive_empty_flushes = 0;
                        *last_decoded_frame_id = Some(frame_id);
                        let dec_us = t0.elapsed().as_micros() as u32;
                        let prev_dec = shared_decode_us.load(Ordering::Relaxed);
                        let smoothed_dec_us = if prev_dec == 0 {
                            dec_us
                        } else {
                            ((u64::from(prev_dec) * 3 + u64::from(dec_us)) / 4) as u32
                        };
                        shared_decode_us.store(smoothed_dec_us, Ordering::Relaxed);
                        if let Ok(mut hud) = decode_hud.lock() {
                            if hud.route.is_none() {
                                hud.route = Some(route);
                            }
                            hud.local_decode_us = smoothed_dec_us;
                            let sample = (shared_rtt_us.load(Ordering::Relaxed) as f32) / 1000.0;
                            hud.stats.rtt_ms = smooth_rtt_ms(hud.stats.rtt_ms, sample);
                        }
                        match (decode_frame_sink)(decoded) {
                            Ok(()) => {
                                *consecutive_render_errors = 0;
                                let _ = decode_ev_tx.send(ClientDecodeEvent::FrameRendered {
                                    epoch: worker_epoch,
                                });
                            }
                            Err(render_err) => {
                                *consecutive_render_errors =
                                    consecutive_render_errors.saturating_add(1);
                                warn!(
                                    "client video render error ({}/{}): {render_err:#}",
                                    *consecutive_render_errors,
                                    CONSECUTIVE_ERROR_FALLBACK_THRESHOLD
                                );
                                if *consecutive_render_errors
                                    >= CONSECUTIVE_ERROR_FALLBACK_THRESHOLD
                                {
                                    *fallback_emitted_for_epoch = true;
                                    let _ = decode_ev_tx.send(
                                        ClientDecodeEvent::FallbackTriggered {
                                            epoch: worker_epoch,
                                            failed_tier: worker_tier,
                                            reason: FallbackReason::ConsecutiveRenderErrors {
                                                count: *consecutive_render_errors,
                                                last_error: render_err.to_string(),
                                            },
                                        },
                                    );
                                    return false;
                                }
                            }
                        }
                        true
                    }
                    Ok(None) => {
                        *consecutive_decode_errors = 0;
                        *consecutive_empty_decodes = consecutive_empty_decodes.saturating_add(1);
                        if *consecutive_empty_decodes >= EMPTY_DECODE_FLUSH_THRESHOLD {
                            *consecutive_empty_decodes = 0;
                            *consecutive_empty_flushes =
                                consecutive_empty_flushes.saturating_add(1);
                            warn!(
                                "client video decoder produced no output for {} consecutive frames (fid={} flush={}/{} epoch={}); flushing & requesting IDR",
                                EMPTY_DECODE_FLUSH_THRESHOLD,
                                frame_id,
                                *consecutive_empty_flushes,
                                EMPTY_DECODE_FALLBACK_THRESHOLD,
                                worker_epoch
                            );
                            *awaiting_keyframe = true;
                            *last_decoded_frame_id = None;
                            dec.flush();
                            if *consecutive_empty_flushes >= EMPTY_DECODE_FALLBACK_THRESHOLD {
                                *fallback_emitted_for_epoch = true;
                                let _ = decode_ev_tx.send(ClientDecodeEvent::FallbackTriggered {
                                    epoch: worker_epoch,
                                    failed_tier: worker_tier,
                                    reason: FallbackReason::ConsecutiveDecodeErrors {
                                        count: *consecutive_empty_flushes,
                                        last_error:
                                            "decoder produced no output across repeated IDR flushes"
                                                .to_string(),
                                    },
                                });
                            } else {
                                let _ = decode_ev_tx.send(ClientDecodeEvent::RequestKeyFrame {
                                    epoch: worker_epoch,
                                });
                            }
                            return false;
                        }
                        *last_decoded_frame_id = Some(frame_id);
                        true
                    }
                    Err(err) => {
                        *consecutive_empty_decodes = 0;
                        *consecutive_decode_errors = consecutive_decode_errors.saturating_add(1);
                        warn!(
                            "client video decode error ({}/{}): {err}",
                            *consecutive_decode_errors, CONSECUTIVE_ERROR_FALLBACK_THRESHOLD
                        );
                        *awaiting_keyframe = true;
                        *last_decoded_frame_id = None;
                        dec.flush();
                        if *consecutive_decode_errors >= CONSECUTIVE_ERROR_FALLBACK_THRESHOLD {
                            *fallback_emitted_for_epoch = true;
                            let _ = decode_ev_tx.send(ClientDecodeEvent::FallbackTriggered {
                                epoch: worker_epoch,
                                failed_tier: worker_tier,
                                reason: FallbackReason::ConsecutiveDecodeErrors {
                                    count: *consecutive_decode_errors,
                                    last_error: err.to_string(),
                                },
                            });
                        } else {
                            let _ = decode_ev_tx.send(ClientDecodeEvent::RequestKeyFrame {
                                epoch: worker_epoch,
                            });
                        }
                        false
                    }
                }
            };

            loop {
                let recv_wait = if gap_started_at.is_some() {
                    Duration::from_millis(10)
                } else {
                    Duration::from_millis(250)
                };
                let rtt_dur = Duration::from_micros(u64::from(shared_rtt_us.load(Ordering::Relaxed)));
                let is_wan_decode = !matches!(route, RouteKind::LanDirect);
                let gap_timeout = if is_wan_decode {
                    rtt_dur
                        .saturating_mul(4)
                        .clamp(Duration::from_millis(55), Duration::from_millis(180))
                } else {
                    rtt_dur
                        .saturating_mul(3)
                        .clamp(Duration::from_millis(40), Duration::from_millis(90))
                };
                let gap_idr_cooldown = if is_wan_decode {
                    Duration::from_millis(500)
                } else {
                    Duration::from_millis(250)
                };

                match decode_rx.recv_timeout(recv_wait) {
                    Ok(ClientDecodeCmd::Destroy) => {
                        decoder = None;
                        awaiting_keyframe = true;
                        last_decoded_frame_id = None;
                        highest_keyframe_id = None;
                        consecutive_decode_errors = 0;
                        consecutive_empty_decodes = 0;
                        consecutive_empty_flushes = 0;
                        consecutive_render_errors = 0;
                        gap_started_at = None;
                        reorder_buf.clear();
                    }
                    Ok(ClientDecodeCmd::Reconfig { epoch, profile }) => {
                        // Strict synchronous teardown before instantiating new decoder.
                        decoder = None;
                        shared_decode_us.store(0, Ordering::Relaxed);
                        worker_epoch = epoch;
                        worker_tier = profile.tier_index;
                        awaiting_keyframe = true;
                        last_decoded_frame_id = None;
                        highest_keyframe_id = None;
                        consecutive_decode_errors = 0;
                        consecutive_empty_decodes = 0;
                        consecutive_empty_flushes = 0;
                        consecutive_render_errors = 0;
                        fallback_emitted_for_epoch = false;
                        last_gap_idr_at = Instant::now();
                        gap_started_at = None;
                        reorder_buf.clear();

                        match (decoder_factory)(DecoderConfig {
                            codec: profile.codec,
                            backend: profile.client_backend,
                            width: profile.encode_width,
                            height: profile.encode_height,
                            hdr: profile.hdr,
                            yuv444: profile.yuv444,
                        }) {
                            Ok(next_dec) => {
                                info!(
                                    "client decoder ready: epoch={} tier={} backend={:?}",
                                    epoch,
                                    worker_tier,
                                    next_dec.backend()
                                );
                                decoder = Some(next_dec);
                                let _ = decode_ev_tx.send(ClientDecodeEvent::DecoderInitialized {
                                    epoch,
                                    tier_index: worker_tier,
                                    result: Ok(()),
                                });
                            }
                            Err(err) => {
                                warn!(
                                    "client decoder init failed (epoch={} tier={}): {err}",
                                    epoch, worker_tier
                                );
                                fallback_emitted_for_epoch = true;
                                let _ = decode_ev_tx.send(ClientDecodeEvent::DecoderInitialized {
                                    epoch,
                                    tier_index: worker_tier,
                                    result: Err(err.to_string()),
                                });
                            }
                        }
                    }
                    Ok(ClientDecodeCmd::Frame {
                        epoch,
                        frame_id,
                        is_keyframe,
                        capture_ts_us,
                        data,
                    }) => {
                        if epoch != worker_epoch || fallback_emitted_for_epoch {
                            continue;
                        }
                        let Some(dec) = decoder.as_mut() else {
                            continue;
                        };
                        if is_keyframe {
                            // Never step backwards to a stale delayed uni-stream IDR.
                            if highest_keyframe_id.is_some_and(|hi| frame_id <= hi)
                                || (!awaiting_keyframe
                                    && last_decoded_frame_id.is_some_and(|prev| frame_id <= prev))
                            {
                                debug!(
                                    "ignoring stale keyframe fid={} (highest_kf={:?} last_dec={:?} epoch={})",
                                    frame_id, highest_keyframe_id, last_decoded_frame_id, worker_epoch
                                );
                                continue;
                            }
                            awaiting_keyframe = false;
                            reorder_buf.retain(|&id, _| id > frame_id);
                        } else if awaiting_keyframe {
                            if reorder_buf.len() >= REORDER_MAX_FRAMES {
                                if let Some(&oldest) = reorder_buf.keys().next() {
                                    reorder_buf.remove(&oldest);
                                }
                            }
                            reorder_buf.insert(frame_id, (capture_ts_us, data));
                            if last_gap_idr_at.elapsed() >= Duration::from_millis(500) {
                                last_gap_idr_at = Instant::now();
                                let _ = decode_ev_tx.send(ClientDecodeEvent::RequestKeyFrame {
                                    epoch: worker_epoch,
                                });
                            }
                            continue;
                        } else if last_decoded_frame_id.is_some_and(|prev| frame_id <= prev) {
                            // Ignore late duplicate or already-decoded P-frame.
                            continue;
                        } else if last_decoded_frame_id
                            .is_some_and(|prev| frame_id != prev.wrapping_add(1))
                        {
                            // Buffer future P-frame briefly so an in-flight uni-stream IDR or
                            // NACK-recovered frame can arrive without triggering a false IDR storm.
                            if reorder_buf.len() >= REORDER_MAX_FRAMES {
                                if let Some(&oldest) = reorder_buf.keys().next() {
                                    reorder_buf.remove(&oldest);
                                }
                            }
                            reorder_buf.insert(frame_id, (capture_ts_us, data));
                            let started = *gap_started_at.get_or_insert_with(Instant::now);
                            let min_buffered = reorder_buf.keys().next().copied().unwrap_or(frame_id);
                            let missing_span = last_decoded_frame_id
                                .map(|prev| min_buffered.saturating_sub(prev).saturating_sub(1))
                                .unwrap_or(0);
                            // When a burst blackhole wipes out >= 6 consecutive frames, NACK cannot
                            // salvage every frame before stall; request an IDR after 15ms grace.
                            let effective_gap_timeout = if missing_span >= 6 {
                                gap_timeout.min(Duration::from_millis(15))
                            } else {
                                gap_timeout
                            };
                            if started.elapsed() >= effective_gap_timeout
                                || reorder_buf.len() >= REORDER_MAX_FRAMES
                            {
                                warn!(
                                    "client decode frame gap: prev={:?} buffered_min={:?} len={} waited={}ms epoch={} -> flush & request IDR",
                                    last_decoded_frame_id,
                                    reorder_buf.keys().next().copied(),
                                    reorder_buf.len(),
                                    started.elapsed().as_millis(),
                                    worker_epoch
                                );
                                awaiting_keyframe = true;
                                gap_started_at = None;
                                reorder_buf.clear();
                                if last_gap_idr_at.elapsed() >= gap_idr_cooldown {
                                    last_gap_idr_at = Instant::now();
                                    let _ = decode_ev_tx.send(ClientDecodeEvent::RequestKeyFrame {
                                        epoch: worker_epoch,
                                    });
                                }
                            }
                            continue;
                        }

                        let ok = decode_one(
                            dec.as_mut(),
                            frame_id,
                            capture_ts_us,
                            &data,
                            worker_epoch,
                            worker_tier,
                            &mut awaiting_keyframe,
                            &mut last_decoded_frame_id,
                            &mut consecutive_decode_errors,
                            &mut consecutive_empty_decodes,
                            &mut consecutive_empty_flushes,
                            &mut consecutive_render_errors,
                            &mut fallback_emitted_for_epoch,
                        );
                        if fallback_emitted_for_epoch {
                            decoder = None;
                            gap_started_at = None;
                            reorder_buf.clear();
                            continue;
                        }
                        if ok {
                            if is_keyframe {
                                highest_keyframe_id = Some(
                                    highest_keyframe_id.map_or(frame_id, |hi| hi.max(frame_id)),
                                );
                            }
                            gap_started_at = None;
                            while let Some(next_expected) =
                                last_decoded_frame_id.map(|p| p.wrapping_add(1))
                            {
                                let Some((p_ts, p_data)) = reorder_buf.remove(&next_expected) else {
                                    break;
                                };
                                let p_ok = decode_one(
                                    dec.as_mut(),
                                    next_expected,
                                    p_ts,
                                    &p_data,
                                    worker_epoch,
                                    worker_tier,
                                    &mut awaiting_keyframe,
                                    &mut last_decoded_frame_id,
                                    &mut consecutive_decode_errors,
                                    &mut consecutive_empty_decodes,
                                    &mut consecutive_empty_flushes,
                                    &mut consecutive_render_errors,
                                    &mut fallback_emitted_for_epoch,
                                );
                                if !p_ok || fallback_emitted_for_epoch {
                                    if fallback_emitted_for_epoch {
                                        decoder = None;
                                        reorder_buf.clear();
                                    } else if awaiting_keyframe {
                                        last_gap_idr_at = Instant::now();
                                    }
                                    break;
                                }
                            }
                            if let Some(prev) = last_decoded_frame_id {
                                reorder_buf.retain(|&id, _| id > prev);
                            }
                            if !awaiting_keyframe && !fallback_emitted_for_epoch && !reorder_buf.is_empty() {
                                gap_started_at = Some(Instant::now());
                            }
                        } else {
                            gap_started_at = None;
                            if awaiting_keyframe && !fallback_emitted_for_epoch {
                                last_gap_idr_at = Instant::now();
                            }
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(started) = gap_started_at {
                            let min_buffered = reorder_buf.keys().next().copied();
                            let missing_span = match (last_decoded_frame_id, min_buffered) {
                                (Some(prev), Some(min_id)) => {
                                    min_id.saturating_sub(prev).saturating_sub(1)
                                }
                                _ => 0,
                            };
                            let effective_gap_timeout = if missing_span >= 6 {
                                gap_timeout.min(Duration::from_millis(15))
                            } else {
                                gap_timeout
                            };
                            if !awaiting_keyframe
                                && !fallback_emitted_for_epoch
                                && started.elapsed() >= effective_gap_timeout
                            {
                                if decoder.is_some() {
                                    warn!(
                                        "client decode frame gap timeout: prev={:?} buffered_min={:?} len={} waited={}ms epoch={} -> flush & request IDR",
                                        last_decoded_frame_id,
                                        reorder_buf.keys().next().copied(),
                                        reorder_buf.len(),
                                        started.elapsed().as_millis(),
                                        worker_epoch
                                    );
                                    awaiting_keyframe = true;
                                    gap_started_at = None;
                                    reorder_buf.clear();
                                    if last_gap_idr_at.elapsed() >= gap_idr_cooldown {
                                        last_gap_idr_at = Instant::now();
                                        let _ = decode_ev_tx.send(
                                            ClientDecodeEvent::RequestKeyFrame {
                                                epoch: worker_epoch,
                                            },
                                        );
                                    }
                                }
                            }
                        } else if awaiting_keyframe
                            && decoder.is_some()
                            && !fallback_emitted_for_epoch
                            && last_gap_idr_at.elapsed() >= Duration::from_millis(500)
                        {
                            last_gap_idr_at = Instant::now();
                            let _ = decode_ev_tx.send(ClientDecodeEvent::RequestKeyFrame {
                                epoch: worker_epoch,
                            });
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
        .expect("spawn fluxdesk-video-decode thread")
}
