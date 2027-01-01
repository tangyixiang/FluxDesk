use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use fluxdesk_capture::{CapturePixelFormat, CaptureRotation, CapturedFrame};
use fluxdesk_platform::{DisplayManager, FluxDeskPaths};
use fluxdesk_proto::{CodecCapability, MediaBackend, VideoCodec};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::bitstream::{
    PROBE_CLIP_H264_1080P, PROBE_CLIP_HEVC_4K, PROBE_CLIP_HEVC_1080P, validate_keyframe_bitstream,
};
use crate::{DecoderConfig, EncoderConfig, create_decoder, create_encoder};

pub const CACHE_SCHEMA_VERSION: u32 = 10;
const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(12);
const SMOKE_ENCODE_TIMEOUT: Duration = Duration::from_millis(2000);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodecCapabilityCache {
    pub schema_version: u32,
    pub fingerprint: String,
    pub gpu_description: String,
    pub gpu_vendor_id: String,
    pub gpu_device_id: String,
    pub driver_version: String,
    pub encoders: Vec<CodecCapability>,
    pub decoders: Vec<CodecCapability>,
    #[serde(default)]
    pub probe_diagnostics: Vec<String>,
}

struct EnvFingerprint {
    fingerprint: String,
    gpu_description: String,
    gpu_vendor_id: String,
    gpu_device_id: String,
    driver_version: String,
    primary_width: u32,
    primary_height: u32,
}

static MEM_CACHE: OnceLock<Mutex<Option<CodecCapabilityCache>>> = OnceLock::new();
static PROBE_MUTEX: OnceLock<Mutex<()>> = OnceLock::new();

pub fn default_cache_path() -> Option<PathBuf> {
    FluxDeskPaths::discover()
        .ok()
        .map(|p| p.data_dir.join("codec_capability_cache.json"))
}

pub fn parse_backend_name(raw: &str) -> Option<MediaBackend> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "nvenc" | "ffmpeg_nvenc" => Some(MediaBackend::FfmpegNvenc),
        "amf" | "ffmpeg_amf" => Some(MediaBackend::FfmpegAmf),
        "qsv" | "ffmpeg_qsv" => Some(MediaBackend::FfmpegQsv),
        "mf" | "mft" | "ffmpeg_mf" => Some(MediaBackend::FfmpegMf),
        "openh264" | "ffmpeg_openh264" => Some(MediaBackend::FfmpegOpenH264),
        "vpx" | "vp9" | "ffmpeg_vpx" => Some(MediaBackend::FfmpegVpx),
        "d3d11va" | "ffmpeg_d3d11va" => Some(MediaBackend::FfmpegD3d11va),
        "sw" | "ffmpeg_sw" => Some(MediaBackend::FfmpegSw),
        "vt" | "macos_vt" => Some(MediaBackend::MacosVt),
        "android_mediacodec" | "mediacodec" => Some(MediaBackend::AndroidMediacodec),
        "ios_vt" => Some(MediaBackend::IosVt),
        _ => None,
    }
}

pub fn backend_cli_name(backend: MediaBackend) -> &'static str {
    match backend {
        MediaBackend::FfmpegNvenc => "ffmpeg_nvenc",
        MediaBackend::FfmpegAmf => "ffmpeg_amf",
        MediaBackend::FfmpegQsv => "ffmpeg_qsv",
        MediaBackend::FfmpegMf => "ffmpeg_mf",
        MediaBackend::FfmpegOpenH264 => "ffmpeg_openh264",
        MediaBackend::FfmpegVpx => "ffmpeg_vpx",
        MediaBackend::FfmpegD3d11va => "ffmpeg_d3d11va",
        MediaBackend::FfmpegSw => "ffmpeg_sw",
        MediaBackend::MacosVt => "macos_vt",
        MediaBackend::AndroidMediacodec => "android_mediacodec",
        MediaBackend::IosVt => "ios_vt",
    }
}

