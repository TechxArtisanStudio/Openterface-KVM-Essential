# Openterface KVM Essential 精简版跨平台 KVM 计划方案

| 项目 | 内容 |
|---|---|
| 目标 | 用 Rust + Openterface_Core 实现仅含视频流、音频、串口、HID 功能的精简版 KVM 主机软件 |
| 参考实现 | `../Openterface_QT`（Qt6/C++，Windows/Linux）、`../Openterface_QT/third_party/Openterface_Core` |
| Core 基线 | `third_party/Openterface_Core` master @ `599931189fe50b8d1fdfd6ecbe71e1ebc0345fde` |
| 目标平台 | Windows、Linux、macOS（三平台并行） |
| 支持设备 | Mini-KVM（Gen1）、KVM-GO（Gen3）、V3 |
| 更新日期 | 2026-12-21 |
| 状态 | 进行中（Phase 0 骨架完成；macOS Phase 1 串口链路与输入包、Phase 2 设备发现/匹配/芯片 HID/USB 模式、Phase 3 视频采集与预览、Phase 4 音频回环、Phase 5 键鼠输入捕获与映射、Phase 6 会话编排/热插拔/基础 UI 完成并真机 `--hardware` 34 passed/0 failed；Phase 6 真机 UI 拔插/角色切换与 Windows/Linux 后端待验证） |

---

## 1. 范围与决策

### 1.1 已确认的决策（2026-12-16）

| 编号 | 决策 |
|---|---|
| D1 | 一次性支持 Mini-KVM / KVM-GO / V3 三种设备代际 |
| D2 | 视频采集使用三平台原生后端（Windows: Media Foundation；Linux: V4L2；macOS: AVFoundation），不引入 FFmpeg/GStreamer |
| D3 | 保留视频芯片 HID 配置（检测、寄存器读写、启动初始化、输入状态轮询）与 USB host/target 模式切换 |
| D4 | Windows / Linux / macOS 三平台并行开发与验证 |
| D5 | 保留音频播放（target 音频→主机扬声器回环），与视频一致使用三平台原生音频后端，不做主机→target 麦克风直通 |

### 1.2 范围内功能

- **视频**：UVC 采集（优先 MJPEG 1920x1080@30，回退 720p30 / YUYV）、解码、显示、全屏、宽高比保持、无信号提示、断线重连
- **音频**：设备 UAC 音频输入（target 音频）→ 主机默认扬声器回环播放；格式协商与必要的重采样/声道转换；音量滑块与静音、切换时淡入淡出防爆音；音频设备枚举/匹配与热插拔重连
- **串口**：设备枚举与匹配、CH9329 / CH32V208 识别、波特率处理、DTR 控制、读线程与粘包解析、串口热插拔重连
- **HID**：视频芯片 HID feature report 传输（三平台原生/封装）、芯片检测、寄存器读写（`op_video_chip_controller_*`）、启动初始化（GPIO0/SPDIFOUT 同步，否则视频黑帧）、视频输入状态轮询（HDMI 连接/分辨率/帧率）
- **输入**：键盘（物理键→HID、修饰键、自动重复、失焦释放）、鼠标绝对模式（窗口坐标→0..4096）、鼠标相对模式（指针锁定）、按钮/滚轮；主机按键映射到 Core 输入包构建
- **USB 模式**：host/target 切换与状态（CH32V208 串口 0x17；MS21xx HID 寄存器；CH9329 路径按现有实现验证）
- **会话**：连接状态机、热插拔检测（轮询 + 去抖）、重连、基础 UI（视频窗口 + 精简状态栏/切换控件 + 音量/静音）

### 1.3 非目标（本阶段不做）

- 主机→target 麦克风直通、录音/音频文件输出、音效处理
- 固件刷写、自定义 EDID 编辑、工厂复位
- 脚本/宏引擎（Core 宏解析 API 保留可用，不做 UI/执行器）
- MCP/本地服务、AI 聊天、录制/截图
- KeyMod 设备支持（Core profile 已有，后续可扩）
- 多语言 UI（已由 [UI_MultiLanguage_Plan.md](UI_MultiLanguage_Plan.md) 单独立项，Phase 1–3 已落地：13 种语言目录齐备，双平台手动走查待补）、复杂设置页、安卓/移动端
- 硬件解码（CUDA/QSV/VideoToolbox）——先做软件解码并测量性能，不满足再评估

---

## 2. 设备矩阵

| 设备 | USB 标识 | 视频芯片 | 串口芯片 | 备注 |
|---|---|---|---|---|
| Mini-KVM（Gen1） | 复合 `534D:2109`（HID+Camera+Audio）+ 串口 `1A86:7523` | MS2109 | CH9329 | 串口独立端口；芯片 HID 在视频复合设备内 |
| KVM-GO（Gen3） | 复合 `345F:2132`（HID+Camera+Audio）+ 串口 `1A86:FE0C` | MS2130S | CH32V208 | 串口与视频可能不在同一 USB 端口链 |
| V3 | 复合 `345F:2109`（HID+Camera+Audio）+ 串口 `1A86:FE0C` | MS2109S | CH32V208 | 寄存器映射按 MS2109S |

音频说明：三款设备的音频接口都在视频复合设备内（UAC），主机侧表现为 USB 音频输入设备（旧实现按设备描述含 `Openterface` 且配合端口链匹配，见 `../Openterface_QT/host/audiomanager.cpp`）。Core 仅有 `OP_CAPABILITY_AUDIO_CAPTURE`、`OP_DEVICE_IF_AUDIO` 与 `audio_path` 字段，没有音频 I/O 实现，需由 Rust 前端完整实现。

代号与 Core 对应：`op_profile_find_by_id("mini-kvm" / "kvm-go" / "kvm-go-gen3" / "kvm-go-v3")`，详见 `../Openterface_QT/third_party/Openterface_Core/src/profile/profile.c`。

已知串口规则（来自 Core `serial_chip_types.h`）：

- CH9329：默认 9600，支持 9600 / 115200，支持命令式配置
- CH32V208：仅 115200，不支持命令式配置，支持串口 0x17 USB 切换

---

## 3. 架构与技术选型

### 3.1 总体结构

```
┌──────────────────────────────────────────────────────────────┐
│ app (eframe/egui + wgpu)                                     │
│   视频显示 · 音量/静音 · 状态栏 · USB 切换 · 全屏 · 指针捕获  │
└───────────────┬──────────────────────────────────────────────┘
                │ 事件/状态（channel）
┌───────────────▼──────────────┐   ┌───────────────────────────┐
│ kvm（会话编排）               │   │ input（输入映射）           │
│  Discover→Open→Init→Ready    │◄──┤ winit KeyCode/Mouse → Core │
│  重连/去抖 · 状态轮询 · USB  │   │ 输入包（键盘/鼠标/媒体键） │
└───────┬───────────┬──────────┘   └─────────────┬─────────────┘
        │           │                            │
┌───────▼─────┐ ┌───▼──────────┐   ┌────────────┐ │ ┌──────────────────┐
│ video       │ │ platform     │   │ audio      │ │ │ core（Rust 封装） │
│ 原生后端     │ │ 枚举/匹配    │   │ UAC采集→   │ └►│ core-sys FFI      │
│ MF/V4L2/AVF │ │ HID/串口/音频│◄─►│ 扬声器回环  │   │ Openterface_Core  │
│             │ │ 后端         │   │ WASAPI/ALSA│   └──────────────────┘
└─────────────┘ └──────────────┘   │ /CoreAudio │
                                   └────────────┘
```

### 3.2 Cargo workspace 布局

```
Openterface KVM Essential/
├── Cargo.toml                  # workspace
├── rust-toolchain.toml         # 固定 stable 版本
├── third_party/Openterface_Core/  # git submodule（固定 SHA）
├── crates/
│   ├── core-sys/               # Core C 源编译（cc）+ bindgen 绑定；无业务逻辑
│   ├── core/                   # 安全封装、DeviceInfo 构造、backend trait 与 vtable 桥接
│   ├── platform/               # 设备枚举与匹配、HID/串口 OS 实现、热插拔轮询
│   │   src/{linux,windows,macos}.rs + match_rules.rs（纯逻辑）
│   ├── input/                  # 键鼠事件→HID usage→Core 包构建；坐标映射
│   ├── video/                  # VideoSource trait + 帧管道；v4l2/windows_mac/macos_avf
│   ├── audio/                  # AudioSource/AudioSink trait + 音频管道；wasapi/alsa/coreaudio
│   ├── kvm/                    # Session 状态机、芯片/串口/视频/音频编排、USB 模式
│   └── app/                    # 可执行文件：egui UI + 诊断子命令 --probe
├── docs/
│   └── Openterface-KVM-Essential_Plan.md
└── tests/fixtures/             # golden 字节向量、样例 MJPEG 帧
```

### 3.3 Core FFI 策略

- **构建**：`core-sys/build.rs` 用 `cc` crate 按 `third_party/Openterface_Core/CMakeLists.txt` 的源文件清单编译（11 个核心 C 文件 + native 层 11 个 C 文件），不依赖 cmake；`bindgen` 生成绑定（`--allowlist` 限定 `op_*`/`OP_*`）。
- **ABI 安全**：所有 C 回调 trampoline 内 `catch_unwind`，禁止 panic 跨 `extern "C"`；Core 分配的内存由 Core 的 release/destroy 函数释放（`op_hid_device_session_destroy`、`op_video_chip_controller_destroy`、`op_native_transport_release` 等）。
- **后端注册**：Rust 构造静态 `op_platform_backends_t`（`op_platform_hid_backend_t` + `op_platform_serial_backend_t`），在 `main` 最早阶段调用 `op_core_register_platform_backends`（参考 `../Openterface_QT/core/qt_platform_backend.cpp`）。
- **包体/校验规则**：与 Core 一致，直接用 `op_input_build_*` 返回的完整包（含末尾 checksum）发送，**禁止二次追加 checksum**（参考 `../Openterface_QT/target/InputAdapter.cpp` 的 body 封装与发送层契约；Rust 侧以“构建即完整包”为单一规则并用测试锁死）。
- **串口 transport**：注册后端后通过 `op_native_transport_init_serial` 初始化 `op_transport_t`，收发走 `op_transport_write/read`；Core 的 serial backend 只有 open/close/read/write，波特率切换、DTR、热插拔重连、读线程由 Rust 前端实现（`native_entry.c` 的 control 返回 NOT_SUPPORTED）。

