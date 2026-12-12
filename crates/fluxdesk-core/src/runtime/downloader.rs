use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::Utc;
use fluxdesk_platform::FluxDeskPaths;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::config::UpdateConfig;
use crate::runtime::archive::extract_archive;
use crate::runtime::manifest::{InstalledRuntime, RuntimeKind, RuntimeManifest};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseAsset {
    pub kind: RuntimeKind,
    pub tag: String,
    pub asset_name: String,
    pub download_url: String,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadProgress {
    pub kind: RuntimeKind,
    pub source: String,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    digest: Option<String>,
}

pub struct RuntimeManager {
    paths: FluxDeskPaths,
    http: reqwest::Client,
}

impl RuntimeManager {
    pub fn new(paths: FluxDeskPaths) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent("FluxDesk/0.1")
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(300))
            .build()?;
        Ok(Self { paths, http })
    }

    pub fn should_check_updates(&self, cfg: &UpdateConfig) -> bool {
        if !cfg.auto_check_enabled {
            return false;
        }
        let Ok(manifest) = RuntimeManifest::load(&self.paths.runtime_manifest_file()) else {
            return true;
        };
        let last = manifest.last_checked_at.or(cfg.last_check_at);
        match last {
            None => true,
            Some(ts) => {
                let elapsed = Utc::now().signed_duration_since(ts);
                elapsed.num_days() >= i64::from(cfg.check_interval_days)
            }
        }
    }

    pub fn mark_checked(&self) -> Result<()> {
        let manifest_path = self.paths.runtime_manifest_file();
        let mut manifest = RuntimeManifest::load(&manifest_path)?;
        manifest.last_checked_at = Some(Utc::now());
        manifest.save(&manifest_path)
    }

    /// Resolve latest official release asset for the current OS and CPU architecture.
    /// Defaults to GitHub API; automatically falls back to configured mirror proxy on failure.
    pub async fn fetch_latest_release(
        &self,
        kind: RuntimeKind,
        cfg: &UpdateConfig,
    ) -> Result<ReleaseAsset> {
        let primary_url = format!(
            "{}/repos/{}/releases/latest",
            cfg.github_api_base.trim_end_matches('/'),
            kind.repo()
        );
        let release = match self.fetch_release_json(&primary_url).await {
            Ok(rel) => rel,
            Err(primary_err) => {
                if let Some(proxy) = cfg
                    .mirror_proxy_prefix
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let fallback_url = build_proxy_url(proxy, &primary_url);
                    warn!(
                        "GitHub API failed for {:?} ({primary_err}); falling back to mirror proxy",
                        kind
                    );
                    self.fetch_release_json(&fallback_url)
                        .await
                        .with_context(|| {
                            format!(
                                "both primary GitHub API and mirror proxy failed for {:?}",
                                kind
                            )
                        })?
                } else {
                    return Err(primary_err);
                }
            }
        };

        let asset = select_platform_asset(kind, &release.assets).with_context(|| {
            format!(
                "no compatible asset found in {} release {} for {}/{}",
                kind.repo(),
                release.tag_name,
                std::env::consts::OS,
                std::env::consts::ARCH
            )
        })?;

        let sha256 = asset
            .digest
            .as_deref()
            .and_then(|d| d.strip_prefix("sha256:"))
            .map(str::to_string);

        Ok(ReleaseAsset {
            kind,
            tag: release.tag_name,
            asset_name: asset.name.clone(),
            download_url: asset.browser_download_url.clone(),
            sha256,
        })
    }

    pub async fn ensure_latest_if_needed<F>(
        &self,
        kind: RuntimeKind,
        cfg: &UpdateConfig,
        has_active_session: bool,
        on_progress: F,
    ) -> Result<(String, bool)>
    where
        F: FnMut(DownloadProgress),
    {
        let release = self.fetch_latest_release(kind, cfg).await?;
        let manifest = RuntimeManifest::load(&self.paths.runtime_manifest_file()).unwrap_or_default();
        if manifest.active_version(kind) == Some(release.tag.as_str())
            && manifest.active_dir(kind).is_some()
        {
            let _ = self.mark_checked();
            return Ok((release.tag, false));
        }
        let installed = self
            .install_release(&release, cfg, has_active_session, on_progress)
            .await?;
        Ok((installed.version, true))
    }

    /// Download, SHA256-verify, extract into a versioned directory, and atomically activate.
    pub async fn install_release<F>(
        &self,
        release: &ReleaseAsset,
        cfg: &UpdateConfig,
        has_active_session: bool,
        mut on_progress: F,
    ) -> Result<InstalledRuntime>
    where
        F: FnMut(DownloadProgress),
    {
        if release.kind == RuntimeKind::Sunshine && has_active_session {
            bail!("cannot switch Sunshine runtime while a streaming session is active");
        }

        self.paths.ensure_dirs()?;
        let base_dir = self.paths.runtime_dir.join(release.kind.dir_name());
        std::fs::create_dir_all(&base_dir)?;

        let staging_file = base_dir.join(format!(".staging-{}", release.asset_name));
        let downloaded_sha = self
            .download_with_fallback(release, cfg, &staging_file, &mut on_progress)
            .await?;

        if let Some(expected) = release.sha256.as_deref() {
            if !downloaded_sha.eq_ignore_ascii_case(expected) {
                let _ = std::fs::remove_file(&staging_file);
                bail!(
                    "SHA256 mismatch for {}: expected {}, got {}",
                    release.asset_name,
                    expected,
                    downloaded_sha
                );
            }
        }

        let target_dir = base_dir.join(&release.tag);
        if target_dir.exists() {
            std::fs::remove_dir_all(&target_dir)?;
        }
        std::fs::create_dir_all(&target_dir)?;

        extract_archive(&staging_file, &target_dir)?;
        let _ = std::fs::remove_file(&staging_file);

        let manifest_path = self.paths.runtime_manifest_file();
        let mut manifest = RuntimeManifest::load(&manifest_path)?;
        let prev_dir = manifest
            .runtimes
            .get(release.kind.dir_name())
            .map(|r| r.install_dir.clone())
            .filter(|p| p != &target_dir && p.exists());

        let record = InstalledRuntime {
            version: release.tag.clone(),
            install_dir: target_dir,
            previous_dir: prev_dir,
            sha256: Some(downloaded_sha),
            updated_at: Utc::now(),
        };
        manifest
            .runtimes
            .insert(release.kind.dir_name().to_string(), record.clone());
        manifest.last_checked_at = Some(Utc::now());
        manifest.save(&manifest_path)?;

        info!(
            "installed {:?} {} at {}",
            release.kind,
            record.version,
            record.install_dir.display()
        );
        Ok(record)
    }

    pub fn rollback(&self, kind: RuntimeKind) -> Result<Option<PathBuf>> {
        let manifest_path = self.paths.runtime_manifest_file();
        let mut manifest = RuntimeManifest::load(&manifest_path)?;
        let Some(entry) = manifest.runtimes.get_mut(kind.dir_name()) else {
            return Ok(None);
        };
        let Some(prev) = entry.previous_dir.take() else {
            return Ok(None);
        };
        if !prev.exists() {
            return Ok(None);
        }
        entry.install_dir = prev.clone();
        entry.updated_at = Utc::now();
        manifest.save(&manifest_path)?;
        warn!("rolled back {:?} to {}", kind, prev.display());
        Ok(Some(prev))
    }

    async fn fetch_release_json(&self, url: &str) -> Result<GithubRelease> {
        let resp = self
            .http
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .with_context(|| format!("request failed: {url}"))?;
        if !resp.status().is_success() {
            bail!("HTTP {} from {url}", resp.status());
        }
        Ok(resp.json::<GithubRelease>().await?)
    }

    async fn download_with_fallback<F>(
        &self,
        release: &ReleaseAsset,
        cfg: &UpdateConfig,
        dest: &Path,
        on_progress: &mut F,
    ) -> Result<String>
    where
        F: FnMut(DownloadProgress),
    {
        match self
            .stream_download(
                release.kind,
                "github",
                &release.download_url,
                dest,
                on_progress,
            )
            .await
        {
            Ok(sha) => Ok(sha),
            Err(primary_err) => {
                if let Some(proxy) = cfg
                    .mirror_proxy_prefix
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let proxy_url = build_proxy_url(proxy, &release.download_url);
                    warn!(
                        "direct GitHub download failed for {} ({primary_err}); switching to mirror proxy",
                        release.asset_name
                    );
                    self.stream_download(release.kind, "mirror", &proxy_url, dest, on_progress)
                        .await
                        .with_context(|| {
                            format!(
                                "download failed on both GitHub and mirror proxy for {}",
                                release.asset_name
                            )
                        })
                } else {
                    Err(primary_err)
                }
            }
        }
    }

    async fn stream_download<F>(
        &self,
        kind: RuntimeKind,
        source: &str,
        url: &str,
        dest: &Path,
        on_progress: &mut F,
    ) -> Result<String>
    where
        F: FnMut(DownloadProgress),
    {
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .with_context(|| format!("download request failed: {url}"))?;
        if !resp.status().is_success() {
            bail!("HTTP {} downloading {url}", resp.status());
        }
        let total = resp.content_length();
        let mut file = std::fs::File::create(dest)?;
        let mut hasher = Sha256::new();
        let mut downloaded: u64 = 0;

        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            file.write_all(&chunk)?;
            hasher.update(&chunk);
            downloaded += chunk.len() as u64;
            on_progress(DownloadProgress {
                kind,
                source: source.to_string(),
                downloaded_bytes: downloaded,
                total_bytes: total,
            });
        }
        file.flush()?;
        Ok(hex::encode(hasher.finalize()))
    }
}

