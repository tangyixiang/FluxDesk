# FluxDesk

跨平台双向远程桌面客户端（Windows <-> Windows、Windows <-> macOS），基于纯 Rust GPUI 界面、自研双平面传输引擎（TCP mTLS 控制面 + UDP AEAD 媒体面）以及 EasyTier P2P 穿透构建。

## 架构概览

- `crates/fluxdesk-proto`：Ed25519 设备身份与双向 mTLS、Protocol v4 信令、24 字节定长媒体数据包头与键鼠/音频/遥测契约。
- `crates/fluxdesk-platform`：凭据管理、显示器与虚拟屏控制、权限与防火墙检查、物理 LAN IP 过滤与子进程托管。
- `crates/fluxdesk-capture`：Windows DXGI Desktop Duplication / WGC 自适应采集与 macOS ScreenCaptureKit 零拷贝采集及独立光标抓取。
- `crates/fluxdesk-codec`：Windows 原生硬件编码（NVENC / AMF / oneVPL QSV）配合动态链接 LGPL FFmpeg（D3D11VA 硬解 / MediaFoundation / VP9 / 软件解码）与 macOS VideoToolbox 硬编硬解，配合独立子进程真探测与缓存。
- `crates/fluxdesk-media` / `crates/fluxdesk-input` / `crates/fluxdesk-audio`：自适应码率（ABR）、NACK/RS-FEC 恢复、HID 跨端键鼠映射、WASAPI / CoreAudio Process Tap 音频与 Opus 编解码。
- `crates/fluxdesk-core`：双平面传输引擎（`control_tcp` + `media_udp`）、EasyTier 托管、mDNS 局域网发现、动态协商降级与剪贴板/文件传输。
- `crates/fluxdesk-service`：Windows Session 0 SCM 服务与 macOS `launchd` 守护进程管理。
- `crates/fluxdesk-cli`：环境与硬件自检（`doctor`）、无界面宿主（`serve`）、服务管理（`service`）与显示恢复（`restore-displays`）。
- `apps/fluxdesk-gpui`：纯 Rust GPUI 桌面端（浅色/深色主题、DirectComposition / Metal 底层零拷贝视频渲染与系统托盘）。

更多架构细节见 [doc/ARCHITECTURE.md](doc/ARCHITECTURE.md)，编译与依赖说明见 [doc/BUILD.md](doc/BUILD.md)。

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
$env:EASYTIER_DIR="D:\code\FluxDesk\sidecar\easytier"
powershell -ExecutionPolicy Bypass -File packaging/windows/package.ps1
```

## 许可与版权

Copyright (c) 2025-2027 FluxDesk. All rights reserved.

FluxDesk 为闭源商业软件，使用条款见 [LICENSE](LICENSE)。随包分发或使用的第三方开源组件许可与源码获取说明见 [THIRD_PARTY_LICENSES.txt](THIRD_PARTY_LICENSES.txt)。