/// Fast non-blocking lookup of memory/disk codec capability cache.
/// Returns `None` on cold cache without spawning the `--probe-codecs` subprocess.
pub fn load_cached_capabilities_only(
    cache_path_override: Option<&Path>,
) -> Option<CodecCapabilityCache> {
    let resolved_path = cache_path_override
        .map(Path::to_path_buf)
        .or_else(default_cache_path);
    let env_fp = gather_env_fingerprint();

    let mem_lock = MEM_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = mem_lock.lock() {
        if let Some(cached) = guard.as_ref() {
            if cached.schema_version == CACHE_SCHEMA_VERSION
                && cached.fingerprint == env_fp.fingerprint
            {
                return Some(cached.clone());
            }
        }
    }

    if let Some(path) = resolved_path.as_ref() {
        if let Some(disk) = read_cache_file(path) {
            if is_cache_usable(&disk, &env_fp.fingerprint) {
                if let Ok(mut guard) = mem_lock.lock() {
                    *guard = Some(disk.clone());
                }
                return Some(disk);
            }
        }
    }
    None
}

/// Load capability matrix from disk cache when fingerprint matches, otherwise run
/// real 1-frame smoke probes inside an isolated child process (`--probe-codecs`).
pub fn load_or_probe_capabilities(cache_path_override: Option<&Path>) -> CodecCapabilityCache {
    if let Some(cached) = load_cached_capabilities_only(cache_path_override) {
        return cached;
    }

    let probe_lock = PROBE_MUTEX.get_or_init(|| Mutex::new(()));
    let _probe_guard = probe_lock.lock().unwrap_or_else(|e| e.into_inner());

    // Re-check after acquiring the single-flight probe lock in case a concurrent caller just finished.
    if let Some(cached) = load_cached_capabilities_only(cache_path_override) {
        return cached;
    }

    let resolved_path = cache_path_override
        .map(Path::to_path_buf)
        .or_else(default_cache_path);
    let env_fp = gather_env_fingerprint();
    let mem_lock = MEM_CACHE.get_or_init(|| Mutex::new(None));

    let fresh = probe_with_isolation(&env_fp);
    if let Some(path) = resolved_path.as_ref() {
        if should_persist_cache(&fresh) {
            if let Err(err) = write_cache_atomic(path, &fresh) {
                warn!(
                    "failed to persist codec capability cache to {}: {err:#}",
                    path.display()
                );
            }
        } else {
            warn!(
                "skipping disk cache write for hardware-less probe on GPU {} ({})",
                fresh.gpu_description, fresh.gpu_vendor_id
            );
        }
    }
    if let Ok(mut guard) = mem_lock.lock() {
        *guard = Some(fresh.clone());
    }
    fresh
}

/// Run real 1-frame smoke tests in the current process without reading or writing cache.
pub fn run_probe_in_process_no_cache(backend_filter: Option<MediaBackend>) -> CodecCapabilityCache {
    let env_fp = gather_env_fingerprint();
    let mut diagnostics = Vec::new();
    let encoders = probe_encoders_live(&env_fp, backend_filter, &mut diagnostics);
    let decoders = probe_decoders_live(backend_filter, &mut diagnostics);
    CodecCapabilityCache {
        schema_version: CACHE_SCHEMA_VERSION,
        fingerprint: env_fp.fingerprint,
        gpu_description: env_fp.gpu_description,
        gpu_vendor_id: env_fp.gpu_vendor_id,
        gpu_device_id: env_fp.gpu_device_id,
        driver_version: env_fp.driver_version,
        encoders,
        decoders,
        probe_diagnostics: diagnostics,
    }
}

/// Entry point invoked by `--probe-codecs --out <path> [--backend <name>]` subprocesses.
pub fn run_probe_cli(out_path: &Path, backend_filter: Option<MediaBackend>) -> Result<()> {
    let result = run_probe_in_process_no_cache(backend_filter);
    write_cache_atomic(out_path, &result)
}

fn expects_windows_hardware_codec(gpu_vendor_id: &str) -> bool {
    cfg!(target_os = "windows")
        && !gpu_vendor_id.eq_ignore_ascii_case("0x0000")
        && !gpu_vendor_id.eq_ignore_ascii_case("0x1414")
}

fn has_hardware_encoder_and_decoder(cache: &CodecCapabilityCache) -> bool {
    cache.encoders.iter().any(|c| c.is_hardware) && cache.decoders.iter().any(|c| c.is_hardware)
}

fn should_persist_cache(cache: &CodecCapabilityCache) -> bool {
    if cache.encoders.is_empty() || cache.decoders.is_empty() {
        return false;
    }
    if expects_windows_hardware_codec(&cache.gpu_vendor_id)
        && !has_hardware_encoder_and_decoder(cache)
    {
        return false;
    }
    true
}

