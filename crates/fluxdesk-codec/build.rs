use std::env;
use std::path::{Path, PathBuf};

fn resolve_ffmpeg_dir(manifest_dir: &Path) -> Option<PathBuf> {
    if let Some(dir) = env::var_os("FFMPEG_DIR") {
        let path = PathBuf::from(dir);
        if path.exists() {
            return Some(path);
        }
    }
    let workspace_default = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .map(|root| root.join("third_party").join("ffmpeg-lgpl-win64"));
    workspace_default.filter(|p| p.exists())
}

fn main() {
    println!("cargo:rerun-if-changed=csrc/ff_bridge.h");
    println!("cargo:rerun-if-changed=csrc/ff_bridge.c");
    println!("cargo:rerun-if-env-changed=FFMPEG_DIR");
    println!("cargo:rustc-check-cfg=cfg(has_ff_bridge)");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let Some(ffmpeg_dir) = resolve_ffmpeg_dir(&manifest_dir) else {
        if cfg!(windows) {
            panic!(
                "FFMPEG_DIR is not set and third_party/ffmpeg-lgpl-win64 was not found. \
                 Run scripts/windows/build-ffmpeg-lgpl.ps1 or set FFMPEG_DIR to an LGPL FFmpeg Windows SDK."
            );
        }
        println!(
            "cargo:warning=FFMPEG_DIR not set; skipping csrc/ff_bridge.c compilation during cross-check"
        );
        return;
    };

    let include_dir = ffmpeg_dir.join("include");
    let lib_dir = ffmpeg_dir.join("lib");
    let header_probe = include_dir.join("libavcodec").join("avcodec.h");
    if !header_probe.exists() || !lib_dir.exists() {
        panic!(
            "Invalid FFMPEG_DIR ({}): expected include/libavcodec/avcodec.h and lib/",
            ffmpeg_dir.display()
        );
    }

    let mut build = cc::Build::new();
    build
        .file("csrc/ff_bridge.c")
        .include(&include_dir)
        .include("csrc")
        .warnings(true);
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        build.flag("/std:c11");
    } else {
        build.flag("-std=c11");
    }
    build.compile("fluxdesk_ff_bridge");

    println!("cargo:rustc-cfg=has_ff_bridge");
    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=avcodec");
    println!("cargo:rustc-link-lib=avutil");
    println!("cargo:rustc-link-lib=d3d11");
}
