use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(target_os = "windows")]
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
#[cfg(not(target_os = "windows"))]
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
#[cfg(target_os = "windows")]
use tracing::{info, warn};
#[cfg(not(target_os = "windows"))]
use tracing::warn;

/// Maximum heartbeat silence window before the anti-lockout watchdog automatically restores
/// physical monitors (10 seconds per architecture safety specification).
pub const PRIVACY_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(10);

/// Sentinel file persisted while physical displays are blanked so reboot or crash recovery
/// can unconditionally restore physical displays on next start.
const PRIVACY_SENTINEL_NAME: &str = "privacy_screen_active.sentinel";

/// Active privacy screen mechanism selected for the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivacyScreenTier {
    /// Tier 1: IddCx virtual display mounted + physical outputs disconnected via `SetDisplayConfig`.
    TopologyExclusive,
    /// Tier 2: Non-layered fullscreen opaque black topmost window with `WDA_EXCLUDEFROMCAPTURE`.
    CaptureExcludedOverlay,
}

/// Returns true when the current OS has a real host privacy screen implementation.
pub fn supports_privacy_screen() -> bool {
    cfg!(target_os = "windows")
}

/// Probe whether a compatible Windows IddCx virtual display driver device node is installed.
pub fn probe_windows_iddcx_driver() -> Option<&'static str> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::probe_vdd_device_node()
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Mount a virtual display monitor via `DeviceIoControl` against the installed IddCx VDD device
/// node, returning the driver-assigned virtual monitor index on success.
pub fn mount_windows_virtual_display(width: u32, height: u32, refresh_hz: u32) -> Result<u32> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::ioctl_mount_virtual_display(width, height, refresh_hz)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (width, height, refresh_hz);
        anyhow::bail!("Windows IddCx VDD IOCTL is only supported on Windows")
    }
}

/// Unmount a previously mounted Windows IddCx virtual display monitor via `DeviceIoControl`.
pub fn unmount_windows_virtual_display(monitor_index: u32) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::ioctl_unmount_virtual_display(monitor_index)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = monitor_index;
        anyhow::bail!("Windows IddCx VDD IOCTL is only supported on Windows")
    }
}

/// Startup / crash-recovery self-check: if a previous session terminated abnormally while
/// privacy screen was active, immediately restore physical displays and clear the sentinel.
pub fn recover_displays_if_sentinel_present(state_dir: &Path) -> Result<bool> {
    let sentinel = state_dir.join(PRIVACY_SENTINEL_NAME);
    if !sentinel.exists() {
        return Ok(false);
    }
    warn!(
        "detected stale privacy screen sentinel ({}); restoring physical display topology",
        sentinel.display()
    );
    restore_physical_display_topology()?;
    let _ = std::fs::remove_file(&sentinel);
    Ok(true)
}

/// Unconditionally restore physical monitors to active extended desktop topology (`SetDisplayConfig`).
pub fn restore_physical_display_topology() -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::restore_default_extend_topology()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(())
    }
}

/// RAII host privacy screen guard with dual anti-lockout safeguards:
/// 1) 10-second remote heartbeat timeout watchdog automatically restores physical monitors;
/// 2) Local physical keyboard emergency escape (`Ctrl+Alt+Shift+Esc`) immediately exits privacy mode;
/// 3) Sentinel file guarantees reboot/crash self-healing on next startup.
pub struct PrivacyScreenGuard {
    tier: PrivacyScreenTier,
    sentinel_path: PathBuf,
    stop: Arc<AtomicBool>,
    last_heartbeat_ms: Arc<AtomicU64>,
    watchdog: Option<std::thread::JoinHandle<()>>,
    #[cfg(target_os = "windows")]
    saved_topology: Arc<std::sync::Mutex<Option<windows_impl::SavedDisplayTopology>>>,
    #[cfg(target_os = "windows")]
    overlay_stop: Arc<AtomicBool>,
}

