# Windows 远控串流优化 TODO

日期：2026-12-13  
测试环境：
- 被控端（Host）：`Intel(R) Iris(R) Xe Graphics`，物理屏 `3200x2000@60fps`，`dxgi-duplicate-output1` + `windows-mft-d3d11`（HEVC, `async=true`, `d3d11_bound=true`, `isolated_dev=true`）
- 主控端（Client）：`Radeon RX 560 XT`，`windows-mft-d3d11va` + DirectComposition 渲染层，局域网直连（`LanDirect`）

---

## 1. 已完成修复

- **修复 `SaveConfig` 无条件重启本机服务**：修改 `apps/fluxdesk-gpui/src/backend/worker.rs` 中 `BackendCommand::SaveConfig`，仅在 `device_name`、`easytier`、`host` 或 `overrides` 变化时才调用 `eng.start_services().await` 重载监听服务；仅保存 `stream_defaults` / `device_presets`（顶部栏切换分辨率、FPS、画面比例）时只写配置文件，不再触发本地 QUIC/Control 服务重启。

---

## 2. 2K@60fps 不流畅根因分析

### 2.1 各分辨率实测数据对比（2 秒统计窗口）

| 分辨率 | 被控端 `cap` vs `enc` | 被控端单帧耗时 | 主控端解码 / 渲染耗时 | 实际 FPS | 关键现象 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **1920x1080@60** | `cap=110-127`, `enc=110-125` | `cap=1.7-1.9ms`, `csc=0.2ms`, `enc=3.8-4.9ms` | `dec=0.2-0.8ms`, `ren=0.4-1.6ms` | **56-62 fps** | 流畅，几乎不丢帧，`loss=0.0%`, `queue_drop=0` |
| **2560x1440@60** | `cap=67-83`, `enc=42-61` | `cap=0.9-2.0ms`, `csc=0.2-0.4ms`, `enc=9.1-12.9ms` | `dec=0.3-0.9ms`, `ren=0.3-2.1ms` | **18-30 fps**（偶发 40+） | **约 30%-50% 的采集帧被直接丢弃**，日志高频报 `MFT encoder did not accept input sample` |
| **3200x2000@60** | `cap=59-65`, `enc=13-14` | `cap=0.8-1.0ms`, `csc=6.7-15.2ms`, `enc=16.3-16.5ms` | `dec=0.2-1.2ms`, `ren=0.2-2.4ms` | **6-7 fps**（低负载 20+） | 核显带宽与编码器同时顶满，约 78% 采集帧被丢弃 |

### 2.2 核心定位结论

1. **主控端与网络无瓶颈**：2K 下主控端解码 `0.3-0.9 ms`、渲染 `0.3-2.1 ms`，局域网活跃 RTT `2.3-6.1 ms`，`loss=0.0%`，`queue_drop=0`。
2. **2K 下 CSC 缩放不是瓶颈**：被控端日志显示 2K 时 `cap=0.9-2.0ms`、`csc=0.2-0.4ms`。
3. **2K 掉帧的直接根因在 `crates/fluxdesk-codec/src/windows_mft.rs` 的 `submit_mft_input` 超时丢帧**：
   - 位置：`crates/fluxdesk-codec/src/windows_mft.rs` 约 L336-L370。
   - 逻辑：异步 MFT 送帧前调用 `state.wait_for_any(16ms)`；当 2K HEVC 编码单帧偶发超过 `16 ms`（例如 `17-22 ms`）时，`need_input == 0` 且 `have_output == 0`，循环直接 `break` 返回 `Ok(false)` 并**丢弃当前采集帧**（日志高频打印 `WARN MFT encoder did not accept input sample (force_idr=false, pending=0)`）。
   - 结果：采集了 81 帧但只编出 42 帧，导致 2K 实际帧率被腰斩。
4. **切分辨率瞬间重建 MFT 耗时约 800 ms**：日志中切换后首帧 `enc=789-898ms`，属于重建编码器实例的一次性开销。
5. **其他次要现象**：
   - 全程 10 分钟偶发 2 次 `client decode frame gap`（`12:05:57`、`12:06:21`），均在 1 秒内通过 IDR 恢复。
   - 画面完全静止（`dg=0`）时 RTT 偶发波动到 `20-44 ms`，操作恢复后立即回到 `2-5 ms`（无线省电/空闲态正常现象）。

