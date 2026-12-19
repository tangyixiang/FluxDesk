use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use fluxdesk_capture::{CapturePixelFormat, CaptureRotation, CapturedFrame};
use fluxdesk_codec::bitstream::validate_keyframe_bitstream;
use fluxdesk_codec::{
    DecodedVideoFrame, DecoderConfig, EncoderConfig, MediaError, backend_cli_name,
    create_decoder, create_encoder, load_or_probe_capabilities, run_probe_in_process_no_cache,
};
use fluxdesk_proto::{MediaBackend, VideoCodec};

#[derive(Parser)]
#[command(name = "media_cli", about = "FluxDesk media-v2 contract verification CLI")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run real 1-frame smoke probe for all platform encoders and decoders
    Probe {
        #[arg(long)]
        no_cache: bool,
    },
    /// Contract 1: verify first-frame IDR + parameter sets and forced IDR on frame 12
    TestIdr {
        #[arg(long)]
        all_encoders: bool,
    },
    /// Contract 2: verify resolution matrix (1080p / 1440p / 3200x2000 / 3440x1440)
    TestRes {
        #[arg(long)]
        all_encoders: bool,
    },
    /// Contract 3: end-to-end colorbars loopback pixel accuracy check (mean error < 15)
    Loopback {
        #[arg(long, default_value = "colorbars")]
        pattern: String,
    },
    /// Contract 4: repeated create/encode+decode/destroy stress check
    StressRecreate {
        #[arg(long, default_value_t = 30)]
        iterations: usize,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Probe { no_cache } => cmd_probe(no_cache),
        Commands::TestIdr { all_encoders } => cmd_test_idr(all_encoders),
        Commands::TestRes { all_encoders } => cmd_test_res(all_encoders),
        Commands::Loopback { pattern } => cmd_loopback(&pattern),
        Commands::StressRecreate { iterations } => cmd_stress_recreate(iterations),
    }
}

fn cmd_probe(no_cache: bool) -> Result<()> {
    let cache = if no_cache {
        run_probe_in_process_no_cache(None)
    } else {
        load_or_probe_capabilities(None)
    };
    println!("{}", serde_json::to_string_pretty(&cache)?);
    if cache.encoders.is_empty() || cache.decoders.is_empty() {
        bail!("probe returned empty encoders or decoders");
    }
    Ok(())
}

fn cmd_test_idr(all_encoders: bool) -> Result<()> {
    let caps = run_probe_in_process_no_cache(None);
    let encoders = if all_encoders {
        caps.encoders
    } else {
        caps.encoders.into_iter().take(1).collect()
    };
    if encoders.is_empty() {
        bail!("no available encoders found during probe");
    }

    let frame = make_colorbars_bgra(1280, 720, 0);
    for cap in encoders {
        let mut enc = create_encoder(EncoderConfig {
            codec: cap.codec,
            backend: cap.backend,
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 8_000,
            hdr: false,
            yuv444: false,
        })
        .with_context(|| format!("create encoder {:?} ({:?})", cap.codec, cap.backend))?;

        let first = encode_wait(&mut *enc, &frame, false, 1280, 720)?;
        if !first.is_keyframe || !validate_keyframe_bitstream(cap.codec, &first.data) {
            bail!(
                "Contract 1 failed on {:?} ({:?}): frame 1 was not a valid self-contained keyframe",
                cap.codec,
                cap.backend
            );
        }

        for idx in 1..=10u64 {
            let f = make_colorbars_bgra(1280, 720, idx * 16_667);
            let _ = encode_wait(&mut *enc, &f, false, 1280, 720)?;
        }

        let f12_pts = 11 * 16_667;
        let f12 = make_colorbars_bgra(1280, 720, f12_pts);
        let mut forced = encode_wait(&mut *enc, &f12, true, 1280, 720)?;
        if forced.pts_us < f12_pts {
            let f13 = make_colorbars_bgra(1280, 720, 12 * 16_667);
            forced = encode_wait(&mut *enc, &f13, false, 1280, 720)?;
        }
        if !forced.is_keyframe || !validate_keyframe_bitstream(cap.codec, &forced.data) {
            bail!(
                "Contract 1 failed on {:?} ({:?}): force_idr=true on frame 12 did not emit valid keyframe",
                cap.codec,
                cap.backend
            );
        }
        println!(
            "[PASS] test-idr: {:?} ({}) first={}B forced_idr={}B",
            cap.codec,
            backend_cli_name(cap.backend),
            first.data.len(),
            forced.data.len()
        );
    }
    Ok(())
}

