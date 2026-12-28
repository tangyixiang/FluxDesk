use std::sync::Arc;

use super::bridge::StreamBridge;

#[cfg(target_os = "windows")]
mod win32_impl {
    use std::collections::HashMap;
    use std::mem::size_of;
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    use anyhow::{Context, Result};
    use fluxdesk_core::{CursorLookup, WindowsCursorCache, win_scancode_to_hid_usage};
    use fluxdesk_proto::InputEvent;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::Input::Ime::{HIMC, ImmAssociateContext};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_CAPITAL, VK_CONTROL, VK_ESCAPE, VK_F4, VK_LCONTROL, VK_LMENU,
        VK_LSHIFT, VK_LWIN, VK_MENU, VK_NUMLOCK, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN,
        VK_SCROLL, VK_SHIFT, VK_SNAPSHOT, VK_SPACE, VK_TAB,
    };
    use windows::Win32::UI::Input::{
        GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
        RIDEV_REMOVE, RIM_TYPEMOUSE, RegisterRawInputDevices,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, CallWindowProcW, ClipCursor, GWLP_WNDPROC, GetClientRect, GetCursorPos,
        GetForegroundWindow, HHOOK, HTCLIENT, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_UP,
        PostMessageW, SetCursor, SetWindowLongPtrW, SetWindowsHookExW, UnhookWindowsHookEx,
        WH_KEYBOARD_LL, WM_ACTIVATE, WM_APP, WM_INPUT, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS,
        WM_MOUSEHWHEEL, WM_MOUSEWHEEL, WM_NCDESTROY, WM_SETCURSOR, WM_SETFOCUS, WM_SYSKEYDOWN,
        WM_SYSKEYUP, WNDPROC,
    };

    use super::super::bridge::StreamBridge;

    pub const WM_FLUX_CURSOR_SYNC: u32 = WM_APP + 11;
    const WA_INACTIVE_VAL: usize = 0;
    const LLKHF_INJECTED_FLAG: u32 = 0x0000_0010;
    const MOUSE_MOVE_ABSOLUTE_FLAG: u16 = 0x0001;

    struct SubclassState {
        prev_wndproc: isize,
        saved_himc: isize,
        bridge: Arc<StreamBridge>,
        cursor_cache: Mutex<WindowsCursorCache>,
        focus_active: AtomicBool,
    }

    static SUBCLASSES: OnceLock<Mutex<HashMap<isize, Arc<SubclassState>>>> = OnceLock::new();
    static LL_HOOK_HANDLE: AtomicIsize = AtomicIsize::new(0);
    static ACTIVE_HOOK_HWND: AtomicIsize = AtomicIsize::new(0);
    // Lock-free 256-bit bitmap tracking currently intercepted virtual-key codes for balanced keyups.
    static INTERCEPTED_VKS: [AtomicU64; 4] = [
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
    ];
    static LOCAL_HOTKEY_HIDS: [AtomicU64; 4] = [
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
    ];
    static ACTIVE_HOOK_BRIDGE: OnceLock<Mutex<Option<Arc<StreamBridge>>>> = OnceLock::new();

    fn subclasses() -> &'static Mutex<HashMap<isize, Arc<SubclassState>>> {
        SUBCLASSES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn hook_bridge_slot() -> &'static Mutex<Option<Arc<StreamBridge>>> {
        ACTIVE_HOOK_BRIDGE.get_or_init(|| Mutex::new(None))
    }

    fn set_vk_intercepted(vk: u32, down: bool) {
        if vk < 256 {
            let word = (vk / 64) as usize;
            let bit = 1u64 << (vk % 64);
            if down {
                INTERCEPTED_VKS[word].fetch_or(bit, Ordering::Relaxed);
            } else {
                INTERCEPTED_VKS[word].fetch_and(!bit, Ordering::Relaxed);
            }
        }
    }

    fn is_vk_intercepted(vk: u32) -> bool {
        if vk < 256 {
            let word = (vk / 64) as usize;
            let bit = 1u64 << (vk % 64);
            (INTERCEPTED_VKS[word].load(Ordering::Relaxed) & bit) != 0
        } else {
            false
        }
    }

    fn clear_intercepted_vks() {
        for slot in &INTERCEPTED_VKS {
            slot.store(0, Ordering::Relaxed);
        }
        for slot in &LOCAL_HOTKEY_HIDS {
            slot.store(0, Ordering::Relaxed);
        }
    }

    fn set_local_hotkey_hid(hid: u16, down: bool) {
        if hid < 256 {
            let word = (hid / 64) as usize;
            let bit = 1u64 << (hid % 64);
            if down {
                LOCAL_HOTKEY_HIDS[word].fetch_or(bit, Ordering::Relaxed);
            } else {
                LOCAL_HOTKEY_HIDS[word].fetch_and(!bit, Ordering::Relaxed);
            }
        }
    }

    fn is_local_hotkey_hid(hid: u16) -> bool {
        if hid < 256 {
            let word = (hid / 64) as usize;
            let bit = 1u64 << (hid % 64);
            (LOCAL_HOTKEY_HIDS[word].load(Ordering::Relaxed) & bit) != 0
        } else {
            false
        }
    }

    fn is_local_fluxdesk_hotkey(hid: u16, mods: u8, panel_open: bool) -> bool {
        if panel_open && hid == 0x29 {
            return true;
        }
        let ctrl = (mods & 0x01) != 0;
        let shift = (mods & 0x02) != 0;
        let alt = (mods & 0x04) != 0;
        let win = (mods & 0x08) != 0;
        // Windows requires Ctrl+Shift+Win+M/L/H/F to avoid conflicting with common Ctrl+Shift app shortcuts.
        ctrl && shift && !alt && win && matches!(hid, 0x10 | 0x0F | 0x0B | 0x09)
    }

    pub struct Win32StreamAttachment {
        hwnd_isize: isize,
        bridge: Arc<StreamBridge>,
    }

    impl Win32StreamAttachment {
        pub fn attach(hwnd_isize: isize, bridge: Arc<StreamBridge>) -> Result<Self> {
            let hwnd = HWND(hwnd_isize as *mut std::ffi::c_void);
            bridge.stream_hwnd.store(hwnd_isize, Ordering::Relaxed);

            register_mouse_raw_input(hwnd, true)?;

            // Enable remote IME mode: disassociate local IME context so local candidates never block typing.
            let saved_himc = unsafe { ImmAssociateContext(hwnd, HIMC::default()).0 as isize };

            let focused = unsafe { GetForegroundWindow() == hwnd };
            let state = Arc::new(SubclassState {
                prev_wndproc: 0,
                saved_himc,
                bridge: Arc::clone(&bridge),
                cursor_cache: Mutex::new(WindowsCursorCache::default()),
                focus_active: AtomicBool::new(focused),
            });

            let old_prev = {
                let mut map = subclasses().lock().unwrap();
                map.remove(&hwnd_isize).map(|old| old.prev_wndproc)
            };
            if let Some(old_proc) = old_prev {
                if old_proc != 0 {
                    unsafe {
                        SetWindowLongPtrW(hwnd, GWLP_WNDPROC, old_proc);
                    }
                }
            }

            let prev = unsafe {
                SetWindowLongPtrW(hwnd, GWLP_WNDPROC, stream_wndproc as *const () as isize)
            };
            if prev == 0 {
                if saved_himc != 0 {
                    unsafe {
                        let _ = ImmAssociateContext(hwnd, HIMC(saved_himc as *mut std::ffi::c_void));
                    }
                }
                anyhow::bail!("SetWindowLongPtrW(GWLP_WNDPROC) failed for stream window");
            }

            let state_with_prev = Arc::new(SubclassState {
                prev_wndproc: prev,
                saved_himc: state.saved_himc,
                bridge: Arc::clone(&bridge),
                cursor_cache: Mutex::new(WindowsCursorCache::default()),
                focus_active: AtomicBool::new(focused),
            });
            if let Ok(mut map) = subclasses().lock() {
                map.insert(hwnd_isize, state_with_prev);
            }

            install_ll_keyboard_hook(hwnd_isize, Arc::clone(&bridge));
            bridge.native_keyboard_active.store(true, Ordering::Relaxed);
            sync_pointer_clip(hwnd, &bridge, focused);

            Ok(Self { hwnd_isize, bridge })
        }

        pub fn refresh_pointer_lock(&self) {
            let hwnd = HWND(self.hwnd_isize as *mut std::ffi::c_void);
            let focused = unsafe { GetForegroundWindow() == hwnd };
            sync_pointer_clip(hwnd, &self.bridge, focused);
            notify_cursor_updated(self.hwnd_isize);
        }
    }

    impl Drop for Win32StreamAttachment {
        fn drop(&mut self) {
            detach_hwnd(self.hwnd_isize);
        }
    }

    pub fn notify_cursor_updated(hwnd_isize: isize) {
        if hwnd_isize == 0 {
            return;
        }
        let hwnd = HWND(hwnd_isize as *mut std::ffi::c_void);
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_FLUX_CURSOR_SYNC, WPARAM(0), LPARAM(0));
        }
    }

    fn detach_hwnd(hwnd_isize: isize) {
        if hwnd_isize == 0 {
            return;
        }
        let hwnd = HWND(hwnd_isize as *mut std::ffi::c_void);
        unsafe {
            let _ = ClipCursor(None);
        }
        let _ = register_mouse_raw_input(hwnd, false);

        let (removed, no_remaining) = subclasses()
            .lock()
            .ok()
            .map(|mut map| {
                let r = map.remove(&hwnd_isize);
                (r, map.is_empty())
            })
            .unwrap_or((None, true));

        if ACTIVE_HOOK_HWND.load(Ordering::Relaxed) == hwnd_isize {
            ACTIVE_HOOK_HWND.store(0, Ordering::Relaxed);
            for slot in &INTERCEPTED_VKS {
                slot.store(0, Ordering::Relaxed);
            }
            if let Ok(mut slot) = hook_bridge_slot().lock() {
                *slot = None;
            }
        }
        if no_remaining {
            let hh = LL_HOOK_HANDLE.swap(0, Ordering::Relaxed);
            if hh != 0 {
                unsafe {
                    let _ = UnhookWindowsHookEx(HHOOK(hh as *mut std::ffi::c_void));
                }
            }
        }

        if let Some(entry) = removed {
            entry.bridge.stream_hwnd.store(0, Ordering::Relaxed);
            entry
                .bridge
                .native_keyboard_active
                .store(false, Ordering::Relaxed);
            if entry.saved_himc != 0 {
                unsafe {
                    let _ = ImmAssociateContext(hwnd, HIMC(entry.saved_himc as *mut std::ffi::c_void));
                }
            }
            if entry.prev_wndproc != 0 {
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_WNDPROC, entry.prev_wndproc);
                }
            }
        }
    }

    fn register_mouse_raw_input(hwnd: HWND, enable: bool) -> Result<()> {
        let rid = RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x02,
            dwFlags: if enable { Default::default() } else { RIDEV_REMOVE },
            hwndTarget: if enable { hwnd } else { HWND::default() },
        };
        unsafe {
            RegisterRawInputDevices(&[rid], size_of::<RAWINPUTDEVICE>() as u32)
                .context("RegisterRawInputDevices(mouse)")?;
        }
        Ok(())
    }

    fn is_cursor_in_overlay(hwnd: HWND, bridge: &StreamBridge) -> bool {
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt) }.is_err() {
            return false;
        }
        if !unsafe { ScreenToClient(hwnd, &mut pt) }.as_bool() {
            return false;
        }
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32;
        let scale = dpi / 96.0;
        bridge.point_in_overlay(pt.x as f32 / scale, pt.y as f32 / scale)
    }

    fn sync_pointer_clip(hwnd: HWND, bridge: &StreamBridge, focused: bool) {
        let should_clip =
            focused && bridge.is_pointer_locked() && !is_cursor_in_overlay(hwnd, bridge);
        unsafe {
            if should_clip {
                let mut rc = RECT::default();
                if GetClientRect(hwnd, &mut rc).is_ok() {
                    let mut tl = POINT {
                        x: rc.left,
                        y: rc.top,
                    };
                    let mut br = POINT {
                        x: rc.right,
                        y: rc.bottom,
                    };
                    if ClientToScreen(hwnd, &mut tl).as_bool()
                        && ClientToScreen(hwnd, &mut br).as_bool()
                    {
                        let clip_rc = RECT {
                            left: tl.x,
                            top: tl.y,
                            right: br.x.max(tl.x + 1),
                            bottom: br.y.max(tl.y + 1),
                        };
                        let _ = ClipCursor(Some(&clip_rc));
                        return;
                    }
                }
            }
            let _ = ClipCursor(None);
        }
    }

    fn install_ll_keyboard_hook(hwnd_isize: isize, bridge: Arc<StreamBridge>) {
        if let Ok(mut slot) = hook_bridge_slot().lock() {
            *slot = Some(bridge);
        }
        ACTIVE_HOOK_HWND.store(hwnd_isize, Ordering::Relaxed);
        if LL_HOOK_HANDLE.load(Ordering::Relaxed) == 0 {
            if let Ok(hook) =
                unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), None, 0) }
            {
                LL_HOOK_HANDLE.store(hook.0 as isize, Ordering::Relaxed);
            }
        }
    }

    fn is_vk_physically_down(vk: u32) -> bool {
        let async_down = unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 };
        async_down || is_vk_intercepted(vk)
    }

    fn modifier_vk_down(vk: u32, current_vk: u32, current_pressed: bool) -> bool {
        if vk == current_vk {
            current_pressed
        } else {
            is_vk_physically_down(vk)
        }
    }

    fn compute_modifiers_mask_for(current_vk: u32, current_pressed: bool) -> u8 {
        let mut mask = 0u8;
        if modifier_vk_down(VK_LCONTROL.0 as u32, current_vk, current_pressed)
            || modifier_vk_down(VK_RCONTROL.0 as u32, current_vk, current_pressed)
            || (current_vk != VK_LCONTROL.0 as u32
                && current_vk != VK_RCONTROL.0 as u32
                && modifier_vk_down(VK_CONTROL.0 as u32, current_vk, current_pressed))
        {
            mask |= 0x01;
        }
        if modifier_vk_down(VK_LSHIFT.0 as u32, current_vk, current_pressed)
            || modifier_vk_down(VK_RSHIFT.0 as u32, current_vk, current_pressed)
            || (current_vk != VK_LSHIFT.0 as u32
                && current_vk != VK_RSHIFT.0 as u32
                && modifier_vk_down(VK_SHIFT.0 as u32, current_vk, current_pressed))
        {
            mask |= 0x02;
        }
        if modifier_vk_down(VK_LMENU.0 as u32, current_vk, current_pressed)
            || modifier_vk_down(VK_RMENU.0 as u32, current_vk, current_pressed)
            || (current_vk != VK_LMENU.0 as u32
                && current_vk != VK_RMENU.0 as u32
                && modifier_vk_down(VK_MENU.0 as u32, current_vk, current_pressed))
        {
            mask |= 0x04;
        }
        if modifier_vk_down(VK_LWIN.0 as u32, current_vk, current_pressed)
            || modifier_vk_down(VK_RWIN.0 as u32, current_vk, current_pressed)
        {
            mask |= 0x08;
        }
        mask
    }

    fn is_pure_modifier_vk(vk: u32) -> bool {
        vk == VK_LWIN.0 as u32
            || vk == VK_RWIN.0 as u32
            || vk == VK_LMENU.0 as u32
            || vk == VK_RMENU.0 as u32
            || vk == VK_LCONTROL.0 as u32
            || vk == VK_RCONTROL.0 as u32
            || vk == VK_LSHIFT.0 as u32
            || vk == VK_RSHIFT.0 as u32
    }

    fn is_non_repeating_vk(vk: u32) -> bool {
        is_pure_modifier_vk(vk)
            || vk == VK_CAPITAL.0 as u32
            || vk == VK_NUMLOCK.0 as u32
            || vk == VK_SCROLL.0 as u32
    }

    fn is_system_shortcut_vk(vk: u32, modifiers: u8) -> bool {
        let ctrl_down = (modifiers & 0x01) != 0;
        let shift_down = (modifiers & 0x02) != 0;
        let alt_down = (modifiers & 0x04) != 0;
        let win_down = (modifiers & 0x08) != 0;
        if vk == VK_LWIN.0 as u32 || vk == VK_RWIN.0 as u32 || win_down {
            return true;
        }
        if vk == VK_SNAPSHOT.0 as u32 {
            return true;
        }
        if alt_down
            && (vk == VK_TAB.0 as u32
                || vk == VK_ESCAPE.0 as u32
                || vk == VK_F4.0 as u32
                || vk == VK_SPACE.0 as u32
                || vk == VK_LMENU.0 as u32
                || vk == VK_RMENU.0 as u32)
        {
            return true;
        }
        if ctrl_down && vk == VK_ESCAPE.0 as u32 {
            // Covers both Ctrl+Esc (Start menu) and Ctrl+Shift+Esc (Task Manager).
            let _ = shift_down;
            return true;
        }
        false
    }

    unsafe extern "system" fn ll_keyboard_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code < 0 {
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }
        let target_hwnd = ACTIVE_HOOK_HWND.load(Ordering::Relaxed);
        if target_hwnd == 0 {
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }
        let fg = unsafe { GetForegroundWindow() }.0 as isize;
        if fg != target_hwnd {
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }

        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        if (kb.flags.0 & LLKHF_INJECTED_FLAG) != 0 {
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }

        let bridge = hook_bridge_slot().lock().ok().and_then(|g| g.clone());
        let Some(bridge) = bridge else {
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        };
        let pressed = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN)
            && (kb.flags.0 & LLKHF_UP.0) == 0;
        let mods = compute_modifiers_mask_for(kb.vkCode, pressed);
        let extended = (kb.flags.0 & LLKHF_EXTENDED.0) != 0;
        if let Some(hid_usage) = win_scancode_to_hid_usage(kb.scanCode as u16, extended) {
            let panel_open = bridge.panel_open.load(Ordering::Relaxed);
            if pressed && is_local_fluxdesk_hotkey(hid_usage, mods, panel_open) {
                if !is_local_hotkey_hid(hid_usage) {
                    set_local_hotkey_hid(hid_usage, true);
                    bridge.push_local_hotkey(hid_usage);
                    bridge.send_input(InputEvent::ReleaseAllKeys);
                }
                return LRESULT(1);
            }
            if !pressed && is_local_hotkey_hid(hid_usage) {
                set_local_hotkey_hid(hid_usage, false);
                return LRESULT(1);
            }
        }
        if !bridge.intercept_shortcuts.load(Ordering::Relaxed) {
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }

        let already_down = is_vk_intercepted(kb.vkCode);
        let was_intercepted = !pressed && already_down;

        if !is_system_shortcut_vk(kb.vkCode, mods) && !was_intercepted {
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }
        set_vk_intercepted(kb.vkCode, pressed);

        // Swallow Windows key-repeat bursts for pure modifier keys that are already down.
        if pressed && already_down && is_pure_modifier_vk(kb.vkCode) {
            return LRESULT(1);
        }

        if let Some(hid_usage) = win_scancode_to_hid_usage(kb.scanCode as u16, extended) {
            bridge.flush_mouse_before_action();
            bridge.send_input(InputEvent::Key {
                hid_usage,
                pressed,
                modifiers: mods,
            });
            return LRESULT(1);
        }

        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    unsafe extern "system" fn stream_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let hwnd_isize = hwnd.0 as isize;

        if msg == WM_NCDESTROY {
            let prev = subclasses()
                .lock()
                .ok()
                .and_then(|mut map| map.remove(&hwnd_isize))
                .map(|e| e.prev_wndproc)
                .unwrap_or(0);
            if ACTIVE_HOOK_HWND
                .compare_exchange(hwnd_isize, 0, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                let h = LL_HOOK_HANDLE.swap(0, Ordering::AcqRel);
                if h != 0 {
                    unsafe {
                        let _ = UnhookWindowsHookEx(HHOOK(h as *mut std::ffi::c_void));
                    }
                }
                if let Ok(mut slot) = hook_bridge_slot().lock() {
                    *slot = None;
                }
                clear_intercepted_vks();
            }
            unsafe {
                let _ = ClipCursor(None);
            }
            return call_prev(prev, hwnd, msg, wparam, lparam);
        }

        // Clone Arc<SubclassState> and immediately release SUBCLASSES lock BEFORE invoking
        // any Win32 API (ClipCursor / SetCursor / CallWindowProcW) to prevent re-entrancy deadlock.
        let state = subclasses()
            .lock()
            .ok()
            .and_then(|map| map.get(&hwnd_isize).cloned());
        let Some(state) = state else {
            return LRESULT(0);
        };
        let prev_wndproc = state.prev_wndproc;

        match msg {
            WM_SETFOCUS => {
                state.focus_active.store(true, Ordering::Relaxed);
                unsafe {
                    let _ = ImmAssociateContext(hwnd, HIMC::default());
                }
                sync_pointer_clip(hwnd, &state.bridge, true);
            }
            WM_KILLFOCUS => {
                state.focus_active.store(false, Ordering::Relaxed);
                clear_intercepted_vks();
                unsafe {
                    let _ = ClipCursor(None);
                }
                state.bridge.send_input(InputEvent::ReleaseAllKeys);
            }
            WM_ACTIVATE => {
                let focused = (wparam.0 & 0xFFFF) != WA_INACTIVE_VAL;
                state.focus_active.store(focused, Ordering::Relaxed);
                sync_pointer_clip(hwnd, &state.bridge, focused);
                if !focused {
                    clear_intercepted_vks();
                    state.bridge.send_input(InputEvent::ReleaseAllKeys);
                }
            }
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
                let pressed = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
                let is_repeat = pressed && ((lparam.0 >> 30) & 1) != 0;
                if is_repeat && is_non_repeating_vk(wparam.0 as u32) {
                    return LRESULT(0);
                }
                let scan_code = ((lparam.0 >> 16) & 0xFF) as u16;
                let extended = ((lparam.0 >> 24) & 1) != 0;
                if let Some(hid_usage) = win_scancode_to_hid_usage(scan_code, extended) {
                    let mods = compute_modifiers_mask_for(wparam.0 as u32, pressed);
                    let panel_open = state.bridge.panel_open.load(Ordering::Relaxed);
                    if pressed && is_local_fluxdesk_hotkey(hid_usage, mods, panel_open) {
                        set_local_hotkey_hid(hid_usage, true);
                        return call_prev(prev_wndproc, hwnd, msg, wparam, lparam);
                    }
                    if !pressed && is_local_hotkey_hid(hid_usage) {
                        set_local_hotkey_hid(hid_usage, false);
                        return call_prev(prev_wndproc, hwnd, msg, wparam, lparam);
                    }
                    state.bridge.flush_mouse_before_action();
                    // Windows only delivers WM_KEYUP (never WM_KEYDOWN) for PrintScreen when
                    // LL shortcut interception is off; emit a clean press+release pulse.
                    if !pressed && wparam.0 as u32 == VK_SNAPSHOT.0 as u32 {
                        state.bridge.send_input(InputEvent::Key {
                            hid_usage,
                            pressed: true,
                            modifiers: mods,
                        });
                    }
                    state.bridge.send_input(InputEvent::Key {
                        hid_usage,
                        pressed,
                        modifiers: mods,
                    });
                    return LRESULT(0);
                }
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                // Forward raw Windows wheel deltas directly when over the remote canvas so
                // GPUI neither rewrites Shift+Wheel into HWheel nor multiplies by local line count.
                if !is_cursor_in_overlay(hwnd, &state.bridge) {
                    let raw_delta = ((wparam.0 >> 16) as u16) as i16;
                    if raw_delta != 0 {
                        let (dx, dy) = if msg == WM_MOUSEWHEEL {
                            (0, raw_delta)
                        } else {
                            // Wire convention matches macOS/GPUI (+dx = left, -dx = right);
                            // Windows WM_MOUSEHWHEEL uses +delta = right, so negate here.
                            let negated = (-i32::from(raw_delta))
                                .clamp(i32::from(i16::MIN), i32::from(i16::MAX))
                                as i16;
                            (negated, 0)
                        };
                        state.bridge.flush_mouse_before_action();
                        state.bridge.send_input(InputEvent::MouseWheel { dx, dy });
                    }
                    return LRESULT(0);
                }
            }
            WM_INPUT => {
                let focused = unsafe { GetForegroundWindow() == hwnd };
                if focused
                    && state.bridge.is_pointer_locked()
                    && !is_cursor_in_overlay(hwnd, &state.bridge)
                {
                    read_raw_mouse_delta(lparam, &state.bridge);
                }
            }
            WM_SETCURSOR => {
                let hit_code = (lparam.0 & 0xFFFF) as u16;
                let focused = unsafe { GetForegroundWindow() == hwnd };
                if hit_code == HTCLIENT as u16 && !is_cursor_in_overlay(hwnd, &state.bridge) {
                    if state.bridge.is_pointer_locked() && focused {
                        unsafe {
                            SetCursor(None);
                        }
                        return LRESULT(1);
                    } else if let Some(shape) = state.bridge.latest_cursor() {
                        let scale = current_cursor_scale(hwnd, &state.bridge);
                        let lookup = state
                            .cursor_cache
                            .lock()
                            .ok()
                            .map(|mut c| c.resolve_scaled(&shape, scale))
                            .unwrap_or(CursorLookup::Failed);
                        match lookup {
                            CursorLookup::Hidden => {
                                unsafe {
                                    SetCursor(None);
                                }
                                return LRESULT(1);
                            }
                            CursorLookup::Handle(hc) => {
                                unsafe {
                                    SetCursor(Some(hc));
                                }
                                return LRESULT(1);
                            }
                            CursorLookup::Failed => {}
                        }
                    }
                }
            }
            WM_FLUX_CURSOR_SYNC => {
                let focused = unsafe { GetForegroundWindow() == hwnd };
                state.focus_active.store(focused, Ordering::Relaxed);
                sync_pointer_clip(hwnd, &state.bridge, focused);
                if focused && !is_cursor_in_overlay(hwnd, &state.bridge) {
                    if state.bridge.is_pointer_locked() {
                        unsafe {
                            SetCursor(None);
                        }
                    } else if let Some(shape) = state.bridge.latest_cursor() {
                        let scale = current_cursor_scale(hwnd, &state.bridge);
                        let lookup = state
                            .cursor_cache
                            .lock()
                            .ok()
                            .map(|mut c| c.resolve_scaled(&shape, scale))
                            .unwrap_or(CursorLookup::Failed);
                        match lookup {
                            CursorLookup::Hidden => unsafe {
                                SetCursor(None);
                            },
                            CursorLookup::Handle(hc) => unsafe {
                                SetCursor(Some(hc));
                            },
                            CursorLookup::Failed => {}
                        }
                    }
                }
                return LRESULT(0);
            }
            _ => {}
        }

        call_prev(prev_wndproc, hwnd, msg, wparam, lparam)
    }

    fn current_cursor_scale(hwnd: HWND, bridge: &StreamBridge) -> f32 {
        let mut rc = RECT::default();
        if unsafe { GetClientRect(hwnd, &mut rc) }.is_ok() {
            let cw = (rc.right - rc.left).max(1) as u32;
            let ch = (rc.bottom - rc.top).max(1) as u32;
            let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32;
            return bridge.cursor_scale(cw, ch, dpi / 96.0);
        }
        1.0
    }

    fn read_raw_mouse_delta(lparam: LPARAM, bridge: &StreamBridge) {
        let mut size = size_of::<RAWINPUT>() as u32;
        let mut raw = RAWINPUT::default();
        let bytes = unsafe {
            GetRawInputData(
                HRAWINPUT(lparam.0 as *mut std::ffi::c_void),
                RID_INPUT,
                Some(&mut raw as *mut RAWINPUT as *mut std::ffi::c_void),
                &mut size,
                size_of::<RAWINPUTHEADER>() as u32,
            )
        };
        if bytes == u32::MAX || bytes < size_of::<RAWINPUTHEADER>() as u32 {
            return;
        }
        if raw.header.dwType != RIM_TYPEMOUSE.0 {
            return;
        }
        let mouse = unsafe { raw.data.mouse };
        if (mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE_FLAG) == 0
            && (mouse.lLastX != 0 || mouse.lLastY != 0)
        {
            bridge.push_relative_mouse(mouse.lLastX, mouse.lLastY);
        }
    }

    fn call_prev(prev_wndproc: isize, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if prev_wndproc != 0 {
            let proc: WNDPROC = unsafe { std::mem::transmute(prev_wndproc) };
            unsafe { CallWindowProcW(proc, hwnd, msg, wparam, lparam) }
        } else {
            LRESULT(0)
        }
    }
}

/// Platform attachment binding raw pointer lock, hardware cursor sync, remote IME mode, and shortcut interception.
pub struct StreamInputAttachment {
    #[cfg(target_os = "windows")]
    inner: win32_impl::Win32StreamAttachment,
}

impl StreamInputAttachment {
    pub fn attach(hwnd_isize: isize, bridge: Arc<StreamBridge>) -> anyhow::Result<Self> {
        #[cfg(target_os = "windows")]
        {
            Ok(Self {
                inner: win32_impl::Win32StreamAttachment::attach(hwnd_isize, bridge)?,
            })
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (hwnd_isize, bridge);
            Ok(Self {})
        }
    }

    pub fn refresh_pointer_lock(&self) {
        #[cfg(target_os = "windows")]
        self.inner.refresh_pointer_lock();
    }
}

pub fn notify_cursor_updated(hwnd_isize: isize) {
    #[cfg(target_os = "windows")]
    win32_impl::notify_cursor_updated(hwnd_isize);
    #[cfg(not(target_os = "windows"))]
    let _ = hwnd_isize;
}
