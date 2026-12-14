use anyhow::Result;
use fluxdesk_proto::DisplayInfo;

#[derive(Debug)]
pub struct VirtualDisplayHandle {
    pub display_id: String,
    pub width: u32,
    pub height: u32,
    #[cfg(target_os = "macos")]
    _macos_guard: Option<macos::MacVirtualDisplay>,
    #[cfg(target_os = "windows")]
    vdd_monitor_index: Option<u32>,
}

impl Drop for VirtualDisplayHandle {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        if let Some(idx) = self.vdd_monitor_index.take() {
            let _ = crate::privacy::unmount_windows_virtual_display(idx);
        }
    }
}

impl VirtualDisplayHandle {
    pub fn display_id(&self) -> &str {
        &self.display_id
    }
}

/// RAII guard for per-stream display adjustments (macOS virtual display or Windows mode switch).
#[derive(Debug)]
pub struct DisplaySessionGuard {
    pub virtual_display_id: Option<String>,
    _virtual_display: Option<VirtualDisplayHandle>,
    #[cfg(target_os = "windows")]
    _windows_mode: Option<windows_impl::WindowsDisplayModeGuard>,
}

impl DisplaySessionGuard {
    pub fn none() -> Self {
        Self {
            virtual_display_id: None,
            _virtual_display: None,
            #[cfg(target_os = "windows")]
            _windows_mode: None,
        }
    }

    pub fn prepare(
        width: Option<u32>,
        height: Option<u32>,
        refresh_hz: Option<u32>,
        use_virtual_display: bool,
    ) -> Result<Self> {
        let (Some(w), Some(h)) = (width, height) else {
            return Ok(Self::none());
        };
        let hz = refresh_hz.unwrap_or(60).clamp(30, 240);

        #[cfg(target_os = "macos")]
        {
            if use_virtual_display && DisplayManager::supports_virtual_display() {
                let handle = DisplayManager::create_virtual_display(w, h, hz)?;
                let id = handle.display_id.clone();
                return Ok(Self {
                    virtual_display_id: Some(id),
                    _virtual_display: Some(handle),
                });
            }
            Ok(Self::none())
        }

        #[cfg(target_os = "windows")]
        {
            if use_virtual_display && DisplayManager::supports_virtual_display() {
                let handle = DisplayManager::create_virtual_display(w, h, hz)?;
                let id = handle.display_id.clone();
                return Ok(Self {
                    virtual_display_id: Some(id),
                    _virtual_display: Some(handle),
                    _windows_mode: None,
                });
            }
            let guard = windows_impl::WindowsDisplayModeGuard::apply_primary(w, h, hz)?;
            Ok(Self {
                virtual_display_id: None,
                _virtual_display: None,
                _windows_mode: Some(guard),
            })
        }

        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = (w, h, hz, use_virtual_display);
            Ok(Self::none())
        }
    }
}

pub struct DisplayManager;

impl DisplayManager {
    pub fn list_displays() -> Result<Vec<DisplayInfo>> {
        #[cfg(target_os = "macos")]
        {
            macos::list_displays()
        }
        #[cfg(target_os = "windows")]
        {
            windows_impl::list_displays()
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Ok(Vec::new())
        }
    }

    pub fn supports_virtual_display() -> bool {
        #[cfg(target_os = "macos")]
        {
            macos::supports_virtual_display()
        }
        #[cfg(target_os = "windows")]
        {
            crate::privacy::probe_windows_iddcx_driver().is_some()
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            false
        }
    }