fn cmd_test_res(all_encoders: bool) -> Result<()> {
    let caps = run_probe_in_process_no_cache(None);
    let encoders = if all_encoders {
        caps.encoders
    } else {
        caps.encoders.into_iter().take(1).collect()
    };
    if encoders.is_empty() {
        bail!("no available encoders found during probe");
    }

    let matrix = [(1920, 1080), (2560, 1440), (3200, 2000), (3440, 1440)];
    for cap in encoders {
        for &(w, h) in &matrix {
            let cfg = EncoderConfig {
                codec: cap.codec,
                backend: cap.backend,
                width: w,
                height: h,
                fps: 60,
                bitrate_kbps: 16_000,
                hdr: false,
                yuv444: false,
            };
            match create_encoder(cfg) {
                Ok(mut enc) => {
                    let frame = make_colorbars_bgra(w, h, 0);
                    match encode_wait(&mut *enc, &frame, true, w, h) {
                        Ok(pkt) => {
                            if !pkt.is_keyframe || !validate_keyframe_bitstream(cap.codec, &pkt.data)
                            {
                                bail!(
                                    "Contract 2 failed on {:?} ({:?}) {}x{}: invalid IDR output",
                                    cap.codec,
                                    cap.backend,
                                    w,
                                    h
                                );
                            }
                            println!(
                                "[PASS] test-res: {:?} ({}) {}x{} -> {}B",
                                cap.codec,
                                backend_cli_name(cap.backend),
                                w,
                                h,
                                pkt.data.len()
                            );
                        }
                        Err(err) => {
                            bail!(
                                "Contract 2 failed on {:?} ({:?}) {}x{}: encode error after init: {err:#}",
                                cap.codec,
                                cap.backend,
                                w,
                                h
                            );
                        }
                    }
                }
                Err(MediaError::UnsupportedResolution { .. })
                | Err(MediaError::InitFailed { .. }) => {
                    println!(
                        "[SKIP/UNSUPPORTED] test-res: {:?} ({}) explicitly rejected {}x{}",
                        cap.codec,
                        backend_cli_name(cap.backend),
                        w,
                        h
                    );
                }
                Err(err) => {
                    bail!(
                        "Contract 2 unexpected error on {:?} ({:?}) {}x{}: {err}",
                        cap.codec,
                        cap.backend,
                        w,
                        h
                    );
                }
            }
        }
    }
    Ok(())
}

fn cmd_loopback(pattern: &str) -> Result<()> {
    if pattern != "colorbars" {
        bail!("unsupported loopback pattern '{pattern}', expected 'colorbars'");
    }
    let caps = run_probe_in_process_no_cache(None);
    let w = 640u32;
    let h = 360u32;
    let src_frame = make_colorbars_bgra(w, h, 10_000);

    let mut pairs_tested = 0usize;
    for enc_cap in &caps.encoders {
        for dec_cap in caps
            .decoders
            .iter()
            .filter(|d| d.codec == enc_cap.codec)
        {
            let mut enc = create_encoder(EncoderConfig {
                codec: enc_cap.codec,
                backend: enc_cap.backend,
                width: w,
                height: h,
                fps: 60,
                bitrate_kbps: 8_000,
                hdr: false,
                yuv444: false,
            })?;
            let mut dec = create_decoder(DecoderConfig {
                codec: dec_cap.codec,
                backend: dec_cap.backend,
                width: w,
                height: h,
                hdr: false,
                yuv444: false,
            })?;

            let pkt = encode_wait(&mut *enc, &src_frame, true, w, h)?;
            let decoded = match dec.decode(&pkt.data, pkt.pts_us)? {
                Some(frame) => frame,
                None => {
                    let pkt2 = encode_wait(&mut *enc, &src_frame, false, w, h)?;
                    dec.decode(&pkt2.data, pkt2.pts_us)?
                        .context("decoder produced no frame for colorbars keyframe")?
                }
            };
            verify_colorbars_sample(decoded, w, h, enc_cap.codec, enc_cap.backend, dec_cap.backend)?;
            pairs_tested += 1;
        }
    }
    if pairs_tested == 0 {
        bail!("no matching encoder/decoder pairs available for loopback verification");
    }
    Ok(())
}

