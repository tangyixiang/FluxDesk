use std::path::Path;

use anyhow::{Result, bail};

pub fn extract_archive(archive: &Path, dest: &Path) -> Result<()> {
    let ext = archive
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    match ext.as_str() {
        "zip" => extract_zip(archive, dest),
        "dmg" => extract_dmg(archive, dest),
        other => bail!("unsupported archive extension: .{other}"),
    }
}

fn extract_zip(archive: &Path, dest: &Path) -> Result<()> {
    let file = std::fs::File::open(archive)?;
    let mut zip = zip::ZipArchive::new(file)?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        let Some(rel) = entry.enclosed_name() else {
            continue;
        };
        let out_path = dest.join(rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&out_path)?;
        } else {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut out = std::fs::File::create(&out_path)?;
            std::io::copy(&mut entry, &mut out)?;
            #[cfg(unix)]
            if let Some(mode) = entry.unix_mode() {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&out_path, std::fs::Permissions::from_mode(mode));
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn extract_dmg(archive: &Path, dest: &Path) -> Result<()> {
    use anyhow::Context;
    use std::process::Command;

    let mount_point = dest.join(".dmg-mount");
    std::fs::create_dir_all(&mount_point)?;

    let status = Command::new("hdiutil")
        .args(["attach", "-nobrowse", "-readonly", "-mountpoint"])
        .arg(&mount_point)
        .arg(archive)
        .status()
        .context("failed to run hdiutil attach")?;
    if !status.success() {
        let _ = std::fs::remove_dir_all(&mount_point);
        bail!("hdiutil attach failed for {}", archive.display());
    }

    let copy_res = (|| -> Result<()> {
        let mut copied = 0usize;
        for entry in std::fs::read_dir(&mount_point)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("app") {
                let target_app = dest.join(entry.file_name());
                let cp = Command::new("cp")
                    .args(["-R"])
                    .arg(&path)
                    .arg(&target_app)
                    .status()?;
                if !cp.success() {
                    bail!("failed to copy app bundle from dmg");
                }
                let _ = Command::new("xattr")
                    .args(["-dr", "com.apple.quarantine"])
                    .arg(&target_app)
                    .status();
                copied += 1;
            }
        }
        if copied == 0 {
            bail!("no .app bundle found inside {}", archive.display());
        }
        Ok(())
    })();

    let _ = Command::new("hdiutil")
        .args(["detach", "-force"])
        .arg(&mount_point)
        .status();
    let _ = std::fs::remove_dir_all(&mount_point);
    copy_res
}

#[cfg(not(target_os = "macos"))]
fn extract_dmg(_archive: &Path, _dest: &Path) -> Result<()> {
    bail!(".dmg extraction is only supported on macOS")
}