### 3.4 关键约束与已知坑（来自现有实现，实施时必须遵守）

| 主题 | 约束 | 依据 |
|---|---|---|
| 启动初始化 | 必须打开芯片 HID 并完成初始化（读 GPIO0→同步 SPDIFOUT），否则采集设备出合法但全黑的帧 | `../Openterface_QT/main.cpp:403`；`../Openterface_QT/video/videohid.cpp` `VideoHid::start()` |
| Windows HID 打开 | 必须 `GENERIC_READ` + `FILE_FLAG_OVERLAPPED`，只请求读权限；feature 请求失败时按 report id 0x00/0x01 回退重试 | `../Openterface_QT/core/qt_hid_context.cpp:35` |
| 串口 DTR | 打开后关闭 DTR，避免 CH9329/CH340 被复位/误动作；USB 切换时按现有流程操作 DTR | `../Openterface_QT/serial/SerialPortManager.cpp:2398,3496` |
| 串口独占 | Windows 串口独占，进程内保证唯一句柄，Core transport 复用该句柄，不二次打开 | `docs/Openterface_Core_Integration_Summary.md`（旧仓库） |
| 包校验 | 发送层只追加一次 checksum；`op_ch9329_parse_packet` 要求长度严格相等，接收层按 header len 裁剪并保留“校验错仍可用 / 忽略尾随字节”的容错 | 旧仓库 `serial/ProtocolAdapter.cpp`、`tests/core_integration/tst_protocol_adapter.cpp` |
| 芯片检测 | `op_video_chip_detect_from_device` 优先 `chip_hint`，否则按 VID/PID 或 hid_path 中的 `345F:2132`→MS2130S、`345F:2109`→MS2109S、`534D:2109`→MS2109；构造 DeviceInfo 时必须正确填 `vendor_id/product_id/chip_hint/protocol_flags/capabilities/hid_path/serial_path/camera_path` | `third_party/Openterface_Core/src/chip/chip_detector.c` |
| USB 切换 | CH32V208 走串口 0x17（`op_usb_mode_serial_provider`）；MS21xx 走 HID 寄存器（spdifout 位，旧固件阈值 `24081309` 决定 bit 0x10/0x01）；CH9329 路径需在真机验证（旧实现为发命令 + DTR toggle） | `third_party/Openterface_Core/src/usb_mode/*`；`serial/SerialPortManager.cpp:3496-3603` |
| Linux 重枚举 | USB 重枚举后 hidraw 序号、video 节点、tty 节点都会变；禁止缓存设备路径，必须按 VID/PID + 属性重新枚举；视频切换后需等待约 1500ms | `video/transport/LinuxHIDTransport.cpp`；`host/cameramanager.cpp:261-265` |
| 热插拔 | 断线时释放 transport（`op_native_transport_release`）并在重连后重新绑定；RTS/DTR 复位前先检查端口存活 | 旧仓库 `docs/Openterface_Core_Integration_Summary.md` §6 |
| 音频方向 | 仅 target→host：捕获 Openterface UAC 输入设备并播放到主机默认扬声器；不要使用系统默认输入设备，找不到 Openterface 音频设备时保持静音 | `../Openterface_QT/host/audiomanager.cpp:33-98` |
| 音频格式/防爆音 | 优先输入设备 preferredFormat，其次 48000Hz/2ch/Int16，再退 44100Hz；输出不支持时重采样/转换；启动与设备切换先静音再淡入，断开时淡出；禁止找不到输出设备时崩溃 | `../Openterface_QT/host/audiomanager.cpp:592-735`、`host/audiothread.cpp` |
| 音频关闭安全 | 旧实现退出时曾出现音频对象跨线程销毁崩溃（强制 terminate/泄漏规避）；Rust 侧音频线程单一所有者，Drop 顺序先停流再释放设备句柄，不跨线程销毁 | `../Openterface_QT/host/audiothread.cpp:42-84` |

### 3.5 平台实现矩阵（三平台并行）

| 子系统 | Windows | Linux | macOS |
|---|---|---|---|
| HID feature | `windows-sys`：`CreateFileW(GENERIC_READ, FILE_FLAG_OVERLAPPED)` + `HidD_SetFeature`/`HidD_GetFeature`，失败回退 report id 0/1；枚举用 `SetupAPI`/`hidapi` | `hidapi`（static hidraw）或直接 `/dev/hidraw*` + `HIDIOCSFEATURE/HIDIOCGFEATURE`；匹配 `/sys/class/hidraw/*/device/uevent` | `hidapi`（IOKit）优先；feature report 行为 Phase 0 验证，异常则直连 `objc2-io-kit` |
| 串口 | `serialport` crate；阻塞/超时读线程；DTR 控制；Windows 独占 | `serialport` crate；`/dev/ttyACM*` 按 VID/PID 匹配；dialout 权限/udev 说明 | `serialport` crate；`/dev/cu.*`；CH340/CH9329 驱动与命名 Phase 0 实测 |
| 视频枚举 | MF `IMFActivate` 设备符号链接含 `VID_xxxx&PID_xxxx`；按 Openterface VID/PID 匹配 | `/sys/class/video4linux/videoN`（name、VID/PID、bus_info）；优先取采集节点 | `AVCaptureDeviceDiscoverySession`；VID/PID 需 IOKit 辅助映射（Phase 0 验证）；TCC 摄像头权限 + `Info.plist` |
| 视频采集 | MF `IMFSourceReader`；协商 MJPG（1920x1080@30）→回退 1280x720@30 / YUYV / NV12；解复用错误处理 | V4L2 ioctl mmap streaming（`v4l` crate 或 `nix` 直调）；`V4L2_PIX_FMT_MJPEG` 优先，YUYV 回退；`poll` 超时 | `objc2-av-foundation`：`AVCaptureSession` + `AVCaptureVideoDataOutput`（BGRA 或逐帧 MJPEG）；GCD 队列 |
| 解码/转换 | MJPG 用纯 Rust `zune-jpeg`（或 `turbojpeg` 绑定，实测后定）；YUYV/NV12→RGB 用 SIMD | 同左 | AVFoundation 直接输出 BGRA（可省解码） |
| 渲染 | `eframe/egui`（wgpu）：视频帧上传纹理、等比缩放/黑边、全屏 | 同左（X11/Wayland） | 同左（Metal via wgpu） |
| 音频枚举/匹配 | WASAPI `IMMDeviceEnumerator`/`IMMDevice`：按 endpoint 属性、设备实例 ID（USB VID/PID 或容器 ID，必要时 friendly name 含 `Openterface`）匹配；默认渲染端点作输出 | ALSA（`alsa` crate）或 Pulse/PipeWire：按 `/proc/asound/card*/usb` 的 VID/PID + PCM 名称匹配 Openterface；输出走 default/PipeWire sink | CoreAudio HAL（`objc2-core-audio`/AudioUnit）：枚举 USB 音频设备，按名称 + IOKit VID/PID 映射；输出用系统默认输出设备 |
| 音频采集/播放 | WASAPI shared mode（`IAudioClient` + `IAudioCaptureClient`/`IAudioRenderClient`），`windows` crate | ALSA PCM 捕获 + 播放双句柄线程（或 libpulse 绑定）；用户需在 `audio` 组 | CoreAudio AudioUnit/HAL 回调（实时线程只拷贝、不分配）；需麦克风 TCC 权限与 `NSMicrophoneUsageDescription` |
| 键鼠捕获 | winit 窗口事件 + 指针锁定 `CursorGrabMode::Locked` + `DeviceEvent::MouseMotion` | 同左；Wayland 指针锁定能力实测，不可用回退绝对模式 | 同左；窗口内事件无需辅助功能权限；Command→GUI 修饰键 |
| 权限/打包 | 无额外驱动（CH340 异常时提示装驱动）；zip/安装包 | udev 规则（hidraw/video/tty）；deb/AppImage | 必须 `.app` bundle + `NSCameraUsageDescription`；ad-hoc/正式签名与公证 |

产品 UI 选型：`eframe/egui`（逻辑 UI 轻量，全屏与纹理上传简单）；平台事件可用 `eframe` 自带 `winit` 接入键盘/指针锁定。

### 3.6 音频链路设计

```
Openterface UAC 输入（target 音频）
  → 采集线程（原生后端，preferredFormat 或 48kHz/2ch/Int16 回退 44.1kHz）
  → 有界环形缓冲（目标缓冲 40–80ms）
  → 音量增益 / 静音 / 淡入淡出
  → 格式转换（必要时重采样、声道映射）
  → 输出线程（主机默认扬声器）
```

要点：

- 仅做 target→host 回环播放：不混音、不录音、不做主机→target 麦克风直通；找不到 Openterface 音频输入设备时保持静音并上报状态，绝不退回系统默认麦克风。
- 音频生命周期独立于视频/串口：设备热插拔时淡出→停流→释放句柄，重新出现后重开；音频故障不影响视频与键鼠控制。
- 欠载补静音避免断流/爆音；缓冲设上限防止延迟膨胀；UI 提供音量滑块（0–100%）与静音开关，首次连接默认静音后淡入。
- 关闭顺序有严格约束：由音频线程单一所有者负责停流与释放设备句柄，避免旧 Qt 实现里跨线程销毁导致的退出崩溃（见 §3.4）。
- macOS 采集 USB 音频会触发麦克风 TCC 授权：`.app` 的 `Info.plist` 需同时包含 `NSCameraUsageDescription` 与 `NSMicrophoneUsageDescription`；拒绝授权时仅音频静音，不影响视频与控制。
- Core 无音频协议实现，`audio` crate 独立完成；Core 侧仅使用 `OP_CAPABILITY_AUDIO_CAPTURE` 与 `DeviceInfo.audio_path` 做能力描述。

---

## 4. 测试策略

### 4.1 分层

1. **单元测试（`cargo test`，三平台 CI 必跑）**
   - 协议/包体 golden 字节、checksum 只追加一次、输入映射表、设备匹配规则表、坐标映射、串口接收裁剪容错、芯片检测规则、USB 模式状态、视频格式协商决策表、帧队列丢旧帧行为、音频格式协商决策表、环形缓冲欠载/溢出、增益与淡入曲线
