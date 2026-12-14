# FluxDesk macOS 端开发事项与待办清单 (TODO)

> 本文档基于当前分支 `feat/native-streaming-engine` 的代码实况维护。所有 P0 与 P1 底层实现已完成，并在 Apple Silicon macOS (arm64) 本机通过全量 `cargo test --workspace`（47 项测试全部通过）。剩余 P2 项为真机交互、跨端联调与长稳烤机验收。

---

## 1. 现状总览

| 模块 | 文件路径 | 当前状态 | 剩余验收项 |
| :--- | :--- | :--- | :--- |
| ScreenCaptureKit 采集 | `crates/fluxdesk-capture/src/macos_sck.rs`、`crates/fluxdesk-capture/src/macos_cursor.rs` | 已完成 `SCShareableContent` / `SCContentFilter` / `SCStreamConfiguration` / `SCStream` 生命周期、`SCStreamOutput` 回调（过滤非 `.complete` 空闲帧 + 零拷贝 `CVPixelBuffer` 传递 + `Drop` 自动 `CFRelease`）及 `CGSCurrentCursorSeed` + `NSCursor` 独立 RGBA32 光标位图抓取 | 真机 TCC 授权交互与动态分辨率重配实测 |
| VideoToolbox 编解码 | `crates/fluxdesk-codec/src/macos_vt.rs` | 已完成编码输出 AVCC/HVCC -> Annex-B 转换（关键帧内联 VPS/SPS/PPS）与 `VideoToolboxDecoder::decode()` 硬件解码（Annex-B 切分、参数集重建会话、Metal 零拷贝 `CVPixelBuffer` 输出），本机 H.264/HEVC 编解码闭环测试通过 | Intel Mac 机型与 Windows 双向串流互通实测 |
| Metal 双层渲染 | `apps/fluxdesk-gpui/src/stream/video_renderer.rs` (`metal_impl`) | 已完成 `NSView` 底层独立 `CAMetalLayer` 挂载、内置 NV12 (BT.709 Full Range) / P010 (BT.2020 PQ->SDR) MSL 着色器编译、`MTLCommandBuffer` 提交与完成回调保活、`resize` / `set_scale_mode` 同步 | 真机窗口缩放、Retina 多屏切换与低负载实测 |
| 系统音频环回 | `crates/fluxdesk-audio/src/macos_audio.rs` | 已完成 macOS 14.2+ CoreAudio Process Tap 主路径及 macOS 12.3–14.1（或 Process Tap 不可用时）`ScreenCaptureKit` `SCStreamOutputTypeAudio` 自动回退链路，共用无锁 SPSC 与 Opus 编码管线 | 8 小时连续音频环回烤机与 TCC 拒权 RMS 告警实测 |
| 键鼠注入与快捷键接管 | `crates/fluxdesk-input/src/macos_input.rs`、`apps/fluxdesk-gpui/src/stream/input_macos.rs` | 已实现 `CGEventPost`、`Cmd <-> Ctrl` 映射、2–4 ms 合并与 `CGEventTap` 接管 | 真机验证 TCC 辅助功能权限与 `Cmd+Tab` / `Cmd+Space` 吞键行为 |
| 虚拟屏与守护进程 | `crates/fluxdesk-platform/src/display.rs`、`crates/fluxdesk-service/src/macos_daemon.rs` | 已实现 `CGVirtualDisplay`（60 Hz 限频 + 稳定序列号防 `colorsyncd` 死锁）、`HostPowerGuard` (`IOPMAssertion`) 与 `launchd` plist 控制 | 真机验证多屏切换与 `launchctl bootstrap` |
| 打包与公证 | `packaging/macos/Info.plist`、`packaging/macos/entitlements.plist`、`packaging/macos/bundle.sh` | 已补齐权限声明（含 `LSMinimumSystemVersion = 12.3`）、Hardened Runtime 权限配置及 Developer ID 签名/公证流程（未配置证书时回退开发态签名） | 使用正式 Apple Developer ID 证书执行 `.dmg` 公证与安装自检 |

