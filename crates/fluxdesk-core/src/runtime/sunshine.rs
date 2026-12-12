use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;
use fluxdesk_platform::{FluxDeskPaths, ManagedChild, SecretStore, configure_background_command};
use fluxdesk_proto::SunshinePortSet;
use rand::Rng;
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::runtime::fs_util::find_binary_recursive;

const SUNSHINE_USER_KEY: &str = "sunshine_api_user";
const SUNSHINE_PASS_KEY: &str = "sunshine_api_pass";
const PAIRING_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Serialize)]
struct PinPayload<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pairing_id: Option<&'a str>,
    pin: &'a str,
    name: &'a str,
}

#[derive(Debug, Deserialize)]
struct PendingPairings {
    pairings: Vec<PendingPairing>,
}

#[derive(Debug, Deserialize)]
struct PendingPairing {
    id: String,
}

pub struct SunshineAdapter {
    binary: PathBuf,
    paths: FluxDeskPaths,
    secrets: SecretStore,
    child: Option<ManagedChild>,
    active_ports: Option<SunshinePortSet>,
}

impl SunshineAdapter {
    pub fn new(binary: PathBuf, paths: FluxDeskPaths, secrets: SecretStore) -> Self {
        Self {
            binary,
            paths,
            secrets,
            child: None,
            active_ports: None,
        }
    }

    pub fn binary_path(&self) -> &Path {
        &self.binary
    }

    pub fn is_running(&mut self) -> bool {
        match &mut self.child {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        }
    }

    pub fn active_ports(&self) -> Option<SunshinePortSet> {
        self.active_ports
    }

    /// Ensure isolated sunshine.conf and API credentials exist, then start Sunshine.
    pub fn start(&mut self, base_port: u16) -> Result<SunshinePortSet> {
        let ports = SunshinePortSet::from_base(base_port)
            .ok_or_else(|| anyhow::anyhow!("invalid Sunshine base port {base_port}"))?;
        self.paths.ensure_dirs()?;
        self.stop();

        let conf_path = self.write_config(ports)?;
        let (user, pass) = self.ensure_credentials()?;

        // Initialize credentials into isolated sunshine_state.json without manual web setup.
        let mut cred_cmd = self.base_command(&conf_path);
        configure_background_command(&mut cred_cmd);
        let cred_status = cred_cmd
            .args(["--creds", &user, &pass])
            .status()
            .with_context(|| format!("failed to initialize Sunshine credentials via {}", self.binary.display()))?;
        if !cred_status.success() {
            bail!("sunshine --creds exited with status {cred_status}");
        }

        let cmd = self.base_command(&conf_path);
        let child = ManagedChild::spawn("sunshine", cmd)?;
        info!(
            "started Sunshine pid={} base_port={} web_ui={}",
            child.id(),
            ports.base_port,
            ports.web_ui_tcp
        );
        self.child = Some(child);
        self.active_ports = Some(ports);
        Ok(ports)
    }

    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            child.stop();
        }
        self.active_ports = None;
    }

    pub async fn probe_ready(&self) -> bool {
        let Some(ports) = self.active_ports else {
            return false;
        };
        tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::TcpStream::connect(("127.0.0.1", ports.web_ui_tcp)),
        )
        .await
        .map(|r| r.is_ok())
        .unwrap_or(false)
    }

    /// Submit a 4-digit Moonlight pairing PIN directly to local Sunshine REST API.
    pub async fn submit_pin(&self, pin: &str, client_name: &str) -> Result<()> {
        let ports = self
            .active_ports
            .ok_or_else(|| anyhow::anyhow!("Sunshine is not running"))?;
        submit_pin_to_port(&self.secrets, ports.web_ui_tcp, pin, client_name).await
    }

    fn base_command(&self, conf_path: &Path) -> Command {
        let mut cmd = Command::new(&self.binary);
        // Sunshine resolves bundled relative assets (e.g. assets/apps.json) against CWD on Windows.
        if let Some(work_dir) = self.binary.parent().filter(|p| p.is_dir()) {
            cmd.current_dir(work_dir);
        }
        cmd.arg(conf_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd
    }

    fn write_config(&self, ports: SunshinePortSet) -> Result<PathBuf> {
        let state_file = self.paths.sunshine_config_dir.join("sunshine_state.json");
        let apps_file = self.paths.sunshine_config_dir.join("apps.json");
        let conf_path = self.paths.sunshine_config_dir.join("sunshine.conf");

        let content = format!(
            "port = {}\ncredentials_file = {}\nfile_state = {}\nfile_apps = {}\nmin_log_level = info\n",
            ports.base_port,
            state_file.display(),
            state_file.display(),
            apps_file.display(),
        );
        std::fs::write(&conf_path, content)
            .with_context(|| format!("failed to write {}", conf_path.display()))?;
        Ok(conf_path)
    }

    fn ensure_credentials(&self) -> Result<(String, String)> {
        if let (Ok(Some(u)), Ok(Some(p))) = (
            self.secrets.get(SUNSHINE_USER_KEY),
            self.secrets.get(SUNSHINE_PASS_KEY),
        ) {
            return Ok((u, p));
        }

        let user = "fluxdesk".to_string();
        let mut rng = rand::thread_rng();
        let bytes: [u8; 18] = rng.r#gen();
        let pass = hex::encode(bytes);
        self.secrets.set(SUNSHINE_USER_KEY, &user)?;
        self.secrets.set(SUNSHINE_PASS_KEY, &pass)?;
        Ok((user, pass))
    }
}

