use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn parse_version_segments(name: &str) -> Option<Vec<u32>> {
    let parts: Vec<u32> = name
        .split('.')
        .map(|part| part.parse::<u32>().ok())
        .collect::<Option<Vec<_>>>()?;
    if parts.is_empty() {
        None
    } else {
        Some(parts)
    }
}

fn find_windows_sdk_rc() -> Vec<PathBuf> {
    let mut results = Vec::new();
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86") => "x86",
        Ok("aarch64") => "arm64",
        _ => "x64",
    };

    if let (Ok(sdk_dir), Ok(sdk_ver)) = (env::var("WindowsSdkDir"), env::var("WindowsSDKVersion")) {
        let ver = sdk_ver.trim_end_matches(['\\', '/']);
        let candidate = PathBuf::from(sdk_dir).join("bin").join(ver).join(arch).join("rc.exe");
        if candidate.is_file() {
            results.push(candidate);
        }
    }

    for env_key in ["ProgramFiles(x86)", "ProgramFiles"] {
        let Ok(base) = env::var(env_key) else {
            continue;
        };
        let kits_bin = PathBuf::from(base).join("Windows Kits").join("10").join("bin");
        let Ok(entries) = std::fs::read_dir(&kits_bin) else {
            continue;
        };

        let mut versioned: Vec<(Vec<u32>, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if let Some(ver) = parse_version_segments(name) {
                let candidate = path.join(arch).join("rc.exe");
                if candidate.is_file() {
                    versioned.push((ver, candidate));
                }
            }
        }
        versioned.sort_by(|a, b| b.0.cmp(&a.0));
        results.extend(versioned.into_iter().map(|(_, p)| p));

        let unversioned = kits_bin.join(arch).join("rc.exe");
        if unversioned.is_file() {
            results.push(unversioned);
        }
    }

    results
}

fn try_compile_rc(
    compiler: &Path,
    is_llvm_rc: bool,
    out_dir: &Path,
    rc_file: &str,
    res_file: &str,
) -> bool {
    let mut cmd = Command::new(compiler);
    cmd.current_dir(out_dir);
    if is_llvm_rc {
        cmd.arg("/no-preprocess").arg("/FO");
    } else {
        cmd.arg("/nologo").arg("/fo");
    }
    cmd.arg(res_file).arg(rc_file);

    let res_path = out_dir.join(res_file);
    matches!(cmd.status(), Ok(s) if s.success()) && res_path.is_file()
}

pub fn compile_windows_resource(out_dir: &Path, rc_file: &str, res_file: &str) {
    println!("cargo:rerun-if-env-changed=RC");
    println!("cargo:rerun-if-env-changed=WindowsSdkDir");
    println!("cargo:rerun-if-env-changed=WindowsSDKVersion");

    let res_path = out_dir.join(res_file);

    if let Ok(explicit_rc) = env::var("RC") {
        let trimmed = explicit_rc.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            let is_llvm = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.to_ascii_lowercase().contains("llvm-rc"))
                .unwrap_or(false);
            if try_compile_rc(&path, is_llvm, out_dir, rc_file, res_file) {
                println!("cargo:rustc-link-arg-bins={}", res_path.display());
                return;
            }
        }
    }

    for compiler in [
        "llvm-rc",
        "/opt/homebrew/opt/llvm/bin/llvm-rc",
        "/usr/local/opt/llvm/bin/llvm-rc",
    ] {
        if try_compile_rc(Path::new(compiler), true, out_dir, rc_file, res_file) {
            println!("cargo:rustc-link-arg-bins={}", res_path.display());
            return;
        }
    }

    for compiler in ["rc.exe", "rc"] {
        if try_compile_rc(Path::new(compiler), false, out_dir, rc_file, res_file) {
            println!("cargo:rustc-link-arg-bins={}", res_path.display());
            return;
        }
    }

    for candidate in find_windows_sdk_rc() {
        if try_compile_rc(&candidate, false, out_dir, rc_file, res_file) {
            println!("cargo:rustc-link-arg-bins={}", res_path.display());
            return;
        }
    }

    panic!(
        "No Windows resource compiler (rc.exe or llvm-rc) found. \
         Install Windows SDK or LLVM, or set the RC environment variable to the path of rc.exe."
    );
}
