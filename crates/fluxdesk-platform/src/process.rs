use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tracing::warn;

/// Configure a background/CLI subprocess so it does not flash a console window on Windows.
pub fn configure_background_command(cmd: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = cmd;
    }
}

#[cfg(target_os = "windows")]
struct WindowsJobHandle(windows_sys::Win32::Foundation::HANDLE);

// Win32 kernel Job Object handles are process-global and safe to move/share across threads.
#[cfg(target_os = "windows")]
unsafe impl Send for WindowsJobHandle {}
#[cfg(target_os = "windows")]
unsafe impl Sync for WindowsJobHandle {}

/// Supervised child process that guarantees cleanup on drop (Win32 Job Object on Windows,
/// terminate + wait on Unix/macOS).
pub struct ManagedChild {
    name: String,
    child: Child,
    #[cfg(target_os = "windows")]
    job_handle: Option<WindowsJobHandle>,
}

impl ManagedChild {
    pub fn spawn(name: impl Into<String>, mut cmd: Command) -> Result<Self> {
        let name = name.into();
        configure_background_command(&mut cmd);
        let child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn managed process {name}"))?;

        #[cfg(target_os = "windows")]
        let job_handle = attach_windows_job(&child);

        Ok(Self {
            name,
            child,
            #[cfg(target_os = "windows")]
            job_handle,
        })
    }

    pub fn spawn_gui(name: impl Into<String>, mut cmd: Command) -> Result<Self> {
        let name = name.into();
        let child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn GUI process {name}"))?;

        #[cfg(target_os = "windows")]
        let job_handle = attach_windows_job(&child);

        Ok(Self {
            name,
            child,
            #[cfg(target_os = "windows")]
            job_handle,
        })
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
        Ok(self.child.try_wait()?)
    }

    pub fn wait_with_timeout(&mut self, timeout: Duration) -> Result<Option<ExitStatus>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(Some(status));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn stop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            if let Err(err) = self.child.kill() {
                warn!("failed to kill managed process {}: {err}", self.name);
            }
            let _ = self.child.wait();
        }
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        self.stop();
        #[cfg(target_os = "windows")]
        if let Some(handle) = self.job_handle.take() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(handle.0);
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn attach_windows_job(child: &Child) -> Option<WindowsJobHandle> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok == 0 {
            CloseHandle(job);
            return None;
        }
        let proc_handle = child.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
        if AssignProcessToJobObject(job, proc_handle) == 0 {
            CloseHandle(job);
            return None;
        }
        Some(WindowsJobHandle(job))
    }
}