fn is_cache_usable(cache: &CodecCapabilityCache, current_fp: &str) -> bool {
    cache.schema_version == CACHE_SCHEMA_VERSION
        && cache.fingerprint == current_fp
        && should_persist_cache(cache)
}

fn read_cache_file(path: &Path) -> Option<CodecCapabilityCache> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<CodecCapabilityCache>(&raw).ok()
}

fn write_cache_atomic(path: &Path, cache: &CodecCapabilityCache) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create cache dir {}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let json = serde_json::to_string_pretty(cache)?;
    std::fs::write(&tmp, json).with_context(|| format!("write temp cache {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("rename cache to {}", path.display()))?;
    Ok(())
}

fn is_probe_host_executable(exe: &Path) -> bool {
    let Some(stem) = exe.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    matches!(
        stem.to_ascii_lowercase().as_str(),
        "fluxdesk-gpui" | "fluxdesk-cli" | "fluxdesk" | "media_cli"
    )
}

fn probe_with_isolation(env_fp: &EnvFingerprint) -> CodecCapabilityCache {
    let Ok(exe) = std::env::current_exe() else {
        return run_probe_in_process_no_cache(None);
    };
    if !is_probe_host_executable(&exe) {
        return run_probe_in_process_no_cache(None);
    }

    let tmp_dir = std::env::temp_dir();
    let out_file = tmp_dir.join(format!("fluxdesk-probe-{}.json", std::process::id()));
    if let Ok(mut cache) = invoke_probe_child(&exe, &out_file, None) {
        let _ = std::fs::remove_file(&out_file);
        if cache.fingerprint != env_fp.fingerprint {
            cache.fingerprint = env_fp.fingerprint.clone();
        }
        return cache;
    }
    let _ = std::fs::remove_file(&out_file);

    warn!("full codec probe subprocess failed/crashed; isolating backends individually");
    let mut encoders = Vec::new();
    let mut decoders = Vec::new();
    let mut diagnostics = Vec::new();
    for &backend in all_platform_backends() {
        let part_file = tmp_dir.join(format!(
            "fluxdesk-probe-{}-{}.json",
            std::process::id(),
            backend_cli_name(backend)
        ));
        match invoke_probe_child(&exe, &part_file, Some(backend)) {
            Ok(part) => {
                encoders.extend(part.encoders);
                decoders.extend(part.decoders);
                diagnostics.extend(part.probe_diagnostics);
            }
            Err(err) => {
                let msg = format!("{backend:?}: isolated probe crashed/failed ({err:#})");
                warn!("{msg}");
                diagnostics.push(msg);
            }
        }
        let _ = std::fs::remove_file(&part_file);
    }

    encoders.sort_by_key(|c| c.priority);
    decoders.sort_by_key(|c| c.priority);

    CodecCapabilityCache {
        schema_version: CACHE_SCHEMA_VERSION,
        fingerprint: env_fp.fingerprint.clone(),
        gpu_description: env_fp.gpu_description.clone(),
        gpu_vendor_id: env_fp.gpu_vendor_id.clone(),
        gpu_device_id: env_fp.gpu_device_id.clone(),
        driver_version: env_fp.driver_version.clone(),
        encoders,
        decoders,
        probe_diagnostics: diagnostics,
    }
}

fn invoke_probe_child(
    exe: &Path,
    out_file: &Path,
    backend: Option<MediaBackend>,
) -> Result<CodecCapabilityCache> {
    let stderr_file = out_file.with_extension("stderr.log");
    let mut cmd = Command::new(exe);
    cmd.arg("--probe-codecs").arg("--out").arg(out_file);
    if let Some(b) = backend {
        cmd.arg("--backend").arg(backend_cli_name(b));
    }
    if let Ok(file) = std::fs::File::create(&stderr_file) {
        cmd.stderr(std::process::Stdio::from(file));
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawn probe subprocess {}", exe.display()))?;
    let deadline = Instant::now() + SUBPROCESS_TIMEOUT;
    let mut child_failed: Option<String> = None;
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                child_failed = Some(format!("probe subprocess exited with {status}"));
            }
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            child_failed = Some(format!(
                "probe subprocess timed out after {:?}",
                SUBPROCESS_TIMEOUT
            ));
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let stderr_log = std::fs::read_to_string(&stderr_file).unwrap_or_default();
    let _ = std::fs::remove_file(&stderr_file);
    if let Some(err_msg) = child_failed {
        let trimmed = stderr_log.trim();
        if !trimmed.is_empty() {
            warn!("codec probe subprocess stderr:\n{trimmed}");
        }
        bail!("{err_msg}");
    }

    let cache =
        read_cache_file(out_file).context("probe subprocess produced no readable output JSON")?;
    if !should_persist_cache(&cache) {
        let trimmed = stderr_log.trim();
        if !trimmed.is_empty() {
            warn!("codec probe subprocess diagnostics:\n{trimmed}");
        }
    }
    Ok(cache)
}

fn all_platform_backends() -> &'static [MediaBackend] {
    #[cfg(target_os = "windows")]
    {
        &[
            MediaBackend::FfmpegNvenc,
            MediaBackend::FfmpegAmf,
            MediaBackend::FfmpegQsv,
            MediaBackend::FfmpegMf,
            MediaBackend::FfmpegVpx,
            MediaBackend::FfmpegD3d11va,
            MediaBackend::FfmpegSw,
        ]
    }
    #[cfg(target_os = "macos")]
    {
        &[MediaBackend::MacosVt]
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        &[]
    }
}