/// Single-source Sunshine `/api/pin` REST helper using OS SecretStore Basic Auth.
pub async fn submit_pin_to_port(
    secrets: &SecretStore,
    web_ui_port: u16,
    pin: &str,
    client_name: &str,
) -> Result<()> {
    let user = secrets
        .get(SUNSHINE_USER_KEY)?
        .context("missing sunshine_api_user in keyring")?;
    let pass = secrets
        .get(SUNSHINE_PASS_KEY)?
        .context("missing sunshine_api_pass in keyring")?;
    let auth_header = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
    );

    // Loopback Sunshine API must never go through system/env HTTP proxies.
    let client = reqwest::Client::builder()
        .no_proxy()
        .danger_accept_invalid_certs(true)
        .timeout(Duration::from_secs(10))
        .build()?;

    let url = format!("https://127.0.0.1:{web_ui_port}/api/pin");
    let pairing_id = wait_pending_pairing_id(&client, &url, &auth_header).await?;
    let resp = client
        .post(&url)
        .header("Authorization", auth_header)
        .json(&PinPayload {
            pairing_id: pairing_id.as_deref(),
            pin,
            name: client_name,
        })
        .send()
        .await
        .with_context(|| format!("failed to POST PIN to {url}"))?;

    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("Sunshine /api/pin rejected ({status}): {body}");
    }
    if serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v.get("status").and_then(serde_json::Value::as_bool))
        == Some(false)
    {
        bail!("Sunshine rejected the PIN: {body}");
    }
    Ok(())
}

