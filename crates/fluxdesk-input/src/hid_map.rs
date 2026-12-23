use fluxdesk_proto::OsKind;

use crate::KeyMappingMode;

/// USB HID Usage ID (Page 0x07 Keyboard/Keypad) translated to PS/2 Set-1 scancode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WinScancode {
    pub code: u16,
    pub extended: bool,
}

/// Apply cross-OS modifier mapping (e.g. macOS Cmd <-> Windows Ctrl in OfficeIntuitive mode).
pub fn translate_hid_usage(
    hid_usage: u16,
    from_os: OsKind,
    to_os: OsKind,
    mode: KeyMappingMode,
) -> u16 {
    if mode == KeyMappingMode::GameRawPassthrough || from_os == to_os {
        return hid_usage;
    }
    let crosses_macos = matches!(
        (from_os, to_os),
        (OsKind::MacOs, OsKind::Windows) | (OsKind::Windows, OsKind::MacOs)
    );
    if !crosses_macos {
        return hid_usage;
    }

    match hid_usage {
        0xE0 => 0xE3, // Left Ctrl <-> Left GUI (Cmd)
        0xE3 => 0xE0,
        0xE4 => 0xE7, // Right Ctrl <-> Right GUI (Cmd)
        0xE7 => 0xE4,
        other => other,
    }
}

const HID_SCANCODE_TABLE: &[(u16, u16, bool)] = &[
    (0x04, 0x1E, false), // A
    (0x05, 0x30, false), // B
    (0x06, 0x2E, false), // C
    (0x07, 0x20, false), // D
    (0x08, 0x12, false), // E
    (0x09, 0x21, false), // F
    (0x0A, 0x22, false), // G
    (0x0B, 0x23, false), // H
    (0x0C, 0x17, false), // I
    (0x0D, 0x24, false), // J
    (0x0E, 0x25, false), // K
    (0x0F, 0x26, false), // L
    (0x10, 0x32, false), // M
    (0x11, 0x31, false), // N
    (0x12, 0x18, false), // O
    (0x13, 0x19, false), // P
    (0x14, 0x10, false), // Q
    (0x15, 0x13, false), // R
    (0x16, 0x1F, false), // S
    (0x17, 0x14, false), // T
    (0x18, 0x16, false), // U
    (0x19, 0x2F, false), // V
    (0x1A, 0x11, false), // W
    (0x1B, 0x2D, false), // X
    (0x1C, 0x15, false), // Y
    (0x1D, 0x2C, false), // Z
    (0x1E, 0x02, false), // 1
    (0x1F, 0x03, false), // 2
    (0x20, 0x04, false), // 3
    (0x21, 0x05, false), // 4
    (0x22, 0x06, false), // 5
    (0x23, 0x07, false), // 6
    (0x24, 0x08, false), // 7
    (0x25, 0x09, false), // 8
    (0x26, 0x0A, false), // 9
    (0x27, 0x0B, false), // 0
    (0x28, 0x1C, false), // Enter
    (0x29, 0x01, false), // Escape
    (0x2A, 0x0E, false), // Backspace
    (0x2B, 0x0F, false), // Tab
    (0x2C, 0x39, false), // Space
    (0x2D, 0x0C, false), // -
    (0x2E, 0x0D, false), // =
    (0x2F, 0x1A, false), // [
    (0x30, 0x1B, false), // ]
    (0x31, 0x2B, false), // \
    (0x33, 0x27, false), // ;
    (0x34, 0x28, false), // '
    (0x35, 0x29, false), // `
    (0x36, 0x33, false), // ,
    (0x37, 0x34, false), // .
    (0x38, 0x35, false), // /
    (0x39, 0x3A, false), // CapsLock
    (0x3A, 0x3B, false), // F1
    (0x3B, 0x3C, false), // F2
    (0x3C, 0x3D, false), // F3
    (0x3D, 0x3E, false), // F4
    (0x3E, 0x3F, false), // F5
    (0x3F, 0x40, false), // F6
    (0x40, 0x41, false), // F7
    (0x41, 0x42, false), // F8
    (0x42, 0x43, false), // F9
    (0x43, 0x44, false), // F10
    (0x44, 0x57, false), // F11
    (0x45, 0x58, false), // F12
    (0x46, 0x37, true),  // PrintScreen
    (0x47, 0x46, false), // ScrollLock
    (0x48, 0x45, false), // Pause
    (0x49, 0x52, true),  // Insert
    (0x4A, 0x47, true),  // Home
    (0x4B, 0x49, true),  // PageUp
    (0x4C, 0x53, true),  // Delete
    (0x4D, 0x4F, true),  // End
    (0x4E, 0x51, true),  // PageDown
    (0x4F, 0x4D, true),  // Right
    (0x50, 0x4B, true),  // Left
    (0x51, 0x50, true),  // Down
    (0x52, 0x48, true),  // Up
    (0x53, 0x45, true),  // NumLock
    (0x54, 0x35, true),  // Numpad /
    (0x55, 0x37, false), // Numpad *
    (0x56, 0x4A, false), // Numpad -
    (0x57, 0x4E, false), // Numpad +
    (0x58, 0x1C, true),  // Numpad Enter
    (0x59, 0x4F, false), // Numpad 1
    (0x5A, 0x50, false), // Numpad 2
    (0x5B, 0x51, false), // Numpad 3
    (0x5C, 0x4B, false), // Numpad 4
    (0x5D, 0x4C, false), // Numpad 5
    (0x5E, 0x4D, false), // Numpad 6
    (0x5F, 0x47, false), // Numpad 7
    (0x60, 0x48, false), // Numpad 8
    (0x61, 0x49, false), // Numpad 9
    (0x62, 0x52, false), // Numpad 0
    (0x63, 0x53, false), // Numpad .
    (0x64, 0x56, false), // Non-US \ and | (ISO)
    (0x65, 0x5D, true),  // Application / Menu
    (0xE0, 0x1D, false), // Left Control
    (0xE1, 0x2A, false), // Left Shift
    (0xE2, 0x38, false), // Left Alt
    (0xE3, 0x5B, true),  // Left GUI (Win/Cmd)
    (0xE4, 0x1D, true),  // Right Control
    (0xE5, 0x36, false), // Right Shift
    (0xE6, 0x38, true),  // Right Alt
    (0xE7, 0x5C, true),  // Right GUI
];