fn cmd_stress_recreate(iterations: usize) -> Result<()> {
    let caps = run_probe_in_process_no_cache(None);
    let enc_cap = caps
        .encoders
        .first()
        .context("no encoder available for stress-recreate")?;
    let dec_cap = caps
        .decoders
        .iter()
        .find(|d| d.codec == enc_cap.codec)
        .context("no matching decoder available for stress-recreate")?;

    let w = 1280u32;
    let h = 720u32;
    let src = make_colorbars_bgra(w, h, 0);
    for iter in 0..iterations {
        let mut enc = create_encoder(EncoderConfig {
            codec: enc_cap.codec,
            backend: enc_cap.backend,
            width: w,
            height: h,
            fps: 60,
            bitrate_kbps: 8_000,
            hdr: false,
            yuv444: false,
        })?;
        let mut dec = create_decoder(DecoderConfig {
            codec: dec_cap.codec,
            backend: dec_cap.backend,
            width: w,
            height: h,
            hdr: false,
            yuv444: false,
        })?;

        for f_idx in 0..5u64 {
            let pkt = encode_wait(&mut *enc, &src, f_idx == 0, w, h)?;
            let _ = dec.decode(&pkt.data, pkt.pts_us)?;
        }
        drop(dec);
        drop(enc);
        if (iter + 1) % 10 == 0 || iter + 1 == iterations {
            println!(
                "[PASS] stress-recreate: {}/{} ({:?} -> {:?})",
                iter + 1,
                iterations,
                enc_cap.backend,
                dec_cap.backend
            );
        }
    }
    Ok(())
}

fn encode_wait(
    enc: &mut dyn fluxdesk_codec::VideoEncoder,
    frame: &CapturedFrame,
    force_idr: bool,
    width: u32,
    height: u32,
) -> Result<fluxdesk_codec::EncodedPacket> {
    if let Some(pkt) = enc.encode(frame, force_idr)? {
        return Ok(pkt);
    }
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut pumped = false;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
        if let Some(pkt) = enc.drain_pending()? {
            return Ok(pkt);
        }
        if !pumped && deadline.saturating_duration_since(Instant::now()) <= Duration::from_millis(470) {
            pumped = true;
            let next_pts = frame.pts_us().saturating_add(16_667);
            let pump_frame = make_colorbars_bgra(width, height, next_pts);
            if let Some(pkt) = enc.encode(&pump_frame, false)? {
                return Ok(pkt);
            }
        }
    }
    bail!("encoder timed out waiting for packet")
}

/// Build a 640x360 (or arbitrary WxH) 4-quadrant BGRA colorbars test image:
/// Top-Left = Red, Top-Right = Green, Bottom-Left = Blue, Bottom-Right = White.
fn make_colorbars_bgra(width: u32, height: u32, pts_us: u64) -> CapturedFrame {
    let stride = width * 4;
    let mut data = vec![0u8; (stride as usize) * (height as usize)];
    let hw = width / 2;
    let hh = height / 2;
    for y in 0..height {
        for x in 0..width {
            let off = ((y * width + x) * 4) as usize;
            let (b, g, r) = match (x < hw, y < hh) {
                (true, true) => (0u8, 0u8, 255u8),     // Red
                (false, true) => (0u8, 255u8, 0u8),    // Green
                (true, false) => (255u8, 0u8, 0u8),    // Blue
                (false, false) => (255u8, 255u8, 255u8), // White
            };
            data[off] = b;
            data[off + 1] = g;
            data[off + 2] = r;
            data[off + 3] = 255;
        }
    }
    CapturedFrame::CpuBuffer {
        width,
        height,
        stride,
        format: CapturePixelFormat::Bgra8Unorm,
        rotation: CaptureRotation::Identity,
        pts_us,
        data,
    }
}