#[cfg(target_os = "windows")]
fn cached_windows_hardware_gpus() -> Vec<crate::windows::GpuAdapterInfo> {
    static HW_GPU_CACHE: OnceLock<Mutex<Option<Vec<crate::windows::GpuAdapterInfo>>>> =
        OnceLock::new();
    let lock = HW_GPU_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = lock.lock() {
        if let Some(gpus) = guard.as_ref() {
            return gpus.clone();
        }
    }
    let gpus = crate::windows::enumerate_hardware_gpus();
    if !gpus.is_empty() {
        if let Ok(mut guard) = lock.lock() {
            *guard = Some(gpus.clone());
        }
    }
    gpus
}

fn compute_env_fingerprint_hash(
    gpu_vendor_id: &str,
    gpu_device_id: &str,
    driver_version: &str,
    primary_width: u32,
    primary_height: u32,
) -> String {
    // Hardware encoders always probe up to 3840x2160 and software encoders up to 1920x1200,
    // so display switches at or below 4K (e.g. match_client_resolution 4K <-> 2K or virtual
    // display mounts) must not invalidate the codec cache and trigger blocking re-probes.
    let fp_w = primary_width.max(3840);
    let fp_h = primary_height.max(2160);
    let raw_fp = format!(
        "{}|{}|{}|{}|{}x{}",
        env!("CARGO_PKG_VERSION"),
        gpu_vendor_id,
        gpu_device_id,
        driver_version,
        fp_w,
        fp_h
    );
    hex::encode(Sha256::digest(raw_fp.as_bytes()))
}

fn gather_env_fingerprint() -> EnvFingerprint {
    let displays = DisplayManager::list_displays().unwrap_or_default();
    let primary = displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| displays.first());
    let (primary_width, primary_height) = primary
        .map(|d| (d.width.max(1920), d.height.max(1080)))
        .unwrap_or((1920, 1080));

    #[cfg(target_os = "windows")]
    let (gpu_description, gpu_vendor_id, gpu_device_id, driver_version) = {
        let gpus = cached_windows_hardware_gpus();
        if gpus.is_empty() {
            (String::new(), String::new(), String::new(), String::new())
        } else {
            let desc = gpus
                .iter()
                .map(|g| g.description.as_str())
                .collect::<Vec<_>>()
                .join(" + ");
            let first = &gpus[0];
            let all_drivers = gpus
                .iter()
                .map(|g| format!("{}:{}:{}", g.vendor_id, g.device_id, g.driver_version))
                .collect::<Vec<_>>()
                .join(",");
            (
                desc,
                first.vendor_id.clone(),
                first.device_id.clone(),
                all_drivers,
            )
        }
    };

    #[cfg(target_os = "macos")]
    let (gpu_description, gpu_vendor_id, gpu_device_id, driver_version) = {
        let model = run_short_cmd("sysctl", &["-n", "hw.model"]).unwrap_or_default();
        let os_ver = run_short_cmd("sw_vers", &["-productVersion"]).unwrap_or_default();
        (
            if model.is_empty() {
                String::new()
            } else {
                format!("Apple {model}")
            },
            "0x106B".to_string(),
            model,
            os_ver,
        )
    };

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let (gpu_description, gpu_vendor_id, gpu_device_id, driver_version) =
        (String::new(), String::new(), String::new(), String::new());

    let fingerprint = compute_env_fingerprint_hash(
        &gpu_vendor_id,
        &gpu_device_id,
        &driver_version,
        primary_width,
        primary_height,
    );

    EnvFingerprint {
        fingerprint,
        gpu_description,
        gpu_vendor_id,
        gpu_device_id,
        driver_version,
        primary_width,
        primary_height,
    }
}