2. **集成测试（mock/进程内假设备，三平台 CI 必跑）**
   - `MockHidBackend`：实现 vtable，内存寄存器表 + 预设响应；跑 Core `op_video_chip_controller_*` / `op_usb_mode_*` / `op_video_status_poller_*`，逐字节比对 HID feature 请求序列
   - `MockSerialEndpoint`：记录写入字节、注入响应（键盘回显、GET_INFO、USB_SWITCH、粘包、坏校验）；跑 Core transport + 输入包 + 接收解析全链路
   - `FakeVideoSource`：固定 MJPEG 帧序列/丢帧/断线；测帧管道、重连
   - `FakeAudioSource`/`FakeAudioSink`：生成正弦测试音，验证采集→缓冲→增益→转换→输出字节流、欠载静音、淡入淡出包络、设备移除/重连
   - `Session` 状态机：假后端注入断线/重连/延迟，验证去抖、释放与重绑顺序
3. **真机测试（本地、opt-in，不阻塞 CI）**
   - `#[ignore]` + 环境变量（如 `OPF_LIVE_SERIAL=COM3`、`OPF_LIVE_HID_...`），参考旧仓库 `tests/core_integration/tst_target_status_live.cpp` 的手动工具模式
   - 每阶段验收表 + Phase 8 全设备矩阵
4. **Golden 向量来源（从旧仓库移植到 `tests/fixtures/`）**
   - `../Openterface_QT/tests/core_integration/tst_input_adapter.cpp`（28 例）
   - `tst_protocol_adapter.cpp`（23 例）
   - `tst_script_packets.cpp`（8 例，选择性移植宏/包体用例）
   - `tst_chip_register.cpp`（9 例）、`tst_chip_controller.cpp`（12 例）
   - `tst_platform_backend.cpp`（22 例，mock 语义）
   - `tst_serial_transport.cpp`（14 例）
   - `tst_core_watchdog.cpp`（8 例，可选，watchdog 属后续）
   - 旧测试文件保持只读参考，不在旧仓库修改
   - 音频无既有测试可移植，在 `tests/fixtures/` 新增正弦波/静音 PCM 样例与期望输出 hash，作为音频管道 golden

### 4.2 测试矩阵（按阶段累计）

| 阶段 | 单元测试 | 集成测试（mock） | 真机验证 |
|---|---|---|---|
| P0 | FFI 常量/layout、Core version/link | backend vtable 桥接（mock） | Win/Linux `--probe`；macOS 编译/枚举 |
| P1 | 输入包 golden、解析裁剪、芯片识别、波特率规则 | 串口收发 + 键鼠包 + GET_INFO | Win/Linux target 收到键盘/鼠标；macOS 串口读写 |
| P2 | 匹配规则 fixture、芯片检测、USB 模式分支 | HID 寄存器序列 golden、USB 切换 mock | 三平台三设备：检测/寄存器/状态/USB 切换 |
| P3 | 格式协商、MJPEG 解码 golden、帧队列丢弃 | FakeVideoSource 帧管道/断线重连 | 三平台三设备 1080p30 显示、HDMI 拔插、重连 |
| P4 | 音频格式协商、环形缓冲欠载/溢出、增益/淡入淡出包络、音频设备匹配 | FakeAudioSource/Sink 正弦波回环、格式转换 golden、设备移除/重连 | 三平台三设备：target 音频可听、无声不爆音、静音/音量、热插拔恢复 |
| P5 | 键位表 golden、绝对坐标边界、鼠标增量和分片 | 输入→包→mock 串口全链路 | 三平台 target 键鼠操作（含组合键、失焦释放、捕获切换） |
| P6 | 会话状态机、去抖/重连时序 | 假设备注入拔插、释放/重绑 | 三平台运行中拔插恢复、USB 切换 |
| P7 | — | — | 三平台 CI 产物安装/启动 |
| P8 | — | — | 全设备×全系统矩阵、延迟/CPU/长稳测试 |

---

## 5. 分阶段计划

> 每个阶段完成标准：对应测试全部通过并汇报数量；`cargo fmt --check`、`cargo clippy -- -D warnings`、三平台 `cargo build` 全绿；进度勾选同步更新本文档。

### Phase 0 — 仓库骨架、Core FFI 与三平台可行性 spike

**目标**：证明 Rust 能编译链接 Core、实现 backend vtable，并在三平台完成枚举与最小硬件 I/O。

**代码改动**
- [x] 添加 submodule `third_party/Openterface_Core` 并固定在 `599931189fe50b8d1fdfd6ecbe71e1ebc0345fde`
- [x] 创建 Cargo workspace、`rust-toolchain.toml`、7 个 crate 骨架
- [x] `core-sys`：`build.rs`（`cc` 按 Core 源清单编译 + `bindgen`）；导出 `op_*` FFI；测试链接 `op_core_version`
- [x] `core`：`HidBackend` / `SerialBackend` trait + `op_platform_hid_backend_t`/`op_platform_serial_backend_t` vtable 桥（`catch_unwind`）；`DeviceInfo` RAII 构造器；`MockHidBackend`/`MockSerialEndpoint`
- [x] `platform`：枚举接口 + 三平台枚举初版（HID VID/PID、串口端口、摄像头设备名/路径）
- [x] `app`：`--probe` 子命令打印 Core 版本、枚举结果与匹配到的代际
- [x] 文档：`docs/platform-notes.md` 记录 spike 实测结论（见 §7 待验证清单）

**测试**
- [x] 单元：FFI 结构体尺寸/常量断言（对照 `include/openterface/*.h` 关键宏）；Core link 测试
- [x] 集成：mock backend 注册后调用 `op_hid_device_session_*` / `op_native_transport_init_serial` 成功；未注册返回 `OP_STATUS_NOT_SUPPORTED`
- [ ] 真机：Windows/Linux 用 `--probe` 识别 Mini-KVM/KVM-GO/V3 的 VID/PID 与节点；macOS 至少编译 + 枚举，有真机则完成 HID feature 读写与串口打开验证
  - 进度（2026-12-16）：KVM-GO 真机 macOS 已完成 `--probe` 识别（`345F:2132` + `1A86:FE0C`）、MS2130S HID feature 读寄存器与串口 `0x17` 查询（`--hardware` 29 passed/0 failed：HDMI/固件 25.05.22.10/2560x1440@59.97/SPDIFOUT/USB 模式 target）；串口静默根因定位为官方固件 `USBD_Status_In()` 处理 `SET_LINE_CODING` 时取消 EP3 却不清 `USBD_Endp3_Busy`（响应通道永久卡死），以及 macOS tty `tcsetattr` 后首条命令易丢；macOS 后端在 `open` 内加入探测重试与 `0x31 CMD_SYSTEM_RESET` 软复位重枚举自动恢复（真机 8/8、复位后 3/3 通过）。详见 `docs/platform-notes.md` §3.4

**验收标准**
- 三平台 `cargo build --all-targets` 与 `cargo test` 通过
- Windows/Linux 可枚举出正确的视频/串口/HID 节点；HID feature 读取芯片寄存器成功（如 MS2109 0xFA8C）
- spike 结论清单逐项有“可行/风险/替代方案”的记录

> Phase 0 进度（2026-12-16）：仓库骨架、Core FFI、mock backend 桥接与各 crate 纯逻辑/Fake 测试已完成；macOS 本机 `cargo build --all-targets`、`cargo test --workspace`（93 个测试）、`cargo fmt --check`、`cargo clippy --all-targets -- -D warnings` 全绿。已实现 macOS 真实后端（IOKit HID + POSIX 串口）与 `--hardware` 真机诊断子命令，并在 KVM-GO（Gen3）上跑通 MS2130S HID 读写与串口诊断（修复 Core 固定 11/65 字节请求与 HID 描述符 9 字节 Feature report 不匹配导致设备挂死；串口后端以 `0x17` 探测重试 + `0x31` 软复位重枚举自动恢复固件 `USBD_Endp3_Busy` 卡死与 tty 首条丢包，真机 8/8、复位后 3/3、`--hardware` 29 passed/0 failed，详见 `docs/platform-notes.md` §3.4）。Windows/Linux 构建与 Mini-KVM/V3 真机 spike 尚未执行。

---

### Phase 1 — 串口链路与输入包（三平台并行）

**目标**：通过 Core 输入包 + 串口控制 target 键鼠，三平台串口后端可用。

**代码改动**
- [x] `platform` 串口实现（macOS 已完成，Windows/Linux 待实现）：POSIX termios 打开/关闭（`ENOENT/ENODEV/ENXIO→NotFound`、`EACCES/EPERM/EBUSY→Busy`、`ETIMEDOUT→Timeout`），后台读线程 `poll(50ms)` + `mpsc` 传递、首块超时 + 60 ms 帧空闲聚合、`write` 持锁串行化、动态波特率（device hint → 芯片默认 → 9600）、打开前后清 DTR（`TIOCMBIC/TIOCMBIS`）、断线/挂起检测（返回 `Status::Io`）；保留 CH32V208 open 探测重试与 `0x31` 软复位恢复
- [x] `core`：`SerialBackend` 注册与 Core transport（`op_native_transport_init_serial`）封装 `op_transport_write/read`；`MockSerialBackend` 支持 GET_INFO / GET_PARA_CFG / SET_PARA_CFG / CMD_RESET / `0x17` / 键鼠媒体 ACK 自动应答、FIFO 流读取、波特率失配与断线模拟
- [x] `kvm` 串口会话（`kvm::serial::SerialSession`）：按 VID/PID 识别 CH9329 / CH32V208；CH9329 波特率 9600/115200 探测与命令式切换（`SET_PARA_CFG` + 50 ms + `CMD_RESET` 重开验证）；CH32V208 固定 115200；打开失败/占用/权限错误映射；`GET_INFO` / `GET_PARA_CFG` / `0x17` USB 模式查询与切换；`send_packet` 原样发送并校验 checksum 单次性
- [x] 接收解析：`StreamParser` 按 header len 裁剪 + `parse_ch9329_packet_lenient` + 保留旧容错语义（垃圾跳过、尾随 `0x57` 保留、坏校验仍出帧、最大 255 字节负载），内部为有界 `Vec`+`drain`（等价环形缓冲，最大帧长 261 字节）
- [x] `input`：键盘状态机（最多 6 键、可传 CH9329 workaround flag 的 `press_char_with_flags`/`press_named_with_flags` 等）、鼠标绝对/相对包构建调用 `op_input_build_*`、`MediaState`/`AppleFnState` 媒体与 Apple 功能键封装；校验仅一次（完整包直发）
- [x] `tests/fixtures`：新增 `input_golden.json` 与 `protocol_golden.json`，覆盖键鼠/媒体/Apple Fn/workaround/控制帧 golden 字节（本机旧 QT 仓库无 `tst_input_adapter.cpp`/`tst_protocol_adapter.cpp`/`tst_script_packets.cpp` 文件，改由 Core `input_test.c` 参考向量与 Rust/Core 构建器逐字节对齐生成并锁定）

