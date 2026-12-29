use anyhow::Result;
use fluxdesk_platform::SecretStore;
use fluxdesk_proto::DeviceIdentity;

const IDENTITY_SECRET_KEY: &str = "device_ed25519_pkcs8";

/// Read persistent Ed25519 device identity from `secrets.json` without creating new keys.
pub fn load_existing_identity(secrets: &SecretStore) -> Option<DeviceIdentity> {
    let pem = secrets.get(IDENTITY_SECRET_KEY).ok()??;
    DeviceIdentity::from_pkcs8_pem(&pem).ok()
}

/// Load or generate the persistent Ed25519 device identity stored in `secrets.json`.
pub fn load_or_create_identity(secrets: &SecretStore) -> Result<DeviceIdentity> {
    if let Some(id) = load_existing_identity(secrets) {
        return Ok(id);
    }

    let identity = DeviceIdentity::generate();
    let pem = identity.to_pkcs8_pem()?;
    secrets.set(IDENTITY_SECRET_KEY, &pem)?;
    Ok(identity)
}
