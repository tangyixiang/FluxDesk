# FluxDesk 编译规范与双平台依赖版本说明

本文档约束 FluxDesk 在 Windows 与 macOS 下的统一构建流程、工具链规范、第三方依赖版本及许可证合规边界。

---

## 1. 公共构建规范

### 1.1 Rust 工具链

- **Rust 通道**：`stable`（仓库未固定 `rust-toolchain.toml`，CI 流水线使用 `dtolnay/rust-toolchain@stable`）。
- **Workspace 规范**：[Cargo.toml](../Cargo.toml) 使用 `edition = "2024"`、`resolver = "2"`，包含 11 个工作区 Crate；GUI 依赖仓内补丁 `patches/gpui`（`gpui 0.2.2`）。
- **当前已验证编译器基线**：`rustc 1.98.1` / `cargo 1.98.1`。

### 1.2 许可证与二进制边界

- **静态 Rust 依赖审计**：根目录 [deny.toml](../deny.toml) 禁止 GPL / AGPL 传递依赖，CI 通过 [deny.yml](../.github/workflows/deny.yml) 执行 `cargo deny check licenses bans sources`。
- **FFmpeg 边界（仅 Windows）**：严格使用 **LGPL-2.1+** 动态链接配置构建，严禁启用 `--enable-gpl` 或 `--enable-nonfree`，运行期必须动态加载 `avcodec-*.dll`、`avutil-*.dll` 等共享库。
- **EasyTier Sidecar（双平台）**：独立子进程边界运行（`v2.6.4`），打包脚本会在未指定 `EASYTIER_DIR` 且无本地缓存时自动从 GitHub Release 下载对应平台归档。

---

## 2. Windows 编译规范（`x86_64-pc-windows-msvc`）

### 2.1 系统环境与基础工具链版本

| 组件 | 要求 / 已验证版本 | 说明 |
| --- | --- | --- |
| 目标架构 | Windows x64（`x86_64-pc-windows-msvc`） | 安装包与 FFmpeg 构建脚本仅面向 64 位 Windows |
| Visual Studio / MSVC | Visual Studio 2022 Build Tools（MSVC `19.44.35229`） | 须通过 `vcvars64.bat` 或 `x64 Native Tools` 环境调用 |
| Windows SDK | `10.0.26100.0`（与 `windows 0.61.3` 匹配） | 提供 D3D11、DXGI、DirectComposition、WGC、WASAPI、SCM API |
| CMake | `3.31.6-msvc6`（随 VS Build Tools 提供） | 供 C/C++ 构建脚本（如未预设静态库时的 `audiopus_sys` 等）使用 |
| 包管理器 | `vcpkg`（已验证版本 `2026-11-30`） | 安装于 `C:\vcpkg` 或通过 `VCPKG_INSTALLATION_ROOT` 指定 |
| POSIX 构建宿主 | MSYS2（`C:\msys64`） | 用于执行 FFmpeg `./configure` 与并行 `make` |
| MSYS2 构建工具 | `make 4.4.1`、`pkgconf 3.0.3#1`（`pkg-config 3.0.11`）、`diffutils`、`nasm 3.02` | [build-ffmpeg-lgpl.ps1](../scripts/windows/build-ffmpeg-lgpl.ps1) 在缺失时通过 `pacman` 自动安装 |
| 安装包打包器 | NSIS `v3.13`（`makensis.exe`） | 打包脚本用于生成 `FluxDesk-Setup-x64.exe`，缺失时仅跳过安装程序输出便携 Zip |

### 2.2 FFmpeg 与编解码依赖版本

Windows 端通过 [crates/fluxdesk-codec/csrc/ff_bridge.c](../crates/fluxdesk-codec/csrc/ff_bridge.c) 对接 FFmpeg，构建与运行均依赖以下版本：

