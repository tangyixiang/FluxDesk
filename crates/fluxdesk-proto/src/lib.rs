pub mod datagram;
pub mod framing;
pub mod identity;
pub mod messages;
pub mod ports;

pub use datagram::{
    AudioDatagram, MEDIA_DATAGRAM_HEADER_LEN, MOUSE_ABS_DATAGRAM_GROUP_ID,
    MOUSE_REL_DATAGRAM_GROUP_ID, MediaDatagramHeader, MediaDatagramType, decode_audio_datagram,
    decode_mouse_abs_datagram, decode_mouse_rel_datagram, encode_audio_datagram,
    encode_mouse_abs_datagram, encode_mouse_rel_datagram,
};
pub use framing::{
    MAX_FRAME_SIZE, compute_auth_proof, decode_frame, encode_frame, read_frame, verify_auth_proof,
    write_frame,
};
pub use identity::{
    DeviceIdentity, TlsIdentityMaterial, device_id_from_cert_der, device_id_from_public_key,
};
pub use messages::{
    ClipboardPayload, CodecCapability, ControlMessage, CursorShapeUpdate, DisplayInfo,
    FallbackReason, InputEvent, MediaBackend, MediaCapabilities, NodeCapabilities, OsKind,
    PROTOCOL_VERSION, RuntimeVersions, StreamProfile, StreamRequestSpec, TelemetryStats,
    VideoCodec,
};
pub use ports::{DEFAULT_QUIC_PORT, PortProtocol, PortRule};
