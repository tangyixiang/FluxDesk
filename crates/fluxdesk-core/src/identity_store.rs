use anyhow::Result;
use fluxdesk_platform::{FluxDeskPaths, SecretStore};
use fluxdesk_proto::DeviceIdentity;

const IDENTITY_SECRET_KEY: &str = "device_ed25519_pkcs8";

/// Read persistent Ed25519 device identity without creating or writing new keys on disk.
pub fn load_existing_identity(
    secrets: &SecretStore,
    paths: &FluxDeskPaths,
) -> Option<DeviceIdentity> {
    if let Ok(Some(pem)) = secrets.get(IDENTITY_SECRET_KEY) {
        if let Ok(id) = DeviceIdentity::from_pkcs8_pem(&pem) {
            return Some(id);
        }
    }
    let fallback_key_file = paths.config_dir.join("device.key");
    if fallback_key_file.exists() {
        if let Ok(pem) = std::fs::read_to_string(&fallback_key_file) {
            return DeviceIdentity::from_pkcs8_pem(&pem).ok();
        }
    }
    None
}

/// Load persistent Ed25519 device identity from OS keyring, falling back to config directory
/// only if the OS keyring is unavailable in a headless environment.
pub fn load_or_create_identity(
    secrets: &SecretStore,
    paths: &FluxDeskPaths,
) -> Result<DeviceIdentity> {
    if let Some(id) = load_existing_identity(secrets, paths) {
        return Ok(id);
    }

    let fallback_key_file = paths.config_dir.join("device.key");
    let identity = DeviceIdentity::generate();
    let pem = identity.to_pkcs8_pem()?;
    if secrets.set(IDENTITY_SECRET_KEY, &pem).is_err() {
        std::fs::write(&fallback_key_file, &pem)?;
    }
    Ok(identity)
}
