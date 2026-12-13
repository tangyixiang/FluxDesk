# FluxDesk macOS 端未完成事项与待办清单 (TODO)

> 本文档基于当前分支 `feat/native-streaming-engine` 的代码实况梳理。所有 macOS 平台模块均已建立 `#[cfg(target_os = "macos")]` 编译骨架或部分原生实现，但受限于当前开发环境为 Windows，**尚未在 macOS 真机编译与实测**，且视频采集、硬解与渲染存在未闭合的底层实现。

---

## 1. 现状总览

| 模块 | 文件路径 | 当前状态 | 阻断项 |
| :--- | :--- | :--- | :--- |
| ScreenCaptureKit 采集 | `crates/fluxdesk-capture/src/macos_sck.rs` | 已搭建结构体、TCC 预检、Retina 像素查询与 zero-copy helper | 未实例化并启动真实 `SCStream` + `SCStreamOutput` ObjC 代理；缺少系统光标位图抓取 |
| VideoToolbox 编解码 | `crates/fluxdesk-codec/src/macos_vt.rs` | `VideoToolboxEncoder` 主干已编写 | 编码输出未从 AVCC 转为 Annex-B；`VideoToolboxDecoder::decode()` 为空队列读取桩代码 |
| Metal 双层渲染 | `apps/fluxdesk-gpui/src/stream/video_renderer.rs` (`metal_impl`) | 已创建 `CVMetalTextureCache` 并映射 Y/UV `CVMetalTextureRef` | 未向 `NSView` 挂载 `CAMetalLayer`，未编译 Shader，未提交 `MTLCommandBuffer` 绘制与 `presentDrawable` |
| 系统音频环回 | `crates/fluxdesk-audio/src/macos_audio.rs` | 已实现 macOS 14.2+ CoreAudio Process Tap（独立线程防 TCC 阻塞 + 无锁 SPSC + RMS 静音检测） | 缺少 macOS 12.3–14.1 系统的 `ScreenCaptureKit Audio` 回退链路 |
| 键鼠注入与快捷键接管 | `crates/fluxdesk-input/src/macos_input.rs`、`apps/fluxdesk-gpui/src/stream/input_macos.rs` | 已实现 `CGEventPost`、`Cmd <-> Ctrl` 映射、2–4 ms 合并与 `CGEventTap` 接管 | 需 macOS 真机编译验证 TCC 辅助功能权限与 `Cmd+Tab` / `Cmd+Space` 吞键行为 |
| 虚拟屏与守护进程 | `crates/fluxdesk-platform/src/display.rs`、`crates/fluxdesk-service/src/macos_daemon.rs` | 已实现 `CGVirtualDisplay`（60 Hz 限频 + 稳定序列号防 `colorsyncd` 死锁）与 `launchd` plist 控制 | 需在 macOS Sequoia 真机验证多屏切换与 `launchctl bootstrap` |

---

## 2. 详细待办任务

### P0：端到端视频串流阻断项

- [ ] **实装 `MacOsSckCapturer` 的 `SCStream` 生命周期与输出回调**
  - 文件：`crates/fluxdesk-capture/src/macos_sck.rs`
  - 现状：`MacOsSckCapturer::new` 当前设置 `_stream_guard: None`，`acquire_next` 会持续等待空 `frame_rx` 直至超时。
  - 待办：
    1. 通过 `objc2` 异步查询 `SCShareableContent` 获取目标 `SCDisplay`，构建 `SCContentFilter` 与 `SCStreamConfiguration`（`pixelFormat = '420f'`、`showsCursor = false`、`queueDepth = 3`、物理 Retina 分辨率、目标帧率）。
    2. 定义实现 `SCStreamOutput` 协议的 Objective-C 代理类（`stream:didOutputSampleBuffer:ofType:`），提取 `CMSampleBufferGetImageBuffer` 并调用已有的 `retain_cv_pixel_buffer` / `wrap_iosurface_zero_copy` 推送至有界 `SyncSender`（满队列丢弃旧帧保持 1 帧排空）。
    3. 启动 `startCaptureWithCompletionHandler:`，并在 `Drop` / `reconfigure` 时同步调用 `stopCaptureWithCompletionHandler:`。

- [ ] **实现 macOS 独立光标位图抓取**
  - 文件：`crates/fluxdesk-capture/src/macos_sck.rs`（或新增 `macos_cursor.rs`）
  - 待办：
    1. 结合 `NSCursor.currentSystemCursor` / `CGSCurrentCursorSeed` 检测光标形状与可见性变化。
    2. 光栅化为 RGBA32 位图、提取 hotspot，并复用 64-bit FNV-1a 哈希去重填充 `CaptureTick.pointer_shape`，与 Windows 端 0 ms 本地光标渲染闭环对齐。

