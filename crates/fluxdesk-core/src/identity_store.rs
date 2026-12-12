use anyhow::Result;
use fluxdesk_platform::{FluxDeskPaths, SecretStore};
use fluxdesk_proto::DeviceIdentity;

const IDENTITY_SECRET_KEY: &str = "device_ed25519_pkcs8";

/// Load persistent Ed25519 device identity from OS keyring, falling back to config directory
/// only if the OS keyring is unavailable in a headless environment.
pub fn load_or_create_identity(
    secrets: &SecretStore,
    paths: &FluxDeskPaths,
) -> Result<DeviceIdentity> {
    if let Ok(Some(pem)) = secrets.get(IDENTITY_SECRET_KEY) {
        if let Ok(id) = DeviceIdentity::from_pkcs8_pem(&pem) {
            return Ok(id);
        }
    }

    let fallback_key_file = paths.config_dir.join("device.key");
    if fallback_key_file.exists() {
        let pem = std::fs::read_to_string(&fallback_key_file)?;
        return DeviceIdentity::from_pkcs8_pem(&pem);
    }

    let identity = DeviceIdentity::generate();
    let pem = identity.to_pkcs8_pem()?;
    if secrets.set(IDENTITY_SECRET_KEY, &pem).is_err() {
        std::fs::write(&fallback_key_file, &pem)?;
    }
    Ok(identity)
}