**测试**
- [x] 单元：键盘/鼠标/介质键/Apple Fn golden 字节；checksum 单次性（严格解析 + fixture 静态校验）；CH9329 workaround flag 差异；解析器（半包、任意逐字节分片、粘包、垃圾前缀、坏校验、超长/最大 255 长度字段、声明长度不足不提前出帧）
- [x] 集成：mock 串口自动回显校验写入字节序列；GET_INFO / GET_PARA_CFG 响应解析；SET_PARA_CFG+RESET 波特率切换；**串口 0x17 USB 切换包**报文与响应（mock）；`SerialSession` 芯片探测/命令流/断线错误映射
- [ ] 真机：Windows/Linux 发送单键、组合键、绝对鼠标移动/点击；macOS 串口打开与写入
  - 进度（2026-12-16）：macOS 已完成 `--hardware` 中接入 `SerialSession`（CH32V208 以固定 115200 打开、`GET_INFO` 版本 0x01、`0x17` 查询 target、写入 14 字节全零 key-release 键盘报告后再次 `GET_INFO` 确认链路存活），KVM-GO 真机连续 3 次 **34 passed, 0 failed (PASS)**（原 29 项 + 5 项 session 检查，elapsed 5.3–5.5 s）；CH9329（`1A86:7523`）无真机，仅 mock + QT 协议参考验证；Windows/Linux 串口后端与真机输入待实现/验证

**验收标准**
- [ ] 三平台编译+单测+集成通过（当前仅 macOS 完成编译/测试；Windows/Linux 待验证）
- [ ] Windows/Linux 真机上 target 能收到键盘输入和鼠标移动/点击（待验证）
- [x] 串口断线后能检测并报告 Disconnected（macOS 读线程 `POLLHUP/POLLERR` 置断开并返回 `Status::Io`，mock 单测 + 集成测试覆盖；重连在 Phase 6 完整化）

> Phase 1（macOS）进度（2026-12-16）：`cargo test --workspace` 127 个测试全部通过（app 15、audio 18、core 27、input 20、kvm 21、platform 19、video 7）；`cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings` 全绿。KVM-GO 真机 `--hardware` 连续 3 次 34 passed/0 failed，详见 `docs/platform-notes.md` §3.5。

---

### Phase 2 — 设备发现、匹配、芯片 HID 与 USB 模式

**目标**：三平台完成设备代际识别、芯片 HID 配置、视频输入状态和 USB host/target 切换。

**代码改动**
- [x] `platform/match_rules.rs`（纯逻辑）：代际匹配规则、复合设备 HID 接口选择（vendor-defined 接口）、串口匹配（VID/PID）、摄像头匹配（VID/PID + location）；输出 `MatchedDevice { profile, video_profile, serial_profile, device_id, video_node, serial_node, hid_path, serial_path, camera_path, serial_chip, video_chip, protocol_flags, interface_flags, default_baudrate, capabilities }`；`video_device_info`/`serial_device_info`/`control_device_info` 构造 Core `DeviceInfo`；`platform::enumerate_hid_interfaces`/`enumerate_serial_ports`/`enumerate_cameras` 提供输入快照
- [ ] `platform` HID 后端三平台：Linux hidraw ioctl；Windows `windows-sys`（读数权限 + OVERLAPPED + report id 回退）；macOS IOKit 已完成（Phase 0/1，见 `platform-notes.md` §3.4）
- [ ] `platform` 摄像头枚举与 VID/PID 匹配：macOS `system_profiler SPCameraDataType` 解析与 `select_camera` 已完成；Windows 符号链接、Linux sysfs 待实现
- [x] `kvm` 芯片会话：`ChipSession` 封装 `op_hid_device_session_create/open`、`op_video_chip_controller_create/detect/get_register_set/read/write`；启动初始化序列（GPIO0 读取→SPDIFOUT 同值同步，失败保留原状态不强制切 host）；HID 连续失败计数与降级策略（`ChipOptions`/`Degraded`/`reset_degradation`）
- [x] `kvm` 输入状态轮询：`InputStatusMonitor` 封装 `op_video_status_poller_create/poll`（默认 1s，可配置）；发布 HDMI 连接/分辨率/帧率事件并去重
- [x] `kvm` USB 模式：`UsbModeController` 绑定 `op_usb_mode_endpoint_*`（device/hid_session/transport/chip_controller）；`get/set`；路由 `SerialCommand`（CH32V208 `0x17` 优先）/`ChipRegister`（MS21xx SPDIFOUT 位，固件阈值 `24081309` 选 `0x10`/`0x01`）/`ChipRegisterWithDtrPulse`（CH9329 寄存器写 + DTR 脉冲钩子，无真机仅 mock）
- [x] `app --probe`：输出代际、芯片类型、匹配规则解析的 profile/`device_id`/HID/串口/摄像头路径/协议能力；固件版本、HDMI 状态、USB 模式保留在 `--hardware` 输出（需真实 HID/串口 I/O）；`app --hardware` 改用 `match_devices` 解析 video/serial profile 替换硬编码 `ms2130s-video`/`kvm-go-gen3`

**测试**
- [x] 单元：匹配规则表 fixture（三设备枚举快照 + 干扰设备：`match_rules` 8 测试）；芯片检测与寄存器表地址核对（MS2109/MS2109S/MS2130S，`chip_session`）；USB 模式分支（`usb_mode` + `usb_mode_controller`）
- [x] 集成：`MockHidBackend` 寄存器表驱动 Core chip controller，逐字节比对 feature report 序列（`chip_session` 12 测试：读/写尝试序列、回退、降级、启动同步、输入状态归一化）；mock 串口 USB_SWITCH 查询/设置（`usb_mode_controller` 7 测试：CH32V208 `0x17`、MS2130S/MS2109S 寄存器位、旧固件 bit、CH9329 DTR 脉冲、能力校验）
- [ ] 真机（三平台 × 三设备）：macOS KVM-GO（Gen3）已通过 `--probe`（匹配到 `device_id=345f:2132@00200000`、profile `kvm-go-gen3`、HID/串口/摄像头路径）与 `--hardware` 34 passed/0 failed；Mini-KVM/V3 与 Windows/Linux 真机待验证

**验收标准**
- 三平台能正确识别 Mini-KVM / KVM-GO / V3 并选择对应芯片寄存器表
- HID 寄存器读写成功率与旧实现一致；启动后视频不黑帧（配合 Phase 3 验证）
- USB 切换在三平台三设备均生效，状态可查询

> Phase 2（macOS 路径 + 跨平台纯逻辑）进度（2026-12-16）：`match_rules` 纯逻辑与 macOS 枚举输入接入（`enumerate_hid_interfaces`/`enumerate_serial_ports`/`enumerate_cameras`），`kvm` 新增 `chip.rs`/`video_status.rs`/`usb_mode.rs` 及 `SerialSession::transport()`；`--probe` 与 `--hardware` 已切换至 `match_devices`，`--probe` 输出 `logical_devices`（profile/paths/能力）。`cargo test --workspace` 全绿（app 16、audio 18、core 27、input 20、kvm 50、platform 35、video 7），fmt/clippy 通过；KVM-GO 真机 `--probe` 正确匹配 Gen3，`--hardware` **34 passed/0 failed (PASS)**（固件 25.05.22.10、模式 target）。Windows/Linux 枚举/HID/串口后端与真机由用户单独验证。

---

### Phase 3 — 三平台原生视频采集与显示（并行）

**目标**：三平台用原生后端采集 1080p30 视频并在窗口中低延迟显示。

**代码改动**
- [x] `video`：`VideoSource` trait、`Frame`、`LatestFrameSlot`（只保留最新帧）、错误模型（未授权/被占用/断开/超时）
- [ ] Windows 后端：MF SourceReader，设备枚举/协商（MJPG 1080p30 → 720p30 → YUYV/NV12），MJPG 解码（实测选 `zune-jpeg` 或 `turbojpeg`），断线错误恢复
- [ ] Linux 后端：V4L2 ioctl（`v4l` 或 `nix`），MJPG 优先 + YUYV 回退，`poll` 超时，mmap 缓冲管理，sysfs 匹配
- [x] macOS 后端：AVFoundation（实际以 `cc` 编译 Objective-C ARC shim + GCD 串行队列，`AVCaptureVideoDataOutput` 输出 BGRA）；TCC 权限请求与拒绝提示；开发期 `.app` bundle 与 `Info.plist` 脚本（`scripts/macos-bundle.sh`）
- [x] `app`：egui 渲染视频纹理（等比缩放/黑边/全屏）；FPS 与延迟统计（`--preview` 窗口 + `--video` 诊断）
- [x] 解码：统一输出 RGBA/BGRA（YUYV/NV12→RGB 转换函数，MJPEG 用 `zune-jpeg`，SIMD 可选）

**测试**
- [x] 单元：格式协商决策表（各后端可支持格式集合 → 选择结果）；`LatestFrameSlot` 覆盖/丢帧行为；MJPEG 解码 golden（样例 jpg → 尺寸与像素 hash）；YUYV→RGB 已知像素 golden
- [x] 集成：`FakeVideoSource` 驱动帧管道（正常帧、断线、恢复、切分辨率）；UI 侧只消费最新帧
- [ ] 真机（三平台）：Mini-KVM / KVM-GO / V3 1080p30 显示；HDMI 未接显示无信号；HDMI 拔插恢复；USB 重插恢复

**验收标准**
- 三平台真机稳定显示 1080p30，无明显花屏/黑帧
- 采集到显示延迟目标 ≤ 100ms（本机测量并记录），CPU 占用记录在案
- 无信号/断线有明确状态，不崩溃不卡死