#[cfg(target_os = "macos")]
fn run_short_cmd(bin: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(bin).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn encoder_candidates() -> &'static [(VideoCodec, MediaBackend, bool, u8)] {
    #[cfg(target_os = "windows")]
    {
        &[
            (VideoCodec::Hevc, MediaBackend::FfmpegNvenc, true, 10),
            (VideoCodec::Hevc, MediaBackend::FfmpegAmf, true, 12),
            (VideoCodec::Hevc, MediaBackend::FfmpegQsv, true, 14),
            (VideoCodec::H264, MediaBackend::FfmpegNvenc, true, 20),
            (VideoCodec::H264, MediaBackend::FfmpegAmf, true, 22),
            (VideoCodec::H264, MediaBackend::FfmpegQsv, true, 24),
            (VideoCodec::Hevc, MediaBackend::FfmpegMf, true, 30),
            (VideoCodec::H264, MediaBackend::FfmpegMf, true, 35),
            (VideoCodec::Vp9, MediaBackend::FfmpegVpx, false, 95),
        ]
    }
    #[cfg(target_os = "macos")]
    {
        &[
            (VideoCodec::Hevc, MediaBackend::MacosVt, true, 10),
            (VideoCodec::H264, MediaBackend::MacosVt, true, 20),
        ]
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        &[]
    }
}

fn decoder_candidates() -> &'static [(VideoCodec, MediaBackend, bool, u8)] {
    #[cfg(target_os = "windows")]
    {
        &[
            (VideoCodec::Hevc, MediaBackend::FfmpegD3d11va, true, 10),
            (VideoCodec::H264, MediaBackend::FfmpegD3d11va, true, 20),
            (VideoCodec::Hevc, MediaBackend::FfmpegSw, false, 80),
            (VideoCodec::H264, MediaBackend::FfmpegSw, false, 85),
            (VideoCodec::Vp9, MediaBackend::FfmpegSw, false, 90),
        ]
    }
    #[cfg(target_os = "macos")]
    {
        &[
            (VideoCodec::Hevc, MediaBackend::MacosVt, true, 10),
            (VideoCodec::H264, MediaBackend::MacosVt, true, 20),
        ]
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        &[]
    }
}

