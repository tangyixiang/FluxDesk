#[cfg(target_os = "macos")]
pub mod macos_cursor;
#[cfg(target_os = "macos")]
pub mod macos_sck;
#[cfg(target_os = "windows")]
pub mod windows_dxgi;
#[cfg(target_os = "windows")]
pub mod windows_wgc;

use anyhow::Result;

/// Pixel layout of a captured desktop frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapturePixelFormat {
    Bgra8Unorm,
    Rgba16Float,
    Nv12,
}

/// Output rotation metadata reported by the OS display compositor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaptureRotation {
    #[default]
    Identity,
    Rotate90,
    Rotate180,
    Rotate270,
}

#[cfg(target_os = "windows")]
#[derive(Debug, Clone)]
pub struct D3D11CapturedFrame {
    pub device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    pub context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    pub texture: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    pub format: CapturePixelFormat,
    pub rotation: CaptureRotation,
    pub pts_us: u64,
    pub dirty_rect_count: usize,
}

#[cfg(target_os = "windows")]
unsafe impl Send for D3D11CapturedFrame {}
#[cfg(target_os = "windows")]
unsafe impl Sync for D3D11CapturedFrame {}

/// Captured desktop frame container supporting GPU zero-copy handles and CPU fallback.
#[derive(Debug)]
pub enum CapturedFrame {
    #[cfg(target_os = "windows")]
    D3D11(D3D11CapturedFrame),
    /// Generic raw GPU texture handle (used on macOS IOSurface or non-D3D11 backends).
    GpuHandle {
        raw_ptr: usize,
        width: u32,
        height: u32,
        format: CapturePixelFormat,
        rotation: CaptureRotation,
        pts_us: u64,
        dirty_rect_count: usize,
    },
    /// CPU memory fallback buffer (used only when GPU zero-copy is unavailable or in tests).
    CpuBuffer {
        width: u32,
        height: u32,
        stride: u32,
        format: CapturePixelFormat,
        rotation: CaptureRotation,
        pts_us: u64,
        data: Vec<u8>,
    },
}

#[cfg(target_os = "macos")]
impl Drop for CapturedFrame {
    fn drop(&mut self) {
        if let Self::GpuHandle { raw_ptr, .. } = self {
            let ptr = std::mem::replace(raw_ptr, 0);
            if ptr != 0 {
                #[link(name = "CoreFoundation", kind = "framework")]
                unsafe extern "C" {
                    fn CFRelease(cf: *const std::ffi::c_void);
                }
                unsafe {
                    CFRelease(ptr as *const std::ffi::c_void);
                }
            }
        }
    }
}

impl CapturedFrame {
    pub fn pts_us(&self) -> u64 {
        match self {
            #[cfg(target_os = "windows")]
            Self::D3D11(f) => f.pts_us,
            Self::GpuHandle { pts_us, .. } | Self::CpuBuffer { pts_us, .. } => *pts_us,
        }
    }

    pub fn set_pts_us(&mut self, next_pts_us: u64) {
        match self {
            #[cfg(target_os = "windows")]
            Self::D3D11(f) => f.pts_us = next_pts_us,
            Self::GpuHandle { pts_us, .. } | Self::CpuBuffer { pts_us, .. } => {
                *pts_us = next_pts_us;
            }
        }
    }

    pub fn dimensions(&self) -> (u32, u32) {
        match self {
            #[cfg(target_os = "windows")]
            Self::D3D11(f) => (f.width, f.height),
            Self::GpuHandle { width, height, .. } | Self::CpuBuffer { width, height, .. } => {
                (*width, *height)
            }
        }
    }
}

/// Captured hardware cursor update extracted alongside desktop frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedPointerShape {
    pub shape_hash: u64,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: i16,
    pub hotspot_y: i16,
    pub visible: bool,
    pub rgba32: Vec<u8>,
    /// Recognized OS standard cursor ID (when matched via `GetCursorInfo`), allowing the client
    /// to render a crisp local system cursor via `LoadCursorW` without bitmap scaling artifacts.
    pub system_cursor: Option<fluxdesk_proto::SystemCursorKind>,
}

/// Output produced by a single capture tick.
#[derive(Debug, Default)]
pub struct CaptureTick {
    pub frame: Option<CapturedFrame>,
    pub pointer_shape: Option<CapturedPointerShape>,
    pub pointer_position: Option<(i32, i32, bool)>,
    /// Hint emitted when host detects FPS/3D cursor hide or center-warp confinement.
    pub pointer_locked_hint: Option<bool>,
}

/// Parameters controlling a screen capture session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureConfig {
    pub display_id: Option<String>,
    pub target_fps: u32,
    pub capture_cursor_separately: bool,
    pub allow_wgc_fallback: bool,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            display_id: None,
            target_fps: 60,
            capture_cursor_separately: true,
            allow_wgc_fallback: true,
        }
    }
}