> Phase 3（macOS 路径 + 跨平台纯逻辑）进度（2026-12-17）：`openterface-kvm-essential-video` 新增 `avf`（Objective-C ARC shim：`AVCaptureSession`/`AVCaptureVideoDataOutput` BGRA、GCD 串行投递队列、NSCondition 只保留最新帧、TCC 状态/请求、断线通知）、`avf_format`（AVFoundation 原始格式范围展开/去重/排序与协商）、`convert`（YUYV/NV12/BGRA/strided BGRA→RGBA/BGRA/RGB24）、`decode`（`zune-jpeg`，fixture JPEG golden）、`layout`（`letterbox` 等比黑边几何）、`pipeline`（`CapturePipeline` 后台采集线程、断线重连、无信号超时状态、统计）、`FakeVideoSource::with_size_limit`。`openterface-kvm-essential-app` 新增 `--video [--json] [--device] [--frames] [--timeout-ms] [--save-frame] [--save-frame-index]`（报告平台摄像头/AVF 设备/格式/协商/采集统计、PPM 导出、退出码 0/1/2/3/4/5/6 映射）与 `--preview [--device] [--log <path>]`（egui 0.32.3/eframe 0.32.3 `glow` 纹理显示、`letterbox` 黑边、F10/F11/Esc 全屏、状态栏 FPS/帧等待/丢帧/断线/无信号错误横幅、底栏 `seq`/`identical`/`age`、每秒诊断日志与帧指纹）。`scripts/macos-bundle.sh [debug|release]` 生成带 `NSCameraUsageDescription` 的 ad-hoc 签名 `target/Openterface KVM Essential.app`。`cargo test --workspace` **224 passed / 0 failed**（app 31、audio 18、core 27、input 20、kvm 50、platform 35、video 43；较 Phase 2 新增 video 36、app 15）。首次授权后实测修复一处闪退：AVFoundation 1080p30 格式 `maxFrameDuration=1000000/30000030` 略小于 `CMTimeMake(1,30)`，写入 max duration 抛 `NSInvalidArgumentException` 穿越 Rust 线程边界导致 abort；已改为按格式 `min/maxFrameDuration` 精确夹取，并为所有 Objective-C FFI 入口加 `@try/@catch` 转错误码，fmt/clippy 全绿；KVM-GO 真机 `--video` 正确枚举并协商 `1920x1080@30.000 YUY2`，但当前非交互终端/未授权 TCC 下权限请求被拒，报告 `authorization=not-determined`、`error_kind=permission_denied`、退出码 3；真机 1080p30 显示/延迟/拔插恢复需在已授权 `.app` 中由用户验证。随后用户反馈「视频流一直卡在第一帧」：本机以合成 1080p 帧源跑同一预览循环 8s（574 次 update、99 帧上屏、streaming）排除了 egui 重绘/纹理更新冻结，且无新崩溃报告；因沙盒终端 TCC 无摄像头授权无法直采真机，新增 `--log <path>` 诊断（AVF shim 异常/错误码/会话起停/每 30 帧推帧计数 + `--preview` 每秒 `delivered/shown/fps/seq/hash/identical_streak/ui_updates` + `--video` 报告），用于区分采集停流与 HDMI 源画面静止，待用户运行 `open "target/Openterface KVM Essential.app" --args --preview --log /tmp/op_preview.log` 后据日志定位修复。Windows MF / Linux V4L2 后端与真机按约定由用户单独验证。

---

### Phase 4 — 三平台原生音频链路（并行）

**目标**：三平台完成 target 音频捕获→主机默认扬声器回环播放，带音量/静音与热插拔恢复。

**代码改动**
- [x] `audio`：`AudioSource`/`AudioSink` trait、`AudioFormat`（采样率/声道/样本格式）、有界环形缓冲（目标缓冲 40–80ms）、增益/静音/淡入淡出、格式协商、必要的重采样（`rubato`）与声道映射
- [ ] Windows：WASAPI shared mode（`windows` crate：`IMMDeviceEnumerator`、`IMMDevice`、`IAudioClient`、`IAudioCaptureClient`/`IAudioRenderClient`）；匹配 Openterface 输入端点 + 系统默认渲染端点
- [ ] Linux：ALSA PCM（`alsa` crate）捕获与播放线程；用 `/proc/asound/card*/usb` 与 sysfs 匹配 Openterface USB 音频；在 PulseAudio/PipeWire 环境下验证（必要时补 libpulse/PipeWire 路径）；audio 组权限说明
- [x] macOS：CoreAudio HAL/AudioUnit（`objc2-core-audio`/AudioUnit），枚举并匹配 USB 音频设备（名称 + IOKit VID/PID）、使用系统默认输出设备；麦克风 TCC 权限请求与拒绝降级；`Info.plist` 增加 `NSMicrophoneUsageDescription`
- [x] `kvm`：音频会话生命周期（连接/断开/设备切换）、状态上报（audio_ok / 静音 / 权限不足）；与视频/串口故障解耦
- [x] `app`：音量滑块 + 静音开关 + 音频状态提示

**测试**
- [x] 单元：格式协商决策表（preferred → 48kHz/2ch/Int16 → 44.1kHz 回退 → 重采样）；环形缓冲欠载补静音/溢出丢帧；增益与淡入淡出包络；三平台音频设备匹配规则 fixture
- [x] 集成：`FakeAudioSource`/`FakeAudioSink` 正弦测试音回环输出期望 hash golden；48kHz 立体声→44.1kHz/单声道转换 golden；设备移除→淡出→停流→重连状态机；静音开关零输出
- [ ] 真机（三平台 × 三设备）：target 播放声音→主机默认扬声器输出；连接/切换/断开无爆音；静音与音量生效；音频设备拔插恢复；macOS 首次授权与拒绝授权两条路径（macOS 已完成 KVM-GO 枚举/匹配/打开/`streaming` smoke 与静音/音量参数；可闻输出、授权两条路径、热插拔与 Windows/Linux 真机待验证）

**验收标准**
- 三平台真机 target 音频正常回环到默认扬声器，无可闻爆音、无明显断流
- 找不到 Openterface 音频设备时保持静音，且不影响视频与键鼠；退出无崩溃、无音频线程挂起
- 音频链路延迟目标 ≤ 100ms（记录实测值）

> Phase 4（macOS 路径 + 跨平台纯逻辑）进度（2026-12-17）：`openterface-kvm-essential-audio` 新增 `matching`（`AudioDeviceDescriptor`、`parse_model_uid_vid_pid`、`OPENTERFACE_USB_IDS`、`match_audio_input` 仅匹配 Openterface USB 音频输入且绝不回退系统默认麦克风、`select_audio_output` 取系统默认输出、`negotiate_device_format` 设备标称采样率/声道→I16 回退表、`default_latency_ms`，7 单测）、`loopback`（`LoopbackProcessor` 有界环→`GainStage` 音量/静音/淡入淡出→`convert_channels`→`resample_linear`；`AudioLoopback` 后台线程单一所有者持有/停流/释放 source+sink，断线清环+`GainStage::reset`+重连+重新淡入，统计 `frames_read/written/underruns/overflows/resampled_chunks/disconnects/reconnects/source_errors/sink_errors/output_peak`；7 单测含正弦回环与 48k 立体声→44.1k 单声道 FNV-1a golden）、`native/audio_capture.{h,m}` + `build.rs`（`cc` 以 `-fobjc-arc -fblocks` 编译 Objective-C ARC shim，CoreAudio HAL 枚举设备 UID/名称/model_uid/manufacturer/transport/输入输出通道/采样率/默认输入输出，AUHAL 输入/输出 AudioUnit + 单生产者单消费者原子 FIFO（实时回调只拷贝），AVFoundation 麦克风 TCC 状态/请求（带超时），`O_APPEND` 日志行 `%.3f audio:`）、`macos`（`list_coreaudio_devices`/`default_output_uid`/`authorization_status`/`request_permission`/`CoreAudioSource`/`CoreAudioSink` 安全封装，`reconnect` 先释放再重开，`Drop` 释放；非 I16 拒绝）、`source.rs` trait 增加 `reconnect` 默认方法（Fake 实现为重新打开）、`gain.rs` 增加 `GainStage::reset`。`openterface-kvm-essential-kvm` 新增 `kvm::audio::AudioSession` 状态机（`Idle/Connecting/Streaming/Reconnecting/Failed/Stopped`、`AudioSessionEvent`（DevicesAvailable/DevicesLost/StreamStarted/StreamError/PermissionDenied/FadeInDue/SetMuted/SetVolume/Stop）、`AudioSessionStatus{audio_ok,muted,volume_percent,permission_denied,input_uid,output_uid,reconnect_attempts,last_error}`，首次连接默认静音后淡入、用户静音优先、断线淡出/重连/重试上限、权限拒绝仅音频静音、`Stop` 终态、`sync_from_stats` 镜像 loopback 状态；8 单测）。`openterface-kvm-essential-app` 新增 `--audio [--json] [--device <input-uid>] [--duration-ms <n>] [--volume <0-100>] [--mute] [--log <path>]`（`audio.rs` 报告模型/文本/JSON/退出码 0/1/2/3/4/5/6/`map_audio_error`，`macos_audio.rs` 枚举→匹配→默认输出→格式协商→TCC→打开→`AudioLoopback` 定时运行→统计，`--log` 同时开启 shim 日志并追加报告；非 macOS 返回 6）；`--preview` 内嵌 best-effort 音频回环（失败仅在底栏提示 `audio silent`，不影响视频），首次连接静音 400ms 后淡入，底栏音频状态 + 音量滑块 0–100% + Mute/Unmute + `written/peak/underruns/reconnects`，`--log` 每秒追加 `audio_status/audio_frames_written/audio_peak/audio_underruns/audio_reconnects/audio_volume/audio_muted`，退出时 `stop()` 停流；`--probe/--hardware/--video/--preview/--audio` 互斥及参数校验。`scripts/macos-bundle.sh` 的 `Info.plist` 增加 `NSMicrophoneUsageDescription` 并重建 debug `target/Openterface KVM Essential.app`（codesign 通过）。本机 CoreAudio 实测 8 个设备：KVM-GO 音频输入 `USB2 Digital Audio`（`uid=AppleUSBAudioEngine:MACROSILICON:USB3 Video:20210623:3`、`model_uid=USB3 Digital Audio:345F:2132`、48kHz/2ch），默认输出 EarPods（44.1kHz/2ch）；`./target/debug/openterface-kvm-essential --audio --duration-ms 500` 真机结果 `selected_input=... (matched:345f:2132)`、`selected_output=EarPods (default-output)`、`input_format=48000Hz 2ch i16`、`output_format=44100Hz 2ch i16`、`loopback: streaming`、读 24480 帧/写 22491 帧（51 chunk 重采样）、0 underrun/0 overflow、退出码 0；`--mute --volume 50` 报告 `muted=true, volume=0.5`；`--log` 记录 `source started/sink started/sink stopped/source stopped`。期间修复一处 CoreAudio 查找缺陷：`kAudioHardwarePropertyTranslateUIDToDevice` 在本机 macOS 对 USB 设备返回错误（561211770）导致 `device not found`，改为枚举 `kAudioHardwarePropertyDevices` 并比较 `kAudioDevicePropertyDeviceUID`。`cargo test --workspace` **255 passed / 0 failed**（app 40、audio 32、core 27、input 20、kvm 58、platform 35、video 43；较 Phase 3 新增 31：audio +14、kvm +8、app +9），fmt/clippy 全绿。未覆盖：Windows WASAPI / Linux ALSA 后端与真机；三平台 × 三设备真机音频验收（target 实际播放声音→默认扬声器可闻、首次授权/拒绝两条路径、热插拔与输出切换无爆音、延迟/CPU 实测）。

