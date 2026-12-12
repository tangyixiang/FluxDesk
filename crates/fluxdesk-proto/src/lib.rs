pub mod framing;
pub mod identity;
pub mod messages;
pub mod ports;

pub use framing::{
    MAX_FRAME_SIZE, compute_auth_proof, decode_frame, encode_frame, read_frame, verify_auth_proof,
    write_frame,
};
pub use identity::{DeviceIdentity, TlsIdentityMaterial, device_id_from_public_key};
pub use messages::{
    ClipboardPayload, ControlMessage, DisplayInfo, NodeCapabilities, OsKind, RuntimeVersions,
    StreamRequestSpec,
};
pub use ports::{
    PortProtocol, PortRule, SunshinePortSet, default_slot_for_device, pick_non_conflicting_slot,
};
