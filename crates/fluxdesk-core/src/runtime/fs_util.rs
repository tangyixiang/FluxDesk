use std::path::{Path, PathBuf};

/// Recursively locate a binary file by exact file name inside a managed runtime directory.
pub fn find_binary_recursive(root: &Path, file_name: &str) -> Option<PathBuf> {
    if !root.exists() {
        return None;
    }
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && path.file_name().and_then(|s| s.to_str()) == Some(file_name) {
            return Some(path);
        }
        if path.is_dir() {
            if let Some(found) = find_binary_recursive(&path, file_name) {
                return Some(found);
            }
        }
    }
    None
}

/// Check beside the current executable (for sidecar binaries bundled in the app package).
pub fn find_near_executable(sub_dir: &str, bin_name: &str) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let runtime_sub = dir.join("runtime").join(sub_dir);
    for candidate in [dir.join(bin_name), runtime_sub.join(bin_name)] {
        if candidate.exists() {
            return Some(candidate);
        }
    }
    find_binary_recursive(&runtime_sub, bin_name)
}
