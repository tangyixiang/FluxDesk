# FluxDesk 系统架构参考文档

本文档描述 FluxDesk 当前代码的实际分层结构、传输模型、硬件管线与运维边界。

---

## 1. 架构核心原则

1. **全自研原生流媒体链路**：不依赖 Sunshine / Moonlight 外部运行时及 GPLv3 传递依赖，CI 通过 `deny.toml` + `cargo-deny` 校验许可证合规性；Windows 仅动态链接 LGPL-2.1+ FFmpeg。
2. **EasyTier `--no-tun` 独立 Sidecar 边界**：EasyTier（LGPL-3.0）作为独立子进程运行，关闭虚拟网卡与内置代理 FEC，仅做点对点/中继转发。
3. **双平面传输架构（Protocol v4）**：控制面与媒体面分离（默认服务端口 `17900`），分别负责可靠控制信令与低延迟媒体数据。
4. **单窗口 OS 硬件双层合成**：在同一原生窗口内，底层为自管视频输出层（Windows DirectComposition Flip-Model SwapChain / macOS 子 `CAMetalLayer`），上层为透明 GPUI 界面层，视频播放与 UI 渲染互不触发全窗重绘。
5. **真探测与真实状态暴露**：启动前通过独立子进程真实冒烟校验编解码能力并按环境指纹缓存，缺失能力、权限或驱动节点时显式报错或按阶梯自动降级。

---

## 2. Workspace 11-Crate L0–L6 DAG 分层

严格遵循自下而上的单向依赖有向无环图（DAG），禁止同层互调或跨层反向依赖：

| 层级 | Crate | 核心职责 | 允许依赖的内部 Crate |
| :--- | :--- | :--- | :--- |
| **L0 契约层** | `fluxdesk-proto` | Ed25519 设备身份、mTLS 证书校验、Protocol v4 信令、24B 定长 `MediaDatagramHeader`、`AudioDatagram`、`InputEvent`、`CursorShapeUpdate`、`TelemetryStats` | 无 |
| **L1 平台原语** | `fluxdesk-platform` | 凭据存储、物理 LAN IP 过滤、macOS TCC 检测、Win32 Job Object、Session 0/Winlogon 桌面切换与 `SendSAS` IPC 客户端、Display / `CGVirtualDisplay` / IddCx IOCTL 与两级隐私屏看门狗 | `fluxdesk-proto` |
| **L2 采集层** | `fluxdesk-capture` | Win32 DXGI `DuplicateOutput1` + WGC 自适应切流与硬件光标抓取；macOS `ScreenCaptureKit` 零拷贝采集与独立光标抓取 | `fluxdesk-platform` |
| **L2 编解码层** | `fluxdesk-codec` | Windows D3D11 单 Pass Compute Shader + FFmpeg LGPL 统一编解码（NVENC / AMF / QSV / MediaFoundation / OpenH264 / VP9 / D3D11VA）；macOS VideoToolbox；子进程真探测与指纹缓存 | `fluxdesk-proto`, `fluxdesk-capture` |
| **L2 音频层** | `fluxdesk-audio` | 无锁 SPSC 环、Catmull-Rom 重采样、RMS 静音检测、Opus (`audiopus`) 5/10 ms 编解码、WASAPI Loopback、macOS CoreAudio Process Tap / SCK 回退、`cpal` 播放 | `fluxdesk-proto`, `fluxdesk-platform` |
| **L2 输入层** | `fluxdesk-input` | USB HID Usage ID 跨平台键位映射（办公 `Cmd <-> Ctrl` / 游戏 1:1）、2–4 ms 鼠标移动合并、`SendInput`、`CGEventPost` | `fluxdesk-proto`, `fluxdesk-platform` |
| **L3 媒体传输层** | `fluxdesk-media` | Sans-I/O 引擎：`MediaPacketizer`、`FrameReassembler`、`reed-solomon-turbo` SIMD FEC、Kalman BWE ABR、Pacer、恢复调度器、`AudioJitterBuffer` | `fluxdesk-proto` |
| **L4 业务编排层** | `fluxdesk-core` | 双平面传输（`control_tcp` + `media_udp`）、会话状态机、LAN/EasyTier 探测与路由升迁、mDNS、动态协商、文本与 PNG 剪贴板、文件传输 | L0–L3 全部 Crate |
| **L5 提权宿主层** | `fluxdesk-service` | Windows Session 0 LocalSystem SCM 服务、令牌投射拉起特权 Worker、命名管道 IPC；macOS `launchd` 管理 | `fluxdesk-proto`, `fluxdesk-platform`, `fluxdesk-core` |
| **L6 表现与工具层** | `apps/fluxdesk-gpui` | GPUI 桌面端、原生双层视频视口、悬浮控制条、遥测 HUD、文件拖拽与设置页 | `fluxdesk-core`, `fluxdesk-proto`, `fluxdesk-platform` |
| **L6 CLI 入口** | `crates/fluxdesk-cli` | `doctor` 只读环境诊断、`serve`、`service`（安装/卸载/状态/SendSAS）与 `restore-displays` | `fluxdesk-core`, `fluxdesk-platform`, `fluxdesk-service` |

---

## 3. 双平面传输架构

默认端口 `17900`（TCP 控制面 + UDP 媒体面）：

1. **TCP mTLS 控制面（`control_tcp.rs`）**：Ed25519 双向 mTLS 认证与 `device_id` 证书钉扎，承载会话建连、能力协商与降级、键盘/鼠标点击滚动、关键帧/NACK/RPSI 控制信令、剪贴板（文本 / PNG）、文件传输及遥测统计。
2. **UDP AEAD 媒体面（`media_udp.rs`）**：传输视频分片（`VideoData`）与 Reed-Solomon 冗余片（`VideoFec`，携带 `session_epoch` 隔离）、Opus 音频包（局域网 5 ms / 公网 10 ms）以及高频鼠标移动（`MouseMoveRel` / `MouseMoveAbs`）。

---

## 4. 关键子系统设计

- **丢包恢复与自适应码率（ABR）**：
  - 按 `RS-FEC -> NACK -> RPSI / 节流 PLI` 分级处理丢包。
  - ABR 采用 1D 毫秒级卡尔曼单向延迟梯度滤波器先于丢包识别队列膨胀，结合丢包率执行分档降级与迟滞恢复。
- **路由选择与无缝升迁**：
  - 优先局域网直连，公网走 EasyTier `--no-tun` P2P/Relay；串流过程中周期探测更优路径并切换通道。
- **Windows 特权与显示安全**：
  - 安装 `FluxDeskService` 后，Session 0 服务响应会话切换并在 `winsta0\default` 投射启动 Worker，支持锁屏直连、UAC 穿透与远程 `SendSAS`。
  - 物理隐私屏具备“10s 远程心跳超时自动恢复 + `Ctrl+Alt+Shift+Esc` 本地热键紧急退出 + 崩溃哨兵启动自愈”三重防锁死保障。