---

## 3. Windows 虚拟屏技术（IddCx VDD）现状与评估

### 3.1 当前代码现状

Windows 上**尚未实际启用虚拟屏**：
- `crates/fluxdesk-platform/src/display.rs` 与 `crates/fluxdesk-platform/src/privacy.rs` 仅实现了 macOS 原生 `CGVirtualDisplay`，以及 Windows 侧探测外部 IddCx 驱动设备节点（`\\.\FluxDeskVdd` / `\\.\SudoVDA` / `\\.\VirtualDisplayDriver`）的预留 IOCTL 接口，安装包未附带虚拟屏驱动。
- `DisplaySessionGuard::prepare` 仅接在旧版 TCP 控制服务 `crates/fluxdesk-core/src/control/server.rs` 中；当前统一 QUIC v2 主链路（`crates/fluxdesk-core/src/service.rs`）传入的 `virtual_display_id` 为 `None`。
- 当前切分辨率采用“DXGI 采集物理屏 `3200x2000` -> GPU Compute Shader 缩放 -> 硬件编码输出”。

### 3.2 引入 Windows 虚拟屏的收益与边界

- **能明显提升的部分（显示效果与体验）**：
  - **点对点清晰度与比例**：Windows 直接按目标分辨率（如 `2560x1440@60` / `1920x1080@60`）原生渲染字体，避免 `3200x2000` (16:10) 非整数倍缩放到 16:9 带来的小字发虚与黑边/裁剪。
  - **支持高刷、合盖/无头主机与真隐私黑屏**。
  - **降低 DWM 合成与采集显存带宽**：桌面分辨率从 `3200x2000` 降到 `2560x1440` 可减少 42% 帧缓冲像素量，缓解核显高负载时的带宽压力。
- **不能直接解决的部分（2K 帧率核心瓶颈）**：
  - 2K 下 `cap=1.1ms`、`csc=0.2ms`，瓶颈在 MFT 编码器吞吐与 `submit_mft_input` 超时丢帧。不修编码端问题，单靠虚拟屏无法把 2K 从 25 fps 提到 60 fps。
- **分发成本**：Windows IddCx 驱动需要 EV 签名/WHQL 认证，或集成开源驱动（如 Virtual-Display-Driver / SudoVDA）并引导管理员权限安装。

---

## 4. 下一步开发 TODO

- [ ] **P0：修复异步 MFT 送帧超时丢帧（通用逻辑，不针对特定机型）**
  - 检查 `crates/fluxdesk-codec/src/windows_mft.rs` 中 `submit_mft_input`（L336-L370）及 `encode` / `drain_pending_encoded` 交互。
  - 避免 `wait_for_any(16ms)` 刚过就 `break` 丢帧：在 `in_flight > 0` 或编码器即将完成时适当放宽等待窗口或先 drain 输出再提交，消除 2K 下 `cap=81, enc=42` 的半数丢帧现象。
  - 排查并消除 2K 下频繁出现的 `MFT encoder did not accept input sample (force_idr=false, pending=0)`。
- [ ] **P1：支持 H.264 / HEVC 编码格式切换与 2K 编码参数调优**
  - 在顶部显示菜单和 `device_presets` 中开放编码格式选择（Auto / H.264 / HEVC）。
  - 实测核显在 2K@60fps 下 H.264 与 HEVC 的编码耗时和吞吐对比。
- [ ] **P2：点对点清晰度与虚拟屏方案**
  - 短期（无驱动依赖）：评估在 QUIC v2 主链路按需接入 `DisplaySessionGuard`（连接时临时切换物理屏分辨率，断开自动恢复），先获得点对点文字清晰度与显存减负。
  - 中长期：评估集成标准 Windows IddCx 虚拟屏驱动（含驱动安装检测与引导），支持无头主机、自定义分辨率/高刷与真隐私屏。

---

## 5. 附录：2026-12-13 关键实测日志摘录

### 5.1 被控端日志关键片段（Host: Intel Iris Xe, 3200x2000）

