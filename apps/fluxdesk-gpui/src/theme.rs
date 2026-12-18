use std::sync::atomic::{AtomicBool, Ordering};

use fluxdesk_core::ThemeMode;
use gpui::{Hsla, WindowAppearance, rgb, rgba};

static IS_DARK: AtomicBool = AtomicBool::new(false);

pub fn is_dark() -> bool {
    IS_DARK.load(Ordering::Relaxed)
}

pub fn sync_theme(mode: ThemeMode, appearance: WindowAppearance) {
    let dark = match mode {
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
        ThemeMode::System => matches!(
            appearance,
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        ),
    };
    IS_DARK.store(dark, Ordering::Relaxed);
}

pub fn bg_app() -> Hsla {
    if is_dark() {
        rgb(0x111419).into()
    } else {
        rgb(0xf6f7f9).into()
    }
}

pub fn bg_sidebar() -> Hsla {
    if is_dark() {
        rgb(0x161a21).into()
    } else {
        rgb(0xf0f2f5).into()
    }
}

pub fn bg_surface() -> Hsla {
    if is_dark() {
        rgb(0x1b2028).into()
    } else {
        rgb(0xffffff).into()
    }
}

pub fn bg_surface_hover() -> Hsla {
    if is_dark() {
        rgb(0x232a35).into()
    } else {
        rgb(0xedf0f5).into()
    }
}

pub fn bg_input() -> Hsla {
    if is_dark() {
        rgb(0x14181e).into()
    } else {
        rgb(0xffffff).into()
    }
}

pub fn bg_subtle() -> Hsla {
    if is_dark() {
        rgb(0x232a35).into()
    } else {
        rgb(0xedf0f5).into()
    }
}

pub fn border() -> Hsla {
    if is_dark() {
        rgb(0x262d38).into()
    } else {
        rgb(0xe2e6ed).into()
    }
}

pub fn border_strong() -> Hsla {
    if is_dark() {
        rgb(0x353f4f).into()
    } else {
        rgb(0xcfd6e2).into()
    }
}

pub fn text_primary() -> Hsla {
    if is_dark() {
        rgb(0xf3f4f6).into()
    } else {
        rgb(0x111827).into()
    }
}

pub fn text_secondary() -> Hsla {
    if is_dark() {
        rgb(0xb6bfcc).into()
    } else {
        rgb(0x4b5563).into()
    }
}

pub fn text_muted() -> Hsla {
    if is_dark() {
        rgb(0x7c8798).into()
    } else {
        rgb(0x6b7280).into()
    }
}

pub fn text_on_accent() -> Hsla {
    rgb(0xffffff).into()
}

pub fn accent() -> Hsla {
    if is_dark() {
        rgb(0x3b82f6).into()
    } else {
        rgb(0x2563eb).into()
    }
}

pub fn accent_hover() -> Hsla {
    if is_dark() {
        rgb(0x2563eb).into()
    } else {
        rgb(0x1d4ed8).into()
    }
}

pub fn accent_soft() -> Hsla {
    if is_dark() {
        rgba(0x3b82f629).into()
    } else {
        rgba(0x2563eb1a).into()
    }
}

pub fn green() -> Hsla {
    if is_dark() {
        rgb(0x22c55e).into()
    } else {
        rgb(0x16a34a).into()
    }
}

pub fn green_text() -> Hsla {
    if is_dark() {
        rgb(0x4ade80).into()
    } else {
        rgb(0x15803d).into()
    }
}

pub fn green_soft() -> Hsla {
    if is_dark() {
        rgba(0x22c55e26).into()
    } else {
        rgba(0x16a34a1c).into()
    }
}

pub fn amber() -> Hsla {
    if is_dark() {
        rgb(0xf59e0b).into()
    } else {
        rgb(0xd97706).into()
    }
}

pub fn amber_text() -> Hsla {
    if is_dark() {
        rgb(0xfbbf24).into()
    } else {
        rgb(0xb45309).into()
    }
}

pub fn amber_soft() -> Hsla {
    if is_dark() {
        rgba(0xf59e0b26).into()
    } else {
        rgba(0xd977061e).into()
    }
}

pub fn red_text() -> Hsla {
    if is_dark() {
        rgb(0xf87171).into()
    } else {
        rgb(0xdc2626).into()
    }
}

pub fn red_soft() -> Hsla {
    if is_dark() {
        rgba(0xef444429).into()
    } else {
        rgba(0xdc26261c).into()
    }
}

pub fn bg_overlay() -> Hsla {
    if is_dark() {
        rgba(0x1a1f27eb).into()
    } else {
        rgba(0xffffffed).into()
    }
}

pub fn bg_overlay_pill() -> Hsla {
    if is_dark() {
        rgba(0x181c24e0).into()
    } else {
        rgba(0xffffffe8).into()
    }
}

pub fn overlay_border() -> Hsla {
    if is_dark() {
        rgba(0xffffff24).into()
    } else {
        rgba(0x0f172a1c).into()
    }
}

pub fn overlay_btn_bg() -> Hsla {
    if is_dark() {
        rgba(0xffffff0f).into()
    } else {
        rgba(0x0f172a0a).into()
    }
}

pub fn overlay_btn_hover() -> Hsla {
    if is_dark() {
        rgba(0xffffff1f).into()
    } else {
        rgba(0x0f172a14).into()
    }
}

pub fn modal_backdrop() -> Hsla {
    if is_dark() {
        rgba(0x07090db8).into()
    } else {
        rgba(0x0f172a5c).into()
    }
}
