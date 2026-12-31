use std::path::{Path, PathBuf};

use anyhow::Result;

/// Strip Windows extended-length verbatim path prefixes (`\\?\` / `\\?\UNC\`) so paths placed
/// into `CF_HDROP` are accepted cleanly by Windows Explorer and standard shell targets.
pub fn normalize_windows_clipboard_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        stripped.to_string()
    } else {
        raw.into_owned()
    }
}

/// Return the Windows clipboard sequence number (`0` if unsupported or access denied).
pub fn windows_clipboard_sequence_number() -> u32 {
    #[cfg(target_os = "windows")]
    {
        windows_impl::clipboard_sequence_number()
    }
    #[cfg(not(target_os = "windows"))]
    {
        0
    }
}

/// Return a concise summary of formats currently present on the Windows clipboard for diagnostics.
pub fn windows_clipboard_format_summary() -> String {
    #[cfg(target_os = "windows")]
    {
        windows_impl::clipboard_format_summary()
    }
    #[cfg(not(target_os = "windows"))]
    {
        String::new()
    }
}

/// Read `CF_HDROP` file paths directly from the Windows interactive desktop clipboard.
/// Returns `Ok(None)` when no `CF_HDROP` format is currently on the clipboard.
pub fn read_windows_clipboard_files() -> Result<Option<Vec<PathBuf>>> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::read_cf_hdrop()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(None)
    }
}

/// Atomically place `CF_HDROP` (+ `Preferred DropEffect = DROPEFFECT_COPY`) onto the Windows
/// interactive desktop clipboard using a temporary message-only `HWND` (`HWND_MESSAGE`) so
/// `EmptyClipboard()` + `SetClipboardData()` satisfies Win32 ownership rules under both
/// interactive user processes and headless `LocalSystem` workers.
pub fn set_windows_clipboard_files(paths: &[PathBuf]) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::write_cf_hdrop(paths)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = paths;
        anyhow::bail!("set_windows_clipboard_files is only supported on Windows")
    }
}

#[cfg(target_os = "windows")]
pub use windows_impl::WindowsClipboardStaRunner;