| 依赖项 | 版本 / Triplet | 作用与产物 |
| --- | --- | --- |
| FFmpeg（上游源码） | **`8.1.4`**（SHA256: `8155BDAF6640BFCEC206D543A152832D1737A225EB64EDF7D9E4F912F0F04BAC`） | 精简 LGPL 动态库：仅构建 `avcodec`（`avcodec-62.dll`）与 `avutil`（`avutil-60.dll`）；原生支持 AMF `forced_idr` |
| `amd-amf` | `1.5.3#1`（`x64-windows`） | AMD AMF 硬件编码头文件（`h264_amf` / `hevc_amf`） |
| `nv-codec-headers` | `n11.1.5.3`（源码构建自 GitHub tag） | NVIDIA NVENC 头文件（兼容老款驱动；运行期按需动态加载 `nvcuda.dll`） |
| `libvpl` | `2.17.0#1`（`x64-windows`） | Intel oneVPL 调度库，随包携带 `libvpl.dll` |
| `libvpx` | `1.17.0`（`x64-windows`） | VP9 软件编解码器（以静态库编入 `avcodec-62.dll`） |
| `openh264` | `2.7.0`（`x64-windows`） | H.264 软件编码回退，随包携带 `openh264-8.dll` |
| `opus` | `opus:x64-windows-static`（CI 使用，供 `audiopus_sys v0.1.8`） | CI 设置 `LIBOPUS_LIB_DIR` 与 `LIBOPUS_STATIC=1`；本地未设时由 `audiopus_sys` 借助 VS CMake 编译 |
| EasyTier Runtime | `v2.6.4`（`easytier-windows-x86_64`） | 随包打入 `runtime\easytier\`（`easytier-core.exe`、`easytier-cli.exe`、`Packet.dll` 等） |

FFmpeg `8.1.4` 裁剪规格由 [build-ffmpeg-lgpl.ps1](../scripts/windows/build-ffmpeg-lgpl.ps1) 固定，输出至 `third_party\ffmpeg-lgpl-win64`：
- 全局开关：`--toolchain=msvc --arch=x86_64 --enable-shared --disable-static --disable-programs --disable-doc --disable-everything --disable-network --disable-avdevice --disable-avformat --disable-avfilter --disable-swresample --disable-swscale`。
- 启用编码器：`h264_nvenc,hevc_nvenc,h264_amf,hevc_amf,h264_qsv,hevc_qsv,h264_mf,hevc_mf,libopenh264,libvpx_vp9`。
- 启用解码器与硬解：`h264,hevc,vp9,libvpx_vp9` 及 `h264_d3d11va,h264_d3d11va2,hevc_d3d11va,hevc_d3d11va2`。

### 2.3 Windows 环境关键注意事项

1. **`PATH` 与 `vcvars64.bat` 执行顺序**：在 `cmd /c` 中必须先将 `third_party\ffmpeg-lgpl-win64\bin` 加入 `PATH`，再调用 `vcvars64.bat`（否则命令行解析期展开 `%PATH%` 会丢弃 `vcvars64.bat` 写入的编译器路径）。
2. **`VCPKG_ROOT` 冲突隔离**：`vcvars64.bat` 会把 `VCPKG_ROOT` 指向 Visual Studio 内置空目录；构建脚本已显式传 `--vcpkg-root`，手动执行 `vcpkg` 时也需清空 `VCPKG_ROOT` 或显式指定 `--vcpkg-root=C:\vcpkg`。
3. **中文 Windows MSVC 适配**：FFmpeg `8.1.4` 上游 `configure` 默认用 `grep -q ^Microsoft` 识别 MSVC，在中文版 Visual Studio 输出“用于 x64 的 Microsoft ...”且缺失英文语言包时会探测失败，且 `CC_IDENT` 含非 ASCII 字符会导致 `rc.exe` 报错；[build-ffmpeg-lgpl.ps1](../scripts/windows/build-ffmpeg-lgpl.ps1) 已在配置阶段自动适配这两项环境问题，不修改任何编解码器 C 源码。
4. **CRT 一致性**：`vcpkg` 的 `x64-windows` triplet 使用 `/MD` 动态 CRT，FFmpeg `--extra-cflags` 必须包含 `-MD`。
5. **MSYS2 `pkg-config` 隔离**：若系统 `PATH` 中存在 Strawberry Perl 自带的 `pkg-config`，其不支持多区间版本约束查询（`ffnvcodec >= 11.1.5.3 ffnvcodec < 12.0`）；[build-ffmpeg-lgpl.ps1](../scripts/windows/build-ffmpeg-lgpl.ps1) 会显式检测并传入 MSYS2 的 `/usr/bin/pkg-config`（或 `/mingw64/bin/pkg-config`）。
6. **跨版本重建**：SDK 目录内通过 `.ffmpeg-version` 记录当前构建版本（如 `8.1.4-nv11.1.5.3-mf`），仅在 `lib\avcodec.lib` 存在且版本一致时跳过重建；升级版本号时脚本会自动清理旧 `bin`/`include`/`lib`/`share` 目录。

### 2.4 Windows 标准构建与验证命令

在仓库根目录执行（需确保可访问外网下载依赖，必要时预先配置 `HTTP_PROXY` / `HTTPS_PROXY`）：

```cmd
:: 1. 构建 LGPL FFmpeg 8.1.4 SDK（需 MSVC 与 vcpkg 环境）
cmd /c "call ""C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"" && set ""VCPKG_ROOT="" && powershell -ExecutionPolicy Bypass -File scripts\windows\build-ffmpeg-lgpl.ps1"

:: 2. 运行全工作区测试与硬件编解码契约检查
cmd /c "set ""PATH=%CD%\third_party\ffmpeg-lgpl-win64\bin;%PATH%"" && set ""FFMPEG_DIR=%CD%\third_party\ffmpeg-lgpl-win64"" && call ""C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"" >nul && cargo test --workspace && cargo run -p fluxdesk-codec --example media_cli -- probe --no-cache && cargo run -p fluxdesk-codec --example media_cli -- test-idr --all-encoders && cargo run -p fluxdesk-codec --example media_cli -- test-res --all-encoders && cargo run -p fluxdesk-codec --example media_cli -- loopback --pattern colorbars && cargo run -p fluxdesk-codec --example media_cli -- stress-recreate --iterations 30"