---

### Phase 5 — 键鼠输入捕获与映射

**目标**：窗口内键鼠操作通过 Core 包正确控制 target。

**代码改动**
- [x] `input` 键盘：物理键→HID usage 表（`physical::PhysicalKey`，US 布局起步，Shift 符号与大小写不改变物理位置）；修饰键状态（8 个左右 Ctrl/Shift/Alt/GUI）；macOS Command→GUI（`ModifierSnapshot` 在 app 层映射）；自动重复策略（按下只发一次，释放才清；重复事件计数不重发）；6 键上限；失焦/切换设备/切换模式时发送全释放包
- [x] `input` 鼠标绝对：窗口坐标→视频显示区域归一化→0..4096（`Viewport`/`map_absolute_to_range`，16:9 黑边与极端值钳制）；按钮位图、滚轮（超 ±127 分片）；视频区域外坐标钳制；按下状态跨移动保持；同坐标去重
- [x] `input` 鼠标相对：指针锁定（`CursorGrabMode::Locked` + `DeviceEvent::MouseMotion`，`PointerCapture`/`RelativePointerPolicy` 平台策略）；`RelativeMotion` 累计位移按 i8 分片发送并限速/合并（默认每帧 8 包、小数余量与丢弃统计）；捕获开关主机热键（`F9` 捕获/释放、`Esc` 释放）；Wayland 不支持时自动回退绝对模式
- [x] `app`：输入事件路由与模式切换 UI（`preview_input::HostInput`：egui 事件/修饰键→`InputRouter`→完整 CH9329 包逐字节写入串口；捕获/释放、绝对/相对切换、失焦释放、拖出面板按钮释放、串口重连先全释放；底栏状态/统计/错误与 `--log` 字段）
- [x] 键盘布局：先内置 US；非 US 布局表迁移列为后续扩展点（记录自 `../Openterface_QT/target/KeyboardLayouts.cpp` 与 `config/keyboards`）；主键盘/小键盘键位区分留待 winit 物理键层扩展

**测试**
- [x] 单元：物理键 + 修饰键 → 14 字节键盘包 golden（含 workaround flag、6 键上限、重复按键不重发）；绝对坐标映射（含 16:9 黑边、极端值 0/4096）；鼠标位移分片（±127 溢出、>255 分段、限速、小数余量）；失焦释放包
- [x] 集成：输入事件→Core 包→mock 串口写出字节序列比对（`kvm/tests/input_forwarding.rs` 与 `app` mock 串口端到端单测）；指针锁定模式切换状态机（`PointerCapture` + `InputRouter::switch_mode`）
- [ ] 真机（三平台）：打字（字母/数字/符号/功能键/组合键/自动重复）、鼠标移动/点击/拖动/滚轮、捕获释放（macOS KVM-GO 已完成 14 字节键盘释放报告写入 + `GET_INFO` 链路存活 smoke；target 实际交互需在已授权 `.app` 中由用户验证；Windows/Linux 待验证）

**验收标准**
- 三平台 target 键鼠行为正确，无卡键、无重复字符、失焦不粘键
- 相对鼠标在 Windows/macOS 可用；Linux 至少 X11 可用，Wayland 有明确回退行为

> Phase 5（macOS 路径 + 跨平台纯逻辑）进度（2026-12-17）：`openterface-kvm-essential-input` 新增 `physical`（`PhysicalKey` 覆盖字母/数字/标点/F1–F24/导航编辑/小键盘/8 个左右修饰键，`label`/`hid_usage`/`MODIFIER_KEYS`/`modifier_bit`，左 Ctrl/Shift/Alt/Meta→LGUI、右→RGUI）、`capture`（`MouseMode`/`GrabMode`/`HostPlatform` 含 `current()` 与 `detect_linux_session`、`RelativePointerPolicy`：macOS/Windows `Locked`、Linux X11 `Confined`、Wayland 不支持时自动回退 absolute，`PointerCapture` 捕获/释放/切换/失焦/抓取失败状态机）、`router`（`ModifierSnapshot`、`InputPacket::{Keyboard(14B),MouseAbsolute(13B),MouseRelative(11B),Media(10B),AppleFn(8B)}`、`InputStats`、`InputRouter`：重复按下与自动重复不重发、6 键上限、修饰键同步、绝对同坐标去重且拖动保持按钮、滚轮分片、`switch_mode` 先发旧模式全释放、`release_all` 键盘+当前模式鼠标释放）、`mouse` 扩展 `MouseButton`、`Viewport`/`map_absolute_to_range` 黑边钳制与 `RelativeMotion`（小数余量、±127 分片、默认每帧 8 包限速与丢弃统计）；`tests/router_golden.rs` + `tests/fixtures/input_golden.json` 逐字节校验物理键/修饰键/绝对/相对与 workaround flag。`openterface-kvm-essential-app` 新增 `preview_input.rs`（仅 macOS 编译）：`HostInput` 通过 `match_devices` 选中与预览相机同设备的串口（回退 CH32V208/KVM-GO/默认节点）并打开 `SerialSession`，将 egui `Event::{Key,PointerMoved,PointerButton,MouseMoved,MouseWheel,WindowFocused,PointerGone}` 与每帧 `Modifiers` 路由到 `InputPacket` 并逐包写入串口；macOS `Command`→GUI，`F9` 捕获/释放、`Esc` 释放、`F10/F11` 全屏不转发；绝对模式按视频面板 rect（`VideoGeometry`）映射并处理拖出面板按钮释放、相对模式按帧 `flush_relative()`、滚轮 `WheelAccumulator`（Line/Page/Point 累积转行）；失焦一次性全释放并退出捕获、切换模式先释放旧模式、串口重连先发全释放；`CursorGrab`（macOS Locked）/`CursorVisible` 经 `ViewportCommand` 下发，串口失败仅提示不阻塞视频/音频；`--preview` 底栏加入 `input:` 状态（connected/capture/mouse 模式/grab/统计/错误 + Capture/Release、Mouse 模式与 Reconnect input 按钮，捕获中禁用全屏与音量控件），`--log` 每秒与退出追加 `input_*` 字段。`openterface-kvm-essential-kvm` 新增 `tests/input_forwarding.rs`（事件→`InputRouter`→`MockSerialBackend` 逐字节写出与 `parse_ch9329_packet` 严格校验；指针捕获状态切换模式与 grab 策略）。`cargo test --workspace` **297 passed / 0 failed**（app 51（43+8 CLI）、audio 32、core 27、input 49（38 单测+7 fixture+4 router golden）、kvm 60（30+12+2+4+5+7）、platform 35、video 43；较 Phase 4 新增 42：input +29、kvm +2、app +11），fmt/clippy 全绿；KVM-GO 真机 `--hardware` 34 passed/0 failed（含 `serial.session_input_write` 14 字节键盘释放报告写入 + `GET_INFO` 链路存活）。未覆盖：egui 无法区分主键盘与小键盘键位（映射主键位置，winit 层物理键扩展点）；真实指针锁定下的相对 Y 方向与滚轮方向/速度手感、target 实际打字/点击/拖动/滚轮/捕获的 `.app` 交互验证（当前非交互终端摄像头 TCC 拒绝无法进入窗口）；Windows/Linux 输入后端与真机按约定由用户单独验证。

> 附加计划（多语言键盘布局与 Host Paste，见 [Keyboard_Layout_Plan.md](Keyboard_Layout_Plan.md)）进度（2026-12-21）：`openterface-kvm-essential-input` 新增 `layout.rs`（Qt JSON 兼容解析、14 套内置布局嵌入、`<config>/keyboards/*.json` 同名覆盖与坏文件告警、逻辑键/字符→HID usage 与死键步骤解析），`router.rs` 支持布局感知路由与按物理键追踪的自动 Shift/AltGr（快捷键不误加修饰、切换先全释放、失焦/释放清空），`paste.rs` 改为布局驱动步骤队列（`PasteJob::with_layout`，支持死键序列、`unicode_map` 回退、CJK 跳过统计，保留 US `new` 兼容包装）；`openterface-kvm-essential-app` 新增 `HostInput::set_keyboard_layout`（全释放并取消粘贴）、`Event::Key`+`Event::Text` 配对与布局感知粘贴、键盘布局设置持久化（`keyboard_layout`，旧设置兼容）、启动扫描用户布局目录、工具栏键盘图标 popover 选择器（即时生效并提示、串口/诊断栏/粘贴浮层显示当前布局）、`--preview --keyboard-layout <id>`（CLI > 设置 > 默认 `qwerty_us`，非法/缺值/非 preview 退出码 2 并列出可用 id）及 en/zh 文案。`cargo test --workspace` **419 passed / 0 failed**（app 99（89 单测 + 10 CLI）、audio 33、core 27、input 81、kvm 88、platform 40、video 51），fmt/clippy 全绿；真机多主机布局 × 目标布局键盘/粘贴矩阵待用户在已授权 `.app` 与真机 target 上执行并回填计划文档。

---

### Phase 6 — 会话编排、热插拔与基础 UI