/// Unified trait for platform screen capturers (DXGI/WGC on Windows, ScreenCaptureKit on macOS).
pub trait ScreenCapturer: Send {
    fn backend_name(&self) -> &'static str;
    fn acquire_next(&mut self, timeout_ms: u32) -> Result<CaptureTick>;
    fn reconfigure(&mut self, config: CaptureConfig) -> Result<()>;

    /// Recover from a stalled capture backend that delivered zero frames before
    /// `FirstFrameTimeout` (e.g. hot-switch DXGI -> WGC on Windows).
    /// Returns `Ok(true)` when a backend switch or reinitialization was performed.
    fn recover_stalled(&mut self) -> Result<bool> {
        Ok(false)
    }
}

pub fn create_default_capturer(config: CaptureConfig) -> Result<Box<dyn ScreenCapturer>> {
    create_default_capturer_with_clock(config, std::time::Instant::now())
}

pub fn create_default_capturer_with_clock(
    config: CaptureConfig,
    started_at: std::time::Instant,
) -> Result<Box<dyn ScreenCapturer>> {
    #[cfg(target_os = "windows")]
    {
        match windows_dxgi::DxgiDesktopCapturer::new_with_clock(config.clone(), started_at) {
            Ok(cap) if config.allow_wgc_fallback => Ok(Box::new(
                AdaptiveWgcDxgiCapturer::from_dxgi_with_clock(config, cap, started_at),
            )),
            Ok(cap) => Ok(Box::new(cap)),
            Err(dxgi_err) if config.allow_wgc_fallback => {
                tracing::warn!(
                    "DXGI DuplicateOutput1 unavailable ({dxgi_err:#}); falling back to adaptive WGC (auto-switches to DXGI on UAC/Winlogon)"
                );
                Ok(Box::new(AdaptiveWgcDxgiCapturer::new_with_clock(
                    config, started_at,
                )?))
            }
            Err(dxgi_err) => Err(dxgi_err),
        }
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos_sck::MacOsSckCapturer::new_with_clock(
            config, started_at,
        )?))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (config, started_at);
        anyhow::bail!("native screen capturer not yet implemented on this OS")
    }
}

#[cfg(target_os = "windows")]
enum AdaptiveCaptureMode {
    /// Default low-latency DXGI Desktop Duplication; promotes to WGC if external software causes
    /// repeated `DXGI_ERROR_ACCESS_LOST` interruptions on the normal desktop.
    PrimaryDxgi(windows_dxgi::DxgiDesktopCapturer),
    /// WGC active for normal desktop with on-demand DXGI hot-switch during UAC / Lock Screen.
    WgcWithSecureDxgi {
        wgc: windows_wgc::WgcDesktopCapturer,
        dxgi_secure: Option<windows_dxgi::DxgiDesktopCapturer>,
    },
}

/// Adaptive Windows capturer that prefers DXGI Desktop Duplication on clean systems,
/// automatically hot-switches to WGC when DXGI experiences frequent `ACCESS_LOST` disruptions
/// (3+ times within 20s on non-secure desktop), and temporarily hot-switches WGC -> DXGI
/// whenever Windows enters the `Winlogon` secure desktop (UAC prompt / Lock Screen).
#[cfg(target_os = "windows")]
pub struct AdaptiveWgcDxgiCapturer {
    config: CaptureConfig,
    started_at: std::time::Instant,
    mode: AdaptiveCaptureMode,
}

#[cfg(target_os = "windows")]
impl AdaptiveWgcDxgiCapturer {
    pub fn new(config: CaptureConfig) -> Result<Self> {
        Self::new_with_clock(config, std::time::Instant::now())
    }

    pub fn new_with_clock(config: CaptureConfig, started_at: std::time::Instant) -> Result<Self> {
        let wgc = windows_wgc::WgcDesktopCapturer::new_with_clock(config.clone(), started_at)?;
        Ok(Self {
            config,
            started_at,
            mode: AdaptiveCaptureMode::WgcWithSecureDxgi {
                wgc,
                dxgi_secure: None,
            },
        })
    }

    pub fn from_dxgi(config: CaptureConfig, dxgi: windows_dxgi::DxgiDesktopCapturer) -> Self {
        Self::from_dxgi_with_clock(config, dxgi, std::time::Instant::now())
    }

    pub fn from_dxgi_with_clock(
        config: CaptureConfig,
        dxgi: windows_dxgi::DxgiDesktopCapturer,
        started_at: std::time::Instant,
    ) -> Self {
        Self {
            config,
            started_at,
            mode: AdaptiveCaptureMode::PrimaryDxgi(dxgi),
        }
    }
}