/// Convert USB HID Usage ID (Keyboard/Keypad Page 0x07) to Windows AT/PS2 Set-1 scancode.
pub fn hid_usage_to_win_scancode(usage: u16) -> Option<WinScancode> {
    HID_SCANCODE_TABLE
        .iter()
        .find(|(u, _, _)| *u == usage)
        .map(|&(_, code, extended)| WinScancode { code, extended })
}

/// Convert Windows AT/PS2 Set-1 scancode back to USB HID Usage ID.
pub fn win_scancode_to_hid_usage(code: u16, extended: bool) -> Option<u16> {
    HID_SCANCODE_TABLE
        .iter()
        .find(|&&(_, c, ext)| c == code && ext == extended)
        .map(|&(u, _, _)| u)
}

/// Convert a GPUI/W3C lowercase key name into a USB HID Usage ID.
pub fn gpui_key_to_hid_usage(key: &str) -> Option<u16> {
    if key.len() == 1 {
        let ch = key.as_bytes()[0].to_ascii_lowercase();
        return match ch {
            b'a'..=b'z' => Some(0x04 + u16::from(ch - b'a')),
            b'1'..=b'9' => Some(0x1E + u16::from(ch - b'1')),
            b'0' => Some(0x27),
            b'!' => Some(0x1E),
            b'@' => Some(0x1F),
            b'#' => Some(0x20),
            b'$' => Some(0x21),
            b'%' => Some(0x22),
            b'^' => Some(0x23),
            b'&' => Some(0x24),
            b'*' => Some(0x25),
            b'(' => Some(0x26),
            b')' => Some(0x27),
            b'-' | b'_' => Some(0x2D),
            b'=' | b'+' => Some(0x2E),
            b'[' | b'{' => Some(0x2F),
            b']' | b'}' => Some(0x30),
            b'\\' | b'|' => Some(0x31),
            b';' | b':' => Some(0x33),
            b'\'' | b'"' => Some(0x34),
            b'`' | b'~' => Some(0x35),
            b',' | b'<' => Some(0x36),
            b'.' | b'>' => Some(0x37),
            b'/' | b'?' => Some(0x38),
            _ => None,
        };
    }
    let usage = match key.to_ascii_lowercase().as_str() {
        "enter" | "return" => 0x28,
        "escape" | "esc" => 0x29,
        "backspace" => 0x2A,
        "tab" => 0x2B,
        "space" => 0x2C,
        "capslock" | "caps_lock" => 0x39,
        "f1" => 0x3A,
        "f2" => 0x3B,
        "f3" => 0x3C,
        "f4" => 0x3D,
        "f5" => 0x3E,
        "f6" => 0x3F,
        "f7" => 0x40,
        "f8" => 0x41,
        "f9" => 0x42,
        "f10" => 0x43,
        "f11" => 0x44,
        "f12" => 0x45,
        "printscreen" => 0x46,
        "scrolllock" | "scroll_lock" => 0x47,
        "pause" | "break" => 0x48,
        "insert" => 0x49,
        "home" => 0x4A,
        "pageup" => 0x4B,
        "delete" | "del" => 0x4C,
        "end" => 0x4D,
        "pagedown" => 0x4E,
        "right" | "arrowright" => 0x4F,
        "left" | "arrowleft" => 0x50,
        "down" | "arrowdown" => 0x51,
        "up" | "arrowup" => 0x52,
        "numlock" | "num_lock" => 0x53,
        "numpaddivide" => 0x54,
        "numpadmultiply" => 0x55,
        "numpadsubtract" => 0x56,
        "numpadadd" => 0x57,
        "numpadenter" => 0x58,
        "numpad1" => 0x59,
        "numpad2" => 0x5A,
        "numpad3" => 0x5B,
        "numpad4" => 0x5C,
        "numpad5" => 0x5D,
        "numpad6" => 0x5E,
        "numpad7" => 0x5F,
        "numpad8" => 0x60,
        "numpad9" => 0x61,
        "numpad0" => 0x62,
        "numpaddecimal" => 0x63,
        "contextmenu" | "menu" => 0x65,
        "control" | "ctrl" | "lcontrol" => 0xE0,
        "shift" | "lshift" => 0xE1,
        "alt" | "lalt" => 0xE2,
        "platform" | "meta" | "super" | "win" | "cmd" => 0xE3,
        "rcontrol" => 0xE4,
        "rshift" => 0xE5,
        "ralt" => 0xE6,
        "rplatform" | "rmeta" | "rwin" => 0xE7,
        _ => return None,
    };
    Some(usage)
}