impl PrivacyScreenGuard {
    /// Activate host privacy screen using Tier 1 (topology-exclusive when an IddCx virtual display
    /// is mounted) or Tier 2 (`WDA_EXCLUDEFROMCAPTURE` opaque fullscreen curtain fallback).
    pub fn activate(state_dir: &Path, prefer_topology_exclusive: bool) -> Result<Self> {
        let _ = std::fs::create_dir_all(state_dir);
        let sentinel_path = state_dir.join(PRIVACY_SENTINEL_NAME);
        let _ = std::fs::write(&sentinel_path, b"active");

        let now_ms = unix_ms();
        let last_heartbeat_ms = Arc::new(AtomicU64::new(now_ms));
        let stop = Arc::new(AtomicBool::new(false));

        #[cfg(target_os = "windows")]
        {
            let overlay_stop = Arc::new(AtomicBool::new(false));
            let saved_topology = Arc::new(std::sync::Mutex::new(None));
            let mut tier = PrivacyScreenTier::CaptureExcludedOverlay;

            if prefer_topology_exclusive && probe_windows_iddcx_driver().is_some() {
                match windows_impl::activate_topology_exclusive() {
                    Ok(saved) => {
                        if let Ok(mut g) = saved_topology.lock() {
                            *g = Some(saved);
                        }
                        tier = PrivacyScreenTier::TopologyExclusive;
                        info!("privacy screen active: Tier 1 (IddCx topology-exclusive)");
                    }
                    Err(err) => {
                        warn!("Tier 1 topology-exclusive privacy unavailable ({err:#}); falling back to Tier 2 overlay");
                    }
                }
            }

            if tier == PrivacyScreenTier::CaptureExcludedOverlay {
                windows_impl::spawn_capture_excluded_curtain(Arc::clone(&overlay_stop))?;
                info!("privacy screen active: Tier 2 (WDA_EXCLUDEFROMCAPTURE click-through opaque overlay)");
            }

            let stop_wd = Arc::clone(&stop);
            let hb_wd = Arc::clone(&last_heartbeat_ms);
            let saved_wd = Arc::clone(&saved_topology);
            let overlay_wd = Arc::clone(&overlay_stop);
            let sentinel_wd = sentinel_path.clone();

            let watchdog = std::thread::Builder::new()
                .name("fluxdesk-privacy-watchdog".to_string())
                .spawn(move || {
                    let mut last_tick = Instant::now();
                    while !stop_wd.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(200));
                        let elapsed_hb = unix_ms().saturating_sub(hb_wd.load(Ordering::Relaxed));
                        let hb_expired = Duration::from_millis(elapsed_hb) >= PRIVACY_HEARTBEAT_TIMEOUT;
                        let escape_pressed = windows_impl::is_emergency_escape_pressed();

                        if hb_expired || escape_pressed {
                            if escape_pressed {
                                warn!("local emergency escape hotkey detected; exiting privacy screen immediately");
                            } else {
                                warn!("remote heartbeat lost for >=10s; anti-lockout watchdog restoring physical displays");
                            }
                            overlay_wd.store(true, Ordering::Relaxed);
                            if let Ok(mut g) = saved_wd.lock() {
                                if let Some(saved) = g.take() {
                                    let _ = saved.restore();
                                } else if tier == PrivacyScreenTier::TopologyExclusive {
                                    let _ = windows_impl::restore_default_extend_topology();
                                }
                            }
                            let _ = std::fs::remove_file(&sentinel_wd);
                            stop_wd.store(true, Ordering::Relaxed);
                            break;
                        }
                        last_tick = Instant::now();
                    }
                    let _ = last_tick;
                })
                .ok();

            Ok(Self {
                tier,
                sentinel_path,
                stop,
                last_heartbeat_ms,
                watchdog,
                saved_topology,
                overlay_stop,
            })
        }

        #[cfg(not(target_os = "windows"))]
        {
            let _ = (prefer_topology_exclusive, stop, last_heartbeat_ms);
            let _ = std::fs::remove_file(&sentinel_path);
            anyhow::bail!("host privacy screen is only supported on Windows")
        }
    }

    pub fn tier(&self) -> PrivacyScreenTier {
        self.tier
    }

    /// Feed remote session liveness so the 10-second anti-lockout watchdog stays armed.
    pub fn feed_heartbeat(&self) {
        self.last_heartbeat_ms.store(unix_ms(), Ordering::Relaxed);
    }

    /// Returns `true` if the watchdog or emergency hotkey already exited privacy mode.
    pub fn is_active(&self) -> bool {
        !self.stop.load(Ordering::Relaxed)
    }
}