**目标**：完整会话生命周期与热插拔恢复，提供日常可用的精简 UI。

**代码改动**
- [x] `kvm` `Session` 状态机：Discovering→Opening→Initializing→Ready→Reconnecting→Disconnected；错误分类与重试；去抖（Linux USB 重枚举 ≥1500ms，其他 300–500ms）
- [x] 热插拔：统一 1s 轮询（HID/串口/摄像头/音频），diff 触发事件；断开时释放 Core transport（`op_native_transport_release`）与 session/controller；重连后重新枚举、重新绑定、重跑启动初始化；避免 RTS/DTR 在海量错误时复位风暴
- [x] `app` UI：视频窗口；精简工具栏（连接状态、设备名/代际、USB host/target 切换、全屏、鼠标捕获、音量滑块/静音）；状态栏（HDMI 连接/分辨率、芯片、固件版本、串口/视频/音频状态）；错误横幅
- [x] 多设备：枚举到多个设备时允许选择（不实现完整 Windows 端口链/多户唯一配对，先按设备列表选择；限制写入 README/计划）

**测试**
- [x] 单元：状态机转换表全覆盖；去抖计时逻辑；重连顺序断言（关闭顺序/重绑顺序/无重复打开串口）
- [x] 集成：假后端注入“仅视频断开 / 仅串口断开 / 仅音频断开 / 整体拔出再插入 / 初始化失败”等场景，断言事件序列与最终状态
- [ ] 真机：三平台运行中拔插 USB、拔插 HDMI、切换 USB host/target，UI 状态与实际一致（macOS KVM-GO `--probe`/`--hardware` 回归 34 passed/0 failed；`--preview` 在非交互终端受摄像头 TCC 限制退出码 3，UI 交互与拔插/角色切换需在已授权 `.app` 中由用户验证；Windows/Linux 待验证）

**验收标准**
- 三平台运行 30 分钟无卡死/泄漏式重试；拔插后自动恢复视频、音频与控制
- 串口始终单句柄打开；无 DTR/RTS 复位循环
- 基础 UI 可完成全部核心操作

> Phase 6（macOS 路径 + 跨平台纯逻辑）进度（2026-12-17）：`openterface-kvm-essential-kvm` 新增 `hotplug.rs`（`Subsystem::{Hid,Serial,Camera,Audio}`、`DevicePresence`/`PresenceDelta` diff、`HotplugTracker`：统一 1s 轮询 `poll_due`、变更需稳定 `debounce_for_current_os()`（Linux `linux_reenumerate_ms=1500`，其他 `debounce_ms=400`）才提交、抖动重置/回退取消、`pending()`/`reset()`，6 单测）与 `orchestrator.rs`（`SessionBackend` 后端抽象与 `SessionOrchestrator`：Discovering→Opening→Initializing→Ready→Reconnecting→Disconnected 全生命周期；打开顺序 `open_serial→open_control→start_video→start_audio`，关闭顺序 `release_input→close_serial→close_control→stop_video→stop_audio`；串口单句柄（重复打开由后端拒绝，`opens==closes`）；重连间隔 `reconnect_interval_ms=1000`、预算 `max_reconnect_attempts=5` 耗尽进入 Disconnected 终态、失败分类 `ErrorClass::{Transient,Unplugged,Permission,Unsupported}`；仅摄像头断开/恢复走 `stop_video`/`start_video` 不影响会话，仅音频断开/恢复 `stop_audio`/`start_audio` 且失败不阻断 Ready，控制/串口丢失走整体 teardown+重连；`restart_video()` 在 Ready 下重建失败的视频管道、`pending_presence()` 供 UI 在轮询间隔内推进去抖；`restart()`/`shutdown()` 释放全部资源；14 单测含 12 个 FakeBackend 集成场景：初始连接/整体拔出再插/仅串口/仅视频/仅音频/音频启动失败/初始化失败重试耗尽/open_control 失败/无设备去抖/restart/shutdown/LinkPresence 映射/restart_video/pending_presence）；`session.rs` 增加 `reconnect_cycle` 计数（重连周期内 Opening/Initializing 失败累计 attempts）、`hotplug_poll_ms=1000`、`classify_session_error`，状态机转换表穷举测试。`openterface-kvm-essential-platform` macOS `enumerate_usb_devices()` 改用 IOKit `IOUSBHostDevice` 直接枚举（`backend="iokit"`，替代 ~4s `system_profiler`/`ioreg` 回退；真机实测 11 设备/2 匹配、`--probe` 约 1.2s）。`openterface-kvm-essential-app`（仅 macOS）新增 `preview_session.rs`：后台 `openterface-hotplug` 统一 1s 轮询（IOKit USB/HID/serial callout、AVF 相机 id 变化才重跑 camera 枚举、CoreAudio Openterface 音频输入），`RawSnapshot`/`PreviewDeviceInfo`/`device_entries` 多设备列表、`presence_for_device` 按目标设备过滤并喂给编排器；`PreviewBackend` 实现 `SessionBackend`（`SerialSession` 所有权从 `HostInput` 移至编排器后端、`ChipSession` 控制芯片 init/HDMI 状态轮询/固件与芯片标签、`CapturePipeline` 视频、`PreviewAudio` 回环与 400ms 首次淡入、`UsbModeController` host/target 查询与切换（CH32V208 串口 0x17，仅 legacy CH9329 写寄存器后脉冲 DTR）、`restart_video` 用 `open_preview_source` 重开相机）；`preview_input.rs` 改为 `detached` + `attach_serial`/`close_serial`/`release_input`/`serial_transport`，从结构上保证单一串口句柄；`preview.rs` 重写为 `SessionOrchestrator` 驱动：工具栏（连接状态/尝试次数/错误分类/Retry、多设备 ComboBox 选择、USB Host/Target 切换、全屏 F10、鼠标捕获 F9 与 Relative/Absolute、音量滑块/静音、错误提示）、状态栏（HDMI 连接/分辨率/帧率、芯片/降级、固件、串口、视频状态、音频状态、profile、帧尺寸/序号/identical、显存统计、协商格式、输入连接/发送包、设备 id/选择原因）、多行错误横幅、Hotplug/Transition/Video failed 日志；`main.rs` 注册模块并更新 `--preview`/`--device` 帮助。`cargo test --workspace` **325 passed / 0 failed**（app 55（47+8 CLI）、audio 32、core 27、input 49、kvm 84（54+12+2+4+5+7）、platform 35、video 43；较 Phase 5 新增 28：kvm +24（session +4、hotplug +6、orchestrator +14）、app +4），fmt/clippy/build 全绿；KVM-GO 真机 `--probe` 输出 `usb backend: iokit`、`11 total, 2 matched`、逻辑设备 `345f:2132@00200000`，`--hardware` **34 passed / 0 failed (PASS)**（elapsed 1546 ms）；本机 `--preview` 因非交互终端摄像头 TCC `not-determined` 退出码 3（与 Phase 3/4/5 相同），窗口 UI 交互、运行中拔插 USB/HDMI 与 host/target 实际切换需在已授权 `.app` 中由用户验证。多设备限制：仅按 `MatchedDevice` + AVFoundation 设备列表选择，未实现完整 Windows 端口链/多户唯一配对；音频 presence 目前取全部 Openterface 音频输入（单设备场景精确，多设备待细化）。未覆盖：Windows/Linux 后端与真机；运行 30 分钟稳定性与真实热插拔恢复数据。

---

### Phase 7 — 三平台打包与 CI

**目标**：三平台 CI 自动构建测试并产出可分发产物。

**代码改动**
- [ ] `.github/workflows/ci.yml`：矩阵 `windows-latest`、`ubuntu-22.04`、`macos-14`；`submodules: recursive`；Rust stable；`cargo fmt --check`、`clippy -D warnings`、`test`、`build --release`
- [ ] Linux 打包：udev 规则文件（hidraw/video/ttyACM）、deb（`cargo-deb`）、AppImage 或 tar.gz；安装说明（dialout/uucp 与 audio 组权限）
- [ ] macOS 打包：`.app` bundle 脚本（`Info.plist` 含 `NSCameraUsageDescription`、`NSMicrophoneUsageDescription`、版本号）、ad-hoc 签名（分发时再考虑 Developer ID 公证）
- [ ] Windows 打包：portable zip（release exe + README）；CH340 驱动提示文案
- [ ] 版本信息：`op_core_version()` 与 app 版本写入状态/About 与 `--version`

**测试**
- [ ] CI 三平台全绿；构建产物可下载并能启动（手动验证记录）
- [ ] 打包产物内含 Core 静态链接（submodule 参与构建）；Linux udev 规则安装后免 root 访问设备

**验收标准**
- 三平台 CI 通过并产出 artifact；从干净系统按 README 步骤可运行

---

### Phase 8 — 全设备真机矩阵验收与性能/稳定性

**目标**：完成支持矩阵的系统性验收，整理已知限制。

**验收矩阵**

| 维度 | 覆盖 |
|---|---|
| 设备 | Mini-KVM、KVM-GO、V3（每类至少一台真机） |
| 主机系统 | Windows 10/11 x64、Ubuntu 22.04/24.04（X11 + Wayland）、macOS 13/14（Intel/Apple Silicon 视可用） |
| Target 系统 | Windows、Ubuntu、macOS |
| 场景 | 键鼠控制、视频显示、音频回环/静音/音量、HDMI 拔插、USB 拔插、USB host/target 切换、全屏、指针捕获、1 小时长稳、20 次热插拔循环 |

**性能/稳定性指标**
- [ ] 1080p30 采集→显示延迟记录（目标 ≤100ms 典型）
- [ ] 音频链路延迟与欠载统计记录（目标 ≤100ms 典型，长稳无连续爆音/断流）
- [ ] CPU 占用记录（软解 MJPG 1080p30 + 音频回环，三平台基线）
- [ ] 内存无持续增长（1 小时 soak，含视频/音频/输入同时运行）
- [ ] 热插拔 20 循环全部恢复或给出可复现缺陷记录

**交付物**
- [ ] `docs/verification-report.md`：矩阵结果表、性能数据、已知限制（例如多设备端口链配对、非 US 键盘布局、硬件解码等）
- [ ] README 更新：支持设备、系统要求、权限设置、已知问题

---

## 6. 待验证清单（Spike，Phase 0–4 逐项关闭）

