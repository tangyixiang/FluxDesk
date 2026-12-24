use std::env;
use std::path::PathBuf;
use std::process::Command;

const WINDOWS_MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="0.3.4.0" processorArchitecture="amd64" name="io.fluxdesk.FluxDesk" type="win32"/>
  <description>FluxDesk Remote Desktop</description>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity
        type="win32"
        name="Microsoft.Windows.Common-Controls"
        version="6.0.0.0"
        processorArchitecture="*"
        publicKeyToken="6595b64144ccf1df"
        language="*"
      />
    </dependentAssembly>
  </dependency>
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
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/PM</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2, PerMonitor</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </windowsSettings>
  </application>
</assembly>
"#;

const VERSION_INFO_RC: &str = r#"
1 VERSIONINFO
FILEVERSION     0,3,0,0
PRODUCTVERSION  0,3,0,0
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
            VALUE "FileDescription",  "FluxDesk Remote Desktop"
            VALUE "FileVersion",      "0.3.4.0"
            VALUE "InternalName",     "FluxDesk"
            VALUE "OriginalFilename", "fluxdesk-gpui.exe"
            VALUE "ProductName",      "FluxDesk"
            VALUE "ProductVersion",   "0.3.4.0"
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

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let ico_path = manifest_dir.join("../../assets/icons/fluxdesk.ico");
    println!("cargo:rerun-if-changed={}", ico_path.display());
    println!("cargo:rerun-if-changed=build.rs");

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let manifest_path = out_dir.join("fluxdesk.manifest");
    let rc_path = out_dir.join("fluxdesk_resources.rc");
    let res_path = out_dir.join("fluxdesk_resources.res");

    std::fs::write(&manifest_path, WINDOWS_MANIFEST).expect("failed to write fluxdesk.manifest");

    let mut rc_content = String::from("1 24 \"fluxdesk.manifest\"\n");
    if ico_path.exists() {
        let ico_escaped = ico_path
            .canonicalize()
            .unwrap_or(ico_path)
            .to_string_lossy()
            .replace('\\', "/");
        rc_content.push_str(&format!("1 ICON \"{ico_escaped}\"\n"));
    }
    rc_content.push_str(VERSION_INFO_RC);
    std::fs::write(&rc_path, rc_content).expect("failed to write fluxdesk_resources.rc");

    let llvm_rc_candidates = [
        "llvm-rc",
        "/opt/homebrew/opt/llvm/bin/llvm-rc",
        "/usr/local/opt/llvm/bin/llvm-rc",
    ];
    for compiler in llvm_rc_candidates {
        let status = Command::new(compiler)
            .current_dir(&out_dir)
            .arg("/no-preprocess")
            .arg("/FO")
            .arg("fluxdesk_resources.res")
            .arg("fluxdesk_resources.rc")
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
            .arg("fluxdesk_resources.res")
            .arg("fluxdesk_resources.rc")
            .status();
        if matches!(status, Ok(s) if s.success()) && res_path.exists() {
            println!("cargo:rustc-link-arg-bins={}", res_path.display());
            return;
        }
    }

    println!("cargo:warning=No Windows resource compiler (llvm-rc/rc.exe) found; skipped embedding Windows resources");
}
