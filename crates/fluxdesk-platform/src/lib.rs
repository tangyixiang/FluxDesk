pub mod display;
pub mod network;
pub mod paths;
pub mod permissions;
pub mod process;
pub mod secrets;

pub use display::{DisplayManager, DisplaySessionGuard, VirtualDisplayHandle};
pub use network::local_ipv4_addresses;
pub use paths::FluxDeskPaths;
pub use permissions::{PermissionCheck, PermissionState, check_permissions, open_permission_pane};
pub use process::{ManagedChild, configure_background_command};
pub use secrets::SecretStore;

pub fn machine_hostname() -> String {
    hostname::get()
        .ok()
        .and_then(|s| s.into_string().ok())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "unknown-host".to_string())
}