---

## 2. 详细待办任务

### P0：端到端视频串流阻断项

- [x] **实装 `MacOsSckCapturer` 的 `SCStream` 生命周期与输出回调**
  - 文件：`crates/fluxdesk-capture/src/macos_sck.rs`、`crates/fluxdesk-capture/src/lib.rs`
  - 已完成：
    1. 通过 `objc2` + `block2` 异步查询 `SCShareableContent` 获取目标 `SCDisplay`，构建 `SCContentFilter` 与 `SCStreamConfiguration`（`pixelFormat = '420f'`、`showsCursor = false`、`queueDepth = 3`、物理 Retina 分辨率、`minimumFrameInterval`）。
    2. 定义实现 `SCStreamOutput` 协议的 Objective-C 代理类 `FluxDeskSckStreamOutput`（`stream:didOutputSampleBuffer:ofType:`），过滤非 `SCFrameStatusComplete` 空闲帧，提取 `CMSampleBufferGetImageBuffer` 并零拷贝推送至有界 `SyncSender`；为 `CapturedFrame::GpuHandle` 补齐 macOS `Drop` 自动 `CFRelease` 防止显存泄漏。
    3. 同步等待 `startCaptureWithCompletionHandler:`，并在 `Drop` / `reconfigure` 时同步调用 `stopCaptureWithCompletionHandler:` 释放资源。

- [x] **实现 macOS 独立光标位图抓取**
  - 文件：`crates/fluxdesk-capture/src/macos_cursor.rs`、`crates/fluxdesk-capture/src/macos_sck.rs`
  - 已完成：
    1. 动态绑定 `CGSCurrentCursorSeed` / `CGCursorIsVisible`，结合 `NSCursor.currentSystemCursor` 检测光标形状与可见性变化。
    2. 通过 `CGImageForProposedRect` + `CGBitmapContextCreate` 光栅化为 RGBA32 位图、按 Retina 比例换算 pixel hotspot，并以 64-bit FNV-1a 哈希去重填充 `CaptureTick.pointer_shape`。

- [x] **补全 `VideoToolboxDecoder::decode()` 硬件解码实现**
  - 文件：`crates/fluxdesk-codec/src/macos_vt.rs`、`crates/fluxdesk-codec/src/lib.rs`
  - 已完成：
    1. 实现 Annex-B (`0x000001` / `0x00000001`) NAL 切分器，识别 H.264 (SPS/PPS) 与 HEVC (VPS/SPS/PPS) 参数集。
    2. 参数集变更或首次收包时调用 `CMVideoFormatDescriptionCreateFromH264ParameterSets` / `CMVideoFormatDescriptionCreateFromHEVCParameterSets` 重建 `VTDecompressionSessionCreate`（开启 `kCVPixelBufferMetalCompatibilityKey = true`，SDR 使用 `'420f'`、HDR 使用 `'xf20'`）。
    3. 将 VCL Slice NAL 重组为 4 字节大端长度前缀 `CMBlockBuffer` 与 `CMSampleBufferCreateReady`，调用 `VTDecompressionSessionDecodeFrame` 同步低延迟解码并返回 `DecodedVideoFrame::GpuTexture`（附 `Drop` 自动 `CFRelease`）。

- [x] **转换 `VideoToolboxEncoder` 输出码流为 Annex-B 格式**
  - 文件：`crates/fluxdesk-codec/src/macos_vt.rs`
  - 已完成：
    1. `is_keyframe == true` 时从 `CMSampleBufferGetFormatDescription` 提取 H.264 SPS/PPS 或 HEVC VPS/SPS/PPS 并以 `0x00000001` 起始码前缀写入帧首。
    2. 将 `CMBlockBuffer` 内所有长度前缀 NAL 单元转换为 `0x00000001` Annex-B 格式，已通过本机 H.264 & HEVC 硬编硬解闭环单测。