#[cfg(target_os = "windows")]
mod windows_impl {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::mem::size_of;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::ptr;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use anyhow::{Result, bail};
    use tracing::warn;
    use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, STGMEDIUM, TYMED_HGLOBAL};
    use windows::Win32::System::Ole::{
        CF_HDROP as WIN_CF_HDROP, OleGetClipboard, OleInitialize, OleUninitialize, ReleaseStgMedium,
    };
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_CLASS_ALREADY_EXISTS, GetLastError, GlobalFree, HANDLE, HGLOBAL,
        HWND, LPARAM, LRESULT, POINT, WPARAM,
    };
    use windows_sys::Win32::System::DataExchange::{
        AddClipboardFormatListener, CloseClipboard, EmptyClipboard, EnumClipboardFormats,
        GetClipboardData, GetClipboardFormatNameW, GetClipboardSequenceNumber,
        GetOpenClipboardWindow, IsClipboardFormatAvailable, OpenClipboard,
        RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Memory::{GHND, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows_sys::Win32::System::Ole::CF_HDROP;
    use windows_sys::Win32::UI::Shell::{DROPFILES, DragQueryFileW, HDROP};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
        GetMessageW, HWND_MESSAGE, KillTimer, MSG, PostMessageW, PostQuitMessage, RegisterClassExW,
        SetTimer, TranslateMessage, WM_APP, WM_CLIPBOARDUPDATE, WM_CLOSE, WM_DESTROY, WM_TIMER,
        WNDCLASSEXW,
    };

    use super::normalize_windows_clipboard_path;
    use crate::desktop::{
        attach_thread_to_default_desktop, is_running_as_system,
        with_active_console_user_impersonation,
    };

    const DROPEFFECT_COPY: u32 = 1;
    const DEBOUNCE_TIMER_ID: usize = 1;
    const WM_APP_RUN_TASK: u32 = WM_APP + 1;

    struct OleStaGuard {
        initialized: bool,
    }

    impl OleStaGuard {
        fn init() -> Self {
            // `OleInitialize` succeeds with `S_OK` or `S_FALSE` (already STA); both require a
            // matching `OleUninitialize` call on drop.
            let initialized = unsafe { OleInitialize(None) }.is_ok();
            Self { initialized }
        }
    }

    impl Drop for OleStaGuard {
        fn drop(&mut self) {
            if self.initialized {
                unsafe {
                    OleUninitialize();
                }
            }
        }
    }

    struct StgMediumGuard(STGMEDIUM);

    impl Drop for StgMediumGuard {
        fn drop(&mut self) {
            unsafe {
                ReleaseStgMedium(&mut self.0);
            }
        }
    }

    struct TempHwndGuard(HWND);

    impl Drop for TempHwndGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
    }

    struct ClipboardOpenGuard;

    impl Drop for ClipboardOpenGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    struct GlobalUnlockGuard(HGLOBAL);

    impl Drop for GlobalUnlockGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = GlobalUnlock(self.0);
                }
            }
        }
    }

    #[cfg(target_pointer_width = "64")]
    unsafe fn set_window_userdata(hwnd: HWND, value: isize) {
        use windows_sys::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW;
        unsafe {
            let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, value);
        }
    }

    #[cfg(target_pointer_width = "32")]
    unsafe fn set_window_userdata(hwnd: HWND, value: isize) {
        use windows_sys::Win32::UI::WindowsAndMessaging::SetWindowLongW;
        unsafe {
            let _ = SetWindowLongW(hwnd, GWLP_USERDATA, value as i32);
        }
    }

    #[cfg(target_pointer_width = "64")]
    unsafe fn get_window_userdata(hwnd: HWND) -> isize {
        use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW;
        unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) }
    }

    #[cfg(target_pointer_width = "32")]
    unsafe fn get_window_userdata(hwnd: HWND) -> isize {
        use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongW;
        unsafe { GetWindowLongW(hwnd, GWLP_USERDATA) as isize }
    }

    type StaTask = Box<dyn FnOnce() + Send>;

    struct StaWindowState {
        debounce_ms: u32,
        on_change: Box<dyn Fn() + Send>,
        queue: Arc<Mutex<VecDeque<StaTask>>>,
    }

    unsafe extern "system" fn clipboard_sta_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let state_ptr = unsafe { get_window_userdata(hwnd) } as *mut StaWindowState;
        if !state_ptr.is_null() {
            let state = unsafe { &mut *state_ptr };
            match msg {
                WM_CLIPBOARDUPDATE => {
                    unsafe {
                        let _ = SetTimer(hwnd, DEBOUNCE_TIMER_ID, state.debounce_ms, None);
                    }
                    return 0;
                }
                WM_TIMER if wparam == DEBOUNCE_TIMER_ID => {
                    unsafe {
                        let _ = KillTimer(hwnd, DEBOUNCE_TIMER_ID);
                    }
                    (state.on_change)();
                    return 0;
                }
                WM_APP_RUN_TASK => {
                    let pending: Vec<StaTask> = state
                        .queue
                        .lock()
                        .map(|mut q| q.drain(..).collect())
                        .unwrap_or_default();
                    for task in pending {
                        task();
                    }
                    return 0;
                }
                WM_CLOSE => {
                    unsafe {
                        let _ = KillTimer(hwnd, DEBOUNCE_TIMER_ID);
                        let _ = RemoveClipboardFormatListener(hwnd);
                        let _ = DestroyWindow(hwnd);
                    }
                    return 0;
                }
                WM_DESTROY => {
                    unsafe {
                        set_window_userdata(hwnd, 0);
                        PostQuitMessage(0);
                    }
                    return 0;
                }
                _ => {}
            }
        } else if msg == WM_CLOSE {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return 0;
        } else if msg == WM_DESTROY {
            unsafe {
                PostQuitMessage(0);
            }
            return 0;
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    /// Dedicated Windows OLE STA thread hosting an `HWND_MESSAGE` clipboard format listener
    /// (`AddClipboardFormatListener` + debounced `WM_CLIPBOARDUPDATE`) and serialized STA task
    /// execution (`run_on_sta`) so all `CF_HDROP`, `OleGetClipboard(IDataObject)`, and `arboard`
    /// clipboard operations execute on one clean, message-pumping STA thread.
    pub struct WindowsClipboardStaRunner {
        hwnd: isize,
        queue: Arc<Mutex<VecDeque<StaTask>>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl WindowsClipboardStaRunner {
        pub fn spawn(
            debounce_ms: u32,
            on_clipboard_change: impl Fn() + Send + 'static,
        ) -> Result<Self> {
            let queue: Arc<Mutex<VecDeque<StaTask>>> = Arc::new(Mutex::new(VecDeque::new()));
            let queue_thread = Arc::clone(&queue);
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<isize>>(1);
            let debounce = debounce_ms.max(10);

            let thread = std::thread::Builder::new()
                .name("fluxdesk-win-clipboard-sta".to_string())
                .spawn(move || {
                    let _ = attach_thread_to_default_desktop();
                    let _ole = OleStaGuard::init();

                    let class_name: Vec<u16> =
                        "FluxDeskClipboardStaListener\0".encode_utf16().collect();
                    let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
                    let wc = WNDCLASSEXW {
                        cbSize: size_of::<WNDCLASSEXW>() as u32,
                        style: 0,
                        lpfnWndProc: Some(clipboard_sta_wndproc),
                        cbClsExtra: 0,
                        cbWndExtra: 0,
                        hInstance: hinstance,
                        hIcon: ptr::null_mut(),
                        hCursor: ptr::null_mut(),
                        hbrBackground: ptr::null_mut(),
                        lpszMenuName: ptr::null(),
                        lpszClassName: class_name.as_ptr(),
                        hIconSm: ptr::null_mut(),
                    };
                    if unsafe { RegisterClassExW(&wc) } == 0 {
                        let err = unsafe { GetLastError() };
                        if err != ERROR_CLASS_ALREADY_EXISTS {
                            let _ = ready_tx.send(Err(anyhow::anyhow!(
                                "RegisterClassExW failed (GetLastError={err})"
                            )));
                            return;
                        }
                    }

                    let window_name: [u16; 1] = [0];
                    let hwnd = unsafe {
                        CreateWindowExW(
                            0,
                            class_name.as_ptr(),
                            window_name.as_ptr(),
                            0,
                            0,
                            0,
                            0,
                            0,
                            HWND_MESSAGE,
                            ptr::null_mut(),
                            hinstance,
                            ptr::null(),
                        )
                    };
                    if hwnd.is_null() {
                        let err = unsafe { GetLastError() };
                        let _ = ready_tx.send(Err(anyhow::anyhow!(
                            "CreateWindowExW(HWND_MESSAGE) failed (GetLastError={err})"
                        )));
                        return;
                    }

                    // Keep state owned on this thread's stack until after GetMessageW finishes so
                    // wndproc always dereferences valid memory and drops cleanly on exit.
                    let mut state = Box::new(StaWindowState {
                        debounce_ms: debounce,
                        on_change: Box::new(on_clipboard_change),
                        queue: queue_thread,
                    });
                    unsafe {
                        set_window_userdata(
                            hwnd,
                            (&mut *state as *mut StaWindowState) as isize,
                        );
                    }

                    if unsafe { AddClipboardFormatListener(hwnd) } == 0 {
                        let err = unsafe { GetLastError() };
                        unsafe {
                            set_window_userdata(hwnd, 0);
                            let _ = DestroyWindow(hwnd);
                        }
                        let _ = ready_tx.send(Err(anyhow::anyhow!(
                            "AddClipboardFormatListener failed (GetLastError={err})"
                        )));
                        return;
                    }

                    let _ = ready_tx.send(Ok(hwnd as isize));

                    let mut msg: MSG = unsafe { std::mem::zeroed() };
                    loop {
                        let rc = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
                        if rc <= 0 {
                            break;
                        }
                        unsafe {
                            let _ = TranslateMessage(&msg);
                            let _ = DispatchMessageW(&msg);
                        }
                    }

                    unsafe {
                        set_window_userdata(hwnd, 0);
                    }
                    drop(state);
                })?;

            let hwnd = ready_rx
                .recv()
                .map_err(|_| anyhow::anyhow!("Windows clipboard STA thread exited during startup"))??;

            Ok(Self {
                hwnd,
                queue,
                thread: Some(thread),
            })
        }

        /// Execute `f` synchronously on the dedicated OLE STA clipboard thread and return its result.
        pub fn run_on_sta<F, R>(&self, f: F) -> Result<R>
        where
            F: FnOnce() -> R + Send + 'static,
            R: Send + 'static,
        {
            let (tx, rx) = std::sync::mpsc::sync_channel::<R>(1);
            {
                let mut q = self
                    .queue
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Windows clipboard STA queue poisoned"))?;
                q.push_back(Box::new(move || {
                    let _ = tx.send(f());
                }));
            }
            let posted = unsafe { PostMessageW(self.hwnd as HWND, WM_APP_RUN_TASK, 0, 0) };
            if posted == 0 {
                let err = unsafe { GetLastError() };
                bail!("PostMessageW(WM_APP_RUN_TASK) failed (GetLastError={err})");
            }
            rx.recv()
                .map_err(|_| anyhow::anyhow!("Windows clipboard STA thread closed before replying"))
        }
    }

    impl Drop for WindowsClipboardStaRunner {
        fn drop(&mut self) {
            if self.hwnd != 0 {
                unsafe {
                    let _ = PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0);
                }
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    pub fn clipboard_sequence_number() -> u32 {
        unsafe { GetClipboardSequenceNumber() }
    }

    pub fn clipboard_format_summary() -> String {
        let Ok(_clip) = open_clipboard_with_retry(ptr::null_mut(), 3, Duration::from_millis(3))
        else {
            let err = unsafe { GetLastError() };
            return format!("open_failed(err={err})");
        };
        let mut names = Vec::new();
        let mut fmt = 0u32;
        for _ in 0..16 {
            fmt = unsafe { EnumClipboardFormats(fmt) };
            if fmt == 0 {
                break;
            }
            let label = match fmt {
                1 => "CF_TEXT".to_string(),
                2 => "CF_BITMAP".to_string(),
                7 => "CF_OEMTEXT".to_string(),
                8 => "CF_DIB".to_string(),
                13 => "CF_UNICODETEXT".to_string(),
                15 => "CF_HDROP".to_string(),
                17 => "CF_DIBV5".to_string(),
                _ => {
                    let mut buf = [0u16; 96];
                    let len = unsafe {
                        GetClipboardFormatNameW(fmt, buf.as_mut_ptr(), buf.len() as i32)
                    };
                    if len > 0 {
                        String::from_utf16_lossy(&buf[..len as usize])
                    } else {
                        format!("fmt_{fmt}")
                    }
                }
            };
            names.push(label);
        }
        if names.is_empty() {
            "empty".to_string()
        } else {
            names.join(",")
        }
    }

    fn open_clipboard_with_retry(
        owner: HWND,
        attempts: usize,
        delay: Duration,
    ) -> std::result::Result<ClipboardOpenGuard, u32> {
        let mut last_err = 0u32;
        for attempt in 0..attempts {
            if unsafe { OpenClipboard(owner) } != 0 {
                return Ok(ClipboardOpenGuard);
            }
            last_err = unsafe { GetLastError() };
            if attempt + 1 < attempts {
                std::thread::sleep(delay);
            }
        }
        Err(last_err)
    }

    fn extract_paths_from_hdrop(handle: HGLOBAL) -> std::result::Result<Vec<PathBuf>, (u32, String)> {
        let locked = unsafe { GlobalLock(handle) };
        if locked.is_null() {
            let err = unsafe { GetLastError() };
            return Err((
                err,
                format!("GlobalLock(CF_HDROP) failed (GetLastError={err})"),
            ));
        }
        let _unlock = GlobalUnlockGuard(handle);

        let hdrop = handle as HDROP;
        let count = unsafe { DragQueryFileW(hdrop, u32::MAX, ptr::null_mut(), 0) };
        if count == 0 {
            let err = unsafe { GetLastError() };
            return Err((
                err,
                format!("DragQueryFileW returned 0 files while CF_HDROP is available (GetLastError={err})"),
            ));
        }
        let mut out = Vec::with_capacity(count as usize);
        let mut buf: Vec<u16> = Vec::new();
        for idx in 0..count {
            let needed = unsafe { DragQueryFileW(hdrop, idx, ptr::null_mut(), 0) };
            if needed == 0 {
                continue;
            }
            buf.clear();
            buf.resize(needed as usize + 1, 0);
            let copied = unsafe { DragQueryFileW(hdrop, idx, buf.as_mut_ptr(), buf.len() as u32) };
            if copied == 0 {
                continue;
            }
            buf.truncate(copied as usize);
            out.push(PathBuf::from(OsString::from_wide(&buf)));
        }
        if out.is_empty() {
            let err = unsafe { GetLastError() };
            return Err((
                err,
                format!("DragQueryFileW extracted 0/{count} paths (GetLastError={err})"),
            ));
        }
        Ok(out)
    }

    fn read_cf_hdrop_once() -> std::result::Result<Option<Vec<PathBuf>>, (u32, String)> {
        if unsafe { IsClipboardFormatAvailable(CF_HDROP as u32) } == 0 {
            return Ok(None);
        }

        let _clip = open_clipboard_with_retry(ptr::null_mut(), 6, Duration::from_millis(5))
            .map_err(|err| {
                let owner = unsafe { GetOpenClipboardWindow() };
                (
                    err,
                    format!(
                        "OpenClipboard(read) failed after 6 attempts (GetLastError={err}, owner={owner:?})"
                    ),
                )
            })?;

        if unsafe { IsClipboardFormatAvailable(CF_HDROP as u32) } == 0 {
            return Ok(None);
        }

        let handle = unsafe { GetClipboardData(CF_HDROP as u32) };
        if handle.is_null() {
            let err = unsafe { GetLastError() };
            return Err((
                err,
                format!("GetClipboardData(CF_HDROP) returned null while CF_HDROP is available (GetLastError={err})"),
            ));
        }

        extract_paths_from_hdrop(handle as HGLOBAL).map(Some)
    }

    /// Fallback COM OLE clipboard reader via `OleGetClipboard` -> `IDataObject::GetData(CF_HDROP)`.
    /// Handles delayed-rendered Explorer `DataObject` entries when raw Win32 `CF_HDROP` has not
    /// been synthesized yet.
    fn read_ole_idataobject_files() -> std::result::Result<Option<Vec<PathBuf>>, String> {
        let _ole = OleStaGuard::init();
        let data_obj = unsafe { OleGetClipboard() }
            .map_err(|e| format!("OleGetClipboard failed: {e}"))?;
        let fmt = FORMATETC {
            cfFormat: WIN_CF_HDROP.0,
            ptd: ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        let Ok(stg) = (unsafe { data_obj.GetData(&fmt) }) else {
            return Ok(None);
        };
        let stg_guard = StgMediumGuard(stg);
        if (stg_guard.0.tymed & (TYMED_HGLOBAL.0 as u32)) == 0 {
            return Ok(None);
        }
        let hglobal = unsafe { stg_guard.0.u.hGlobal.0 };
        if hglobal.is_null() {
            return Ok(None);
        }
        extract_paths_from_hdrop(hglobal as HGLOBAL)
            .map(Some)
            .map_err(|(_, msg)| msg)
    }

    pub fn read_cf_hdrop() -> Result<Option<Vec<PathBuf>>> {
        attach_thread_to_default_desktop()?;
        match read_cf_hdrop_once() {
            Ok(Some(paths)) => Ok(Some(paths)),
            Ok(None) => match read_ole_idataobject_files() {
                Ok(Some(paths)) if !paths.is_empty() => Ok(Some(paths)),
                _ => Ok(None),
            },
            Err((err, msg)) => {
                if let Ok(Some(paths)) = read_ole_idataobject_files() {
                    if !paths.is_empty() {
                        return Ok(Some(paths));
                    }
                }
                if (err == ERROR_ACCESS_DENIED || err == 0) && is_running_as_system() {
                    with_active_console_user_impersonation(read_cf_hdrop_once)
                        .map_err(|(_, retry_msg)| anyhow::anyhow!("{msg}; impersonated retry: {retry_msg}"))
                } else {
                    bail!("{msg}")
                }
            }
        }
    }

    fn write_cf_hdrop_once(paths: &[PathBuf]) -> std::result::Result<(), (u32, String)> {
        let class_name: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let window_name: [u16; 1] = [0];
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                window_name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        if hwnd.is_null() {
            let err = unsafe { GetLastError() };
            return Err((
                err,
                format!("CreateWindowExW(HWND_MESSAGE) failed (GetLastError={err})"),
            ));
        }
        // Declare hwnd guard BEFORE clipboard guard so CloseClipboard runs before DestroyWindow.
        let _hwnd_guard = TempHwndGuard(hwnd);

        let _clip = open_clipboard_with_retry(hwnd, 10, Duration::from_millis(10)).map_err(
            |err| {
                let owner = unsafe { GetOpenClipboardWindow() };
                (
                    err,
                    format!(
                        "OpenClipboard(write) failed after 10 attempts (GetLastError={err}, owner={owner:?})"
                    ),
                )
            },
        )?;

        if unsafe { EmptyClipboard() } == 0 {
            let err = unsafe { GetLastError() };
            return Err((err, format!("EmptyClipboard failed (GetLastError={err})")));
        }

        let mut wide_paths: Vec<Vec<u16>> = Vec::with_capacity(paths.len());
        let mut total_u16: usize = 1; // trailing double-NUL terminator
        for p in paths {
            let normalized = normalize_windows_clipboard_path(p);
            let mut wide: Vec<u16> = normalized.encode_utf16().collect();
            wide.push(0);
            total_u16 = total_u16
                .checked_add(wide.len())
                .ok_or((0, "clipboard file path list size overflow".to_string()))?;
            wide_paths.push(wide);
        }

        let header_size = size_of::<DROPFILES>();
        let payload_bytes = total_u16
            .checked_mul(size_of::<u16>())
            .and_then(|n| n.checked_add(header_size))
            .ok_or((0, "CF_HDROP allocation size overflow".to_string()))?;

        let h_drop = unsafe { GlobalAlloc(GHND, payload_bytes) };
        if h_drop.is_null() {
            let err = unsafe { GetLastError() };
            return Err((
                err,
                format!("GlobalAlloc(CF_HDROP, {payload_bytes}) failed (GetLastError={err})"),
            ));
        }

        unsafe {
            let dst = GlobalLock(h_drop) as *mut u8;
            if dst.is_null() {
                let err = GetLastError();
                let _ = GlobalFree(h_drop);
                return Err((
                    err,
                    format!("GlobalLock(CF_HDROP) failed (GetLastError={err})"),
                ));
            }
            let header = DROPFILES {
                pFiles: header_size as u32,
                pt: POINT { x: 0, y: 0 },
                fNC: 0,
                fWide: 1,
            };
            ptr::write_unaligned(dst as *mut DROPFILES, header);
            let mut cursor = dst.add(header_size) as *mut u16;
            for wide in &wide_paths {
                ptr::copy_nonoverlapping(wide.as_ptr(), cursor, wide.len());
                cursor = cursor.add(wide.len());
            }
            ptr::write_unaligned(cursor, 0u16);
            let _ = GlobalUnlock(h_drop);

            if SetClipboardData(CF_HDROP as u32, h_drop as HANDLE).is_null() {
                let err = GetLastError();
                let _ = GlobalFree(h_drop);
                return Err((
                    err,
                    format!("SetClipboardData(CF_HDROP) failed (GetLastError={err})"),
                ));
            }
        }

        // Signal DROPEFFECT_COPY so Explorer treats Ctrl+V unambiguously as a copy.
        let eff_name: Vec<u16> = "Preferred DropEffect\0".encode_utf16().collect();
        let eff_fmt = unsafe { RegisterClipboardFormatW(eff_name.as_ptr()) };
        if eff_fmt != 0 {
            let h_eff = unsafe { GlobalAlloc(GHND, size_of::<u32>()) };
            if !h_eff.is_null() {
                unsafe {
                    let eff_ptr = GlobalLock(h_eff) as *mut u32;
                    if !eff_ptr.is_null() {
                        ptr::write_unaligned(eff_ptr, DROPEFFECT_COPY);
                        let _ = GlobalUnlock(h_eff);
                        if SetClipboardData(eff_fmt, h_eff as HANDLE).is_null() {
                            let err = GetLastError();
                            let _ = GlobalFree(h_eff);
                            warn!("SetClipboardData(Preferred DropEffect) failed (GetLastError={err})");
                        }
                    } else {
                        let _ = GlobalFree(h_eff);
                    }
                }
            }
        }

        Ok(())
    }

    pub fn write_cf_hdrop(paths: &[PathBuf]) -> Result<()> {
        if paths.is_empty() {
            bail!("cannot write empty file list to Windows clipboard");
        }
        attach_thread_to_default_desktop()?;
        match write_cf_hdrop_once(paths) {
            Ok(()) => Ok(()),
            Err((err, msg)) if err == ERROR_ACCESS_DENIED && is_running_as_system() => {
                with_active_console_user_impersonation(|| write_cf_hdrop_once(paths))
                    .map_err(|(_, retry_msg)| anyhow::anyhow!("{msg}; impersonated retry: {retry_msg}"))
            }
            Err((_, msg)) => bail!("{msg}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_windows_verbatim_prefixes_for_cf_hdrop() {
        assert_eq!(
            normalize_windows_clipboard_path(Path::new(
                r"\\?\C:\ProgramData\FluxDesk\data\transfers\clipboard\abc\test.txt"
            )),
            r"C:\ProgramData\FluxDesk\data\transfers\clipboard\abc\test.txt"
        );
        assert_eq!(
            normalize_windows_clipboard_path(Path::new(r"\\?\UNC\server\share\file.bin")),
            r"\\server\share\file.bin"
        );
        assert_eq!(
            normalize_windows_clipboard_path(Path::new(r"D:\work\notes.md")),
            r"D:\work\notes.md"
        );
    }
}