pub fn build_proxy_url(proxy_prefix: &str, target_url: &str) -> String {
    let trimmed = proxy_prefix.trim_end_matches('/');
    format!("{trimmed}/{target_url}")
}

fn select_platform_asset(kind: RuntimeKind, assets: &[GithubAsset]) -> Option<&GithubAsset> {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;

    match (kind, os, arch) {
        (RuntimeKind::EasyTier, "macos", "aarch64") => assets
            .iter()
            .find(|a| a.name.contains("macos-aarch64") && a.name.ends_with(".zip")),
        (RuntimeKind::EasyTier, "macos", "x86_64") => assets
            .iter()
            .find(|a| a.name.contains("macos-x86_64") && a.name.ends_with(".zip")),
        (RuntimeKind::EasyTier, "windows", "x86_64") => assets
            .iter()
            .find(|a| a.name.contains("windows-x86_64") && a.name.ends_with(".zip")),
        (RuntimeKind::EasyTier, "windows", "aarch64") => assets
            .iter()
            .find(|a| a.name.contains("windows-arm64") && a.name.ends_with(".zip")),

        (RuntimeKind::Moonlight, "macos", _) => assets
            .iter()
            .find(|a| a.name.starts_with("Moonlight-") && a.name.ends_with(".dmg")),
        (RuntimeKind::Moonlight, "windows", "x86_64") => assets
            .iter()
            .find(|a| a.name.contains("Portable-x64") && a.name.ends_with(".zip")),
        (RuntimeKind::Moonlight, "windows", "aarch64") => assets
            .iter()
            .find(|a| a.name.contains("Portable-arm64") && a.name.ends_with(".zip")),

        (RuntimeKind::Sunshine, "macos", "aarch64") => assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case("Sunshine-macOS-arm64.dmg")),
        (RuntimeKind::Sunshine, "macos", "x86_64") => assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case("Sunshine-macOS-x86_64.dmg")),
        (RuntimeKind::Sunshine, "windows", "x86_64") => assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case("Sunshine-Windows-AMD64-lite.zip")),
        (RuntimeKind::Sunshine, "windows", "aarch64") => assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case("Sunshine-Windows-ARM64-lite.zip")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_url_building() {
        assert_eq!(
            build_proxy_url(
                "https://gh-proxy.com/",
                "https://github.com/EasyTier/EasyTier/releases/download/v2.6.4/a.zip"
            ),
            "https://gh-proxy.com/https://github.com/EasyTier/EasyTier/releases/download/v2.6.4/a.zip"
        );
    }
}
