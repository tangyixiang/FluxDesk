use fluxdesk_core::{
    AppConfig, DeviceSnapshot, EasyTierConfig, EasyTierNodeMode, StreamPreset, TransportMode,
};
use fluxdesk_proto::PowerActionKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveView {
    Devices,
    Network,
    Settings,
}

impl ActiveView {
    pub fn title(self) -> &'static str {
        match self {
            Self::Devices => "设备",
            Self::Network => "网络",
            Self::Settings => "设置",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditField {
    DeviceSearch,
    NetworkName,
    NetworkSecret,
    Peers,
    DeviceName,
    ServicePort,
    Fps,
    Bitrate,
    PresetWidth,
    PresetHeight,
    PresetFps,
    PresetBitrate,
}

#[derive(Debug, Clone)]
pub struct StreamPresetModalState {
    pub device: DeviceSnapshot,
    pub width: String,
    pub height: String,
    pub fps: String,
    pub bitrate: String,
    pub video_codec: String,
    // 临时关闭文字锐利增强选项
    // pub sharpen: bool,
    pub clipboard_sync: bool,
    pub enable_audio: bool,
    pub fullscreen: bool,
    pub use_virtual_display: bool,
}

impl StreamPresetModalState {
    pub fn from_device(device: DeviceSnapshot, preset: &StreamPreset) -> Self {
        Self {
            device,
            width: preset.width.map(|v| v.to_string()).unwrap_or_default(),
            height: preset.height.map(|v| v.to_string()).unwrap_or_default(),
            fps: preset.fps.to_string(),
            bitrate: preset.bitrate_kbps.to_string(),
            video_codec: preset.video_codec.clone(),
            // 临时关闭文字锐利增强选项
            // sharpen: preset.sharpen,
            clipboard_sync: preset.clipboard_sync,
            enable_audio: preset.enable_audio,
            fullscreen: preset.fullscreen,
            use_virtual_display: preset.display_id.as_deref() == Some("__virtual__"),
        }
    }

    pub fn to_preset(&self, base: &StreamPreset) -> StreamPreset {
        let mut out = base.clone();
        out.width = self
            .width
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|v| *v >= 640 && *v <= 7680);
        out.height = self
            .height
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|v| *v >= 360 && *v <= 4320);
        if let Ok(v) = self.fps.trim().parse::<u32>() {
            out.fps = v.clamp(15, 240);
        }
        if let Ok(v) = self.bitrate.trim().parse::<u32>() {
            out.bitrate_kbps = v.clamp(1000, 150000);
        }
        out.video_codec = self.video_codec.clone();
        // 临时关闭文字锐利增强，强制保持默认关闭
        // out.sharpen = self.sharpen;
        out.sharpen = false;
        out.clipboard_sync = self.clipboard_sync;
        out.enable_audio = self.enable_audio;
        out.fullscreen = self.fullscreen;
        out.display_id = if self.use_virtual_display {
            Some("__virtual__".to_string())
        } else if out.display_id.as_deref() == Some("__virtual__") {
            None
        } else {
            out.display_id
        };
        out
    }
}

/// Pure presentation-layer form state with Unicode-safe cursor editing.
#[derive(Debug, Clone)]
pub struct FormDrafts {
    pub focused: Option<EditField>,
    pub cursor: usize,
    pub select_all: bool,
    pub device_search: String,
    pub device_filter_online: bool,
    pub alert_dismissed: bool,
    pub transfer_history_open: bool,
    pub transfer_modal_device: Option<DeviceSnapshot>,
    pub power_modal_device: Option<DeviceSnapshot>,
    pub power_confirm_action: Option<PowerActionKind>,
    pub host_id_copied: bool,
    pub node_mode: EasyTierNodeMode,
    pub network_name: String,
    pub network_secret: String,
    pub peers: String,
    pub device_name: String,
    pub service_port: String,
    pub transport_mode: TransportMode,
    pub video_codec: String,
    pub fps: String,
    pub bitrate: String,
    pub preset_modal: Option<StreamPresetModalState>,
}

