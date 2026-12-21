#[cfg(target_os = "windows")]
#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(uPeriod: u32) -> u32;
    fn timeEndPeriod(uPeriod: u32) -> u32;
}

/// Lightweight RAII timer-resolution guard raising Windows system timer granularity to 1 ms
/// for low-jitter client audio scheduling without preventing display sleep.
pub struct TimerResolutionGuard {
    #[cfg(target_os = "windows")]
    timer_period_set: bool,
}

impl TimerResolutionGuard {
    pub fn acquire() -> Self {
        #[cfg(target_os = "windows")]
        {
            let timer_period_set = unsafe { timeBeginPeriod(1) } == 0;
            Self { timer_period_set }
        }
        #[cfg(not(target_os = "windows"))]
        {
            Self {}
        }
    }
}

impl Drop for TimerResolutionGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        if self.timer_period_set {
            unsafe {
                let _ = timeEndPeriod(1);
            }
        }
    }
}

/// RAII power & timer-resolution guard that prevents the host OS from entering idle display or
/// system sleep and raises Windows timer resolution to 1ms while hosting an active stream.
/// - Windows: `SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED)` + `timeBeginPeriod(1)`
/// - macOS: `IOPMAssertionCreateWithName` (`PreventUserIdleDisplaySleep`)
pub struct HostPowerGuard {
    #[cfg(target_os = "windows")]
    active: bool,
    #[cfg(target_os = "windows")]
    timer_period_set: bool,
    #[cfg(target_os = "macos")]
    assertion_id: u32,
}

impl HostPowerGuard {
    pub fn acquire(reason: &str) -> Self {
        #[cfg(target_os = "windows")]
        {
            let _ = reason;
            use windows_sys::Win32::System::Power::{
                ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
            };
            let prev = unsafe {
                SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED)
            };
            let timer_period_set = unsafe { timeBeginPeriod(1) } == 0;
            Self {
                active: prev != 0,
                timer_period_set,
            }
        }
        #[cfg(target_os = "macos")]
        {
            let assertion_id = macos_iokit::acquire_display_sleep_assertion(reason).unwrap_or(0);
            Self { assertion_id }
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            let _ = reason;
            Self {}
        }
    }
}

impl Drop for HostPowerGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        {
            if self.timer_period_set {
                unsafe {
                    let _ = timeEndPeriod(1);
                }
            }
            if self.active {
                use windows_sys::Win32::System::Power::{ES_CONTINUOUS, SetThreadExecutionState};
                unsafe {
                    let _ = SetThreadExecutionState(ES_CONTINUOUS);
                }
            }
        }
        #[cfg(target_os = "macos")]
        if self.assertion_id != 0 {
            macos_iokit::release_assertion(self.assertion_id);
        }
    }
}

#[cfg(target_os = "macos")]
mod macos_iokit {
    use std::ffi::{CString, c_void};

    type CFStringRef = *const c_void;
    type IOPMAssertionLevel = u32;
    type IOPMAssertionID = u32;
    type IOReturn = i32;

    const K_IOPM_ASSERTION_LEVEL_ON: IOPMAssertionLevel = 255;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const i8,
            encoding: u32,
        ) -> CFStringRef;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(
            assertion_type: CFStringRef,
            assertion_level: IOPMAssertionLevel,
            assertion_name: CFStringRef,
            assertion_id: *mut IOPMAssertionID,
        ) -> IOReturn;
        fn IOPMAssertionRelease(assertion_id: IOPMAssertionID) -> IOReturn;
    }

    pub fn acquire_display_sleep_assertion(reason: &str) -> Option<u32> {
        let ty_c = CString::new("PreventUserIdleDisplaySleep").ok()?;
        let reason_c = CString::new(reason).ok()?;
        unsafe {
            let cf_ty = CFStringCreateWithCString(
                std::ptr::null(),
                ty_c.as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            let cf_name = CFStringCreateWithCString(
                std::ptr::null(),
                reason_c.as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            if cf_ty.is_null() || cf_name.is_null() {
                if !cf_ty.is_null() {
                    CFRelease(cf_ty);
                }
                if !cf_name.is_null() {
                    CFRelease(cf_name);
                }
                return None;
            }
            let mut id: IOPMAssertionID = 0;
            let rc = IOPMAssertionCreateWithName(
                cf_ty,
                K_IOPM_ASSERTION_LEVEL_ON,
                cf_name,
                &mut id,
            );
            CFRelease(cf_ty);
            CFRelease(cf_name);
            if rc == 0 && id != 0 { Some(id) } else { None }
        }
    }

    pub fn release_assertion(id: u32) {
        unsafe {
            let _ = IOPMAssertionRelease(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_power_guard_acquires_and_releases_cleanly() {
        let guard = HostPowerGuard::acquire("FluxDesk unit test");
        drop(guard);
    }
}
