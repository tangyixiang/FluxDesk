use std::env;
use std::path::PathBuf;
use std::process::Command;

const CLI_MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="0.1.0.0" processorArchitecture="amd64" name="io.fluxdesk.FluxDeskCLI" type="win32"/>
  <description>FluxDesk CLI</description>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
</assembly>
"#;

const CLI_VERSION_INFO_RC: &str = r#"
1 VERSIONINFO
FILEVERSION     0,1,0,0
PRODUCTVERSION  0,1,0,0
FILEFLAGSMASK   0x3fL
FILEFLAGS       0x0L
FILEOS          0x40004L
FILETYPE        0x1L
FILESUBTYPE     0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "CompanyName",      "FluxDesk"
            VALUE "FileDescription",  "FluxDesk Command Line Utility"
            VALUE "FileVersion",      "0.1.0.0"
            VALUE "InternalName",     "fluxdesk-cli"
            VALUE "OriginalFilename", "fluxdesk-cli.exe"
            VALUE "ProductName",      "FluxDesk"
            VALUE "ProductVersion",   "0.1.0.0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#;

fn main() {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    println!("cargo:rerun-if-changed=build.rs");

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let manifest_path = out_dir.join("fluxdesk_cli.manifest");
    let rc_path = out_dir.join("fluxdesk_cli.rc");
    let res_path = out_dir.join("fluxdesk_cli.res");

    std::fs::write(&manifest_path, CLI_MANIFEST).expect("failed to write fluxdesk_cli.manifest");
    let rc_content = format!("1 24 \"fluxdesk_cli.manifest\"\n{CLI_VERSION_INFO_RC}");
    std::fs::write(&rc_path, rc_content).expect("failed to write fluxdesk_cli.rc");

    for compiler in [
        "llvm-rc",
        "/opt/homebrew/opt/llvm/bin/llvm-rc",
        "/usr/local/opt/llvm/bin/llvm-rc",
    ] {
        let status = Command::new(compiler)
            .current_dir(&out_dir)
            .arg("/no-preprocess")
            .arg("/FO")
            .arg("fluxdesk_cli.res")
            .arg("fluxdesk_cli.rc")
            .status();
        if matches!(status, Ok(s) if s.success()) && res_path.exists() {
            println!("cargo:rustc-link-arg-bins={}", res_path.display());
            return;
        }
    }

    for compiler in ["rc.exe", "rc"] {
        let status = Command::new(compiler)
            .current_dir(&out_dir)
            .arg("/fo")
            .arg("fluxdesk_cli.res")
            .arg("fluxdesk_cli.rc")
            .status();
        if matches!(status, Ok(s) if s.success()) && res_path.exists() {
            println!("cargo:rustc-link-arg-bins={}", res_path.display());
            return;
        }
    }
}