impl FormDrafts {
    pub fn from_config(cfg: &AppConfig) -> Self {
        Self {
            focused: None,
            cursor: 0,
            select_all: false,
            device_search: String::new(),
            device_filter_online: false,
            alert_dismissed: false,
            transfer_history_open: false,
            transfer_modal_device: None,
            power_modal_device: None,
            power_confirm_action: None,
            host_id_copied: false,
            node_mode: cfg.easytier.node_mode,
            network_name: cfg.easytier.network_name.clone(),
            network_secret: cfg.easytier.network_secret.clone(),
            peers: cfg.easytier.effective_peers().join(", "),
            device_name: cfg.device_name.clone().unwrap_or_default(),
            service_port: cfg.host.service_port.to_string(),
            transport_mode: cfg.host.transport_mode,
            video_codec: cfg.stream_defaults.video_codec.clone(),
            fps: cfg.stream_defaults.fps.to_string(),
            bitrate: cfg.stream_defaults.bitrate_kbps.to_string(),
            preset_modal: None,
        }
    }

    pub fn focus_field(&mut self, field: EditField) {
        self.focused = Some(field);
        self.select_all = false;
        self.cursor = self
            .field_value(field)
            .map(|s| s.chars().count())
            .unwrap_or(0);
    }

    pub fn blur(&mut self) {
        self.focused = None;
        self.select_all = false;
    }

    pub fn select_node_mode(&mut self, mode: EasyTierNodeMode, saved_et: &EasyTierConfig) {
        self.node_mode = mode;
        self.peers = match mode {
            EasyTierNodeMode::Public => saved_et.public_peers.join(", "),
            EasyTierNodeMode::SelfHosted => saved_et.custom_peers.join(", "),
            EasyTierNodeMode::Hybrid => saved_et.effective_peers().join(", "),
        };
        if self.focused == Some(EditField::Peers) {
            self.cursor = self.peers.chars().count();
            self.select_all = false;
        }
    }

    pub fn apply_network_to_config(&self, cfg: &mut AppConfig) {
        cfg.easytier.node_mode = self.node_mode;
        cfg.easytier.network_name = self.network_name.trim().to_string();
        cfg.easytier.network_secret = self.network_secret.trim().to_string();
        cfg.easytier.enabled = cfg.easytier.is_configured();
        let peers: Vec<String> = self
            .peers
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        match self.node_mode {
            EasyTierNodeMode::Public => cfg.easytier.public_peers = peers,
            EasyTierNodeMode::SelfHosted | EasyTierNodeMode::Hybrid => {
                cfg.easytier.custom_peers = peers
            }
        }
    }

    pub fn apply_host_to_config(&self, cfg: &mut AppConfig) -> Result<(), String> {
        let service_port = self
            .service_port
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|p| *p >= 1024)
            .ok_or_else(|| "连接端口须为 1024-65535 之间的整数".to_string())?;