/// USB HID Usage ID (Page 0x07) to macOS Carbon/CGKeyCode (`kVK_*` ANSI physical codes).
const HID_MACOS_KEYCODE_TABLE: &[(u16, u16)] = &[
    (0x04, 0x00), // A
    (0x05, 0x0B), // B
    (0x06, 0x08), // C
    (0x07, 0x02), // D
    (0x08, 0x0E), // E
    (0x09, 0x03), // F
    (0x0A, 0x05), // G
    (0x0B, 0x04), // H
    (0x0C, 0x22), // I
    (0x0D, 0x26), // J
    (0x0E, 0x28), // K
    (0x0F, 0x25), // L
    (0x10, 0x2E), // M
    (0x11, 0x2D), // N
    (0x12, 0x1F), // O
    (0x13, 0x23), // P
    (0x14, 0x0C), // Q
    (0x15, 0x0F), // R
    (0x16, 0x01), // S
    (0x17, 0x11), // T
    (0x18, 0x20), // U
    (0x19, 0x09), // V
    (0x1A, 0x0D), // W
    (0x1B, 0x07), // X
    (0x1C, 0x10), // Y
    (0x1D, 0x06), // Z
    (0x1E, 0x12), // 1
    (0x1F, 0x13), // 2
    (0x20, 0x14), // 3
    (0x21, 0x15), // 4
    (0x22, 0x17), // 5
    (0x23, 0x16), // 6
    (0x24, 0x1A), // 7
    (0x25, 0x1C), // 8
    (0x26, 0x19), // 9
    (0x27, 0x1D), // 0
    (0x28, 0x24), // Return
    (0x29, 0x35), // Escape
    (0x2A, 0x33), // Delete (Backspace)
    (0x2B, 0x30), // Tab
    (0x2C, 0x31), // Space
    (0x2D, 0x1B), // -
    (0x2E, 0x18), // =
    (0x2F, 0x21), // [
    (0x30, 0x1E), // ]
    (0x31, 0x2A), // \
    (0x33, 0x29), // ;
    (0x34, 0x27), // '
    (0x35, 0x32), // `
    (0x36, 0x2B), // ,
    (0x37, 0x2F), // .
    (0x38, 0x2C), // /
    (0x39, 0x39), // CapsLock
    (0x3A, 0x7A), // F1
    (0x3B, 0x78), // F2
    (0x3C, 0x63), // F3
    (0x3D, 0x76), // F4
    (0x3E, 0x60), // F5
    (0x3F, 0x61), // F6
    (0x40, 0x62), // F7
    (0x41, 0x64), // F8
    (0x42, 0x65), // F9
    (0x43, 0x6D), // F10
    (0x44, 0x67), // F11
    (0x45, 0x6F), // F12
    (0x49, 0x72), // Help/Insert
    (0x4A, 0x73), // Home
    (0x4B, 0x74), // PageUp
    (0x4C, 0x75), // ForwardDelete
    (0x4D, 0x77), // End
    (0x4E, 0x79), // PageDown
    (0x4F, 0x7C), // RightArrow
    (0x50, 0x7B), // LeftArrow
    (0x51, 0x7D), // DownArrow
    (0x52, 0x7E), // UpArrow
    (0x53, 0x47), // KeypadClear / NumLock
    (0x54, 0x4B), // KeypadDivide
    (0x55, 0x43), // KeypadMultiply
    (0x56, 0x4E), // KeypadMinus
    (0x57, 0x45), // KeypadPlus
    (0x58, 0x4C), // KeypadEnter
    (0x59, 0x53), // Keypad1
    (0x5A, 0x54), // Keypad2
    (0x5B, 0x55), // Keypad3
    (0x5C, 0x56), // Keypad4
    (0x5D, 0x57), // Keypad5
    (0x5E, 0x58), // Keypad6
    (0x5F, 0x59), // Keypad7
    (0x60, 0x5B), // Keypad8
    (0x61, 0x5C), // Keypad9
    (0x62, 0x52), // Keypad0
    (0x63, 0x41), // KeypadDecimal
    (0x64, 0x0A), // ISO Section / Non-US Backslash
    (0xE0, 0x3B), // Left Control
    (0xE1, 0x38), // Left Shift
    (0xE2, 0x3A), // Left Option (Alt)
    (0xE3, 0x37), // Left Command (GUI)
    (0xE4, 0x3E), // Right Control
    (0xE5, 0x3C), // Right Shift
    (0xE6, 0x3D), // Right Option (Alt)
    (0xE7, 0x36), // Right Command (GUI)
];

