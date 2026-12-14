# FluxDesk 系统架构参考文档

> 本文档描述分支 `feat/native-streaming-engine` 当前落地代码的实际分层结构、传输模型、硬件管线与运维边界。完整背景论证与方案推演参见 [FluxDesk_自研远程桌面引擎架构研究.pdf](file:///d:/code/FluxDesk/doc/FluxDesk_自研远程桌面引擎架构研究.pdf)。

---

## 1. 架构核心原则

1. **全自研原生流媒体链路**：彻底剔除 Sunshine / Moonlight 外部托管运行时及 GPLv3 传递依赖，CI 通过 `deny.toml` + `cargo-deny` 强校验许可证合规性。
2. **EasyTier `--no-tun` 独立 Sidecar 边界**：EasyTier (LGPL-3.0) 仅作为独立子进程运行，关闭虚拟网卡与 KCP/QUIC 代理 FEC，仅做单一 QUIC UDP 端口透传（PMTU 上限 1260 B）。
3. **单端口统一 QUIC 控制面 + 媒体面**：所有控制、输入、光标、剪贴板、遥测、文件传输与音视频媒体复用同一个 `quinn::Connection`（Ed25519 双向 mTLS + `device_id` 证书钉扎 + BBR 拥塞控制）。
4. **单窗口 OS 硬件双层合成**：在同一原生窗口内，底层为自管视频输出层（Windows DirectComposition Flip-Model SwapChain / macOS 子 `CAMetalLayer`），上层为透明 GPUI 界面层，视频播放与 UI 渲染物理隔离、互不触发全窗重绘。
5. **全链路真实硬件与系统 API**：无 Mock 或虚假业务兜底；缺失能力、权限或驱动节点时显式暴露真实状态或报错回退。

---

## 2. Workspace 11-Crate L0–L6 DAG 分层

严格遵循自下而上的单向依赖有向无环图（DAG），禁止同层互调或跨层反向依赖：

| 层级 | Crate | 核心职责 | 允许依赖的内部 Crate |
| :--- | :--- | :--- | :--- |
| **L0 契约层** | `fluxdesk-proto` | Ed25519 设备身份、mTLS 证书校验、Control v2 信令、20B 定长 `MediaDatagramHeader`、`AudioDatagram`、`InputEvent`、`CursorShapeUpdate`、`TelemetryStats` | 无 |
| **L1 平台原语** | `fluxdesk-platform` | 凭据存储、物理 LAN IP 过滤、macOS TCC 检测、Win32 Job Object、Session 0/Winlogon 桌面切换与 `SendSAS` IPC 客户端、Display / `CGVirtualDisplay` / IddCx IOCTL 与两级隐私屏看门狗 | `fluxdesk-proto` |
| **L2 采集层** | `fluxdesk-capture` | Win32 DXGI `DuplicateOutput1` + WGC 自适应切流与硬件光标抓取；macOS ScreenCaptureKit（待完成实装） | `fluxdesk-platform` |
| **L2 编解码层** | `fluxdesk-codec` | D3D11 单 Pass Compute Shader (`NV12`/`P010`/`AYUV444`)；Win32 NVENC / AMD AMF / Intel oneVPL / MFT D3D11；macOS VideoToolbox | `fluxdesk-proto`, `fluxdesk-capture` |
| **L2 音频层** | `fluxdesk-audio` | 无锁 SPSC 环、Catmull-Rom 重采样、RMS 静音检测、Opus (`audiopus`) 5/10 ms 编解码、WASAPI Loopback、macOS Process Tap、`cpal` 播放 | `fluxdesk-proto`, `fluxdesk-platform` |
| **L2 输入层** | `fluxdesk-input` | USB HID Usage ID 跨平台键位映射（办公 `Cmd <-> Ctrl` / 游戏 1:1）、2–4 ms 鼠标移动合并、`SendInput`、`CGEventPost` | `fluxdesk-proto`, `fluxdesk-platform` |
| **L3 媒体传输层** | `fluxdesk-media` | Sans-I/O 引擎：`MediaPacketizer`、`FrameReassembler`（1 帧排空）、`reed-solomon-turbo` SIMD FEC、Kalman BWE ABR、4 级恢复调度器、`AudioJitterBuffer` | `fluxdesk-proto` |
| **L4 业务编排层** | `fluxdesk-core` | 会话状态机（抢占 / 8s 重连宽限）、QUIC 多流调度、LAN/EasyTier 探测与 Make-Before-Break 路由升迁、mDNS、文本与 PNG 剪贴板、文件传输 | L0–L3 全部 Crate |
| **L5 提权宿主层** | `fluxdesk-service` | Windows Session 0 LocalSystem SCM 服务、令牌投射拉起特权 Worker、SDDL + `WinVerifyTrust` 命名管道 IPC；macOS `launchd` 管理 | `fluxdesk-proto`, `fluxdesk-platform`, `fluxdesk-core` |
| **L6 表现与工具层** | `apps/fluxdesk-gpui` | GPUI 桌面端、原生双层视频视口、悬浮药丸、遥测 HUD、文件拖拽与设置页 | `fluxdesk-core`, `fluxdesk-proto`, `fluxdesk-platform` |
| **L6 CLI 入口** | `crates/fluxdesk-cli` | `doctor` 只读环境诊断、`serve`、`service`（安装/卸载/状态/SendSAS）与 `restore-displays` | `fluxdesk-core`, `fluxdesk-platform`, `fluxdesk-service` |

---

## 3. 统一 QUIC 传输与媒体数据面

所有主机间媒体会话均收敛到单个 QUIC 连接（默认 UDP `17900`）：

1. **Reliable Bidirectional Stream 0（优先级 100）**：流建连、能力协商、键盘按键、点击、滚动、`NackFrame`、`Rpsi`、`RequestKeyFrame`、`StreamReconfig`、`SendSas`、`PrivacyScreenToggle`。
2. **Reliable Bidirectional Stream 1（优先级 50）**：独立硬件光标形状 `CursorShapeUpdate`、剪贴板 `Text`/`PngImage`、每秒聚合分段遥测 `TelemetryStats`。
3. **Reliable Bidirectional Stream 2+（优先级 0）**：文件拖拽/传输控制流，按总发送预算不超过 20% 节流。
4. **QUIC Unreliable Datagrams**：
   - 视频分片（`VideoData`）与 Reed-Solomon 冗余校验片（`VideoFec`），携带 `stream_epoch` 防止重配后旧包串帧。
   - Opus 音频包（局域网 5 ms / 公网 10 ms，携带前向 FEC）。
   - 高频相对鼠标增量（`MouseMoveRel`，不入队重传）。

---

## 4. 关键子系统设计

- **丢包恢复与自适应码率（ABR）**：
  - 按 `RS-FEC -> NACK (RTT < 35 ms) -> RPSI（NVENC `nvEncInvalidateRefFrames` / 其余编码器 IDR 回退）-> 节流 PLI` 四级处理丢包。
  - ABR 采用 1D 毫秒级卡尔曼单向延迟梯度滤波器先于丢包识别队列膨胀，结合丢包率执行三级降档与 1.5s/5s 迟滞恢复。
- **路由选择与无缝升迁**：
  - 优先局域网直连（PMTU 1452 B）；公网走 EasyTier `--no-tun` P2P/Relay（PMTU 封顶 1260 B）。
  - 串流过程中后台周期探测更优路径，触发 Make-Before-Break 连接迁移与通道提示更新。
- **Windows 特权与显示安全**：
  - 当安装 `FluxDeskService` 后，Session 0 服务响应会话切换并在 `winsta0\default` 投射启动 SYSTEM Worker，实现锁屏直连与 UAC 穿透；未安装服务的用户态宿主可通过命名管道委托服务执行 `SendSAS`。
  - 物理隐私屏具备“10s 远程心跳超时自动恢复 + `Ctrl+Alt+Shift+Esc` 本地热键紧急退出 + 崩溃哨兵启动自愈”三重防锁死保障。