fn verify_colorbars_sample(
    frame: DecodedVideoFrame,
    expected_w: u32,
    expected_h: u32,
    codec: VideoCodec,
    enc_backend: MediaBackend,
    dec_backend: MediaBackend,
) -> Result<()> {
    let (y_plane, uv_plane, y_stride, uv_stride, w, h, is_full_range) = match &frame {
        DecodedVideoFrame::CpuNv12 {
            y_plane,
            uv_plane,
            y_stride,
            uv_stride,
            width,
            height,
            is_full_range,
            ..
        } => (
            y_plane.clone(),
            uv_plane.clone(),
            *y_stride,
            *uv_stride,
            *width,
            *height,
            *is_full_range,
        ),
        DecodedVideoFrame::CpuYuv444 {
            y_plane,
            u_plane,
            v_plane,
            y_stride,
            u_stride,
            v_stride,
            width,
            height,
            is_full_range,
            ..
        } => {
            let cw = (*width as usize) / 2;
            let ch = (*height as usize) / 2;
            let uv_stride = cw * 2;
            let mut uv_plane = vec![128u8; uv_stride * ch];
            for row in 0..ch {
                for col in 0..cw {
                    uv_plane[row * uv_stride + col * 2] = u_plane[(row * 2) * (*u_stride) + col * 2];
                    uv_plane[row * uv_stride + col * 2 + 1] =
                        v_plane[(row * 2) * (*v_stride) + col * 2];
                }
            }
            (
                y_plane.clone(),
                uv_plane,
                *y_stride,
                uv_stride,
                *width,
                *height,
                *is_full_range,
            )
        }
        #[cfg(target_os = "windows")]
        DecodedVideoFrame::D3D11(d3d) => {
            let (y_plane, uv_plane) = fluxdesk_codec::windows::readback_d3d11_nv12_to_cpu(
                &d3d.device,
                &d3d.context,
                &d3d.texture,
                d3d.subresource_index,
                d3d.width,
                d3d.height,
            )?;
            let w = (d3d.width & !1) as usize;
            (
                y_plane,
                uv_plane,
                w,
                w,
                d3d.width,
                d3d.height,
                d3d.is_full_range,
            )
        }
        #[cfg(target_os = "macos")]
        DecodedVideoFrame::CvPixelBuffer { raw_ptr, .. } => {
            fluxdesk_codec::macos::readback_cv_pixel_buffer_nv12(*raw_ptr)
                .context("failed to read back CVPixelBuffer NV12 planes")?
        }
    };

    if w != expected_w || h != expected_h {
        bail!("loopback size mismatch: expected {expected_w}x{expected_h}, got {w}x{h}");
    }

    let sample_points = [
        ("Red", w / 4, h / 4, (255i32, 0i32, 0i32)),
        ("Green", (w * 3) / 4, h / 4, (0i32, 255i32, 0i32)),
        ("Blue", w / 4, (h * 3) / 4, (0i32, 0i32, 255i32)),
        ("White", (w * 3) / 4, (h * 3) / 4, (255i32, 255i32, 255i32)),
    ];

    let mut total_err = 0.0f32;
    for (name, sx, sy, (er, eg, eb)) in sample_points {
        let y_u8 = y_plane[(sy as usize) * y_stride + (sx as usize)] as f32;
        let u_u8 = uv_plane[((sy / 2) as usize) * uv_stride + ((sx / 2) as usize) * 2] as f32;
        let v_u8 = uv_plane[((sy / 2) as usize) * uv_stride + ((sx / 2) as usize) * 2 + 1] as f32;
        let (y_val, u_val, v_val) = if is_full_range {
            (y_u8 / 255.0, (u_u8 - 128.0) / 255.0, (v_u8 - 128.0) / 255.0)
        } else {
            (
                ((y_u8 - 16.0) / 219.0).clamp(0.0, 1.0),
                (u_u8 - 128.0) / 224.0,
                (v_u8 - 128.0) / 224.0,
            )
        };
        // BT.709 YUV -> RGB
        let r = ((y_val + 1.5748 * v_val).clamp(0.0, 1.0) * 255.0).round() as i32;
        let g = ((y_val - 0.187324 * u_val - 0.468124 * v_val).clamp(0.0, 1.0) * 255.0).round()
            as i32;
        let b = ((y_val + 1.8556 * u_val).clamp(0.0, 1.0) * 255.0).round() as i32;
        let err = ((r - er).abs() + (g - eg).abs() + (b - eb).abs()) as f32 / 3.0;
        total_err += err;
        if err > 25.0 {
            bail!(
                "Contract 3 color mismatch at {name} ({:?} -> {:?}): expected RGB({er},{eg},{eb}) got ({r},{g},{b}), err={err:.1}",
                enc_backend,
                dec_backend
            );
        }
    }

    let mean_err = total_err / 4.0;
    if mean_err >= 15.0 {
        bail!(
            "Contract 3 mean pixel error too high ({mean_err:.2} >= 15.0) for {:?} ({:?} -> {:?})",
            codec,
            enc_backend,
            dec_backend
        );
    }
    println!(
        "[PASS] loopback: {:?} ({} -> {}) mean_err={:.2}",
        codec,
        backend_cli_name(enc_backend),
        backend_cli_name(dec_backend),
        mean_err
    );
    Ok(())
}
