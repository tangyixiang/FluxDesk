# FluxDesk

跨平台双向远程桌面客户端（Windows <-> Windows、Windows <-> macOS），基于纯 Rust GPUI 界面、自研统一 QUIC v2 媒体与控制引擎以及 EasyTier P2P 穿透构建。

## 架构概览

- `crates/fluxdesk-proto`：Ed25519 设备身份与双向 mTLS、Control Protocol v3 二进制信令、多路复用 QUIC 传输（TCP 39800 控制 + UDP 17900 统一流媒体）。
- `crates/fluxdesk-capture` / `crates/fluxdesk-codec`：Windows DXGI Desktop Duplication 与 macOS ScreenCaptureKit 零拷贝采集，NVENC / AMF / QSV / VideoToolbox / OpenH264 / VP9 编解码与 D3D11VA 硬件解码。
- `crates/fluxdesk-media` / `crates/fluxdesk-input` / `crates/fluxdesk-audio`：自适应码率（ABR）、NACK/FEC 恢复、HID 跨端键鼠映射、WASAPI / ScreenCaptureKit 音频与 Opus 编解码。
- `crates/fluxdesk-platform`：凭据管理、显示器与虚拟屏控制、权限与防火墙检查、物理 LAN IP 过滤与子进程托管。
- `crates/fluxdesk-core`：EasyTier 托管、mDNS 局域网发现、动态协商、主机/控制端全链路媒体流水线与剪贴板/文件传输。
- `crates/fluxdesk-cli`：命令行自检与工具。
- `apps/fluxdesk-gpui`：纯 Rust GPUI 桌面端（浅色/深色主题、DirectComposition / Metal 底层零拷贝视频渲染与系统托盘）。

## 快速运行

```bash
# 环境与硬件自检
cargo run -p fluxdesk-cli -- doctor

# 启动 GPUI 桌面端
cargo run -p fluxdesk-gpui
```

## 打包

### macOS (.dmg)

```bash
EASYTIER_DIR=/path/to/easytier-macos-aarch64 bash packaging/macos/bundle.sh
```

### Windows (.zip / Setup.exe)

```powershell
$env:FFMPEG_DIR="D:\code\FluxDesk\third_party\ffmpeg-lgpl-win64"
$env:EASYTIER_DIR="D:\code\FluxDesk\third_party\easytier-windows-x86_64"
powershell -ExecutionPolicy Bypass -File packaging/windows/package.ps1
```

更多环境依赖与编译规范请见 `doc/BUILD_SPEC.md`。