```text
2026-12-13T12:05:01.853176Z  INFO fluxdesk_capture::windows_dxgi: DXGI Desktop Duplication initialized: 3200x2000 fmt=Bgra8Unorm rot=Identity
2026-12-13T12:05:01.857926Z  INFO fluxdesk_core::pipeline: host pipeline running: capture=dxgi-duplicate-output1 encoder=windows-mft-d3d11 3200x2000@60fps payload=1360B

# 1080p@60fps：稳定 56-62 fps，enc=3.8-4.9ms，几乎无丢帧
2026-12-13T12:06:06.650893Z  INFO fluxdesk_codec::windows_mft: MFT encoder configured: codec=Hevc 1920x1080@60fps 22000kbps async=true d3d11_bound=true isolated_dev=true
2026-12-13T12:06:11.691246Z  INFO fluxdesk_core::pipeline: host pipeline stats (2s): cap=127 enc=125 idr=0 send_ok=125 send_drop=0 max_shards=95 in_ev=250 need_idr=false | cap=1.7ms csc=0.2ms enc=4.9ms pack=0.1ms rtt=5.0ms 23182kbps 62fps
2026-12-13T12:06:13.699118Z  INFO fluxdesk_core::pipeline: host pipeline stats (2s): cap=93 enc=92 idr=0 send_ok=92 send_drop=0 max_shards=89 in_ev=133 need_idr=false | cap=2.2ms csc=0.3ms enc=3.8ms pack=0.1ms rtt=6.3ms 16737kbps 59fps
2026-12-13T12:07:01.865917Z  INFO fluxdesk_core::pipeline: host pipeline stats (2s): cap=119 enc=118 idr=0 send_ok=118 send_drop=0 max_shards=53 in_ev=251 need_idr=false | cap=1.8ms csc=0.2ms enc=4.4ms pack=0.1ms rtt=4.6ms 22515kbps 60fps
2026-12-13T12:07:03.868711Z  INFO fluxdesk_core::pipeline: host pipeline stats (2s): cap=110 enc=110 idr=0 send_ok=110 send_drop=0 max_shards=78 in_ev=173 need_idr=false | cap=1.9ms csc=0.2ms enc=4.1ms pack=0.1ms rtt=5.2ms 25046kbps 61fps

# 2560x1440@60fps：csc 仅 0.2-0.4ms，但高频 MFT 拒收输入样本导致 cap=81 enc=42
2026-12-13T12:08:01.303104Z  INFO fluxdesk_codec::windows_mft: MFT encoder configured: codec=Hevc 2560x1440@60fps 28000kbps async=true d3d11_bound=true isolated_dev=true
2026-12-13T12:08:03.387335Z  WARN fluxdesk_codec::windows_mft: MFT encoder did not accept input sample (force_idr=false, pending=0)
2026-12-13T12:08:04.410577Z  WARN fluxdesk_codec::windows_mft: MFT encoder did not accept input sample (force_idr=false, pending=0)
2026-12-13T12:08:05.379660Z  INFO fluxdesk_core::pipeline: host pipeline stats (2s): cap=83 enc=54 idr=0 send_ok=54 send_drop=0 max_shards=78 in_ev=253 need_idr=false | cap=1.1ms csc=0.2ms enc=12.9ms pack=0.1ms rtt=8.8ms 12318kbps 27fps
2026-12-13T12:08:09.426038Z  WARN fluxdesk_codec::windows_mft: MFT encoder did not accept input sample (force_idr=false, pending=0)
2026-12-13T12:08:10.440493Z  WARN fluxdesk_codec::windows_mft: MFT encoder did not accept input sample (force_idr=false, pending=0)
2026-12-13T12:08:11.414365Z  INFO fluxdesk_core::pipeline: host pipeline stats (2s): cap=81 enc=42 idr=0 send_ok=42 send_drop=0 max_shards=73 in_ev=251 need_idr=false | cap=1.7ms csc=0.2ms enc=11.8ms pack=0.1ms rtt=5.5ms 10092kbps 21fps
2026-12-13T12:08:13.432852Z  INFO fluxdesk_core::pipeline: host pipeline stats (2s): cap=67 enc=46 idr=0 send_ok=46 send_drop=0 max_shards=72 in_ev=193 need_idr=false | cap=1.6ms csc=0.2ms enc=9.1ms pack=0.1ms rtt=5.9ms 8545kbps 18fps
2026-12-13T12:08:15.435759Z  INFO fluxdesk_core::pipeline: host pipeline stats (2s): cap=68 enc=49 idr=0 send_ok=49 send_drop=0 max_shards=63 in_ev=182 need_idr=false | cap=0.9ms csc=0.2ms enc=12.7ms pack=0.1ms rtt=4.1ms 7327kbps 26fps
2026-12-13T12:08:17.461296Z  INFO fluxdesk_core::pipeline: host pipeline stats (2s): cap=59 enc=57 idr=0 send_ok=57 send_drop=0 max_shards=73 in_ev=107 need_idr=false | cap=3.0ms csc=0.3ms enc=10.1ms pack=0.0ms rtt=10.2ms 6301kbps 30fps

# 3200x2000@60fps：高负载拖动时 csc=6.7-15.2ms, enc=16.5ms，约 78% 帧被拒收
2026-12-13T12:07:17.092371Z  INFO fluxdesk_codec::windows_mft: MFT encoder configured: codec=Hevc 3200x2000@60fps 28000kbps async=true d3d11_bound=true isolated_dev=true
2026-12-13T12:07:26.273748Z  INFO fluxdesk_core::pipeline: host pipeline stats (2s): cap=59 enc=13 idr=0 send_ok=13 send_drop=0 max_shards=56 in_ev=230 need_idr=false | cap=0.8ms csc=15.2ms enc=16.3ms pack=0.1ms rtt=5.4ms 1975kbps 6fps
2026-12-13T12:07:28.305958Z  INFO fluxdesk_core::pipeline: host pipeline stats (2s): cap=65 enc=14 idr=0 send_ok=14 send_drop=0 max_shards=73 in_ev=243 need_idr=false | cap=1.0ms csc=6.7ms enc=16.5ms pack=0.1ms rtt=9.4ms 2383kbps 7fps
```

