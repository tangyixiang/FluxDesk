use fluxdesk_core::{
    AppConfig, DeviceSnapshot, EasyTierConfig, EasyTierNodeMode, StreamPreset, TransportMode,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveView {
    Devices,
    Transfers,
    Network,
    Runtime,
    Settings,
}

impl ActiveView {
    pub fn title(self) -> &'static str {
        match self {
            Self::Devices => "设备",
            Self::Transfers => "剪贴板与传输",
            Self::Network => "EasyTier 网络",
            Self::Runtime => "运行时与权限",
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
    MirrorProxy,
    DeviceName,
    ControlPort,
    MuxPort,
    Fps,
    Bitrate,
    PacketSize,
    TransferPath,
    PresetWidth,
    PresetHeight,
    PresetFps,
    PresetBitrate,
    PresetPacketSize,
}

#[derive(Debug, Clone)]
pub struct StreamPresetModalState {
    pub device: DeviceSnapshot,
    pub width: String,
    pub height: String,
    pub fps: String,
    pub bitrate: String,
    pub packet_size: String,
    pub video_codec: String,
    pub hdr: bool,
    pub yuv444: bool,
    pub absolute_mouse: bool,
    pub clipboard_sync: bool,
}

impl StreamPresetModalState {
    pub fn from_device(device: DeviceSnapshot, preset: &StreamPreset) -> Self {
        Self {
            device,
            width: preset.width.map(|v| v.to_string()).unwrap_or_default(),
            height: preset.height.map(|v| v.to_string()).unwrap_or_default(),
            fps: preset.fps.to_string(),
            bitrate: preset.bitrate_kbps.to_string(),
            packet_size: preset.packet_size_wan.to_string(),
            video_codec: preset.video_codec.clone(),
            hdr: preset.hdr,
            yuv444: preset.yuv444,
            absolute_mouse: preset.absolute_mouse,
            clipboard_sync: preset.clipboard_sync,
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
        if let Ok(v) = self.packet_size.trim().parse::<u32>() {
            out.packet_size_wan = v.clamp(512, 1392);
        }
        out.video_codec = self.video_codec.clone();
        out.hdr = self.hdr;
        out.yuv444 = self.yuv444;
        out.absolute_mouse = self.absolute_mouse;
        out.clipboard_sync = self.clipboard_sync;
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
    pub node_mode: EasyTierNodeMode,
    pub network_name: String,
    pub network_secret: String,
    pub peers: String,
    pub mirror_proxy: String,
    pub device_name: String,
    pub control_port: String,
    pub mux_port: String,
    pub transport_mode: TransportMode,
    pub video_codec: String,
    pub fps: String,
    pub bitrate: String,
    pub packet_size: String,
    pub transfer_path: String,
    pub selected_transfer_device_id: Option<String>,
    pub preset_modal: Option<StreamPresetModalState>,
}

impl FormDrafts {
    pub fn from_config(cfg: &AppConfig) -> Self {
        Self {
            focused: None,
            cursor: 0,
            select_all: false,
            device_search: String::new(),
            node_mode: cfg.easytier.node_mode,
            network_name: cfg.easytier.network_name.clone(),
            network_secret: cfg.easytier.network_secret.clone(),
            peers: cfg.easytier.effective_peers().join(", "),
            mirror_proxy: cfg.updates.mirror_proxy_prefix.clone().unwrap_or_default(),
            device_name: cfg.device_name.clone().unwrap_or_default(),
            control_port: cfg.host.control_port.to_string(),
            mux_port: cfg.host.mux_port.to_string(),
            transport_mode: cfg.host.transport_mode,
            video_codec: cfg.stream_defaults.video_codec.clone(),
            fps: cfg.stream_defaults.fps.to_string(),
            bitrate: cfg.stream_defaults.bitrate_kbps.to_string(),
            packet_size: cfg.stream_defaults.packet_size_wan.to_string(),
            transfer_path: String::new(),
            selected_transfer_device_id: None,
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

    pub fn apply_mirror_to_config(&self, cfg: &mut AppConfig) {
        let trimmed = self.mirror_proxy.trim().to_string();
        cfg.updates.mirror_proxy_prefix = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        };
    }

    pub fn apply_host_to_config(&self, cfg: &mut AppConfig) -> Result<(), String> {
        let ctrl_port = self
            .control_port
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|p| *p >= 1024)
            .ok_or_else(|| "控制端口须为 1024-65535 之间的整数".to_string())?;
        let mux_port = self
            .mux_port
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|p| *p >= 1024 && *p < 65535)
            .ok_or_else(|| "复用端口须为 1024-65534 之间的整数".to_string())?;
        if ctrl_port == mux_port || ctrl_port == mux_port + 1 {
            return Err("控制端口不能与复用端口或其 QUIC 端口 (mux+1) 冲突".to_string());
        }

        let trimmed_name = self.device_name.trim().to_string();
        cfg.device_name = if trimmed_name.is_empty() {
            None
        } else {
            Some(trimmed_name)
        };
        cfg.host.control_port = ctrl_port;
        cfg.host.mux_port = mux_port;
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
        if let Ok(v) = self.packet_size.trim().parse::<u32>() {
            cfg.stream_defaults.packet_size_wan = v.clamp(512, 1392);
        }
    }

    pub fn field_value(&self, field: EditField) -> Option<&str> {
        match field {
            EditField::DeviceSearch => Some(&self.device_search),
            EditField::NetworkName => Some(&self.network_name),
            EditField::NetworkSecret => Some(&self.network_secret),
            EditField::Peers => Some(&self.peers),
            EditField::MirrorProxy => Some(&self.mirror_proxy),
            EditField::DeviceName => Some(&self.device_name),
            EditField::ControlPort => Some(&self.control_port),
            EditField::MuxPort => Some(&self.mux_port),
            EditField::Fps => Some(&self.fps),
            EditField::Bitrate => Some(&self.bitrate),
            EditField::PacketSize => Some(&self.packet_size),
            EditField::TransferPath => Some(&self.transfer_path),
            EditField::PresetWidth => self.preset_modal.as_ref().map(|m| m.width.as_str()),
            EditField::PresetHeight => self.preset_modal.as_ref().map(|m| m.height.as_str()),
            EditField::PresetFps => self.preset_modal.as_ref().map(|m| m.fps.as_str()),
            EditField::PresetBitrate => self.preset_modal.as_ref().map(|m| m.bitrate.as_str()),
            EditField::PresetPacketSize => {
                self.preset_modal.as_ref().map(|m| m.packet_size.as_str())
            }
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
            EditField::MirrorProxy => Some(&mut self.mirror_proxy),
            EditField::DeviceName => Some(&mut self.device_name),
            EditField::ControlPort => Some(&mut self.control_port),
            EditField::MuxPort => Some(&mut self.mux_port),
            EditField::Fps => Some(&mut self.fps),
            EditField::Bitrate => Some(&mut self.bitrate),
            EditField::PacketSize => Some(&mut self.packet_size),
            EditField::TransferPath => Some(&mut self.transfer_path),
            EditField::PresetWidth => self.preset_modal.as_mut().map(|m| &mut m.width),
            EditField::PresetHeight => self.preset_modal.as_mut().map(|m| &mut m.height),
            EditField::PresetFps => self.preset_modal.as_mut().map(|m| &mut m.fps),
            EditField::PresetBitrate => self.preset_modal.as_mut().map(|m| &mut m.bitrate),
            EditField::PresetPacketSize => self.preset_modal.as_mut().map(|m| &mut m.packet_size),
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