        let trimmed_name = self.device_name.trim().to_string();
        cfg.device_name = if trimmed_name.is_empty() {
            None
        } else {
            Some(trimmed_name)
        };
        cfg.host.service_port = service_port;
        cfg.host.transport_mode = self.transport_mode;
        Ok(())
    }

    pub fn apply_stream_to_config(&self, cfg: &mut AppConfig) {
        cfg.stream_defaults.video_codec = self.video_codec.clone();
        if let Ok(v) = self.fps.trim().parse::<u32>() {
            cfg.stream_defaults.fps = v.clamp(15, 240);
        }
        if let Ok(v) = self.bitrate.trim().parse::<u32>() {
            cfg.stream_defaults.bitrate_kbps = v.clamp(1000, 150000);
        }
    }

    pub fn field_value(&self, field: EditField) -> Option<&str> {
        match field {
            EditField::DeviceSearch => Some(&self.device_search),
            EditField::NetworkName => Some(&self.network_name),
            EditField::NetworkSecret => Some(&self.network_secret),
            EditField::Peers => Some(&self.peers),
            EditField::DeviceName => Some(&self.device_name),
            EditField::ServicePort => Some(&self.service_port),
            EditField::Fps => Some(&self.fps),
            EditField::Bitrate => Some(&self.bitrate),
            EditField::PresetWidth => self.preset_modal.as_ref().map(|m| m.width.as_str()),
            EditField::PresetHeight => self.preset_modal.as_ref().map(|m| m.height.as_str()),
            EditField::PresetFps => self.preset_modal.as_ref().map(|m| m.fps.as_str()),
            EditField::PresetBitrate => self.preset_modal.as_ref().map(|m| m.bitrate.as_str()),
        }
    }

    pub fn focused_value(&self) -> Option<&str> {
        self.field_value(self.focused?)
    }

    fn focused_mut(&mut self) -> Option<&mut String> {
        match self.focused? {
            EditField::DeviceSearch => Some(&mut self.device_search),
            EditField::NetworkName => Some(&mut self.network_name),
            EditField::NetworkSecret => Some(&mut self.network_secret),
            EditField::Peers => Some(&mut self.peers),
            EditField::DeviceName => Some(&mut self.device_name),
            EditField::ServicePort => Some(&mut self.service_port),
            EditField::Fps => Some(&mut self.fps),
            EditField::Bitrate => Some(&mut self.bitrate),
            EditField::PresetWidth => self.preset_modal.as_mut().map(|m| &mut m.width),
            EditField::PresetHeight => self.preset_modal.as_mut().map(|m| &mut m.height),
            EditField::PresetFps => self.preset_modal.as_mut().map(|m| &mut m.fps),
            EditField::PresetBitrate => self.preset_modal.as_mut().map(|m| &mut m.bitrate),
        }
    }

    pub fn insert_text(&mut self, text: &str) -> bool {
        let mut cursor = self.cursor;
        let select_all = self.select_all;
        let Some(target) = self.focused_mut() else {
            return false;
        };
        if select_all {
            target.clear();
            cursor = 0;
        }
        let byte_idx = char_to_byte_index(target, cursor);
        target.insert_str(byte_idx, text);
        self.cursor = cursor + text.chars().count();
        self.select_all = false;
        true
    }

    pub fn backspace(&mut self) -> bool {
        let mut cursor = self.cursor;
        let select_all = self.select_all;
        let Some(target) = self.focused_mut() else {
            return false;
        };
        if select_all {
            target.clear();
            self.cursor = 0;
            self.select_all = false;
            return true;
        }
        let len = target.chars().count();
        cursor = cursor.min(len);
        if cursor == 0 {
            return false;
        }
        let start = char_to_byte_index(target, cursor - 1);
        let end = char_to_byte_index(target, cursor);
        target.replace_range(start..end, "");
        self.cursor = cursor - 1;
        true
    }

    pub fn delete_forward(&mut self) -> bool {
        let mut cursor = self.cursor;
        let select_all = self.select_all;
        let Some(target) = self.focused_mut() else {
            return false;
        };
        if select_all {
            target.clear();
            self.cursor = 0;
            self.select_all = false;
            return true;
        }
        let len = target.chars().count();
        cursor = cursor.min(len);
        if cursor >= len {
            return false;
        }
        let start = char_to_byte_index(target, cursor);
        let end = char_to_byte_index(target, cursor + 1);
        target.replace_range(start..end, "");
        self.cursor = cursor;
        true
    }

    pub fn clear_focused(&mut self) -> bool {
        let Some(target) = self.focused_mut() else {
            return false;
        };
        target.clear();
        self.cursor = 0;
        self.select_all = false;
        true
    }

    pub fn move_left(&mut self) -> bool {
        if self.focused.is_none() {
            return false;
        }
        self.select_all = false;
        self.cursor = self.cursor.saturating_sub(1);
        true
    }

    pub fn move_right(&mut self) -> bool {
        let Some(val) = self.focused_value() else {
            return false;
        };
        let len = val.chars().count();
        self.select_all = false;
        self.cursor = (self.cursor + 1).min(len);
        true
    }

    pub fn move_home(&mut self) -> bool {
        if self.focused.is_none() {
            return false;
        }
        self.select_all = false;
        self.cursor = 0;
        true
    }

    pub fn move_end(&mut self) -> bool {
        let Some(len) = self.focused_value().map(|val| val.chars().count()) else {
            return false;
        };
        self.select_all = false;
        self.cursor = len;
        true
    }

    pub fn mark_select_all(&mut self) -> bool {
        let Some(len) = self.focused_value().map(|val| val.chars().count()) else {
            return false;
        };
        self.cursor = len;
        self.select_all = len > 0;
        true
    }
}

pub fn format_with_cursor(value: &str, cursor: usize, select_all: bool) -> String {
    if select_all && !value.is_empty() {
        return format!("[{value}]");
    }
    let idx = char_to_byte_index(value, cursor);
    let mut out = String::with_capacity(value.len() + 1);
    out.push_str(&value[..idx]);
    out.push('|');
    out.push_str(&value[idx..]);
    out
}

fn char_to_byte_index(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(byte_idx, _)| byte_idx)
        .unwrap_or(s.len())
}