    pub fn create_virtual_display(
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<VirtualDisplayHandle> {
        #[cfg(target_os = "macos")]
        {
            macos::create_virtual_display(width, height, refresh_hz)
        }
        #[cfg(target_os = "windows")]
        {
            let monitor_idx = crate::privacy::mount_windows_virtual_display(width, height, refresh_hz)?;
            Ok(VirtualDisplayHandle {
                display_id: format!("vdd:{monitor_idx}"),
                width,
                height,
                vdd_monitor_index: Some(monitor_idx),
            })
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = (width, height, refresh_hz);
            anyhow::bail!("native virtual display creation is not available on this OS without VDD")
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use anyhow::{Result, bail};
    use core_graphics::display::CGDisplay;
    use fluxdesk_proto::DisplayInfo;
    use objc2::encode::{Encode, Encoding};
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2::{msg_send, sel};
    use objc2_foundation::{NSArray, NSString};

    use super::VirtualDisplayHandle;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CgSize {
        width: f64,
        height: f64,
    }

    unsafe impl Encode for CgSize {
        const ENCODING: Encoding =
            Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CgPoint {
        x: f64,
        y: f64,
    }

    unsafe impl Encode for CgPoint {
        const ENCODING: Encoding =
            Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
    }

    #[derive(Debug)]
    pub struct MacVirtualDisplay {
        _retained: Retained<AnyObject>,
    }

    // CGVirtualDisplay objects are ref-counted ObjC instances safely released on drop.
    unsafe impl Send for MacVirtualDisplay {}
    unsafe impl Sync for MacVirtualDisplay {}

    pub fn list_displays() -> Result<Vec<DisplayInfo>> {
        let ids = CGDisplay::active_displays()
            .map_err(|code| anyhow::anyhow!("CGGetActiveDisplayList failed with status {code}"))?;
        let main_id = CGDisplay::main().id;
        let mut out = Vec::with_capacity(ids.len());

        for id in ids {
            let disp = CGDisplay::new(id);
            let bounds = disp.bounds();
            let (pixel_w, pixel_h, refresh_hz) = match disp.display_mode() {
                Some(mode) => (
                    mode.pixel_width() as u32,
                    mode.pixel_height() as u32,
                    mode.refresh_rate().round().max(60.0) as u32,
                ),
                None => (
                    bounds.size.width.round() as u32,
                    bounds.size.height.round() as u32,
                    60,
                ),
            };
            let logical_w = bounds.size.width.max(1.0) as f32;
            let scale_factor = (pixel_w as f32 / logical_w).max(1.0);
            let is_primary = id == main_id;

            out.push(DisplayInfo {
                id: id.to_string(),
                name: if is_primary {
                    format!("Display {} (Main)", id)
                } else {
                    format!("Display {}", id)
                },
                width: pixel_w,
                height: pixel_h,
                refresh_hz,
                scale_factor,
                is_primary,
                is_virtual: false,
            });
        }
        Ok(out)
    }

    pub fn supports_virtual_display() -> bool {
        AnyClass::get(c"CGVirtualDisplay").is_some()
            && AnyClass::get(c"CGVirtualDisplayDescriptor").is_some()
            && AnyClass::get(c"CGVirtualDisplaySettings").is_some()
            && AnyClass::get(c"CGVirtualDisplayMode").is_some()
    }

    /// Dynamically instantiates macOS `CGVirtualDisplay` via Objective-C runtime FFI
    /// without private SDK headers. Dropping the returned handle releases the display.
    pub fn create_virtual_display(
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<VirtualDisplayHandle> {
        let Some(desc_cls) = AnyClass::get(c"CGVirtualDisplayDescriptor") else {
            bail!("CGVirtualDisplayDescriptor not available on this macOS version");
        };
        let Some(disp_cls) = AnyClass::get(c"CGVirtualDisplay") else {
            bail!("CGVirtualDisplay not available on this macOS version");
        };
        let Some(settings_cls) = AnyClass::get(c"CGVirtualDisplaySettings") else {
            bail!("CGVirtualDisplaySettings not available on this macOS version");
        };
        let Some(mode_cls) = AnyClass::get(c"CGVirtualDisplayMode") else {
            bail!("CGVirtualDisplayMode not available on this macOS version");
        };

        // CGVirtualDisplay on macOS is hard-capped at 60 Hz; derive a stable unique serial
        // from the machine hostname so macOS Sequoia `colorsyncd` never deadlocks on duplicate IDs.
        let w = width.clamp(800, 7680);
        let h = height.clamp(600, 4320);
        let hz = refresh_hz.clamp(30, 60) as f64;
        let stable_serial: u32 = {
            let host = crate::machine_hostname();
            let mut hash: u32 = 2_166_136_261;
            for b in host.as_bytes() {
                hash ^= u32::from(*b);
                hash = hash.wrapping_mul(16_777_619);
            }
            hash.max(1)
        };

        unsafe {
            let desc_alloc: *mut AnyObject = msg_send![desc_cls, alloc];
            let desc: Option<Retained<AnyObject>> =
                Retained::from_raw(msg_send![desc_alloc, init]);
            let Some(desc) = desc else {
                bail!("failed to initialize CGVirtualDisplayDescriptor");
            };

            let name = NSString::from_str(&format!("FluxDesk Virtual {:08X}", stable_serial));
            let _: () = msg_send![&*desc, setName: &*name];
            let _: () = msg_send![&*desc, setMaxPixelsWide: w];
            let _: () = msg_send![&*desc, setMaxPixelsHigh: h];
            let _: () = msg_send![&*desc, setSizeInMillimeters: CgSize { width: 597.0, height: 336.0 }];
            let _: () = msg_send![&*desc, setProductID: 0x0101u32];
            let _: () = msg_send![&*desc, setVendorID: 0x1E6Du32];
            let _: () = msg_send![&*desc, setSerialNum: stable_serial];
            let _: () = msg_send![&*desc, setRedPrimary: CgPoint { x: 0.6797, y: 0.3203 }];
            let _: () = msg_send![&*desc, setGreenPrimary: CgPoint { x: 0.2656, y: 0.6914 }];
            let _: () = msg_send![&*desc, setBluePrimary: CgPoint { x: 0.1504, y: 0.0596 }];
            let _: () = msg_send![&*desc, setWhitePoint: CgPoint { x: 0.3125, y: 0.3291 }];

            let disp_alloc: *mut AnyObject = msg_send![disp_cls, alloc];
            let disp_ptr: *mut AnyObject = msg_send![disp_alloc, initWithDescriptor: &*desc];
            let Some(display) = Retained::from_raw(disp_ptr) else {
                bail!("CoreGraphics rejected CGVirtualDisplay creation");
            };

            let mode_alloc: *mut AnyObject = msg_send![mode_cls, alloc];
            let mode_ptr: *mut AnyObject =
                msg_send![mode_alloc, initWithWidth: w, height: h, refreshRate: hz];
            let Some(mode) = Retained::from_raw(mode_ptr) else {
                bail!("failed to allocate CGVirtualDisplayMode");
            };

            let settings_alloc: *mut AnyObject = msg_send![settings_cls, alloc];
            let settings_ptr: *mut AnyObject = msg_send![settings_alloc, init];
            let Some(settings) = Retained::from_raw(settings_ptr) else {
                bail!("failed to allocate CGVirtualDisplaySettings");
            };

            if settings.class().instance_method(sel!(setHiDPI:)).is_some() {
                let _: () = msg_send![&*settings, setHiDPI: 1u32];
            }
            let modes = NSArray::from_slice(&[&*mode]);
            let _: () = msg_send![&*settings, setModes: &*modes];

            let applied: Bool = msg_send![&*display, applySettings: &*settings];
            if !applied.as_bool() {
                bail!("CGVirtualDisplay applySettings failed for {w}x{h}@{refresh_hz}Hz");
            }

            let display_id: u32 = msg_send![&*display, displayID];
            Ok(VirtualDisplayHandle {
                display_id: display_id.to_string(),
                width: w,
                height: h,
                _macos_guard: Some(MacVirtualDisplay { _retained: display }),
            })
        }
    }
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use anyhow::{Result, bail};
    use fluxdesk_proto::DisplayInfo;
    use windows_sys::Win32::Graphics::Gdi::{
        ChangeDisplaySettingsExW, DEVMODEW, DISP_CHANGE_SUCCESSFUL,
        DISPLAY_DEVICE_ACTIVE, DISPLAY_DEVICE_PRIMARY_DEVICE, DISPLAY_DEVICEW,
        DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS,
        EnumDisplayDevicesW, EnumDisplaySettingsW,
    };

    pub struct WindowsDisplayModeGuard {
        device_name: Vec<u16>,
        original_mode: DEVMODEW,
    }

    impl std::fmt::Debug for WindowsDisplayModeGuard {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("WindowsDisplayModeGuard")
                .field("device_name", &utf16_to_string(&self.device_name))
                .field("original_width", &self.original_mode.dmPelsWidth)
                .field("original_height", &self.original_mode.dmPelsHeight)
                .finish()
        }
    }

    impl WindowsDisplayModeGuard {
        pub fn apply_primary(width: u32, height: u32, refresh_hz: u32) -> Result<Self> {
            let primary_name = find_primary_device_name()
                .ok_or_else(|| anyhow::anyhow!("no active primary Windows display found"))?;

            let mut original: DEVMODEW = unsafe { std::mem::zeroed() };
            original.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            let ok = unsafe {
                EnumDisplaySettingsW(primary_name.as_ptr(), ENUM_CURRENT_SETTINGS, &mut original)
            };
            if ok == 0 {
                bail!("EnumDisplaySettingsW failed for primary display");
            }

            let mut requested = original;
            requested.dmPelsWidth = width;
            requested.dmPelsHeight = height;
            requested.dmDisplayFrequency = refresh_hz;
            requested.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;

            let res = unsafe {
                ChangeDisplaySettingsExW(
                    primary_name.as_ptr(),
                    &requested,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            };
            if res != DISP_CHANGE_SUCCESSFUL {
                bail!("ChangeDisplaySettingsExW rejected {width}x{height}@{refresh_hz}Hz (code {res})");
            }

            Ok(Self {
                device_name: primary_name,
                original_mode: original,
            })
        }
    }

    impl Drop for WindowsDisplayModeGuard {
        fn drop(&mut self) {
            unsafe {
                ChangeDisplaySettingsExW(
                    self.device_name.as_ptr(),
                    &self.original_mode,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                );
            }
        }
    }

    fn find_primary_device_name() -> Option<Vec<u16>> {
        let mut index: u32 = 0;
        loop {
            let mut dev: DISPLAY_DEVICEW = unsafe { std::mem::zeroed() };
            dev.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
            let ok = unsafe { EnumDisplayDevicesW(std::ptr::null(), index, &mut dev, 0) };
            if ok == 0 {
                return None;
            }
            index += 1;
            if (dev.StateFlags & DISPLAY_DEVICE_ACTIVE) != 0
                && (dev.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE) != 0
            {
                let len = dev
                    .DeviceName
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(dev.DeviceName.len());
                let mut out = dev.DeviceName[..len].to_vec();
                out.push(0);
                return Some(out);
            }
        }
    }

    pub fn list_displays() -> Result<Vec<DisplayInfo>> {
        let mut out = Vec::new();
        let mut index: u32 = 0;

        loop {
            let mut dev: DISPLAY_DEVICEW = unsafe { std::mem::zeroed() };
            dev.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
            let ok = unsafe { EnumDisplayDevicesW(std::ptr::null(), index, &mut dev, 0) };
            if ok == 0 {
                break;
            }
            index += 1;

            if (dev.StateFlags & DISPLAY_DEVICE_ACTIVE) == 0 {
                continue;
            }

            let mut mode: DEVMODEW = unsafe { std::mem::zeroed() };
            mode.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            let mode_ok = unsafe {
                EnumDisplaySettingsW(dev.DeviceName.as_ptr(), ENUM_CURRENT_SETTINGS, &mut mode)
            };
            if mode_ok == 0 {
                continue;
            }

            let name = utf16_to_string(&dev.DeviceName);
            let is_primary = (dev.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE) != 0;
            out.push(DisplayInfo {
                id: name.clone(),
                name,
                width: mode.dmPelsWidth,
                height: mode.dmPelsHeight,
                refresh_hz: mode.dmDisplayFrequency.max(60),
                scale_factor: 1.0,
                is_primary,
                is_virtual: false,
            });
        }
        Ok(out)
    }

    fn utf16_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }
}