:: 3. 编译 Release 产物并生成便携 Zip 与 NSIS 安装包
cmd /c "set ""PATH=%CD%\third_party\ffmpeg-lgpl-win64\bin;%PATH%"" && set ""FFMPEG_DIR=%CD%\third_party\ffmpeg-lgpl-win64"" && call ""C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"" >nul && powershell -ExecutionPolicy Bypass -File packaging\windows\package.ps1"
```

最终打包产物位于 `dist\windows\`：
- `dist\windows\FluxDesk\`（含主程序、`avcodec-62.dll`、`avutil-60.dll`、`openh264-8.dll`、`libvpl.dll` 及 `runtime\easytier\`）
- `dist\windows\FluxDesk-Windows-x64.zip`
- `dist\windows\FluxDesk-Setup-x64.exe`

---

## 3. macOS 编译规范（`aarch64-apple-darwin` / Apple Silicon）

### 3.1 系统环境与依赖版本

macOS 端的桌面采集、硬件编解码与渲染完全基于 Apple 系统原生框架（见 [crates/fluxdesk-codec/build.rs](../crates/fluxdesk-codec/build.rs) 第 24–27 行：`target_os != "windows"` 时直接跳过 FFmpeg 与 `ff_bridge.c` 编译），**不依赖也不随包携带 FFmpeg**。

| 组件 / 依赖 | 要求 / 来源 | 说明 |
| --- | --- | --- |
| 目标系统与最低版本 | macOS `12.3` 及以上（`LSMinimumSystemVersion = 12.3`，见 [Info.plist](../packaging/macos/Info.plist)） | CI 发布环境在 [release.yml](../.github/workflows/release.yml) 中使用 `macos-15`（`arm64`） |
| 编译器与打包工具链 | Xcode Command Line Tools | 提供 Apple `clang`、`codesign`、`hdiutil`、`xcrun notarytool`、`xcrun stapler` |
| 视频与图形框架 | 系统内置 `ScreenCaptureKit`、`VideoToolbox`、`CoreVideo`、`Metal` / `CAMetalLayer` | Rust 侧通过 `objc2 0.6`、`objc2-foundation 0.3`、`block2 0.6` 调用（[vt.rs](../crates/fluxdesk-codec/src/macos/vt.rs)） |
| `opus`（`audiopus_sys v0.1.8`） | Homebrew：`brew install opus`（`stable` 公式） | CI 通过 `LIBOPUS_LIB_DIR=$(brew --prefix opus)/lib` 与 `LIBOPUS_STATIC=1` 静态链接 |
| EasyTier Runtime | `v2.6.4`（`easytier-macos-aarch64-v2.6.4.zip`；Intel Mac 对应 `x86_64`） | [bundle.sh](../packaging/macos/bundle.sh) 按 `uname -m` 自动匹配，含 `easytier-core` 与 `easytier-cli` |

### 3.2 macOS 签名与公证环境变量（可选）

- `DEVELOPER_ID_APPLICATION`：设置 Apple 签名证书名称（如 `"Developer ID Application: ..."`）时，[bundle.sh](../packaging/macos/bundle.sh) 会按“由内到外”顺序对 `easytier-core`、`easytier-cli`、`fluxdesk-cli` 与 `.app`（配合 [entitlements.plist](../packaging/macos/entitlements.plist)）执行 Hardened Runtime 签名。
- 未设置 `DEVELOPER_ID_APPLICATION` 时，脚本自动回退到 `codesign --force --deep --sign -`（ad-hoc 签名，注意每次重编后屏幕录制/辅助功能等 TCC 授权会重置）。
- `APPLE_NOTARY_PROFILE`：配合 `DEVELOPER_ID_APPLICATION` 与 `xcrun notarytool store-credentials` 配置的钥匙串凭据名称使用，可自动完成 `.dmg` 的公证提交与票据装订（staple）。

### 3.3 macOS 标准构建与打包命令

```bash
# 1. 安装音频静态依赖（建议配置环境变量启用静态链接）
brew install opus
export LIBOPUS_LIB_DIR="$(brew --prefix opus)/lib"
export LIBOPUS_STATIC=1

# 2. 运行工作区编译与单元测试
cargo test --workspace

# 3. 打包 FluxDesk.app 与 FluxDesk-macOS-$(uname -m).dmg
# 如已预先下载 EasyTier，可传入：EASYTIER_DIR=/path/to/easytier-macos-aarch64
bash packaging/macos/bundle.sh
```

最终打包产物位于 `dist/macos/`：
- `dist/macos/FluxDesk.app`
- `dist/macos/FluxDesk-macOS-$(uname -m).dmg`
