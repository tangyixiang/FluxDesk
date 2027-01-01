# FluxDesk 商业化合规审计与改造计划

- **目标分支**：`feat/commercial-compliance`（基于 `refactor/split-pipeline-module` `a5b1812`）
- **审计基准**：仓库当前依赖清单（`v0.5.0`）、Windows / macOS 打包脚本、安全鉴权与安装器配置
- **策略决议**：采用**选项 B（移除高危自编译 OpenH264，默认保留动态链接 LGPL FFmpeg 以 100% 保持现网生产级流畅度与清晰度）**；**Phase 1 + Phase 2 + Phase 3 已全部完成落地与自检**。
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

## 四、商业化分阶段改造计划（已按 `a5b1812` + 选项 B 更新）

### Phase 1：消除 P0 法律/专利红线（已完成）

1. **移除 Npcap `Packet.dll` 及无用驱动 `wintun.dll` / `WinDivert64.sys`**
   - 新增零依赖纯 C11 自研 stub [packet_stub.c](../packaging/windows/packet_stub/packet_stub.c) / [packet_stub.def](../packaging/windows/packet_stub/packet_stub.def) / [build_packet_stub.ps1](../packaging/windows/packet_stub/build_packet_stub.ps1)，仅导出 `easytier-core.exe` 静态导入的 11 个符号。
   - [package.ps1](../packaging/windows/package.ps1) 编译并打包自研 stub `Packet.dll`，移除 Npcap `Packet.dll`、`wintun.dll`、`WinDivert64.sys`。

2. **移除高危自编译 `openh264.dll`（保留动态链接 LGPL FFmpeg）**
   - [build-ffmpeg-lgpl.ps1](../scripts/windows/build-ffmpeg-lgpl.ps1) 移除 `openh264:x64-windows`、`--enable-libopenh264`、`libopenh264` 编码器与 `openh264*.dll` 复制并刷新构建标识。
   - [package.ps1](../packaging/windows/package.ps1) 增加校验，禁止打包任何 `openh264*.dll`。
   - [probe.rs](../crates/fluxdesk-codec/src/probe.rs) 移除 `FfmpegOpenH264` 默认探测候选并递增 `CACHE_SCHEMA_VERSION`。
   - 主力原生硬件编码（NVENC / AMF / QSV）与 `FfmpegD3d11va` / `FfmpegSw` 解码与渲染链路保持不变，流畅度与清晰度零回归。

### Phase 2：闭源商业许可、第三方合规清单与发布工程（已完成）

3. **闭源许可切换与第三方合规文档**
   - 根 [Cargo.toml](../Cargo.toml) 及全部 11 个子 crate 切换为 `license-file = "LICENSE"` 与 `publish = false`；[deny.toml](../deny.toml) 增加 `[licenses.private] ignore = true` 继续拦截 GPL/AGPL 依赖。
   - 新增 [LICENSE](../LICENSE) 与 [THIRD_PARTY_LICENSES.txt](../THIRD_PARTY_LICENSES.txt)（覆盖 FFmpeg 8.1.4 LGPL-2.1、EasyTier v2.6.4 LGPL-3.0 源码链接与替换权声明、GPUI Apache-2.0 修改说明、AMF/NVENC/oneVPL MIT、libopus/libvpx BSD-3-Clause 及 Rust 依赖清单）。
   - [package.ps1](../packaging/windows/package.ps1)、[installer.nsi](../packaging/windows/installer.nsi)、[bundle.sh](../packaging/macos/bundle.sh) 随包分发许可文档；[settings.rs](../apps/fluxdesk-gpui/src/views/settings.rs) 新增“关于与许可”查看入口。

4. **发布元数据、代码签名钩子与去第三方公益节点硬编码**
   - 补全 [apps/fluxdesk-gpui/build.rs](../apps/fluxdesk-gpui/build.rs)、[crates/fluxdesk-cli/build.rs](../crates/fluxdesk-cli/build.rs)、[Info.plist](../packaging/macos/Info.plist) 版权字段，以及 [installer.nsi](../packaging/windows/installer.nsi) `Publisher` / `DisplayIcon` / `URLInfoAbout` / `MUI_PAGE_LICENSE`。
   - [package.ps1](../packaging/windows/package.ps1) 增加可选 `SIGNTOOL` 环境变量签名钩子。
   - [config.rs](../crates/fluxdesk-core/src/config.rs) 与 [network.rs](../apps/fluxdesk-gpui/src/views/network.rs) 移除硬编码 `public.easytier.top:11010`，改为支持 `FLUXDESK_DEFAULT_PEERS` 环境变量注入。

### Phase 3：高危安全加固（已完成）

5. **Windows 提权封堵与文件覆盖保护**
   - [easytier.rs](../crates/fluxdesk-core/src/runtime/easytier.rs) 与 [fluxdesk-service/src/lib.rs](../crates/fluxdesk-service/src/lib.rs)（`HostWorkerIpcRequest::SaveConfig` 边界）在 Release 构建及 `LocalSystem` 服务模式下双端禁止 `overrides` 指向受保护安装目录外路径。
   - [installer.nsi](../packaging/windows/installer.nsi) 收紧 `%ProgramData%\FluxDesk\config` 与 `data\runtime` ACL 为 `SYSTEM/Administrators` 完全控制、`Users` 只读，仅对 `data\logs` 与 `data\transfers`（含剪贴板交接）保留普通用户写入权限。
   - [control_tcp.rs](../crates/fluxdesk-core/src/mux/control_tcp.rs) `receive_file_over_tcp` 增加 `create_new` 原子防静默覆盖（重名自动递增编号）、16 GiB 上限、chunk 超限截断与字节/SHA-256 校验失败清理。

6. **受控端访问鉴权与受信任设备门禁**
   - [framing.rs](../crates/fluxdesk-proto/src/framing.rs) 与 [config.rs](../crates/fluxdesk-core/src/config.rs) 新增随机盐 SHA-256 访问密码哈希（`v1$<salt>$<digest>`，不存明文）、`trusted_device_ids` 白名单与默认开启的 `require_auth_on_lan`。
   - [control_tcp.rs](../crates/fluxdesk-core/src/mux/control_tcp.rs) 关闭私有局域网无条件免密放行，新增单 IP 指数退避限频；[service.rs](../crates/fluxdesk-core/src/service.rs) 在处理 `PrepareStream` / `FileOffer` / `AttachClipboardChannel` / `PowerAction` 前二次校验实时策略。
   - [settings.rs](../apps/fluxdesk-gpui/src/views/settings.rs)、[modals.rs](../apps/fluxdesk-gpui/src/views/modals.rs) 与 [worker.rs](../apps/fluxdesk-gpui/src/backend/worker.rs) 补齐局域网鉴权开关、访问密码设置/清除、受信任设备管理与连接密码自动弹窗交互。

---

## 五、已确认决议

1. **FFmpeg 去留策略**：已选定**选项 B**（移除自编译 OpenH264，保留动态链接 LGPL FFmpeg 并完整履行 LGPL-2.1 声明与替换义务）；若未来需要彻底零 FFmpeg，可再独立验证原生 MediaFoundation 解码器并做 AB 性能与画质对比。
2. **执行顺序**：**Phase 1 -> Phase 2 -> Phase 3** 均已在 `feat/commercial-compliance` 分支落地并通过自检。
