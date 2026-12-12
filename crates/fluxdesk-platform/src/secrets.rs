use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::paths::FluxDeskPaths;

/// User-private local secret store backed by `<config_dir>/secrets.json`
/// with strict `0600` file permissions on Unix/macOS (avoids macOS Keychain
/// password prompts on ad-hoc/unsigned or multi-binary builds).
#[derive(Debug, Clone)]
pub struct SecretStore {
    file_path: PathBuf,
}

impl Default for SecretStore {
    fn default() -> Self {
        let dir = FluxDeskPaths::discover()
            .map(|p| p.config_dir)
            .unwrap_or_else(|_| std::env::temp_dir().join("fluxdesk"));
        Self::at_path(dir.join("secrets.json"))
    }
}

impl SecretStore {
    pub fn for_paths(paths: &FluxDeskPaths) -> Self {
        Self::at_path(paths.config_dir.join("secrets.json"))
    }

    pub fn at_path(file_path: PathBuf) -> Self {
        Self { file_path }
    }

    pub fn get(&self, key: &str) -> Result<Option<String>> {
        let map = self.load_map()?;
        Ok(map.get(key).cloned())
    }

    pub fn set(&self, key: &str, value: &str) -> Result<()> {
        let mut map = self.load_map()?;
        map.insert(key.to_string(), value.to_string());
        self.save_map(&map)
    }

    pub fn delete(&self, key: &str) -> Result<()> {
        let mut map = self.load_map()?;
        if map.remove(key).is_some() {
            self.save_map(&map)?;
        }
        Ok(())
    }

    fn load_map(&self) -> Result<BTreeMap<String, String>> {
        if !self.file_path.exists() {
            return Ok(BTreeMap::new());
        }
        let raw = std::fs::read_to_string(&self.file_path)
            .with_context(|| format!("failed to read {}", self.file_path.display()))?;
        let map: BTreeMap<String, String> = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse {}", self.file_path.display()))?;
        Ok(map)
    }

    fn save_map(&self, map: &BTreeMap<String, String>) -> Result<()> {
        if let Some(parent) = self.file_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let encoded = serde_json::to_string_pretty(map)?;
        let tmp = self.file_path.with_extension("json.tmp");
        std::fs::write(&tmp, encoded)
            .with_context(|| format!("failed to write {}", tmp.display()))?;
        restrict_file_permissions(&tmp);
        std::fs::rename(&tmp, &self.file_path)
            .with_context(|| format!("failed to persist {}", self.file_path.display()))?;
        restrict_file_permissions(&self.file_path);
        Ok(())
    }
}

fn restrict_file_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_secret_store_roundtrip_and_permissions() {
        let path = std::env::temp_dir().join(format!(
            "fluxdesk-secrets-test-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        let store = SecretStore::at_path(path.clone());
        assert_eq!(store.get("k1").unwrap(), None);

        store.set("k1", "v1").unwrap();
        assert_eq!(store.get("k1").unwrap().as_deref(), Some("v1"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        store.delete("k1").unwrap();
        assert_eq!(store.get("k1").unwrap(), None);
        let _ = std::fs::remove_file(&path);
    }
}