- [x] **实装 `MetalDualLayerRenderer` 的 `CAMetalLayer` 绘制管线**
  - 文件：`apps/fluxdesk-gpui/src/stream/video_renderer.rs` (`metal_impl`)
  - 已完成：
    1. 从 `ns_view_isize` 获取宿主 `NSView`（开启 `wantsLayer = YES`），创建独立 `CAMetalLayer` 并通过 `insertSublayer:atIndex:0` 置于 GPUI 透明层之下（`BGRA8Unorm`、`displaySyncEnabled = NO`、`maximumDrawableCount = 2`、无隐式动画 `CATransaction`）。
    2. 内置并编译 MSL 全屏三角形顶点着色器及 `nv12_fs` (BT.709 Full Range) / `p010_fs` (BT.2020 PQ->SDR) 片段着色器，已通过本机 Metal GPU 编译验证。
    3. 在 `render_frame` 中申请 `CAMetalLayer.nextDrawable`，编码渲染指令、`presentDrawable`，并在 `MTLCommandBuffer` 完成回调中释放 `CVMetalTextureRef` 以保活底层 `CVPixelBuffer`；`resize()` 与 `set_scale_mode()` 同步更新视口与 `drawableSize`。

---

### P1：系统兼容与打包签名增强

- [x] **补齐 macOS 12.3–14.1 音频采集回退链路**
  - 文件：`crates/fluxdesk-audio/src/macos_audio.rs`
  - 已完成：通过 `NSProcessInfo.operatingSystemVersion` 探测系统版本；macOS 14.2+ 优先启动 `cpal` CoreAudio Process Tap，系统低于 14.2 或 Process Tap 初始化失败时自动回退 `ScreenCaptureKit` `SCStreamOutputTypeAudio`（48 kHz 立体声，无分配平面交织写入同一无锁 SPSC 环形缓冲区并送入 Opus 编码器）。

- [x] **完善 macOS 打包权限声明与沙盒兼容**
  - 文件：`packaging/macos/Info.plist`、`packaging/macos/entitlements.plist`、`packaging/macos/bundle.sh`
  - 已完成：
    1. 核对并补齐 `NSLocalNetworkUsageDescription`、`NSScreenCaptureUsageDescription`、`NSAudioCaptureUsageDescription`、`NSMicrophoneUsageDescription` 及 `LSMinimumSystemVersion = 12.3`。
    2. 新增 Hardened Runtime 声明文件 `entitlements.plist`，并在 `bundle.sh` 中支持由内向外签名 sidecar/主程序、`DEVELOPER_ID_APPLICATION` 签名与 `APPLE_NOTARY_PROFILE` 公证/staple 流程（未提供证书时自动回退开发态签名）。

---

### P2：macOS 真机编译与验收测试

- [x] 在 Apple Silicon (macOS 14.2+) 执行 `cargo test --workspace`（本机 macOS arm64 全量 47 项测试全部通过；构建需 `libopus` 可通过 `OPUS_LIB_DIR=/opt/homebrew/lib` 或 `pkg-config` 发现）。
- [ ] 在 Intel Mac 平台执行 `cargo test --workspace` 与 VideoToolbox 码控兼容性验证。
- [ ] 验证被控端 TCC 权限（屏幕录制、系统音频、辅助功能）弹窗、拒绝授权时 `RmsSilenceDetector` 告警与 GPUI 设置页一键跳转。
- [ ] 验证 `CGVirtualDisplay` 虚拟屏挂载、分辨率切换及合盖/防休眠 (`HostPowerGuard` `IOPMAssertion`) 行为。
- [ ] 验证 Windows <-> macOS 双向串流：`Ctrl <-> Cmd` 办公快捷键、游戏原始键位透传、`Cmd+Tab` / `Cmd+Space` 吞键穿透、`CAMetalLayer` 低负载渲染。
- [ ] 执行不少于 8 小时的 CoreAudio 环回采集稳定性烤机测试与 `.dmg` 安装包启动自检。
