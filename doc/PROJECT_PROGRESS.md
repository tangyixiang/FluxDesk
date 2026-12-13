# FluxDesk 自研引擎项目进度文档

> 分支：`feat/native-streaming-engine`
> 对标基准：[implementation_plan.md](file:///C:/Users/sky/.gemini/antigravity/brain/360a5bd0-e500-4cb1-84d9-e5d40d076f31/implementation_plan.md) 与《FluxDesk 自研跨平台超低延迟远程桌面引擎架构研究》（已存档于 `doc/FluxDesk_自研远程桌面引擎架构研究.pdf`）。

---

## 1. 阶段进度总览

| Phase | 目标定位 | 当前完成度 | 验证情况 | 未完成摘要 |
| :--- | :--- | :--- | :--- | :--- |
| **Phase 1** | Windows <-> Windows LAN 自研闭环 MVP（M1.1–M1.5） | **代码已收口** | Windows 单元测试全绿（含 GPUI 拖拽修复与双层合成着色器编译） | 需实机双机 E2E 延迟 (< 22 ms)、CPU < 3% 与 4h 烤机验收 |
| **Phase 2** | 音频引擎 + EasyTier 公网弱网调优 + macOS 全链路 | **Windows/公共层完成；macOS 存在桩实现** | 音频 4 项、媒体 ABR/FEC/Jitter 10 项测试通过 | macOS 端 `SCStream`、VT 解码/Annex-B、`CAMetalLayer` 绘制、SCK Audio 回退及真机验证（详见 `doc/MACOS_TODO.md`） |
| **Phase 3** | Windows Session 0 服务 / UAC / 4:4:4 & P010 / AMF & oneVPL / 隐私屏 / CLI | **Rust 代码已收口** | 43 项单测与只读 `fluxdesk-cli doctor` 实测通过 | 需独立 C++/WDK MIT IddCx 驱动编译签名、Admin 真机 UAC/锁屏/SendSAS 实测 |

---

## 2. 分里程碑明细清单

### Phase 1：Windows <-> Windows 局域网自研闭环 MVP

- **M1.1 协议升级、Workspace DAG 重构与旧运行时剔除 — 已完成**
  - 已彻底删除 `sunshine.rs`、`moonlight.rs`、`downloader.rs`、`archive.rs`、`manifest.rs` 及旧端口号槽位逻辑。
  - 已构建严格 L0–L6 有向无环图 11 Crate 架构（L0 `fluxdesk-proto` 到 L6 `fluxdesk-gpui` / `fluxdesk-cli`）。
  - `fluxdesk-proto` 完成 Control v2 信令、20 字节小端定长 `MediaDatagramHeader` 与 `AudioDatagram`。
  - `runtime/easytier.rs` 收敛为单端口 UDP 转发（`--no-tun --latency-first --multi-thread`，PMTU 上限 1260 B）。
  - 已配置根 `deny.toml` 与 `.github/workflows/deny.yml` 执行 `cargo-deny check licenses bans sources`。

- **M1.2 单端口统一 QUIC 引擎与 Sans-I/O 媒体层 — 已完成**
  - 基于 `quinn` + BBR + Ed25519 mTLS 实现 Stream 0（信令/输入优先级 100）、Stream 1（光标/剪贴板/遥测优先级 50）、Stream 2+（文件传输流控优先级 0）与 Unreliable Datagrams。
  - `fluxdesk-media` 完成 `stream_epoch` 隔离、1 帧排空重组、`reed-solomon-turbo` FEC、NACK / PLI 调度及回环集成测试。
  - `control/clipboard.rs` 已同时支持文本与 `ClipboardPayload::PngImage` PNG 图片双向同步及 SHA-256 防回环。

- **M1.3 Windows GPU 零拷贝采集与硬编硬解管线 — 已完成**
  - `fluxdesk-capture` 完成 DXGI `DuplicateOutput1`（RGBA16F / BGRA8）、脏矩形跳过、旋转检测、硬件光标抓取与 WGC 自动回退。
  - `fluxdesk-codec` 完成单 Pass D3D11 Compute Shader（`NV12` / `P010` / `AYUV444`）、MFT D3D11 低延迟硬编硬解及 NVENC D3D11 直连后端。

- **M1.4 输入注入、双模式鼠标与独立光标同步 — 已完成**
  - 统一 USB HID Usage ID 编码，实现 Windows `SendInput` 物理扫描码/绝对坐标多屏注入、`WM_INPUT` 相对鼠标与 2–4 ms 高频移动合并、独立光标 RGBA32 哈希去重渲染。

- **M1.5 GPUI 单窗口双层合成与自有串流 UI — 已完成**
  - `patches/gpui` 已合入 Windows `DragEnter` 拖拽修复（#42227）。
  - `video_renderer.rs` 完成 `DirectComposition` + Waitable Flip-Model `IDXGISwapChain2` 底层挂载与全屏 NV12->RGB Shader，视频渲染零触发 GPUI 重绘。
  - 串流视口内置悬浮控制条、分段延迟遥测 HUD（P50/P95/P99 + 编码后端）、文件拖拽复用 Stream 2+、动态路由标签与 Make-Before-Break LAN 升迁。

---

### Phase 2：音频引擎、公网弱网调优与 macOS 全链路

- **音频引擎（`fluxdesk-audio` + `fluxdesk-media/src/audio_jitter.rs`）— Windows 已完成，macOS 部分待补齐**
  - 已完成无锁页锁定 SPSC 环形缓冲区、Catmull-Rom 立体声重采样、短时 RMS 静音/全零检测、`audiopus` (`libopus` 5/10 ms LowDelay + In-band FEC/PLC)、Windows WASAPI 环回采集（含热插拔与无声泵）及 `cpal` 播放。
  - `AudioJitterBuffer` 完成 12 ms LAN / 30 ms WAN 缓冲与 1.03x 视频主时钟追帧。
  - **待完成（macOS）**：macOS 12.3–14.1 `ScreenCaptureKit Audio` 回退，以及 14.2+ Process Tap 真机 8 小时烤机（见 `doc/MACOS_TODO.md`）。

- **公网弱网调优（`fluxdesk-media`）— 已完成**
  - 1D 毫秒级 `KalmanDelayFilter` + 自适应阈值 BWE + 15% 带宽余量 + 三级降档（1.5s 恢复 / 5s 迟滞防抖）。
  - 4 级丢包恢复阶梯（RS-FEC -> RTT < 35 ms NACK -> RPSI 参考帧锚定 -> 节流 PLI），5% 丢包 / 40 ms RTT 与 10% 丢包 2s 降档仿真测试通过。

- **macOS 全链路适配 — 存在未闭环代码，详见 `doc/MACOS_TODO.md`**
  - 已完成：跨系统 `Cmd <-> Ctrl` 与游戏原键位映射、`MacOsInputInjector`（`CGEventPost`）、`input_macos.rs`（`CGEventTap`）、`CGVirtualDisplay`、`launchd` plist 控制与 `AppKit` 窗口句柄提取。
  - **未完成**：`macos_sck.rs` 真实 `SCStream` 启动与光标抓取、`macos_vt.rs` 解码逻辑与编码 AVCC->Annex-B、`video_renderer.rs::metal_impl` 的 `CAMetalLayer` 绘制管线、macOS 真机编译与压测。

---

### Phase 3：Windows 服务、高阶编解码、隐私屏与运维自检

- **Windows Session 0 服务与锁屏/UAC/SendSAS（`fluxdesk-service` + `fluxdesk-platform`）— 代码已完成，待实机管理员验收**
  - 完成 `FluxDeskService` SCM 托管（`SERVICE_ACCEPT_SESSIONCHANGE`）、`LocalSystem` 令牌投射 `CreateProcessAsUserW("winsta0\\default")`、Job Object、400 ms Worker 崩溃拉起、Winlogon 桌面绑定 (`OpenInputDesktop`/`SetThreadDesktop`)、WGC->DXGI 自适应切换与 `sas.dll!SendSAS(FALSE)`。
  - 完成用户态宿主到服务管道 (`\\.\pipe\FluxDeskServiceIpc`) 的 `SendSAS` 转发及 `wintrust.dll!WinVerifyTrust` 对端 Authenticode 验签。

- **全系硬件直连编码与画质增强（`fluxdesk-codec`）— 代码已完成**
  - 完成 NVIDIA NVENC（含 H.264/HEVC Intra-Refresh、4-Slice、LTR `nvEncInvalidateRefFrames` RPSI、4:4:4 `AYUV` 与 10-bit `P010`）、AMD AMF (`amfrt64.dll`) 与 Intel oneVPL (`libvpl.dll` / `libmfxhw64.dll`，完整 `EncodeFrameAsync` + `SyncOperation` 取流)。
  - 完成 `HostConfig` 灰度开关（`prefer_direct_hw_encoders`、`enable_privacy_screen`、`use_system_service`）与 GPUI 设置页对接。

- **物理隐私屏、虚拟屏 IOCTL 与 CLI 运维（`fluxdesk-platform` + `fluxdesk-cli`）— Rust 侧已完成**
  - 完成两级隐私屏（Tier 1 拓扑独占 + Tier 2 `WDA_EXCLUDEFROMCAPTURE` 非分层黑幕）、10s 心跳超时看门狗、`Ctrl+Alt+Shift+Esc` 紧急逃生、异常重启哨兵恢复。
  - 完成基于 `DeviceIoControl` 的 IddCx 虚拟屏挂载/卸载接口与 `fluxdesk-cli`（`doctor` 纯只读模式、`service` 子命令、`restore-displays`）。

---

## 3. 外部环境与非 Rust 交付项（无法在当前 Windows 沙盒完成）

1. **独立 C++/WDK 驱动工程**：MIT IddCx UMDF 2.0 虚拟屏驱动编译、EV 证书与微软 WHQL 签章（以及可选 VHF 虚拟 HID / 虚拟音频驱动）。
2. **macOS 真机集成与压测**：Apple Silicon / Intel Mac 实机编译、TCC 弹窗回归与 8 小时音频稳定性测试。
3. **Windows 管理员真机验收**：
   - 安装 `FluxDeskService` 后验证重启登录界面免登直连、UAC 安全桌面穿透、远程 `SendSAS`、强杀 Worker < 3s 自动拉起。
   - 双机局域网 1080p60 端到端玻璃延迟 (< 22 ms)、GPUI 主进程 CPU < 3% 与 4 小时连续串流无泄漏验收。
   - 装有 NVIDIA / AMD / Intel QSV 真机驱动下的实机硬件编码流输出回归。

---

## 4. 最新自动化验证基线

- 执行命令：`cargo test --workspace --offline`
  - 结果：**43 passed, 0 failed, 0 ignored**（覆盖 11 个 Workspace Crate）。
- 执行命令：`cargo run -p fluxdesk-cli --offline -- doctor`
  - 结果：退出码 `0`，成功输出本机编解码后端、显示器拓扑、网络与权限只读 JSON 报告。