/// Convert USB HID Usage ID (Page 0x07) to macOS `CGKeyCode`.
pub fn hid_usage_to_macos_keycode(usage: u16) -> Option<u16> {
    HID_MACOS_KEYCODE_TABLE
        .iter()
        .find(|&&(u, _)| u == usage)
        .map(|&(_, code)| code)
}

/// Convert macOS `CGKeyCode` back to USB HID Usage ID.
pub fn macos_keycode_to_hid_usage(keycode: u16) -> Option<u16> {
    HID_MACOS_KEYCODE_TABLE
        .iter()
        .find(|&&(_, code)| code == keycode)
        .map(|&(u, _)| u)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn office_mode_swaps_cmd_and_ctrl_across_macos_windows() {
        assert_eq!(
            translate_hid_usage(0xE3, OsKind::MacOs, OsKind::Windows, KeyMappingMode::OfficeIntuitive),
            0xE0
        );
        assert_eq!(
            translate_hid_usage(0xE0, OsKind::Windows, OsKind::MacOs, KeyMappingMode::OfficeIntuitive),
            0xE3
        );
        assert_eq!(
            translate_hid_usage(0xE3, OsKind::MacOs, OsKind::Windows, KeyMappingMode::GameRawPassthrough),
            0xE3
        );
        assert_eq!(
            hid_usage_to_win_scancode(0x04),
            Some(WinScancode {
                code: 0x1E,
                extended: false
            })
        );
        assert_eq!(win_scancode_to_hid_usage(0x5B, true), Some(0xE3));
        assert_eq!(hid_usage_to_macos_keycode(0xE3), Some(0x37));
        assert_eq!(macos_keycode_to_hid_usage(0x37), Some(0xE3));
        assert_eq!(gpui_key_to_hid_usage("space"), Some(0x2C));
        assert_eq!(gpui_key_to_hid_usage("numpadenter"), Some(0x58));
        assert_eq!(gpui_key_to_hid_usage("!"), Some(0x1E));
        assert_eq!(gpui_key_to_hid_usage("@"), Some(0x1F));
        assert_eq!(gpui_key_to_hid_usage("_"), Some(0x2D));
        assert_eq!(gpui_key_to_hid_usage("+"), Some(0x2E));
        assert_eq!(gpui_key_to_hid_usage("{"), Some(0x2F));
        assert_eq!(gpui_key_to_hid_usage(":"), Some(0x33));
        assert_eq!(gpui_key_to_hid_usage("?"), Some(0x38));
        assert_eq!(gpui_key_to_hid_usage("~"), Some(0x35));
    }
}
