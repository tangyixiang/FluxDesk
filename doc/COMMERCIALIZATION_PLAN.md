# FluxDesk 商业化合规审计与改造计划

- **目标分支**：`feat/commercial-compliance`（基于 `master` `329eb1d`）
- **审计基准**：仓库当前依赖清单、Windows / macOS 打包脚本、安全鉴权与安装器配置
- **说明**：本文档汇总商业化前的开源协议/专利风险评估、全仓库安全与工程审计结果，以及分阶段改造实施计划。本文档属于工程与合规技术分析，正式商业发售与企业级签单前建议由专业知识产权律师做最终确认。

---

## 一、核心结论

现有代码结构与依赖链**不会一票否决商业化**。三家 GPU 原生编码适配（B1 AMD AMF、B2 NVIDIA NVENC、B3 Intel oneVPL/QSV）以及 Rust crate 依赖链本身均为商业友好协议；但在闭源收费、规模分发或企业采购前，存在 **4 个核心合规点**与 **7 个经仓库实查确认的具体风险项**（主要集中在非 Rust 二进制依赖、视频编解码专利、安全鉴权边界、Windows 本地权限边界及 MIT 自身定位），需按计划集中清理。

---

## 二、依赖与协议分级审计

### 1. 低风险：可直接闭源商业化（保留版权声明即可）

- **B1 / B2 / B3 原生硬件编码适配**：
  - [vendor/AMF/LICENSE.txt](../crates/fluxdesk-codec/csrc/vendor/AMF/LICENSE.txt)、[vendor/NVENC/LICENSE.txt](../crates/fluxdesk-codec/csrc/vendor/NVENC/LICENSE.txt)、[vendor/oneVPL/LICENSE.txt](../crates/fluxdesk-codec/csrc/vendor/oneVPL/LICENSE.txt) 全部为 **MIT 协议**，运行时动态加载本机显卡驱动 DLL，无开源传染性。
- **Rust 生态依赖**（[Cargo.toml](../Cargo.toml)、[deny.toml](../deny.toml)、[deny.yml](../.github/workflows/deny.yml)）：
  - CI 已拦截 GPL / AGPL crate，允许列表均为商业友好协议（MIT / Apache-2.0 / BSD / ISC / Zlib / MPL-2.0）。其中 `MPL-2.0` 为**文件级弱传染**，不修改第三方源码文件即不影响主程序闭源。