fn probe_encoders_live(
    env_fp: &EnvFingerprint,
    backend_filter: Option<MediaBackend>,
    diagnostics: &mut Vec<String>,
) -> Vec<CodecCapability> {
    let mut caps: Vec<CodecCapability> = Vec::new();
    let pw = (env_fp.primary_width & !1).max(2);
    let ph = (env_fp.primary_height & !1).max(2);

    for &(codec, backend, is_hardware, priority) in encoder_candidates() {
        if backend_filter.is_some_and(|f| f != backend) {
            continue;
        }
        // FfmpegMf is strictly a fallback for GPUs whose native hardware encoder (NVENC/AMF/QSV)
        // failed; skip probing vendor MFTs when a native hardware encoder already passed for this codec.
        if backend == MediaBackend::FfmpegMf
            && backend_filter.is_none()
            && caps
                .iter()
                .any(|c| c.codec == codec && c.is_hardware && c.backend != MediaBackend::FfmpegMf)
        {
            continue;
        }
        if let Err(reason) = smoke_test_encoder(codec, backend, 1920, 1080, false) {
            if is_hardware {
                diagnostics.push(format!("{codec:?}/{backend:?}: {reason}"));
            }
            continue;
        }

        let mut max_w = 1920u32;
        let mut max_h = 1080u32;
        let mut extra_res = Vec::new();
        if is_hardware {
            if pw > 1920 || ph > 1080 {
                extra_res.push((pw, ph));
            }
            extra_res.push((2560, 1600));
            extra_res.push((3840, 2160));
        } else {
            extra_res.push((1920, 1200));
        }

        for (tw, th) in extra_res {
            if tw <= max_w && th <= max_h {
                continue;
            }
            if smoke_test_encoder(codec, backend, tw, th, false).is_ok()
                && (u64::from(tw) * u64::from(th)) >= (u64::from(max_w) * u64::from(max_h))
            {
                max_w = tw;
                max_h = th;
            }
        }

        let supports_yuv444 = backend == MediaBackend::FfmpegNvenc
            && smoke_test_encoder(codec, backend, 1920, 1080, true).is_ok();

        // Allow 60fps for multi-slice software decode (e.g. NVENC YUV 4:4:4 -> FfmpegSw).
        let max_fps = if is_hardware { 120 } else { 60 };
        info!(
            "probe encoder passed: {:?} ({:?}) max={}x{}@{}fps yuv444={}",
            codec, backend, max_w, max_h, max_fps, supports_yuv444
        );
        caps.push(CodecCapability {
            codec,
            backend,
            is_hardware,
            max_width: max_w,
            max_height: max_h,
            max_fps,
            priority,
            supports_yuv444,
        });
    }
    caps
}

fn probe_decoders_live(
    backend_filter: Option<MediaBackend>,
    diagnostics: &mut Vec<String>,
) -> Vec<CodecCapability> {
    let mut caps: Vec<CodecCapability> = Vec::new();
    for &(codec, backend, is_hardware, priority) in decoder_candidates() {
        if backend_filter.is_some_and(|f| f != backend) {
            continue;
        }
        let (max_w, max_h) = match codec {
            VideoCodec::H264 => {
                if smoke_test_decoder_clip(codec, backend, 1920, 1080, PROBE_CLIP_H264_1080P) {
                    (3840, 2160)
                } else {
                    if is_hardware {
                        diagnostics.push(format!("decode {codec:?}/{backend:?}: failed 1080p smoke clip"));
                    }
                    continue;
                }
            }
            VideoCodec::Hevc => {
                if !smoke_test_decoder_clip(codec, backend, 1920, 1080, PROBE_CLIP_HEVC_1080P) {
                    if is_hardware {
                        diagnostics.push(format!("decode {codec:?}/{backend:?}: failed 1080p smoke clip"));
                    }
                    continue;
                }
                if smoke_test_decoder_clip(codec, backend, 3840, 2160, PROBE_CLIP_HEVC_4K) {
                    (3840, 2160)
                } else {
                    (1920, 1080)
                }
            }
            VideoCodec::Vp9 => {
                if smoke_test_vp9_decoder(backend) {
                    (1920, 1200)
                } else {
                    continue;
                }
            }
        };

        // Allow 60fps for multi-slice software decode (e.g. NVENC YUV 4:4:4 -> FfmpegSw).
        let max_fps = if is_hardware { 120 } else { 60 };
        // FFmpeg software H.264/HEVC decoders natively decode YUV 4:4:4; D3D11VA does not.
        let supports_yuv444 =
            backend == MediaBackend::FfmpegSw && matches!(codec, VideoCodec::H264 | VideoCodec::Hevc);
        info!(
            "probe decoder passed: {:?} ({:?}) max={}x{} yuv444={}",
            codec, backend, max_w, max_h, supports_yuv444
        );
        caps.push(CodecCapability {
            codec,
            backend,
            is_hardware,
            max_width: max_w,
            max_height: max_h,
            max_fps,
            priority,
            supports_yuv444,
        });
    }
    caps
}