- [ ] **补全 `VideoToolboxDecoder::decode()` 硬件解码实现**
  - 文件：`crates/fluxdesk-codec/src/macos_vt.rs`
  - 现状：`decode(&mut self, _packet: &[u8], _pts_us: u64)` 仅从 `self.cb_state.queue` 弹出已有结果，未真正解码入包。
  - 待办：
    1. 实现 Annex-B (`0x000001` / `0x00000001`) NAL 切分器，识别 H.264 (SPS/PPS) 与 HEVC (VPS/SPS/PPS) 参数集。
    2. 检测到参数集或分辨率变化时调用 `CMVideoFormatDescriptionCreateFromH264ParameterSets` / `CMVideoFormatDescriptionCreateFromHEVCParameterSets` 重建 `VTDecompressionSessionCreate`（开启 `kCVPixelBufferMetalCompatibilityKey = true`、`kCVPixelBufferPixelFormatTypeKey = '420f'`）。
    3. 将 VCL Slice NAL 重组为 4 字节大端长度前缀（AVCC/HVCC）`CMBlockBuffer`，构造 `CMSampleBufferCreateReady`，调用 `VTDecompressionSessionDecodeFrame` 并从回调队列弹出 `DecodedVideoFrame::GpuTexture`。

- [ ] **转换 `VideoToolboxEncoder` 输出码流为 Annex-B 格式**
  - 文件：`crates/fluxdesk-codec/src/macos_vt.rs`
  - 现状：`vt_encode_callback` 直接拷贝 `CMBlockBuffer` 中的 AVCC/HVCC 长度前缀字节流，Windows MFT 解码器无法直接解析。
  - 待办：
    1. 当 `is_keyframe == true` 时，从 `CMSampleBufferGetFormatDescription` 提取 VPS/SPS/PPS 并以 `0x00000001` 起始码前缀写入帧首。
    2. 将 `CMBlockBuffer` 内所有 4 字节长度前缀 NAL 单元就地替换为 `0x00000001` Annex-B 起始码，确保 macOS <-> Windows 双向互通。

- [ ] **实装 `MetalDualLayerRenderer` 的 `CAMetalLayer` 绘制管线**
  - 文件：`apps/fluxdesk-gpui/src/stream/video_renderer.rs` (`metal_impl`)
  - 现状：已完成 `NSView` 句柄传递与 `CVMetalTextureCacheCreateTextureFromImage` Y/UV 零拷贝纹理映射，但映射后直接释放纹理，屏幕无图像输出。
  - 待办：
    1. 从 `ns_view_isize` 获取宿主 `NSView`（开启 `wantsLayer = YES`），创建独立 `CAMetalLayer` 作为底层子 Layer（插入 GPUI 透明 Metal Layer 之下，设置 `device`、`pixelFormat = BGRA8Unorm`、`displaySyncEnabled = NO` / `maximumDrawableCount = 2`）。
    2. 编译内置 Metal Shading Language（MSL）全屏三角形顶点着色器与 `NV12` / `P010`（BT.709 Full Range / HDR PQ）-> `BGRA` 片段着色器。
    3. 在 `render_frame` 中申请 `CAMetalLayer.nextDrawable`，通过 `MTLCommandQueue` 编码 `MTLRenderCommandEncoder`、`presentDrawable` 并 `commit`；在 `resize()` 时同步更新子 Layer `frame` 与 `drawableSize`（含 Retina `contentsScale`）。

---

### P1：系统兼容与打包签名增强

- [ ] **补齐 macOS 12.3–14.1 音频采集回退链路**
  - 文件：`crates/fluxdesk-audio/src/macos_audio.rs`
  - 待办：探测 `cpal` CoreAudio Process Tap 初始化失败或系统版本低于 macOS 14.2 时，回退使用 `ScreenCaptureKit` `SCStreamOutputTypeAudio` 采样输出 (`CMSampleBuffer`) 写入同一无锁 SPSC 环形缓冲区并送入 Opus 编码器。

- [ ] **完善 macOS 打包权限声明与沙盒兼容**
  - 文件：`packaging/macos/Info.plist`、`packaging/macos/bundle.sh`
  - 待办：
    1. 核对并补充 `NSLocalNetworkUsageDescription`、`NSScreenCaptureUsageDescription`、`NSAudioCaptureUsageDescription`、`NSMicrophoneUsageDescription`（如需要）。
    2. 明确 Hardened Runtime 与 Apple Developer ID 公证/签章流程（替代当前开发态 `codesign --sign -`）。

---

### P2：macOS 真机编译与验收测试

- [ ] 在 Apple Silicon (macOS 14.2+) 与 Intel Mac 双平台执行 `cargo test --workspace`。
- [ ] 验证被控端 TCC 权限（屏幕录制、系统音频、辅助功能）弹窗、拒绝授权时 `RmsSilenceDetector` 告警与 GPUI 设置页一键跳转。
- [ ] 验证 `CGVirtualDisplay` 虚拟屏挂载、分辨率切换及合盖/防休眠 (`HostPowerGuard` `IOPMAssertion`) 行为。
- [ ] 验证 Windows <-> macOS 双向串流：`Ctrl <-> Cmd` 办公快捷键、游戏原始键位透传、`Cmd+Tab` / `Cmd+Space` 吞键穿透、`CAMetalLayer` 低负载渲染。
- [ ] 执行不少于 8 小时的 CoreAudio 环回采集稳定性烤机测试与 `.dmg` 安装包启动自检。