#[cfg(target_os = "windows")]
impl ScreenCapturer for AdaptiveWgcDxgiCapturer {
    fn backend_name(&self) -> &'static str {
        match &self.mode {
            AdaptiveCaptureMode::PrimaryDxgi(dxgi) => dxgi.backend_name(),
            AdaptiveCaptureMode::WgcWithSecureDxgi {
                wgc,
                dxgi_secure,
            } => {
                if dxgi_secure.is_some() {
                    "windows-dxgi-secure-hotswitch"
                } else {
                    wgc.backend_name()
                }
            }
        }
    }

    fn acquire_next(&mut self, timeout_ms: u32) -> Result<CaptureTick> {
        let promote_to_wgc = match &mut self.mode {
            AdaptiveCaptureMode::PrimaryDxgi(dxgi) => {
                let tick = dxgi.acquire_next(timeout_ms)?;
                if dxgi.frequent_access_lost() && !fluxdesk_platform::is_secure_desktop_active() {
                    true
                } else {
                    return Ok(tick);
                }
            }
            AdaptiveCaptureMode::WgcWithSecureDxgi { .. } => false,
        };

        if promote_to_wgc {
            tracing::warn!(
                "DXGI triggered frequent ACCESS_LOST (3+ in 20s); hot-switching to WGC capturer (DXGI retained for UAC/secure desktop)"
            );
            match windows_wgc::WgcDesktopCapturer::new_with_clock(
                self.config.clone(),
                self.started_at,
            ) {
                Ok(wgc) => {
                    self.mode = AdaptiveCaptureMode::WgcWithSecureDxgi {
                        wgc,
                        dxgi_secure: None,
                    };
                }
                Err(err) => {
                    tracing::warn!(
                        "WGC hot-switch unavailable ({err:#}); staying on DXGI capturer"
                    );
                    if let AdaptiveCaptureMode::PrimaryDxgi(dxgi) = &mut self.mode {
                        dxgi.clear_access_lost_history();
                    }
                    return Ok(CaptureTick::default());
                }
            }
        }

        if let AdaptiveCaptureMode::WgcWithSecureDxgi { wgc, dxgi_secure } = &mut self.mode {
            let secure_active = fluxdesk_platform::is_secure_desktop_active();
            if secure_active {
                if dxgi_secure.is_none() {
                    let _ = fluxdesk_platform::attach_thread_to_active_input_desktop();
                    if let Ok(dxgi) = windows_dxgi::DxgiDesktopCapturer::new_with_clock(
                        self.config.clone(),
                        self.started_at,
                    ) {
                        tracing::info!("hot-switched WGC -> DXGI for Winlogon/UAC secure desktop");
                        *dxgi_secure = Some(dxgi);
                    }
                }
                if let Some(dxgi) = dxgi_secure.as_mut() {
                    return dxgi.acquire_next(timeout_ms);
                }
            } else if dxgi_secure.is_some() {
                tracing::info!("exited secure desktop; returning DXGI -> WGC capturer");
                *dxgi_secure = None;
                let _ = fluxdesk_platform::attach_thread_to_active_input_desktop();
            }
            return wgc.acquire_next(timeout_ms);
        }

        Ok(CaptureTick::default())
    }

    fn reconfigure(&mut self, config: CaptureConfig) -> Result<()> {
        self.config = config.clone();
        match &mut self.mode {
            AdaptiveCaptureMode::PrimaryDxgi(dxgi) => dxgi.reconfigure(config),
            AdaptiveCaptureMode::WgcWithSecureDxgi { wgc, dxgi_secure } => {
                if let Some(dxgi) = dxgi_secure.as_mut() {
                    let _ = dxgi.reconfigure(config.clone());
                }
                wgc.reconfigure(config)
            }
        }
    }

    fn recover_stalled(&mut self) -> Result<bool> {
        let should_switch_to_wgc = match &mut self.mode {
            AdaptiveCaptureMode::PrimaryDxgi(dxgi) => {
                if fluxdesk_platform::is_secure_desktop_active() {
                    tracing::warn!(
                        "DXGI produced zero frames before FirstFrameTimeout on secure desktop; rebuilding DXGI duplication"
                    );
                    dxgi.init_duplication()?;
                    return Ok(true);
                }
                true
            }
            AdaptiveCaptureMode::WgcWithSecureDxgi { .. } => false,
        };
        if !should_switch_to_wgc {
            return Ok(false);
        }
        tracing::warn!(
            "DXGI produced zero frames before FirstFrameTimeout; hot-switching to WGC capturer (DXGI retained for UAC/secure desktop)"
        );
        let wgc = windows_wgc::WgcDesktopCapturer::new_with_clock(
            self.config.clone(),
            self.started_at,
        )?;
        self.mode = AdaptiveCaptureMode::WgcWithSecureDxgi {
            wgc,
            dxgi_secure: None,
        };
        Ok(true)
    }
}