fn smoke_test_encoder(
    codec: VideoCodec,
    backend: MediaBackend,
    width: u32,
    height: u32,
    yuv444: bool,
) -> std::result::Result<(), String> {
    let mut enc = match create_encoder(EncoderConfig {
        codec,
        backend,
        width,
        height,
        fps: 60,
        bitrate_kbps: 8_000,
        hdr: false,
        yuv444,
    }) {
        Ok(enc) => enc,
        Err(err) => {
            let msg = format!("create failed {}x{} yuv444={}: {}", width, height, yuv444, err);
            warn!("probe encoder {:?} ({:?}): {}", codec, backend, msg);
            eprintln!("probe encoder {:?} ({:?}): {}", codec, backend, msg);
            return Err(msg);
        }
    };

    let frame = make_solid_bgra_frame(width, height, 0);
    let start = Instant::now();
    let mut packet = match enc.encode(&frame, true) {
        Ok(p) => p,
        Err(err) => {
            let msg = format!("encode failed {}x{}: {}", width, height, err);
            warn!("probe encoder {:?} ({:?}): {}", codec, backend, msg);
            eprintln!("probe encoder {:?} ({:?}): {}", codec, backend, msg);
            return Err(msg);
        }
    };
    let mut pumped_second = false;
    while packet.is_none() && start.elapsed() < SMOKE_ENCODE_TIMEOUT {
        std::thread::sleep(Duration::from_millis(5));
        match enc.drain_pending() {
            Ok(Some(p)) => {
                packet = Some(p);
                break;
            }
            Ok(None) => {
                if !pumped_second && start.elapsed() >= Duration::from_millis(30) {
                    pumped_second = true;
                    let frame2 = make_solid_bgra_frame(width, height, 16_667);
                    match enc.encode(&frame2, false) {
                        Ok(Some(p)) => {
                            packet = Some(p);
                            break;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            let msg = format!("second-frame pump failed {}x{}: {}", width, height, err);
                            warn!("probe encoder {:?} ({:?}): {}", codec, backend, msg);
                            eprintln!("probe encoder {:?} ({:?}): {}", codec, backend, msg);
                            return Err(msg);
                        }
                    }
                }
            }
            Err(err) => {
                let msg = format!("drain failed {}x{}: {}", width, height, err);
                warn!("probe encoder {:?} ({:?}): {}", codec, backend, msg);
                eprintln!("probe encoder {:?} ({:?}): {}", codec, backend, msg);
                return Err(msg);
            }
        }
    }
    let Some(pkt) = packet else {
        let msg = format!("timed out without packet {}x{}", width, height);
        warn!("probe encoder {:?} ({:?}): {}", codec, backend, msg);
        eprintln!("probe encoder {:?} ({:?}): {}", codec, backend, msg);
        return Err(msg);
    };
    let valid = pkt.is_keyframe && validate_keyframe_bitstream(codec, &pkt.data);
    if !valid {
        let msg = format!(
            "invalid/non-keyframe packet {}x{} is_keyframe={} bytes={}",
            width,
            height,
            pkt.is_keyframe,
            pkt.data.len()
        );
        warn!("probe encoder {:?} ({:?}): {}", codec, backend, msg);
        eprintln!("probe encoder {:?} ({:?}): {}", codec, backend, msg);
        return Err(msg);
    }
    Ok(())
}

fn smoke_test_decoder_clip(
    codec: VideoCodec,
    backend: MediaBackend,
    width: u32,
    height: u32,
    clip: &[u8],
) -> bool {
    let Ok(mut dec) = create_decoder(DecoderConfig {
        codec,
        backend,
        width,
        height,
        hdr: false,
        yuv444: false,
    }) else {
        return false;
    };
    match dec.decode(clip, 1_000) {
        Ok(Some(_)) => true,
        Ok(None) => matches!(dec.decode(clip, 2_000), Ok(Some(_))),
        Err(_) => false,
    }
}

fn smoke_test_vp9_decoder(backend: MediaBackend) -> bool {
    let Ok(mut enc) = create_encoder(EncoderConfig {
        codec: VideoCodec::Vp9,
        backend: MediaBackend::FfmpegVpx,
        width: 320,
        height: 180,
        fps: 30,
        bitrate_kbps: 1_500,
        hdr: false,
        yuv444: false,
    }) else {
        return false;
    };
    let frame = make_solid_bgra_frame(320, 180, 0);
    let Ok(Some(pkt)) = enc.encode(&frame, true) else {
        return false;
    };
    smoke_test_decoder_clip(VideoCodec::Vp9, backend, 320, 180, &pkt.data)
}

