# FluxDesk

跨平台双向远程桌面客户端（Windows <-> Windows、Windows <-> macOS），基于纯 Rust GPUI 界面、EasyTier `--no-tun` 无网卡穿透、Sunshine + Moonlight 托管运行时以及 FluxDesk 自有加密控制协议构建。

## 架构概览

- `crates/fluxdesk-proto`：Ed25519 设备身份与自签 TLS 证书、Control Protocol v1 二进制帧、Sunshine 端口槽位规划。
- `crates/fluxdesk-platform`：系统安全凭据存储（macOS Keychain / Windows Credential Manager）、显示器与虚拟屏检测、macOS TCC 权限检测、物理 LAN IP 过滤、Windows Job Object 子进程托管。
- `crates/fluxdesk-core`：EasyTier `--no-tun` 托管与 RPC 遥测/动态转发、mDNS 局域网发现、Sunshine 独立配置与 `/api/pin` 免网页配对、Moonlight CLI 调度、剪贴板同步、分块文件传输、GitHub 主源 + 镜像代理回退下载与每周安全更新回滚。
- `crates/fluxdesk-cli`：命令行自检、运行时下载与无头守护进程工具。
- `apps/fluxdesk-gpui`：纯 Rust GPUI 桌面端与系统托盘。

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

### Windows (.zip)

```powershell
$env:EASYTIER_DIR="C:\path\to\easytier-windows-x86_64"
pwsh -File packaging/windows/package.ps1
```

GitHub Actions 流水线见 `.github/workflows/release.yml`。