- **UI 框架 GPUI**：
  - [patches/gpui/Cargo.toml](../patches/gpui/Cargo.toml#L30) 为 **Apache-2.0**。保留原版权/NOTICE 并注明对 `patches/gpui` 做过修改即可，不要求主程序开源。
- **其他基础音视频库**：`libopus`（BSD-3-Clause）、`libvpx`（BSD-3-Clause）、`libvpl`（MIT）。

### 2. 中风险：允许闭源商业化，但必须履行 LGPL / 二进制条款

- **FFmpeg LGPL-2.1（Windows 端 `avcodec-*.dll` / `avutil-*.dll`）**：
  - [build-ffmpeg-lgpl.ps1](../scripts/windows/build-ffmpeg-lgpl.ps1#L162) 已采用动态库（`--enable-shared --disable-static`）且未启用 `--enable-gpl` / `--enable-nonfree`。
  - 商业化若保留 FFmpeg，必须继续动态链接、随包附带 LGPL-2.1 文本与对应版本源码/构建说明，且**允许用户自行替换 DLL**。
- **EasyTier Sidecar（`easytier-core` / `easytier-cli`）与 `WinDivert64.sys`（LGPL-3.0）**：
  - EasyTier `v2.6.4` 官方 `LICENSE` 为 **LGPL-3.0**（[package.ps1](../packaging/windows/package.ps1#L86)、[bundle.sh](../packaging/macos/bundle.sh#L95)）。
  - 采用**独立进程 Sidecar** 调用、未静态链接进 FluxDesk 主程序，**不会传染 FluxDesk 开源**；但必须随包附带 LGPL-3.0 声明与对应版本源码获取方式，且不限制用户替换 sidecar（若修改了 EasyTier 源码则须公开修改部分）。
- **`wintun.dll`**：
  - 源码为 GPL-2.0，但 WireGuard 官方预编译签名版附带允许商业软件捆绑的 Prebuilt Binary License（前提：原样分发官方签名二进制、不修改、仅经官方 API 调用、不单独转售并保留声明）。由于 FluxDesk 运行 EasyTier 始终使用 `--no-tun`，实际上无需分发该文件。

### 3. 高风险：商业化前必须解决的 2 个硬坑

1. **Windows 随包分发的 `Packet.dll`（[package.ps1](../packaging/windows/package.ps1#L86)）**：
   - 核验 EasyTier `v2.6.4` 内 `Packet.dll` PE 元数据：`CompanyName = Insecure.Com LLC.`、`ProductName = Npcap`、`Nmap Software LLC`。
   - Npcap 免费版**严禁商业软件随包再分发**（需高价 OEM 授权），直接构成版权侵权风险。
2. **H.264 / HEVC 标准专利费（独立于开源代码协议）**：
   - [vendor/AMF/LICENSE.txt](../crates/fluxdesk-codec/csrc/vendor/AMF/LICENSE.txt#L1-L7) 明确声明 MIT 授权**不包含 H.264 / HEVC 专利许可**。
   - 仅调用操作系统/显卡硬件编解码器（macOS VideoToolbox、Windows NVENC / AMF / QSV / MediaFoundation）通常由 OS 或硬件厂商承担设备端授权，风险较低；但 [build-ffmpeg-lgpl.ps1](../scripts/windows/build-ffmpeg-lgpl.ps1#L46) 中通过 vcpkg **自行从源码编译的 `openh264.dll`** 不享受 Cisco 官方预编译二进制的免费专利兜底，且 FFmpeg 内置 H.264 / HEVC 软解在商业放量分发时可能涉及 Via LA / Access Advance 专利池。

### 4. FluxDesk 自身标为 `MIT` 的影响

- 当前 [Cargo.toml](../Cargo.toml#L19) 声明 `license = "MIT"`：
  - **历史已公开发布的版本**：MIT 不可撤销，任何人均可合法将其用于商用或闭源二次包装。
  - **后续新版本**：只要全部代码版权归项目所有者所有（不存在未签 CLA 的外部贡献者），可随时将仓库转为私有、将新版本切换为闭源商业许可或 Open Core（开源基础版 + 闭源商业版）。

### 5. 商业化前 4 条核心原则

1. **尽早明确开源/闭源边界**：计划闭源商业化时将仓库设为私有，移除 [Cargo.toml](../Cargo.toml#L19) 中对外公开承诺的 `MIT` 声明。
2. **补齐 `THIRD_PARTY_LICENSES.txt`**：在安装包与“关于”界面完整列出 MIT / Apache-2.0 / BSD / MPL-2.0 版权声明、GPUI 修改说明，以及 EasyTier（LGPL-3.0）等组件协议文本与对应版本源码链接。
3. **清理两大二进制/专利隐患**：彻底移除 Npcap `Packet.dll`（及 `--no-tun` 不使用的 `wintun.dll` / `WinDivert64.sys`），移除自编译 `openh264.dll`。
4. **全原生零 FFmpeg 路线**：macOS 端已是零 FFmpeg；Windows 端在 B1/B2/B3 齐备后，将解码与兜底编码切到原生 MediaFoundation D3D11，即可实现双端默认零 FFmpeg。长期若组网层替换为自研或纯 MIT/Apache 协议实现，则可彻底脱离所有 LGPL 组件约束。

---

## 三、全仓库商业化风险深度审计（7 项清单）

| 级别 | 风险项 | 仓库实查依据 | 商业化影响 |
| --- | --- | --- | --- |
| **P0 法律红线** | **1. `Packet.dll` 实锤为 Npcap 专有二进制** | EasyTier `v2.6.4` 内 `Packet.dll` PE 签名：`CompanyName = Insecure.Com LLC.`、`ProductName = Npcap`、`Nmap Software LLC`；[package.ps1](../packaging/windows/package.ps1#L80-L92) 直接随包分发，且同时捆绑了 `--no-tun` 不使用的 `wintun.dll` / `WinDivert64.sys`。 | Npcap 免费版严禁商业软件随包再分发（需 OEM 授权），直接构成版权侵权。 |
| **P0 专利/LGPL** | **2. 自编译 `openh264.dll` 专利敞口 + FFmpeg LGPL-2.1 捆绑** | [build-ffmpeg-lgpl.ps1](../scripts/windows/build-ffmpeg-lgpl.ps1#L46-L171) 通过 vcpkg 源码自编译 `openh264.dll`（无 Cisco 免费专利兜底），且 Windows 端仍为 `FfmpegD3d11va` / `FfmpegSw` / `FfmpegMf` 打包 `avcodec-*.dll` / `avutil-*.dll`。 | 商业收费放量面临 H.264/HEVC 软编软解专利敞口，同时承担 FFmpeg LGPL-2.1 分发义务与 20~30 MB 安装包体积负担。 |
| **P0 高危安全** | **3. 局域网免密无条件接管（无授权门禁）** | [control_tcp.rs](../crates/fluxdesk-core/src/mux/control_tcp.rs#L204-L212) 对所有私有局域网 IP（`10.x` / `172.16.x` / `192.168.x`）直接放行 `secret_ok = true`，且 [service.rs](../crates/fluxdesk-core/src/service.rs#L733-L1140) 缺少白名单、访问口令或弹窗确认。 | 同公司内网、酒店或咖啡厅 Wi-Fi 下任意同网段主机均可直接控制桌面、写入文件或远程关机，属于阻断级安全漏洞。 |
| **P0 高危安全** | **4. Windows 本地提权与明文密钥暴露** | [installer.nsi](../packaging/windows/installer.nsi#L99) 赋予 `BUILTIN\Users` 对 `%ProgramData%\FluxDesk` 的修改权限（`M`）；[config.rs](../crates/fluxdesk-core/src/config.rs#L40-L236) 明文保存 `network_secret` 且允许 `overrides.easytier_core` 指向任意可执行路径。 | 同机低权限用户可篡改 `config.toml` 的 `easytier_core` 路径劫持 `LocalSystem` 权限的 `FluxDeskHostWorker` 执行任意程序，并窃取私钥与组网密钥。 |
| **P1 协议合规** | **5. 自身仍标 `MIT` 且缺少第三方合规文件** | [Cargo.toml](../Cargo.toml#L19) 仍写 `license = "MIT"`；缺失 `THIRD_PARTY_LICENSES.txt`、GPUI（Apache-2.0）修改说明、EasyTier（LGPL-3.0）源码链接；[settings.rs](../apps/fluxdesk-gpui/src/views/settings.rs) 无开源许可查看入口。 | 外部法律审计不通过；EasyTier LGPL-3.0 未履行声明与源码提供义务。 |
| **P1 运营依赖** | **6. 硬编码第三方免费公网节点与 STUN** | [config.rs](../crates/fluxdesk-core/src/config.rs#L8-L11) 硬编码 `public.easytier.top:11010`，[network.rs](../apps/fluxdesk-gpui/src/views/network.rs#L115) 界面示例也指向第三方公益节点。 | 商业产品依赖无 SLA 保障的第三方公益节点，存在断服、限速与元数据外泄风险。 |
| **P2 发布工程** | **7. 缺少签名钩子、安装包元数据与文件传输保护** | [installer.nsi](../packaging/windows/installer.nsi) 缺 `Publisher` / `DisplayIcon` / 许可协议页；[package.ps1](../packaging/windows/package.ps1) 无 `signtool` 代码签名钩子；[apps/fluxdesk-gpui/build.rs](../apps/fluxdesk-gpui/build.rs) 与 [Info.plist](../packaging/macos/Info.plist) 缺版权字段；[control_tcp.rs](../crates/fluxdesk-core/src/mux/control_tcp.rs#L483-L497) 接收同名文件静默覆盖且缺大小校验。 | Windows SmartScreen 拦截未签名安装包；[ipc.rs](../crates/fluxdesk-service/src/ipc.rs#L118) 已有 Authenticode 严格校验逻辑但尚未配合签名启用。 |

---

## 四、商业化分阶段改造计划

### Phase 1：消除协议/专利红线 + Windows 原生 MediaFoundation 编解码

1. **Windows 原生 MediaFoundation D3D11 零拷贝解码器（`NativeMfDecoder`）**
   - 新增 `crates/fluxdesk-codec/csrc/mf_bridge.h`、`mf_bridge.c` 与 `crates/fluxdesk-codec/src/windows/native_mf_decoder.rs`（仅链接 Windows 系统库 `mfplat` / `mfuuid` / `mf` / `d3d11`，零第三方依赖）。
   - 核心链路：
     - 启动 `MFStartup` + 创建 `IMFDXGIDeviceManager` 绑定 D3D11 设备（`ID3D11Multithread` 保护）；
     - 通过 `MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER)` 枚举并优先启用硬件加速 H.264 / HEVC MFT（开启 `CODECAPI_AVLowLatencyMode = TRUE` 与 `MF_SA_D3D11_AWARE`），处理 `MFT_MESSAGE_COMMAND_FLUSH` 与 `MF_E_TRANSFORM_STREAM_CHANGE` 动态分辨率/VUI 变更；
     - 输出 `IMFDXGIBuffer::GetResource(IID_ID3D11Texture2D)` + `GetSubresourceIndex` 直接封装为现有 `DecodedVideoFrame::D3D11(D3D11DecodedFrame)`（附 COM keepalive），**零改动 [video_renderer.rs](../apps/fluxdesk-gpui/src/stream/video_renderer.rs)**；
     - 无硬解时自动回落 Windows 系统自带软件 MFT 输出 `CpuNv12`。
   - **兼容性说明**：Win10/11 全系自带 H.264 硬/软解 MFT；HEVC 硬解依赖系统预装的设备商 HEVC 扩展，缺失时 `probe.rs` 自动探测到 HEVC 不可用并无缝协商 H.264 原生硬解，不会黑屏或崩溃。

2. **Windows 原生 MediaFoundation 编码兜底（`NativeMfEncoder`）+ 剥离 FFmpeg / OpenH264 强依赖**
   - 在 `mf_bridge.c` / `native_mf_encoder.rs` 补充原生 MF 硬件/系统编码器，承接无 AMD / NVIDIA / Intel 专用路径时的 `FfmpegMf` 角色。
   - Windows 端对齐 macOS 端实现**默认零 FFmpeg 构建**（四层全原生编码 `NativeNvenc` / `NativeAmf` / `NativeQsv` / `NativeMf` + 原生 `NativeMfDecoder` 解码）：
     - [build.rs](../crates/fluxdesk-codec/build.rs)、[package.ps1](../packaging/windows/package.ps1)、[release.yml](../.github/workflows/release.yml) 默认不再要求 `FFMPEG_DIR`，安装包彻底移除 `avcodec-*.dll`、`avutil-*.dll`、`openh264*.dll`、`vpx*.dll`（按需为 Intel B3 保留轻量 MIT `libvpl.dll`）。
     - `ff_bridge.c` 改为可选 Cargo feature（`ffmpeg-fallback`，默认关闭），既清零默认包中的 LGPL FFmpeg 与自编译 OpenH264 专利敞口，又保留可回溯能力。

3. **彻底移除 Npcap `Packet.dll` 及无用驱动 `wintun.dll` / `WinDivert64.sys`**
   - 从 [package.ps1](../packaging/windows/package.ps1) 删除 `wintun.dll`、`WinDivert64.sys`（`--no-tun` 模式完全不加载它们）。
   - 针对 `easytier-core.exe` PE 导入表强依赖 `Packet.dll` 的问题：编写约 60 行纯 C11 自研零依赖 stub `Packet.dll`（导出 `Packet.lib` 所需符号，安全返回空列表/失败，因 `--no-tun` 不使用 FakeTCP / L2 抓包），随 Windows 构建编译并替换 Npcap `Packet.dll`，彻底消除 Npcap 版权风险。

### Phase 2：高危安全加固

4. **访问鉴权与受信任设备门禁**
   - 在 [config.rs](../crates/fluxdesk-core/src/config.rs) 新增受控端访问策略：`access_password_hash`（加盐 SHA-256 哈希，不存明文）、`trusted_device_ids`（基于已验签 Ed25519 `device_id` 的白名单）、`require_auth_on_lan`（默认开启）。
   - 在 [control_tcp.rs](../crates/fluxdesk-core/src/mux/control_tcp.rs) 关闭私有局域网无条件免密放行，增加握手失败限频（单 IP 连续失败退避），并在 [service.rs](../crates/fluxdesk-core/src/service.rs) 校验白名单或访问口令后再放行 `StreamRequest` / `FileOffer` / `PowerAction`。

5. **封堵 Windows 本地提权链与文件覆盖风险**
   - 发行构建默认禁止从配置文件读取 `BinaryOverrides` 外部路径（或仅允许与当前 exe 位于同一受保护安装目录且通过 Authenticode 校验的二进制）。
   - 收紧 [installer.nsi](../packaging/windows/installer.nsi) `%ProgramData%\FluxDesk\config` 目录权限，防止普通用户篡改服务配置与读取密钥（同时保持 `data\transfers` / `data\logs` 的正常交互权限）。
   - [control_tcp.rs](../crates/fluxdesk-core/src/mux/control_tcp.rs) 文件接收增加防静默覆盖（重名自动追加序号）与 `total_bytes` 合理性校验。

### Phase 3：商业许可、合规文件与发布工程完善

6. **协议与第三方合规文件**
   - 将 [Cargo.toml](../Cargo.toml) 从 `license = "MIT"` 调整为 `publish = false` + 专有商业许可声明（同步更新 [README.md](../README.md)）。
   - 新增 `THIRD_PARTY_LICENSES.txt`（覆盖所有 Rust 依赖、GPUI Apache-2.0 修改说明、AMF / NVENC / oneVPL MIT、libopus BSD-3-Clause、EasyTier LGPL-3.0 协议全文及 `v2.6.4` 源码获取地址），由 [package.ps1](../packaging/windows/package.ps1) / [bundle.sh](../packaging/macos/bundle.sh) / [installer.nsi](../packaging/windows/installer.nsi) 随包分发，并在 [settings.rs](../apps/fluxdesk-gpui/src/views/settings.rs) 提供查看入口。

7. **发布工程与去第三方基础设施硬编码**
   - 补全 [installer.nsi](../packaging/windows/installer.nsi)（`Publisher`、`DisplayIcon`、`URLInfoAbout`、许可协议页）、[apps/fluxdesk-gpui/build.rs](../apps/fluxdesk-gpui/build.rs) 与 [Info.plist](../packaging/macos/Info.plist) 版权字段；在 [package.ps1](../packaging/windows/package.ps1) 增加可选 `SIGNTOOL` 环境变量签名钩子（对 `fluxdesk-gpui.exe`、`fluxdesk-cli.exe` 及安装包签名）。
   - 将 [config.rs](../crates/fluxdesk-core/src/config.rs) / [network.rs](../apps/fluxdesk-gpui/src/views/network.rs) 中第三方公益节点 `public.easytier.top` 抽离为环境变量/配置项，不再硬编码第三方公网节点。

---

## 五、启动实施前的 2 个待决策项

1. **FFmpeg 去留策略**：
   - **选项 A（推荐）**：Windows 切换为全原生编解码（NVENC / AMF / QSV / MF + MF D3D11 解码）后，默认构建**彻底去掉 FFmpeg / OpenH264 DLL**（保留 `ffmpeg-fallback` 可选 Cargo feature 但默认不编译打包），彻底清零 LGPL FFmpeg 与自编译 OpenH264 专利风险。
   - **选项 B**：优先走原生 MF 解码，但默认构建仍保留 FFmpeg（移除 OpenH264，仅留 LGPL 软解 / VP9 兜底）。
2. **执行范围与顺序**：
   - 一次性按 `Phase 1 -> Phase 2 -> Phase 3` 全部实施，还是先落地 **Phase 1 + Phase 3**，将 Phase 2 的访问密码/授权交互 UI 单独对齐后再实施。
