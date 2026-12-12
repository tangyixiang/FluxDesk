use fluxdesk_proto::SunshinePortSet;

pub const MUX_VERSION: u8 = 1;
pub const MUX_HEADER_LEN: usize = 2;
pub const MAX_UDP_PAYLOAD: usize = 65507;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum LogicalTcpPort {
    Https = 0,
    Http = 1,
    Rtsp = 2,
}

impl LogicalTcpPort {
    pub const ALL: [Self; 3] = [Self::Https, Self::Http, Self::Rtsp];

    pub fn from_u8(val: u8) -> Option<Self> {
        match val {
            0 => Some(Self::Https),
            1 => Some(Self::Http),
            2 => Some(Self::Rtsp),
            _ => None,
        }
    }

    pub fn port_in(self, set: SunshinePortSet) -> u16 {
        match self {
            Self::Https => set.https_tcp,
            Self::Http => set.http_tcp,
            Self::Rtsp => set.rtsp_tcp,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum LogicalUdpPort {
    Video = 0,
    Control = 1,
    Audio = 2,
    Rtsp = 3,
}

impl LogicalUdpPort {
    pub const ALL: [Self; 4] = [Self::Video, Self::Control, Self::Audio, Self::Rtsp];

    pub fn from_u8(val: u8) -> Option<Self> {
        match val {
            0 => Some(Self::Video),
            1 => Some(Self::Control),
            2 => Some(Self::Audio),
            3 => Some(Self::Rtsp),
            _ => None,
        }
    }

    pub fn port_in(self, set: SunshinePortSet) -> u16 {
        match self {
            Self::Video => set.video_udp,
            Self::Control => set.control_udp,
            Self::Audio => set.audio_udp,
            Self::Rtsp => set.rtsp_udp,
        }
    }
}

pub fn encode_udp_frame(channel: LogicalUdpPort, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(MUX_HEADER_LEN + payload.len());
    out.push(MUX_VERSION);
    out.push(channel as u8);
    out.extend_from_slice(payload);
    out
}

pub fn decode_udp_frame(packet: &[u8]) -> Option<(LogicalUdpPort, &[u8])> {
    if packet.len() < MUX_HEADER_LEN || packet[0] != MUX_VERSION {
        return None;
    }
    let ch = LogicalUdpPort::from_u8(packet[1])?;
    Some((ch, &packet[MUX_HEADER_LEN..]))
}

pub fn encode_tcp_header(channel: LogicalTcpPort) -> [u8; MUX_HEADER_LEN] {
    [MUX_VERSION, channel as u8]
}

pub fn decode_tcp_header(header: [u8; MUX_HEADER_LEN]) -> Option<LogicalTcpPort> {
    if header[0] != MUX_VERSION {
        return None;
    }
    LogicalTcpPort::from_u8(header[1])
}
