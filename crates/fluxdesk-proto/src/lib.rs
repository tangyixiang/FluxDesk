pub mod datagram;
pub mod discovery_meta;
pub mod framing;
pub mod identity;
pub mod messages;
pub mod ports;

pub use datagram::{
    AudioDatagram, FastNackDatagram, FastPliDatagram, MEDIA_DATAGRAM_HEADER_LEN,
    MediaDatagramHeader, MediaDatagramType, TwccFeedbackDatagram, decode_audio_datagram,
    decode_fast_nack_datagram, decode_fast_pli_datagram, decode_mouse_abs_datagram,
    decode_mouse_rel_datagram, decode_twcc_feedback_datagram, encode_audio_datagram,
    encode_fast_nack_datagram, encode_fast_pli_datagram, encode_media_hello,
    encode_media_hello_ack, encode_media_ping, encode_media_pong, encode_mouse_abs_datagram,
    encode_mouse_rel_datagram, encode_twcc_feedback_datagram,
};
pub use discovery_meta::{
    DeviceKind, DeviceOs, EASYTIER_HOSTNAME_MAX_CHARS, ParsedEasyTierHostname,
    device_id_matches_prefix, encode_easytier_hostname, parse_easytier_hostname,
    same_normalized_hostname, strip_local_suffix,
};
pub use framing::{
    MAX_FRAME_SIZE, compute_auth_proof, decode_frame, encode_frame, read_frame, verify_auth_proof,
    write_frame,
};
pub use identity::{
    DeviceIdentity, TlsIdentityMaterial, device_id_from_cert_der, device_id_from_public_key,
};
pub use messages::{
    ClipboardFileEntry, ClipboardPayload, CodecCapability, ControlMessage, CursorShapeUpdate,
    DisplayInfo,
    FallbackReason, InputEvent, MediaBackend, MediaCapabilities, NodeCapabilities, OsKind,
    PROTOCOL_VERSION, RuntimeVersions, StreamProfile, StreamRequestSpec, SystemCursorKind,
    TelemetryStats, VideoCodec,
};
pub use ports::{DEFAULT_QUIC_PORT, DEFAULT_SERVICE_PORT, PortProtocol, PortRule};