pub fn make_solid_bgra_frame(width: u32, height: u32, pts_us: u64) -> CapturedFrame {
    let stride = width * 4;
    let mut data = vec![0u8; (stride as usize) * (height as usize)];
    for px in data.chunks_exact_mut(4) {
        px[0] = 0x40;
        px[1] = 0x20;
        px[2] = 0x10;
        px[3] = 0xFF;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_sw_cap(codec: VideoCodec, backend: MediaBackend) -> CodecCapability {
        CodecCapability {
            codec,
            backend,
            is_hardware: false,
            max_width: 1920,
            max_height: 1080,
            max_fps: 30,
            priority: 90,
            supports_yuv444: false,
        }
    }

    #[test]
    fn cache_validation_rejects_old_schema_and_hw_empty_windows_gpu_cache() {
        let mut cache = CodecCapabilityCache {
            schema_version: CACHE_SCHEMA_VERSION - 1,
            fingerprint: "fp1".to_string(),
            gpu_description: "NVIDIA Quadro P1000".to_string(),
            gpu_vendor_id: "0x10DE".to_string(),
            gpu_device_id: "0x1CB1".to_string(),
            driver_version: "31.0".to_string(),
            encoders: vec![dummy_sw_cap(VideoCodec::H264, MediaBackend::FfmpegOpenH264)],
            decoders: vec![dummy_sw_cap(VideoCodec::H264, MediaBackend::FfmpegSw)],
            probe_diagnostics: Vec::new(),
        };
        assert!(!is_cache_usable(&cache, "fp1"));

        cache.schema_version = CACHE_SCHEMA_VERSION;
        if cfg!(target_os = "windows") {
            assert!(!is_cache_usable(&cache, "fp1"));
            assert!(!should_persist_cache(&cache));
        }

        cache.decoders.push(CodecCapability {
            codec: VideoCodec::H264,
            backend: MediaBackend::FfmpegD3d11va,
            is_hardware: true,
            max_width: 3840,
            max_height: 2160,
            max_fps: 60,
            priority: 20,
            supports_yuv444: false,
        });
        if cfg!(target_os = "windows") {
            assert!(!is_cache_usable(&cache, "fp1"));
            assert!(!should_persist_cache(&cache));
        }

        cache.encoders.push(CodecCapability {
            codec: VideoCodec::Hevc,
            backend: MediaBackend::FfmpegNvenc,
            is_hardware: true,
            max_width: 3840,
            max_height: 2160,
            max_fps: 60,
            priority: 10,
            supports_yuv444: true,
        });
        assert!(is_cache_usable(&cache, "fp1"));
        assert!(should_persist_cache(&cache));
    }

    #[test]
    fn load_cached_only_returns_none_for_missing_file_without_blocking() {
        let missing = std::env::temp_dir().join(format!(
            "fluxdesk-missing-cache-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&missing);
        let t0 = Instant::now();
        let res = load_cached_capabilities_only(Some(&missing));
        // If MEM_CACHE is empty in a fresh test process, missing disk file returns None immediately.
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "load_cached_capabilities_only took unexpectedly long: {elapsed:?}"
        );
        if let Some(c) = res {
            assert_eq!(c.schema_version, CACHE_SCHEMA_VERSION);
        }
    }

    #[test]
    fn default_windows_candidates_exclude_openh264() {
        assert!(
            !all_platform_backends().contains(&MediaBackend::FfmpegOpenH264),
            "FfmpegOpenH264 must not be in default probe backends"
        );
        assert!(
            encoder_candidates()
                .iter()
                .all(|(_, backend, _, _)| *backend != MediaBackend::FfmpegOpenH264),
            "FfmpegOpenH264 must not be in default encoder candidates"
        );
    }

    #[test]
    fn fingerprint_stable_across_standard_resolution_switches() {
        let fp_1080 = compute_env_fingerprint_hash("0x10DE", "0x1CB1", "31.0", 1920, 1080);
        let fp_1440 = compute_env_fingerprint_hash("0x10DE", "0x1CB1", "31.0", 2560, 1440);
        let fp_4k = compute_env_fingerprint_hash("0x10DE", "0x1CB1", "31.0", 3840, 2160);
        let fp_5k = compute_env_fingerprint_hash("0x10DE", "0x1CB1", "31.0", 5120, 2880);
        assert_eq!(fp_1080, fp_1440);
        assert_eq!(fp_1440, fp_4k);
        assert_ne!(fp_4k, fp_5k);
    }
}