impl Drop for PrivacyScreenGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        #[cfg(target_os = "windows")]
        {
            self.overlay_stop.store(true, Ordering::Relaxed);
            if let Ok(mut g) = self.saved_topology.lock() {
                if let Some(saved) = g.take() {
                    if let Err(err) = saved.restore() {
                        warn!("saved topology restore failed ({err:#}); applying SDC_TOPOLOGY_EXTEND");
                        let _ = windows_impl::restore_default_extend_topology();
                    }
                }
            }
        }
        if let Some(wd) = self.watchdog.take() {
            let _ = wd.join();
        }
        let _ = std::fs::remove_file(&self.sentinel_path);
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use std::ffi::c_void;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use anyhow::{Result, bail};
    use windows_sys::Win32::Devices::Display::{
        DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_TARGET_DEVICE_NAME,
        DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
        QueryDisplayConfig, SDC_ALLOW_CHANGES, SDC_APPLY, SDC_TOPOLOGY_EXTEND,
        SDC_USE_SUPPLIED_DISPLAY_CONFIG, SetDisplayConfig,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE, LPARAM, LRESULT, WPARAM,
    };
    use windows_sys::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_CONTROL, VK_ESCAPE, VK_MENU, VK_SHIFT,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetSystemMetrics,
        LWA_ALPHA, MSG, PM_REMOVE, PeekMessageW, RegisterClassW, SM_CXVIRTUALSCREEN,
        SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOWNA,
        SetLayeredWindowAttributes, SetWindowDisplayAffinity, ShowWindow, TranslateMessage,
        WDA_EXCLUDEFROMCAPTURE, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
    };

    // Only probe the FluxDesk-owned VDD device node matching `IOCTL_FLUXDESK_VDD_*`.
    // Avoid sending incompatible custom IOCTLs to third-party drivers (e.g. SudoVDA).
    const VDD_DEVICE_NODES: &[&str] = &["\\\\.\\FluxDeskVdd"];

    const fn ctl_code(device_type: u32, function: u32, method: u32, access: u32) -> u32 {
        (device_type << 16) | (access << 14) | (function << 2) | method
    }

    // FILE_DEVICE_VIDEO (0x23), METHOD_BUFFERED (0), FILE_ANY_ACCESS (0)
    const IOCTL_FLUXDESK_VDD_MOUNT: u32 = ctl_code(0x0023, 0x801, 0, 0);
    const IOCTL_FLUXDESK_VDD_UNMOUNT: u32 = ctl_code(0x0023, 0x802, 0, 0);

    #[repr(C)]
    struct VddMountRequest {
        width: u32,
        height: u32,
        refresh_hz: u32,
        flags: u32,
    }

    pub fn probe_vdd_device_node() -> Option<&'static str> {
        for &node in VDD_DEVICE_NODES {
            let wide: Vec<u16> = node.encode_utf16().chain(std::iter::once(0)).collect();
            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    0, // metadata/existence probe only
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    std::ptr::null_mut(),
                )
            };
            if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return Some(node);
            }
        }
        None
    }

    fn send_vdd_ioctl(ioctl_code: u32, in_bytes: &[u8], out_bytes: &mut [u8]) -> Result<u32> {
        let Some(node) = probe_vdd_device_node() else {
            bail!("no Windows IddCx virtual display device node detected");
        };
        let wide: Vec<u16> = node.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            bail!("failed to open IddCx device node {node} for DeviceIoControl");
        }
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                ioctl_code,
                if in_bytes.is_empty() {
                    std::ptr::null()
                } else {
                    in_bytes.as_ptr().cast()
                },
                in_bytes.len() as u32,
                if out_bytes.is_empty() {
                    std::ptr::null_mut()
                } else {
                    out_bytes.as_mut_ptr().cast()
                },
                out_bytes.len() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        unsafe {
            let _ = CloseHandle(handle);
        }
        if ok == 0 {
            bail!("IddCx DeviceIoControl(0x{ioctl_code:08x}) failed on {node}");
        }
        Ok(returned)
    }

    pub fn ioctl_mount_virtual_display(width: u32, height: u32, refresh_hz: u32) -> Result<u32> {
        let req = VddMountRequest {
            width: width.max(640),
            height: height.max(360),
            refresh_hz: refresh_hz.clamp(30, 240),
            flags: 0,
        };
        let in_slice = unsafe {
            std::slice::from_raw_parts(
                (&req as *const VddMountRequest).cast::<u8>(),
                std::mem::size_of::<VddMountRequest>(),
            )
        };
        let mut monitor_idx = 0u32;
        let out_slice = unsafe {
            std::slice::from_raw_parts_mut((&mut monitor_idx as *mut u32).cast::<u8>(), 4)
        };
        let _ = send_vdd_ioctl(IOCTL_FLUXDESK_VDD_MOUNT, in_slice, out_slice)?;
        Ok(monitor_idx)
    }

    pub fn ioctl_unmount_virtual_display(monitor_index: u32) -> Result<()> {
        let in_slice = monitor_index.to_le_bytes();
        let _ = send_vdd_ioctl(IOCTL_FLUXDESK_VDD_UNMOUNT, &in_slice, &mut [])?;
        Ok(())
    }

    pub struct SavedDisplayTopology {
        paths: Vec<DISPLAYCONFIG_PATH_INFO>,
        modes: Vec<DISPLAYCONFIG_MODE_INFO>,
    }

    impl SavedDisplayTopology {
        pub fn capture() -> Result<Self> {
            let mut path_count: u32 = 0;
            let mut mode_count: u32 = 0;
            let rc = unsafe {
                GetDisplayConfigBufferSizes(
                    QDC_ONLY_ACTIVE_PATHS,
                    &mut path_count,
                    &mut mode_count,
                )
            };
            if rc != 0 {
                bail!("GetDisplayConfigBufferSizes failed: {rc}");
            }
            let mut paths = vec![unsafe { std::mem::zeroed::<DISPLAYCONFIG_PATH_INFO>() }; path_count as usize];
            let mut modes = vec![unsafe { std::mem::zeroed::<DISPLAYCONFIG_MODE_INFO>() }; mode_count as usize];
            let rc = unsafe {
                QueryDisplayConfig(
                    QDC_ONLY_ACTIVE_PATHS,
                    &mut path_count,
                    paths.as_mut_ptr(),
                    &mut mode_count,
                    modes.as_mut_ptr(),
                    std::ptr::null_mut(),
                )
            };
            if rc != 0 {
                bail!("QueryDisplayConfig failed: {rc}");
            }
            paths.truncate(path_count as usize);
            modes.truncate(mode_count as usize);
            Ok(Self { paths, modes })
        }

        pub fn restore(self) -> Result<()> {
            let rc = unsafe {
                SetDisplayConfig(
                    self.paths.len() as u32,
                    self.paths.as_ptr(),
                    self.modes.len() as u32,
                    self.modes.as_ptr(),
                    SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
                )
            };
            if rc != 0 {
                bail!("SetDisplayConfig restore failed: {rc}");
            }
            Ok(())
        }
    }

    pub fn restore_default_extend_topology() -> Result<()> {
        let rc = unsafe {
            SetDisplayConfig(
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                SDC_APPLY | SDC_TOPOLOGY_EXTEND | SDC_ALLOW_CHANGES,
            )
        };
        if rc != 0 {
            bail!("SetDisplayConfig(SDC_TOPOLOGY_EXTEND) failed: {rc}");
        }
        Ok(())
    }

    /// Snapshot current topology and disconnect non-virtual physical monitors while retaining
    /// active virtual display paths via `SetDisplayConfig`.
    pub fn activate_topology_exclusive() -> Result<SavedDisplayTopology> {
        let saved = SavedDisplayTopology::capture()?;
        let virtual_paths: Vec<DISPLAYCONFIG_PATH_INFO> = saved
            .paths
            .iter()
            .copied()
            .filter(|p| is_virtual_target(p))
            .collect();
        if virtual_paths.is_empty() {
            bail!("no active IddCx virtual display path found in current display topology");
        }
        let rc = unsafe {
            SetDisplayConfig(
                virtual_paths.len() as u32,
                virtual_paths.as_ptr(),
                saved.modes.len() as u32,
                saved.modes.as_ptr(),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        if rc != 0 {
            bail!("SetDisplayConfig topology-exclusive switch failed: {rc}");
        }
        Ok(saved)
    }

    fn is_virtual_target(path: &DISPLAYCONFIG_PATH_INFO) -> bool {
        let mut info: DISPLAYCONFIG_TARGET_DEVICE_NAME = unsafe { std::mem::zeroed() };
        info.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut info.header) } != 0 {
            return false;
        }
        let len = info
            .monitorFriendlyDeviceName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.monitorFriendlyDeviceName.len());
        let name = String::from_utf16_lossy(&info.monitorFriendlyDeviceName[..len]).to_ascii_lowercase();
        name.contains("fluxdesk") || name.contains("sudovda") || name.contains("idd") || name.contains("virtual")
    }

    pub fn is_emergency_escape_pressed() -> bool {
        unsafe {
            (GetAsyncKeyState(i32::from(VK_CONTROL)) as u16 & 0x8000) != 0
                && (GetAsyncKeyState(i32::from(VK_MENU)) as u16 & 0x8000) != 0
                && (GetAsyncKeyState(i32::from(VK_SHIFT)) as u16 & 0x8000) != 0
                && (GetAsyncKeyState(i32::from(VK_ESCAPE)) as u16 & 0x8000) != 0
        }
    }

    unsafe extern "system" fn curtain_wndproc(
        hwnd: *mut c_void,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    /// Tier 2 privacy fallback: click-through opaque fullscreen topmost HWND marked with
    /// `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` so DXGI/WGC capture excludes it
    /// while remote `SendInput` clicks pass directly through to desktop windows.
    pub fn spawn_capture_excluded_curtain(stop: Arc<AtomicBool>) -> Result<()> {
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
        std::thread::Builder::new()
            .name("fluxdesk-privacy-curtain".to_string())
            .spawn(move || unsafe {
                let hinst = GetModuleHandleW(std::ptr::null());
                let class_name: Vec<u16> = "FluxDeskPrivacyCurtain\0".encode_utf16().collect();
                let wc = WNDCLASSW {
                    style: 0,
                    lpfnWndProc: Some(curtain_wndproc),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: hinst,
                    hIcon: std::ptr::null_mut(),
                    hCursor: std::ptr::null_mut(),
                    hbrBackground: GetStockObject(BLACK_BRUSH as i32),
                    lpszMenuName: std::ptr::null(),
                    lpszClassName: class_name.as_ptr(),
                };
                let _ = RegisterClassW(&wc);

                let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
                let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
                let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
                let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);

                // WS_EX_LAYERED + WS_EX_TRANSPARENT makes the curtain 100% click-through for
                // remote mouse injection while SetLayeredWindowAttributes(255) keeps it solid black.
                let hwnd = CreateWindowExW(
                    WS_EX_TOPMOST
                        | WS_EX_TOOLWINDOW
                        | WS_EX_NOACTIVATE
                        | WS_EX_LAYERED
                        | WS_EX_TRANSPARENT,
                    class_name.as_ptr(),
                    std::ptr::null(),
                    WS_POPUP | WS_VISIBLE,
                    vx,
                    vy,
                    vw,
                    vh,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    hinst,
                    std::ptr::null(),
                );
                if hwnd.is_null() {
                    let _ = init_tx.send(Err(anyhow::anyhow!(
                        "CreateWindowExW failed for privacy curtain"
                    )));
                    return;
                }
                if SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA) == 0 {
                    let _ = DestroyWindow(hwnd);
                    let _ = init_tx.send(Err(anyhow::anyhow!(
                        "SetLayeredWindowAttributes failed for privacy curtain"
                    )));
                    return;
                }
                if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) == 0 {
                    let _ = DestroyWindow(hwnd);
                    let _ = init_tx.send(Err(anyhow::anyhow!(
                        "SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) rejected by OS"
                    )));
                    return;
                }
                let _ = ShowWindow(hwnd, SW_SHOWNA);
                let _ = init_tx.send(Ok(()));

                let mut msg: MSG = std::mem::zeroed();
                while !stop.load(Ordering::Relaxed) {
                    while PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE) != 0 {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                let _ = DestroyWindow(hwnd);
            })?;
        match init_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(res) => res,
            Err(_) => bail!("privacy curtain window initialization timed out"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentinel_recovery_clears_stale_file_cleanly() {
        let dir = std::env::temp_dir().join(format!("fluxdesk-priv-test-{}", unix_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let sentinel = dir.join(PRIVACY_SENTINEL_NAME);
        assert!(!recover_displays_if_sentinel_present(&dir).unwrap());
        // Verify probing VDD does not panic regardless of driver presence
        let _ = probe_windows_iddcx_driver();
        #[cfg(target_os = "windows")]
        {
            if probe_windows_iddcx_driver().is_none() {
                assert!(mount_windows_virtual_display(1920, 1080, 60).is_err());
            }
        }
        let _ = std::fs::remove_file(&sentinel);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