### 5.2 主控端日志关键片段（Client: Radeon RX 560 XT）

```text
# 1080p@60fps：稳定 90-124 帧 / 2s，dec=0.2-0.8ms，ren=0.4-1.6ms，loss=0.0%
2026-12-13T12:06:11.949201Z  INFO fluxdesk_core::pipeline: client decode stats (2s): rx=124 skip_wait_idr=0 gap_reset=0 dec_ok=124 dec_none=0 awaiting_idr=false last_fid=Some(816) | dec=0.6ms ren=0.0ms rtt=3.2ms
2026-12-13T12:06:15.287179Z  INFO fluxdesk_gpui::stream::video_renderer::win32_impl: client render stats (2s): ok=116 sub=2 present_hr=0x00000000 ren=0.8ms video=1920x1080 client=1808x1104
2026-12-13T12:07:01.762895Z  INFO fluxdesk_core::pipeline: client decode stats (2s): rx=117 skip_wait_idr=0 gap_reset=0 dec_ok=117 dec_none=0 awaiting_idr=false last_fid=Some(1672) | dec=0.8ms ren=0.0ms rtt=4.1ms

# 2560x1440@60fps：主控端解码渲染极快（dec=0.3-0.9ms, ren=0.3-1.7ms），但收帧仅 37-64 帧 / 2s
2026-12-13T12:08:05.327808Z  INFO fluxdesk_core::pipeline: client rx stats (2s): dg=1461 assembled=37 kf=0 queue_drop=0 in_sent=213 loss=0.0%
2026-12-13T12:08:05.534232Z  INFO fluxdesk_gpui::stream::video_renderer::win32_impl: client render stats (2s): ok=43 sub=0 present_hr=0x00000000 ren=0.4ms video=2560x1440 client=2560x1351
2026-12-13T12:08:13.488209Z  INFO fluxdesk_core::pipeline: client decode stats (2s): rx=49 skip_wait_idr=0 gap_reset=0 dec_ok=49 dec_none=0 awaiting_idr=false last_fid=Some(2567) | dec=0.8ms ren=0.0ms rtt=2.7ms
2026-12-13T12:08:17.541739Z  INFO fluxdesk_core::pipeline: client decode stats (2s): rx=62 skip_wait_idr=0 gap_reset=0 dec_ok=62 dec_none=0 awaiting_idr=false last_fid=Some(2672) | dec=0.7ms ren=0.0ms rtt=6.1ms
```