/// Newer Sunshine releases require the `pairing_id` of the pending Moonlight request.
/// Returns `None` when the Sunshine build does not expose the pending list (older releases).
async fn wait_pending_pairing_id(
    client: &reqwest::Client,
    url: &str,
    auth_header: &str,
) -> Result<Option<String>> {
    let deadline = tokio::time::Instant::now() + PAIRING_WAIT;
    loop {
        let resp = client
            .get(url)
            .header("Authorization", auth_header)
            .send()
            .await
            .with_context(|| format!("failed to GET pending pairings from {url}"))?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::METHOD_NOT_ALLOWED {
            return Ok(None);
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!("Sunshine pending pairings rejected ({status}): {body}");
        }
        let pending: PendingPairings = resp
            .json()
            .await
            .context("invalid Sunshine pending pairings response")?;
        if let Some(p) = pending.pairings.into_iter().last() {
            return Ok(Some(p.id));
        }
        if tokio::time::Instant::now() >= deadline {
            bail!("no pending Sunshine pairing request found");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

pub fn locate_sunshine_binary(
    active_dir: Option<&Path>,
    managed_root: &Path,
    override_path: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(p) = override_path.filter(|p| p.exists()) {
        return Some(p.to_path_buf());
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(found) = active_dir.and_then(|d| {
            find_binary_recursive(d, "Sunshine").or_else(|| find_binary_recursive(d, "sunshine"))
        }) {
            return Some(found);
        }
        if let Some(found) = find_binary_recursive(managed_root, "Sunshine") {
            return Some(found);
        }
        if let Some(found) = find_binary_recursive(managed_root, "sunshine") {
            return Some(found);
        }
        for candidate in [
            PathBuf::from("/Applications/Sunshine.app/Contents/MacOS/Sunshine"),
            PathBuf::from("/opt/homebrew/bin/sunshine"),
            PathBuf::from("/usr/local/bin/sunshine"),
        ] {
            if candidate.exists() {
                return Some(candidate);
            }
        }
        None
    }

    #[cfg(target_os = "windows")]
    {
        if let Some(found) = active_dir.and_then(|d| find_binary_recursive(d, "sunshine.exe")) {
            return Some(found);
        }
        if let Some(found) = find_binary_recursive(managed_root, "sunshine.exe") {
            return Some(found);
        }
        for candidate in [
            PathBuf::from(r"C:\Program Files\Sunshine\sunshine.exe"),
            PathBuf::from(r"C:\Program Files\LizardByte\Sunshine\sunshine.exe"),
        ] {
            if candidate.exists() {
                return Some(candidate);
            }
        }
        None
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        active_dir
            .and_then(|d| find_binary_recursive(d, "sunshine"))
            .or_else(|| find_binary_recursive(managed_root, "sunshine"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_command_sets_current_dir_to_binary_parent() {
        let dir = std::env::temp_dir().join(format!("fluxdesk-sunshine-cwd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("sunshine.exe");
        let conf = dir.join("sunshine.conf");

        let adapter = SunshineAdapter::new(
            bin,
            FluxDeskPaths::from_root(&dir),
            SecretStore::at_path(dir.join("secrets.json")),
        );
        let cmd = adapter.base_command(&conf);
        assert_eq!(cmd.get_current_dir(), Some(dir.as_path()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Requires managed Sunshine and Moonlight runtimes installed on this machine.
    #[tokio::test]
    #[ignore]
    async fn pin_submission_completes_real_moonlight_pairing() {
        use crate::runtime::manifest::{RuntimeKind, RuntimeManifest};
        use crate::runtime::moonlight::{MoonlightAdapter, locate_moonlight_binary};

        let real = FluxDeskPaths::discover().unwrap();
        let manifest = RuntimeManifest::load(&real.runtime_manifest_file()).unwrap();
        let sunshine_bin = locate_sunshine_binary(
            manifest.active_dir(RuntimeKind::Sunshine).as_deref(),
            &real.sunshine_dir(),
            None,
        )
        .expect("Sunshine runtime not installed");
        let moonlight_bin = locate_moonlight_binary(
            manifest.active_dir(RuntimeKind::Moonlight).as_deref(),
            &real.moonlight_dir(),
            None,
        )
        .expect("Moonlight runtime not installed");

        let root = std::env::temp_dir().join(format!("fluxdesk-pair-e2e-{}", std::process::id()));
        let paths = FluxDeskPaths::from_root(&root);
        paths.ensure_dirs().unwrap();
        let secrets = SecretStore::at_path(root.join("secrets.json"));
        // Moonlight keys saved hosts by address; use a per-run port so stale entries never match.
        let base_port = 20000 + (std::process::id() % 30000) as u16;
        let host_port = format!("127.0.0.1:{base_port}");
        let mut sunshine = SunshineAdapter::new(sunshine_bin, paths, secrets);
        sunshine.start(base_port).unwrap();

        let mut ready = false;
        for _ in 0..120 {
            if sunshine.probe_ready().await {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        assert!(ready, "Sunshine web UI did not become ready");

        let mut pair = MoonlightAdapter::new(moonlight_bin)
            .spawn_pair(&host_port, "4321")
            .unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        sunshine.submit_pin("4321", "fluxdesk-test").await.unwrap();

        let status = tokio::task::spawn_blocking(move || pair.wait_with_timeout(Duration::from_secs(20)))
            .await
            .unwrap()
            .unwrap();
        sunshine.stop();
        let _ = std::fs::remove_dir_all(&root);
        assert!(status.expect("moonlight pair timed out").success());
    }
}
