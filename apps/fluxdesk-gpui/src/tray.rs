use anyhow::Result;
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

pub struct TrayController {
    _tray: TrayIcon,
    pub show_id: String,
    pub refresh_id: String,
    pub quit_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ShowWindow,
    RefreshDevices,
    Quit,
}

impl TrayController {
    pub fn init() -> Result<Self> {
        let menu = Menu::new();
        let show_item = MenuItem::new("打开 FluxDesk", true, None);
        let refresh_item = MenuItem::new("刷新设备列表", true, None);
        let quit_item = MenuItem::new("退出 FluxDesk", true, None);

        let show_id = show_item.id().0.clone();
        let refresh_id = refresh_item.id().0.clone();
        let quit_id = quit_item.id().0.clone();

        menu.append(&show_item)?;
        menu.append(&refresh_item)?;
        menu.append(&quit_item)?;

        let icon = build_fluxdesk_tray_icon()?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("FluxDesk")
            .with_icon(icon)
            .build()?;

        Ok(Self {
            _tray: tray,
            show_id,
            refresh_id,
            quit_id,
        })
    }

    pub fn poll_action(&self) -> Option<TrayAction> {
        if let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id.0 == self.show_id {
                return Some(TrayAction::ShowWindow);
            }
            if event.id.0 == self.refresh_id {
                return Some(TrayAction::RefreshDevices);
            }
            if event.id.0 == self.quit_id {
                return Some(TrayAction::Quit);
            }
        }
        None
    }
}

const TRAY_ICON_RGBA: &[u8] = include_bytes!("../../../assets/icons/tray_32x32.rgba");

fn build_fluxdesk_tray_icon() -> Result<Icon> {
    Ok(Icon::from_rgba(TRAY_ICON_RGBA.to_vec(), 32, 32)?)
}