| 编号 | 待验证项 | 影响 | 验证阶段 | 结论 |
|---|---|---|---|---|
| S1 | Windows HID feature report：`hidapi` 是否满足，还是必须 `windows-sys` 复刻 `GENERIC_READ+OVERLAPPED` | Phase 2 实现选型 | P0 | P0：方案定为 `windows-sys`（见 platform-notes），待 Windows 实测 |
| S2 | macOS CH340/CH9329 驱动与设备名（`/dev/cu.*`）、`serialport` crate VID/PID 是否可得 | macOS 串口链路 | P0/P1 | P0：KVM-GO CH32V208 真机验证为原生 CDC-ACM `/dev/cu.usbmodem1201`，POSIX termios 9600 打开/0x17 查询正常；后端以探测重试 + `0x31` 软复位重枚举自动恢复固件 `USBD_Endp3_Busy` 卡死，真机 8/8、复位后 3/3、`--hardware` 29 passed/0 failed（详见 platform-notes §3.4）；CH340/CH9329 待验证 |
| S3 | macOS 摄像头↔USB VID/PID 映射方式（IOKit）与 TCC 权限流程（未签名/终端运行的边界） | macOS 枚举/采集 | P0/P3 | P0：USB 枚举已用 ioreg 回退验证；摄像头映射与 TCC 待验证 |
| S4 | Linux 复合设备多 hidraw 节点的接口选择规则（usage page/interface）；udev 权限规则 | Linux HID | P0/P2 | P0：方案已记录，待 Linux 实测 |
| S5 | Windows MF SourceReader 对 MJPG 1080p30 的协商与稳定性、断开行为 | Windows 视频 | P3 | 待验证 |
| S6 | Linux V4L2 MJPG/YUYV 能力与重枚举后的节点等待策略 | Linux 视频 | P3 | 待验证 |
| S7 | macOS AVFoundation 视频输出格式选择（BGRA vs MJPG）与延迟 | macOS 视频 | P3 | 待验证 |
| S8 | 软件 MJPG 解码 1080p30 在三平台的 CPU 占用（`zune-jpeg` vs `turbojpeg`） | 解码选型 | P3 | 待验证 |
| S9 | 芯片 HID 启动初始化最小序列（GPIO0 读→SPDIFOUT 同步；避免黑帧）在三设备三平台的行为 | 视频可用性 | P2/P3 | 待验证 |
| S10 | CH9329 USB 切换（命令 + DTR）与 Core `op_usb_mode_*` 的衔接（Core 仅 CH32V208/MS21xx provider） | USB 切换 | P2 | 待验证 |
| S11 | CH9329 9600/115200 探测与切换命令序列在三设备上的实际波特率 | 串口连接 | P1 | 待验证 |
| S12 | Wayland 下 winit 指针锁定/相对移动可用性，不可用时的回退 | 输入 | P5 | 跨平台纯逻辑已验证：`relative_pointer_policy`（macOS/Windows `Locked`、X11 `Confined`、Wayland 不支持时自动回退 absolute）与 `PointerCapture`/`InputRouter` 模式切换测试通过，macOS `CursorGrab::Locked` 已接入 `--preview`；Wayland 真机与真实相对移动手感待验证 |
| S13 | KVM-GO 串口与复合设备跨 USB 端口链时的匹配（不依赖端口链的 VID/PID 匹配是否足够） | 多设备/复插 | P2/P6 | P0 真机验证通过：视频设备在 USB2 Hub（`USB2 Video@01140000`）与直连端口（`USB3 Video@01200000`）间变化仍正确识别为 KVM-GO Gen3，串口/视频不在同一端口链不影响匹配 |
| S14 | `egui/wgpu` 在 Linux/X11+Wayland 与 macOS 的构建/运行依赖与性能 | UI | P0/P3 | macOS 已验证：`eframe/egui 0.32.3`（`default-features=false` + `glow`/`default_fonts`）兼容 Rust 1.85，编译/链接通过；Linux/Windows 待实测 |
| S15 | Windows 串口独占/打开参数、DTR 行为与旧实现对齐 | 串口 | P1 | 待验证 |
| S16 | Windows WASAPI 端点与 Openterface USB 音频设备匹配（endpoint/实例 ID 是否可得 VID/PID，否则按名称）、shared-mode 格式 | Windows 音频 | P0/P4 | P0：仅纯逻辑/Fake 回环测试；WASAPI 待 Phase 4 |
| S17 | Linux 音频后端选型与 PulseAudio/PipeWire 环境下设备匹配（ALSA 名/card 号/`/proc/asound` VID/PID）、`audio` 组权限 | Linux 音频 | P0/P4 | P0：仅纯逻辑/Fake 回环测试；ALSA 待 Phase 4 |
| S18 | macOS CoreAudio USB 音频设备枚举/匹配 + 麦克风 TCC 权限（`NSMicrophoneUsageDescription`、拒绝授权降级） | macOS 音频 | P0/P4 | Phase 4 已实现并实测：CoreAudio HAL 枚举 + `model_uid` 尾 `VID:PID`（KVM-GO `345F:2132`）/名称匹配，AUHAL 输入 + 默认输出播放，`Info.plist` 含 `NSMicrophoneUsageDescription`，TCC 状态/请求/拒绝降级；KVM-GO 真机 `--audio` 回环 `streaming`（48kHz 2ch→EarPods 44.1kHz 2ch 重采样）；首次授权/拒绝两条路径待 `.app` 真机验证 |
| S19 | 三平台 UAC 输入/输出实际格式与差异（采样率/声道/位深），是否必须重采样/声道转换 | 音频格式 | P4 | 部分实测（macOS/KVM-GO）：UAC 输入 48kHz/2ch、默认输出 EarPods 44.1kHz/2ch，需重采样（51 chunk/500ms）；其余设备与 Windows/Linux 待验证 |
| S20 | 音频热插拔、输出设备切换、退出时的无爆音/无崩溃实现（实时线程安全、单一所有者关闭） | 音频稳定性 | P4 | 部分验证：后台线程单一所有者停流并释放句柄（`AudioLoopback::stop`/Drop）、断线清环+重置淡入+重连状态机与 Fake 回环测试通过；真机拔插/输出切换无爆音与延迟实测待验证 |

---

## 7. 风险与缓解

| 风险 | 概率/影响 | 缓解 |
|---|---|---|
| macOS 完全无现成实现，权限/驱动/枚举耗时超预期 | 高/高 | P0 就验证 S2/S3；把 macOS 列为一等公民并行推进；失败点及时改用原生 API（IOKit/AVFoundation） |
| 视频原生三套后端工作量大、格式差异多 | 高/中 | 统一 `Frame` 抽象与前缀逻辑；先保证 MJPG 1080p30 主路径；用 fixture/决策表测试兜底 |
| 热插拔/重枚举竞态（尤其 Linux 和 Windows 串口） | 中/高 | 单一会话状态机 + 串行化设备操作；释放/重绑顺序测试；去抖与 1500ms Linux 等待 |
| HID feature report 平台差异导致寄存器读写失败 | 中/高 | 直接复用旧实现已验证的打开参数；mock 测试先锁定报文序列；失败降级策略 |
| 软件解码性能不足 | 中/中 | P3 实测；必要时换 turbojpeg/SIMD 或 GPU shader YUV→RGB |
| 音频设备匹配/权限差异、爆音或退出崩溃 | 中/中 | P0/P4 先做三平台音频 spike；有界缓冲 + 淡入淡出 + 欠载补静音；音频线程单一所有者关闭；FakeAudio 测试覆盖欠载/断开/重采样 |
| Core 为 C ABI，FFI 生命周期/panic 问题 | 低/高 | 所有回调 `catch_unwind`；RAII 封装 destroy；不跨边界持有 Rust 引用 |
| 三平台并行导致 CI/环境问题 | 中/中 | CI 从 Phase 0 就跑三平台矩阵；平台差异写入 `docs/platform-notes.md` |

---

## 8. 进度总览

- [ ] Phase 0 — 仓库骨架、Core FFI、三平台 spike（骨架与测试完成；Windows/Linux 构建与真机 spike 待做）
- [ ] Phase 1 — 串口链路与输入包（macOS 已完成并真机 34 passed/0 failed；Windows/Linux 串口后端与真机待验证）
- [x] Phase 2 — 设备发现、匹配、芯片 HID、USB 模式（macOS 路径 + 跨平台纯逻辑已完成，真机 KVM-GO 34 passed/0 failed；Windows/Linux 后端与 Mini-KVM/V3 真机待验证）
- [x] Phase 3 — 三平台原生视频采集与显示（macOS AVFoundation + 跨平台纯逻辑 + egui 预览已完成；Windows MF / Linux V4L2 与真机待验证）
- [x] Phase 4 — 三平台原生音频链路（macOS CoreAudio + 跨平台纯逻辑已完成；Windows WASAPI / Linux ALSA 与真机待验证）
- [x] Phase 5 — 键鼠输入捕获与映射（macOS 路径 + 跨平台纯逻辑已完成，KVM-GO 真机 `--hardware` 含输入报告写入 smoke 34 passed/0 failed；target 交互打字/鼠标/捕获与 Windows/Linux 后端待用户验证）
- [x] Phase 6 — 会话编排、热插拔、基础 UI（macOS 路径 + 跨平台纯逻辑已完成；`--probe`/`--hardware` 真机回归通过，UI 拔插/角色切换交互与 Windows/Linux 后端待用户验证）
- [ ] Phase 7 — 三平台打包与 CI
- [ ] Phase 8 — 全设备真机矩阵验收与性能/稳定性

> 附加计划：[界面多语言（UI i18n）](UI_MultiLanguage_Plan.md) — Phase 0–2 与 Phase 3 的 13 种语言目录（en/zh/ja/ko/de/fr/es/it/pt/ru/da/sv/ro，184 key 全覆盖）、运行时切换、跟随系统、设置持久化、字体回退与自动化测试已完成；Windows/macOS 手动截图走查待人工确认。
> 附加计划：[多语言键盘布局与 Host Paste](Keyboard_Layout_Plan.md) — Phase 1–4 代码与自动化测试已完成（`12c72ce`/`c6046c4`/`e0d94bb`/`e086f01`，14 套内置布局 + 自定义目录 + 布局感知粘贴/UI/设置/CLI）；真机矩阵待用户验证。
