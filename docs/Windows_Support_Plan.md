# Windows 同代码支持计划方案

> 目标：**不 fork、不复制仓库**，在现有 workspace 内通过 `cfg(target_os = "windows")` 增加原生后端，使 Windows 与 macOS 共享同一套核心逻辑、CLI 与预览 UI。
> 关联文档：[Openterface-KVM-Essential_Plan.md](Openterface-KVM-Essential_Plan.md)（总体决策 D1–D5、§3.4 约束、Phase 1–8）、[platform-notes.md](platform-notes.md)。
> 当前基线（2026-12-21，Windows 10 x64 + MSYS2 GNU 工具链）：W0–W4 已完成，`cargo test --workspace` **359 passed / 0 failed**，fmt/clippy 全绿；`--probe` 原生 SetupAPI 命中 KVM-GO（含 camera_path），`--hardware` 真机 **34 passed / 0 failed (PASS)**，`--video` 真机 Media Foundation 1920x1080@60 MJPEG 通过（release 120 帧 59.96fps），`--audio` 真机 WASAPI 回环 streaming 0 underrun 通过，`--preview` 在 Windows 可启动窗口并进入 `ready/streaming`（视频 1080p60 MJPEG ~60 fps + 音频 streaming + 串口/控制/HDMI 状态）；交互式键鼠/光标锁定/拔插场景待人工在可见桌面验证；打包 CI 与矩阵（W5/W6）待做。

---

## 0. 结论与可复用边界

**可以做，且大部分工作量是“平台适配器”，不是重写。**

| 模块 | 现状 | Windows 需要做的 |
|---|---|---|
| Core FFI（C17 静态库） | 已跨平台（`cc` + `bindgen`） | 无，仅验证 MSVC/GNU 两种链接 |
| 协议/输入包/解析（`openterface-kvm-essential-core`、`openterface-kvm-essential-input`） | 纯逻辑 + golden 字节，Windows 测试全过 | 无，仅增加 Windows 后端契约测试 |
| 视频格式协商/像素转换/MJPEG 解码/帧管线（`openterface-kvm-essential-video` 纯逻辑） | 跨平台，Windows 测试全过 | 新增 `mf.rs`、`mf_format.rs`（Media Foundation） |
| 音频格式/环形缓冲/增益/重采样/回环线程（`openterface-kvm-essential-audio` 纯逻辑） | 跨平台，Windows 测试全过 | 新增 `windows.rs`（WASAPI shared mode） |
| 设备匹配规则（`openterface-kvm-essential-platform::match_rules`） | 纯逻辑，Windows 测试全过 | 补齐 Windows 枚举输入（HID/串口/摄像头）+ USB 原生枚举 |
| 会话编排/热插拔/芯片/串口会话/USB 模式（`openterface-kvm-essential-kvm`） | 跨平台 + mock，Windows 测试全过 | 基本无改动；验证 HID/串口后端挂接与芯片启动顺序 |
| 预览 UI / 键鼠捕获（`openterface-kvm-essential-app`） | 全部 `#[cfg(target_os = "macos")]` | 打开 cfg、拆平台硬依赖、接 Windows 后端与光标锁定 |
| 打包/CI | 仅 macOS `.app`/DMG workflow | 新增 Windows CI + portable zip |

**必须保留的约束（来自 `docs/Openterface-KVM-Essential_Plan.md` §3.4）：**
- 启动时必须先打开芯片 HID 并完成初始化（读 GPIO0 → 同步 SPDIFOUT），否则视频出合法但全黑的帧。
- Windows HID 打开遵循旧 Qt 实现：`GENERIC_READ` + `FILE_FLAG_OVERLAPPED`，只请求读权限；feature 请求失败时按 report id `0x00` / `0x01` 回退重试。
- 串口打开后关闭 DTR（避免 CH9329/CH340 被复位/误动作）；USB 切换时按现有流程操作 DTR；Windows 串口独占，进程内保证唯一句柄。
- 音频仅 target→host：只匹配 Openterface USB 音频输入，**绝不回退系统默认麦克风**；输出走系统默认扬声器；音频失败不影响视频与控制。
- 发送层只追加一次 checksum，不得在 Windows 后端重复封装。
- 视频/音频/串口全部由后台线程单一所有者释放，不跨线程销毁句柄。

---

## 1. 目标与非目标

**目标**
- Windows 10/11 x64 上与 macOS 功能对齐：`--probe`、`--hardware`、`--video`、`--audio`、`--preview`、键鼠转发、光标捕获、全屏、音频音量/静音、热插拔重连、USB host/target 切换。
- 共享同一套 CLI 参数、退出码语义、报告字段（仅平台后端描述差异）与 UI 布局。
- Windows 原生 API：Media Foundation（视频）、WASAPI（音频）、Win32 HID/串口/SetupAPI（设备与 I/O），遵循 D2 不引入 FFmpeg/GStreamer。
- 不破坏 macOS 路径：新增代码用 cfg 隔离，macOS 现有 325 个测试继续全绿。

**非目标（本计划不做）**
- 主机→target 麦克风、录制、固件刷写、硬件解码、复杂安装器（先 portable zip）、多语言 UI。
- Linux 后端（后续按同样接口补齐）。

---

## 2. 总体架构与代码落点

原则：**纯逻辑留在跨平台层并补 fixture 测试；平台相关代码集中在新文件中，用现有 trait 接入。**

| 层 | 新增/修改文件 | 说明 |
|---|---|---|
| 平台枚举与 I/O | 新增 `crates/platform/src/windows.rs`（及其子模块 `windows/hid.rs`、`windows/serial.rs`、`windows/usb.rs`、`windows/camera.rs`） | `WindowsHidBackend` 实现 `core::HidBackend`；`WindowsSerialBackend` 实现 `core::SerialBackend`；实现 `enumerate_usb`、`enumerate_hid_interfaces`、`enumerate_serial_ports`、`enumerate_cameras`、`pulse_serial_dtr`、`register_host_backends`、`default_serial_port` |
| 视频 | 新增 `crates/video/src/mf.rs`、`crates/video/src/mf_format.rs`（`#[cfg(target_os = "windows")]`） | `MfVideoSource: VideoSource`；MF 媒体类型 ↔ `VideoFormat` 纯映射；设备枚举；错误映射；`set_mf_log_path` |
| 音频 | 新增 `crates/audio/src/windows.rs`（`#[cfg(target_os = "windows")]`）；扩展 `matching.rs` 的 `AudioDeviceDescriptor` | `WasapiSource` / `WasapiSink` 实现 `AudioSource` / `AudioSink`；端点枚举；`E_ACCESSDENIED` → `PermissionDenied` |
| KVM/编排 | 基本不改；按需调整 `preview_session.rs` 的相机存在性探测 | 复用 `SessionOrchestrator`、`HotplugTracker`（Windows 去抖 400ms 已存在）、`ChipSession`、`SerialSession` |
| App | 新增 `crates/app/src/windows_video.rs`、`windows_audio.rs`；修改 `main.rs`、`video.rs`、`audio.rs`、`hardware.rs`、`preview*.rs`、`Cargo.toml` | `--video`/`--audio`/`--hardware`/`--preview` 按平台分发；`eframe` 依赖从 `cfg(target_os = "macos")` 扩到 `cfg(any(target_os = "macos", target_os = "windows"))` |
| 依赖 | workspace 增加 `windows` crate（COM/Win32：Media Foundation、WASAPI、SetupAPI、HID、文件/串口） | **不写 C++ shim**，避免与 GNU/MSVC 工具链 ABI 冲突；具体 features 在 W0 编译验证后固定进 `Cargo.toml` |
| CI/打包 | 新增 `.github/workflows/package-windows.yml`（或通用 `ci.yml` 的 Windows job） | MSVC 为主（GitHub runner 自带 VS），本机 GNU 工具链保持可构建 |

建议在 `crates/platform`、`crates/audio`、`crates/video` 的 `lib.rs` 中用 `#[cfg(target_os = "windows")] pub mod windows;` / `pub mod mf;` 暴露，并在 macOS 侧保持现有导出名不变；app 层只新增平台分支，不复制整条业务流程。

---

## 3. 各子系统详细设计

### 3.1 设备枚举、HID 与串口（`openterface-kvm-essential-platform::windows`）

**USB 枚举**
- 用 SetupAPI / CfgMgr 原生枚举 `USB\VID_*` 设备节点（`SetupDiGetClassDevsW(SetupAPI)` 或 `CM_Get_Device_ID_ListW`），读取 `DEVPKEY_Device_FriendlyName`、`BusReportedDeviceDesc`、`DEVPKEY_Device_Manufacturer`、`SPDRP_ADDRESS`/instance id 作为 location。
- 替换当前每轮热插拔都 spawn PowerShell 的 `powershell-cim` 后端（1s 轮询开销大、且受系统代码页影响）；可保留 PowerShell 作为降级。**本次已临时修复 PowerShell GBK 输出导致中文系统 `--probe` 返回 0 设备的问题（`enumerate.rs`，未提交）。**

**HID 枚举与后端**
- 枚举 `GUID_DEVINTERFACE_HID`：`HidD_GetAttributes`、`HidD_GetProductString`/`HidD_GetManufacturerString`、`HidD_GetPreparsedData` + `HidP_GetCaps`（UsagePage/Usage、报告长度、Report ID）；`path` 使用设备接口路径 `\\?\hid#vid_xxxx&pid_xxxx...`，与 `match_rules` 中 vendor-defined usage page `0xFF00` 选择逻辑对接。
- `WindowsHidBackend::open`：`CreateFileW(..., GENERIC_READ, FILE_SHARE_READ|FILE_SHARE_WRITE, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, ...)`；用 `WaitForSingleObject` + `OVERLAPPED` 实现超时；关闭前 `CancelIoEx`。
- `send_feature_report`/`get_feature_report`：`HidD_SetFeature`/`HidD_GetFeature`；按设备 `FeatureReportByteLength` 和 Report ID 裁剪/规范化报告（纯函数 `normalize_feature_report` + fixture 测试），失败时按 Report ID `0x00` / `0x01` 回退重试。
- 设备定位：`hid_path` 传入接口路径；`create_context` 按路径精确打开，找不到返回 `NotFound`。

**串口枚举与后端**
- 枚举串口：SetupAPI `GUID_DEVINTERFACE_COMPORT` 或 `QueryDosDeviceW`，返回 `SerialPortDescriptor { path: "\\\\.\\COM15", vendor_id, product_id, location }`；通过 `SetupDiGetDeviceProperty(DEVPKEY_Device_InstanceId)` 向上找父 USB 设备 `VID_xxxx&PID_xxxx`（或读 `SPDRP_HARDWAREID`），映射 `1A86:FE0C` CH32V208、`1A86:7523` CH9329。
- `WindowsSerialBackend`：`CreateFileW("\\\\.\\COMx", GENERIC_READ|GENERIC_WRITE, 0 /*独占*/, ..., OPEN_EXISTING, FILE_FLAG_OVERLAPPED, ...)`；`GetCommState`/`SetCommState` 配置波特率、8N1、无流控；`SetCommTimeouts`；打开后 `EscapeCommFunction(CLRDTR)`；实现 `read`/`write`/`close`，错误映射 `ERROR_FILE_NOT_FOUND`/`ERROR_ACCESS_DENIED`（被占用）/`ERROR_GEN_FAILURE` → 对应 `Status`。
- 进程内串口路径规范化（大小写、`\\.\` 前缀）并维护唯一句柄表，避免同一 COM 被二次打开；`pulse_serial_dtr` 用 `EscapeCommFunction(SETDTR)` → sleep → `CLRDTR`。
- 打开/重连逻辑、`0x17` 探测、CH32V208 固定 115200、CH9329 波特率探测全部复用 `openterface-kvm-essential-kvm::serial::SerialSession`，不改协议代码。

**摄像头枚举**
- 用 MF `MFEnumDeviceSources(MFCreateVideoCaptureDeviceSource)` 或 PnP 枚举 `KSCATEGORY_VIDEO_CAMERA` 获取符号链接（形如 `\\?\usb#vid_345f&pid_2132&mi_00#8&...&0000#{...}\global`）。
- 纯解析函数 `parse_windows_camera_symlink` 提取 `vendor_id`/`product_id`（及可用时的 instance/location），填充 `CameraDescriptor { name, vendor_id, product_id, unique_id: symlink, usb_location }`；`unique_id` 作为 `camera_path`，`match_rules::select_camera` 按 VID/PID 匹配（location 仅作偏好）。
- 多摄像头（内置摄像头 + Openterface）时依赖匹配优先；`--device` 支持显式传入符号链接。

**与 Core 注册**
- `platform::windows::register()` 调用 `register_backends(WindowsHidBackend, WindowsSerialBackend)`，返回 `"win32"`；`register_host_backends()` 在 Windows 返回该值。

### 3.2 视频：Media Foundation（`openterface-kvm-essential-video`）

- **纯逻辑** `mf_format.rs`：
  - `VideoFormat { width, height, fps_milli, PixelFormat }` ↔ MF 子类型 GUID 双向映射（`MFVideoFormat_MJPG` ↔ Mjpeg、`MFVideoFormat_YUY2` ↔ Yuy2、`MFVideoFormat_NV12` ↔ Nv12、`MFVideoFormat_RGB32/ARGB32` ↔ Bgra）。
  - `formats_from_mf_media_types`：从 `IMFMediaType` 读取 `MF_MT_SUBTYPE`、`MF_MT_FRAME_SIZE`、`MF_MT_FRAME_RATE`、`MF_MT_INTERLACE_MODE`（仅逐行）、去重排序；复用共享 `select_format`/`negotiate_format` 决策表（1080p/720p 的 60/50/30 fps：MJPEG → YUY2 → NV12 → BGRA；Windows 与 macOS 共用）。
  - 测试：与 `avf_format` 相同风格的 fixture 单测 + 决策表 golden。
- **原生后端** `mf.rs`：
  - 设备列表：`MFCreateDeviceSourceActivate`/`MFEnumDeviceSources` 返回 `MfDeviceInfo { name, unique_id(symlink), model_id }`；`list_mf_devices()` 供 `--video` 报告。
  - `MfVideoSource`：用 `IMFSourceReader`（`MFCreateSourceReaderFromMediaSource` 从激活对象创建；设置 `MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING` 仅在必要时）枚举 `GetNativeMediaType` → `select_format` → `SetCurrentMediaType`；采集循环：`ReadSample` 同步/异步 + 帧超时；把样本 `IMFMediaBuffer` 转成 `Frame`：
    - MJPG → 现有 `decode_mjpeg`；
    - YUY2/NV12 → 现有 `convert_frame`（注意 `IMF2DBuffer` 的 stride/pitch 与 `MF_MT_DEFAULT_STRIDE`，统一处理正/负 stride）；
    - BGRA/RGB32 → 现有 `convert_bgra`（支持 strided、bottom-up）。
  - 错误映射：`MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED` / `MF_E_DEVICE_INVALIDATED` / `ERROR_FILE_NOT_FOUND` → `Disconnected`；`ERROR_ACCESS_DENIED` / 摄像头隐私开关拒绝 → `PermissionDenied`；`MF_E_INVALIDMEDIATYPE` / 无匹配格式 → `UnsupportedFormat`；`MF_E_HW_MFT_FAILED_START_STREAMING` / 设备被占用 → `Busy`；`ReadSample` 超时 → `Timeout`。
  - 生命周期：`start` 启动流、`stop` `Flush` + 释放 reader/activate；`Drop` 释放；日志 `--log` 走 `set_mf_log_path`（线程安全追加，格式与 AVF shim 类似，便于对比排查）。
  - 注意 COM 初始化：采集线程内 `CoInitializeEx(COINIT_MULTITHREADED)`，所有 MF 对象只在该线程创建/销毁。
- **App 接入**：新增 `crates/app/src/windows_video.rs`，镜像 `macos_video.rs` 的流程：`platform_snapshot()` → 选择设备/格式 → `MfVideoSource` → `CapturePipeline`；实现 `fill_and_capture`、`prepare_preview`、`open_preview_source`。`VideoReport` 继续复用；`avf_devices` 字段可保持 JSON 兼容或新增 `mf_devices`（实现时二选一并同步 CLI 测试）。`video.rs` 的 `run`/`set_diagnostic_log_path`/`prepare_preview` 按 `cfg` 分发。

### 3.3 音频：WASAPI shared mode（`openterface-kvm-essential-audio::windows`）

- **设备描述扩展**：给 `AudioDeviceDescriptor` 增加 `#[serde(default)] pub vendor_id: Option<u16>, pub product_id: Option<u16>`（macOS 侧根据 `model_uid` 填充或留空）；`matching.rs` 优先用 VID/PID 判断 Openterface，其次保留 `model_uid`/名称规则；更新现有单测 fixture 与 `macos_audio` 构造处。这样 Windows 不依赖名称猜测。
- **端点枚举**：`IMMDeviceEnumerator::EnumAudioEndpoints(eCapture/eRender, DEVICE_STATE_ACTIVE)`：
  - `IMMDevice::GetId` → `AudioDeviceDescriptor.uid`（WASAPI endpoint id）；
  - `OpenPropertyStore` 读取 `PKEY_Device_FriendlyName`、`PKEY_Device_Manufacturer`；
  - 由 `PKEY_Device_InstanceId` / `PKEY_Device_ContainerId` 经 SetupAPI 找到父 USB 设备 hardware id，填 `vendor_id/product_id`（或通过 `IMMDevice::Activate` 读取 instance id 后解析 VID/PID）；
  - `IAudioClient::GetMixFormat` 获取采样率/声道/格式，填充 `sample_rate`/`input_channels`/`output_channels`/`transport`；默认输入/输出用 `GetDefaultAudioEndpoint(eCapture/eConsole)` 比较。
  - 纯逻辑测试：Windows endpoint 属性 fixture → 描述符 → `match_audio_input` 只选中 `345F:2132` 的输入，不选内置麦克风；无匹配报错保持静音；默认输出选择 `eConsole` 默认渲染设备。
- **采集 `WasapiSource`**：
  - `IAudioClient::Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_NOPERSIST, 100ms, 0, mix_format, null)`；`GetService(IAudioCaptureClient)`；事件句柄 + `read(out, timeout)` 轮询/等待，超时返回 `Timeout`。
  - 混音格式通常是 float32（48kHz/2ch），需要纯转换函数 `float32_to_i16`（带钳位/可选抖动）与声道映射（多声道取前 2 声道或下混规则固定并测试）；`AudioFormat` 仍输出 I16，复用现有回环 DSP/重采样。
  - 错误映射：`AUDCLNT_E_DEVICE_INVALIDATED` / `ERROR_DEVICE_NOT_CONNECTED` → `Disconnected`；`E_ACCESSDENIED`（Windows 隐私设置禁用麦克风）→ `PermissionDenied`；`AUDCLNT_E_UNSUPPORTED_FORMAT` → `UnsupportedFormat`；`AUDCLNT_E_DEVICE_IN_USE`（若独占）→ `Busy`。
  - `reconnect`：释放旧 `IAudioClient`，重新按端点匹配（UID 优先，失效时按 VID/PID+名称重选），不缓存失效句柄。
- **播放 `WasapiSink`**：
  - 获取默认渲染端点（每次打开/重连时 `GetDefaultAudioEndpoint(eRender, eConsole)`，支持默认输出切换）。
  - `IAudioClient` shared + `IAudioRenderClient`：按 buffer duration 分块 `GetBuffer`/`ReleaseBuffer`，`write(samples)` 做 I16 → 混音格式（float32）转换与声道扩展（单声道复制、双声道直写），欠载补零逻辑继续由 `AudioLoopback` 负责；`AUDCLNT_E_DEVICE_INVALIDATED` → `Disconnected`，`reconnect` 重新取默认端点。
  - 所有 COM 对象在音频线程创建/释放；`Drop` 先 `Stop` 再释放 client，不跨线程销毁（沿用 macOS 教训）。
- **App 接入**：新增 `crates/app/src/windows_audio.rs` 镜像 `macos_audio.rs`：枚举 → 匹配输入/默认输出 → 格式协商 → 打开 `AudioLoopback` → 定时统计/退出码；`present_audio_keys()` 改为平台无关 façade（macOS 调 `macos_audio::present_audio_keys`，Windows 枚举匹配的 Openterface 输入端点 UID 列表），供 `preview_session.rs` 热插拔使用。`audio.rs` 的 `run`/`prepare_preview_audio`/`set_diagnostic_log_path` 按 `cfg` 分发。

### 3.4 App 层：UI、输入、硬件诊断与平台解耦

- **启用预览模块**：`main.rs` 中 `preview`、`preview_input`、`preview_session`、`preview_theme` 从 `#[cfg(target_os = "macos")]` 改为 `#[cfg(any(target_os = "macos", target_os = "windows"))]`；`Cargo.toml` 的 `eframe` 依赖同样放开；`run_preview` 在 Windows 调 `preview::run`。
- **解除 macOS 硬依赖**（`preview_session.rs` 等）：
  - `crate::macos_audio::present_audio_keys()` → 平台无关 `audio::present_audio_keys()`；
  - `openterface_kvm_essential_platform::macos::default_serial_port` → 平台无关 `platform::default_serial_port()`（Windows 返回 `\\.\COMn`）；
  - `crate::macos_video::open_preview_source` → `video::open_preview_source(device_unique_id)`（按 cfg 分发到 macos_video / windows_video）；
  - `avf_camera_ids()` / `list_avf_devices()` 在热插拔线程里替换为平台无关的相机设备 id 列表（Windows 可复用 `enumerate_cameras()` 的符号链接集合，或 MF 设备列表；需实测 1s 轮询耗时）。
  - `hardware.rs` 中 `use openterface_kvm_essential_platform::macos::{self, MacHidDevice}` 改为平台无关设备结构/函数（`platform::enumerate_hid_devices` / `find_hid_device` / `default_serial_port`），macOS 实现保持不变，Windows 提供同签名实现；`--hardware` 在 Windows 启用并输出同样的检查项（HID 寄存器读写、固件/HDMI、串口 `GET_INFO`、输入报告写入）。
- **输入与光标**：
  - `preview_input.rs` 的 egui `ViewportCommand::CursorGrab(CursorGrab::Locked)` / `CursorVisible` 已存在；`input::capture` 已声明 Windows `Locked` 支持。W4 先做最小 spike：真机验证 winit/eframe 在 Windows 下 `CursorGrab::Locked` 是否产生可用相对位移；若相对位移不足，增加 Windows Raw Input（`RegisterRawInputDevices` + `WM_INPUT`）作为补充，或按现有 `RelativePointerPolicy` 回退 Confined/绝对模式（**不修改 macOS 默认行为**）。
  - 修饰键映射：验证 `modifier_snapshot` 在 Windows 下 Win 键（`mac_cmd`/GUI）→ `LGUI`、Ctrl 仍为 Ctrl；补单测。物理键表已跨平台。
  - `F9` 捕获/释放、`Esc` 释放、`F10/F11` 全屏走现有 egui 逻辑；Windows 需验证全屏 + 光标锁定组合。
- **热插拔/会话**：复用 `SessionOrchestrator` + `HotplugTracker`（Windows 去抖 400ms 已实现）；优化枚举为原生 API 后 1s 轮询应在毫秒级。验证仅摄像头/音频变化不打断会话、串口/视频失败分类与重连预算。
- **报告与日志**：`--video`/`--audio` 的 backend 字段分别输出 `"Media Foundation"` / `"WASAPI"`；退出码语义与 macOS 一致（0 成功、2 usage、3 权限、4 无信号、5 未找到、6 后端不支持/其他）；诊断日志路径 `--log` 生效。

### 3.5 KVM/Core 层

- 不改协议与会话逻辑；确认：
  - `ChipSession::open_initialized` 在 Windows HID 后端上按现有顺序执行（GPIO0→SPDIFOUT 同步）；
  - `UsbModeController` 的 `SerialCommand(0x17)`、`ChipRegister`（MS21xx SPDIFOUT 位/旧固件阈值）、`ChipRegisterWithDtrPulse`（legacy CH9329）通过 Windows 串口/HID 后端工作；
  - Windows 串口独占与 Core transport 句柄复用（`kvm::serial::SerialSession` 现有单句柄约束）。

---

## 4. 分阶段计划（可勾选）

> 估算是工程量级参考，不含等待真机/硬件。每阶段完成后必须运行 `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 并汇报通过数量；先写方案/测试，再接生产路径。

### Phase W0 — Windows 基线、CI 与可测性（0.5–1 天，已完成）

**代码改动**
- [x] Windows 构建环境打通（Rust 1.100.1 GNU host + MSYS2 gcc + clang libclang；本机已验证 `cargo build --workspace --all-targets` 与全量测试）。
- [x] 修复中文 Windows 下 `--probe` 因 PowerShell GBK 输出导致 JSON 解析失败的枚举问题（`crates/platform/src/enumerate.rs` 强制 UTF-8，并保留为 SetupAPI 为空时的 CIM 降级路径）。
- [x] 处理 Windows 下 `openterface-kvm-essential-app` 的 macOS 专属 dead_code 警告（`video.rs`/`audio.rs` 顶部临时 `#![cfg_attr(not(target_os = "macos"), allow(dead_code))]`，W2/W3 启用 Windows 后端时移除），`clippy --workspace --all-targets -- -D warnings` 在 Windows 通过。
- [x] 在 `Cargo.toml` 引入 `windows = "0.101"` workspace 依赖（SetupAPI/HID/串口/COM/Media Foundation/WASAPI features）；`crates/platform/tests/windows_spike.rs` 验证 COM/WASAPI（`CoCreateInstance(MMDeviceEnumerator)`）与 Media Foundation（`MFStartup/MFShutdown`）编译链接，本机 GNU 工具链通过（MSVC 由 CI 首次运行验证）。
- [x] 新增 `.github/workflows/package-windows.yml`（windows-latest，submodules recursive，Rust 1.100.1，fmt/clippy/test/build --release + portable zip）。
- [x] README 增加 Windows 开发与测试环境说明（工具链、libclang、`cargo test` 命令）。

**测试**
- [x] 单元：基线测试在 Windows 全绿；新增 `windows_spike` 链接 spike、`hid_report` 与 Windows 纯逻辑 fixture 测试。
- [ ] CI：Windows job 待首次 push/手动触发验证（本机 fmt/clippy/test 已全部通过）。

**验收标准**
- 本机 Windows 下 `cargo build --workspace --all-targets`、`cargo fmt --check`、`clippy -D warnings`、`cargo test --workspace` 全绿；macOS CI 与 Windows CI 待远端运行确认。

---

### Phase W1 — 串口、HID 与原生枚举（对应原 Phase 1/2，已完成）

**代码改动**
- [x] `platform::windows::usb`：SetupAPI 原生枚举整机 USB 节点（`GUID_DEVINTERFACE_USB_DEVICE`），friendly name/manufacturer/instance 解析；纯解析 fixture 测试；`enumerate.rs` 主路径切到 `setupapi`，保留 CIM 降级。
- [x] `platform::windows::hid`：HID 接口枚举（`HidD_GetHidGuid` + `HidD_GetAttributes`/`HidD_GetPreparsedData` 读取 usage page/usage）；`WindowsHidBackend`（`CreateFileW(GENERIC_READ, FILE_FLAG_OVERLAPPED)`、`HidD_Get/SetFeature`、共享 `hid_report` 规范化/按 Report ID 校验、读取失败时 Report ID 0x00/0x01 回退、错误码映射、`OPENTERFACE_KVM_ESSENTIAL_HID_TRACE` 日志）。注：Windows 驱动下报告按旧传输原样发送即可（11 字节 MS2130S 请求验证通过）；描述符读取失败时按透传处理。
- [x] `platform::windows::serial`：SetupAPI 枚举 `GUID_DEVINTERFACE_COMPORT`（PortName/USB VID/PID 接口属性 + friendly name/path 降级）、`WindowsSerialBackend`（`CreateFileW` 独占打开、DCB 8N1、COMMTIMEOUTS 读写超时、打开前后清 DTR、帧空闲聚合、CH32V208 `0x17` 探测与 `0x31` 复位重试、`pulse_serial_dtr`、错误映射）。独占由 Windows `FILE_SHARE_MODE(0)` 强制（未另加进程内句柄表）。
- [x] `platform::windows::register()` + `register_host_backends()` 返回 `"win32"`；新增平台无关 `find_hid_interface`、`default_serial_port`，`enumerate_hid_interfaces`/`enumerate_serial_ports`/`pulse_serial_dtr` 按平台分发。
- [x] `app/hardware.rs` 去掉 macOS 专属 import（改用 `enumerate_hid_interfaces`/`find_hid_interface`/`default_serial_port`），`main.rs` 放开 `--hardware` cfg 到 Windows。

**测试**
- [x] 单元（跨平台纯逻辑）：`hid_report` 描述符解析/规范化；SetupAPI 路径与元数据 fixture → `UsbDevice`/`HidInterface`/`SerialPortDescriptor`；DCB 8N1 配置、COM 路径规范化与 COM 名解析、波特率/错误码映射、CH9329 checksum/`0x17` 回复解析；`find_hid_interface` 精确路径/VID-PID/usage-page 选择。
- [x] 集成（契约）：HID/串口后端未打开状态、空报告/非法参数、错误映射、无效路径 context 契约测试；逐字节由真机 `--hardware`（HID feature report 读写、CH9329 `0x17` 请求/响应、14 字节键盘释放报告写入）与现有协议 golden 测试覆盖；未单独抽象可注入 I/O trait。
- [x] 真机（本机 KVM-GO）：`--probe` 原生 SetupAPI 输出 `usb backend: setupapi`、7 设备/2 匹配、`1a86:fe0c`=`\\.\COM15`、`345f:2132` HID `mi_04` usage `ff00:0001`；`--hardware` **34 passed / 0 failed (PASS)**（固件 25.05.22.10、HDMI 1080p59.98、USB mode HID/serial 均为 target、14 字节输入写入后链路存活）；`--hardware --json` 正常输出 `ok: true`。
- [ ] 真机（如有 Mini-KVM / V3）：CH9329 串口与 DTR 路径复用验证；V3 `345f:2109` 识别（本机无设备）。
- [ ] USB host/target 实际切换与拔插恢复真机验证（当前 `--hardware` 为只读诊断，仅验证查询）。

**验收标准**
- [x] Windows 原生枚举 `--probe` 不依赖 PowerShell（CIM 仅作空结果降级），毫秒级返回正确结果；`--hardware` 真机通过。
- [x] Windows `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 全绿（293 passed / 0 failed：app 28、audio 32、core 27、input 49、kvm 84、platform 35、video 38）。
- [ ] macOS 325 tests 不回归（本机无 macOS 环境，待 macOS/CI 确认；macOS 路径仅改为经平台无关 façade 调用，行为保持一致）。

> W0/W1 进度（2026-12-21）：`cargo test --workspace` **293 passed / 0 failed**，`fmt`/`clippy -D warnings` 全绿；`--probe` 原生 SetupAPI 命中 KVM-GO；`--hardware` 真机 **34 passed / 0 failed (PASS)**（elapsed ~1.36s）；`--hardware --json` `ok: true`。偏差记录：HID 描述符 IOCTL 在零权限查询句柄上返回空，当前回退为透传（旧传输契约在 Windows 验证可用）；串口独占依赖 OS `FILE_SHARE_MODE(0)`；未单独抽象可注入 I/O trait。下一步：W2 Media Foundation 视频采集。

---

### Phase W2 — 视频采集与诊断（Media Foundation，已完成）

**代码改动**
- [x] `video::mf_format`（跨平台纯逻辑）：MF 子类型（MJPG/YUY2/NV12/RGB32/ARGB32）↔ `PixelFormat` 双向映射、`MF_MT_FRAME_SIZE/FRAME_RATE` 解析、隔行过滤、格式排序去重、strided YUY2/NV12/BGRA 重排（正 stride 填充、NV12 Y/UV 双平面、BGRA 负 stride 翻转）。
- [x] `video::mf`（`cfg(windows)`）：`MFEnumDeviceSources` 设备枚举、`IMFSourceReader` 采集（`GetNativeMediaType` 枚举、`SetStreamSelection`、`SetCurrentMediaType`、同步 `ReadSample`、`ConvertToContiguousBuffer` + `Lock` 拷贝）、MJPEG 用 `decode_mjpeg`、YUY2/NV12/BGRA 用共享转换器、HRESULT→`VideoError` 映射、`set_mf_log_path` 日志、`Drop/stop` Flush + 释放。
- [x] `platform::camera` Windows 枚举：Media Foundation 符号链接 + friendly name，解析 USB VID/PID 生成 `CameraDescriptor`，`--probe` 输出 `camera_path` 并与 `match_rules::select_camera` 匹配。
- [x] `app/windows_video.rs`：`fill_and_capture`（`--video` 文本/JSON 报告、`mf devices`、格式协商、帧统计、PPM 导出、退出码）、`prepare_preview`、`open_preview_source`；`app/video.rs` 按平台分发并在 `VideoReport` 增加 `mf_devices`；`windows_video` 在采集前 best-effort 打开 `ChipSession::open_initialized` 同步 GPIO0→SPDIFOUT（失败不影响其它摄像头）。
- [x] `--log` 路由到 `openterface_kvm_essential_video::set_mf_log_path`（打开/启动/停止与错误事件，非逐帧刷屏）。

**测试**
- [x] 单元（跨平台）：`mf_format` 6 个测试（子类型双向映射、MF 媒体类型字段解析与拒绝隔行/非视频、格式归一化、YUY2/NV12/BGRA stride 重排与 NV12→RGBA 转换）。
- [x] 单元（app）：`windows_video` 3 个测试（requested / first-available、KVM-GO 摄像头优先匹配、缺失/空设备列表）；`cargo test --workspace` 全绿。
- [ ] 集成（mock 样本层驱动 pipeline）：未单独抽象 MF 样本 mock；由真实 `IMFSourceReader` + 现有 `CapturePipeline` 覆盖。
- [x] 真机（Windows + KVM-GO）：`--probe` 枚举 2 个摄像头（内置 + Openterface），`camera_path` 匹配 KVM-GO；`--video --frames 30 --timeout-ms 5000` 连续两次 **30/30 frames, 1920x1080@30.000 MJPEG, capture streaming, result OK, exit 0**；`--save-frame` 导出 1920x1080 P6 PPM（6,220,817 bytes）；`--video --json` `ok: true, backend: "Media Foundation"`；`--log` 正常写入。
- [x] 芯片初始化：`OPENTERFACE_KVM_ESSENTIAL_VIDEO_TRACE=1` 观察 `chip=Ms2130s`, `gpio0_target=Some(true)`, `spdifout_target=Some(true)`, `spdifout_synced=true`（best-effort 成功）。
- [ ] 帧内容校验：KVM-GO 真机保存的 PPM 像素为均匀 0x07（近黑）；芯片初始化已成功、HDMI 状态为 1080p60，需在 target 输出可见亮画面时复测确认非全黑（或检查是否仍有 SPDIFOUT/信号源因素）。
- [ ] HDMI 拔插无信号恢复、摄像头被占用/Windows 隐私拒绝路径真机验证（当前未做物理拔插与拒绝设置测试）。

**验收标准**
- [x] Windows 测试、fmt、clippy 全绿；`--video` 真机稳定采集 1920x1080@30 MJPEG 无崩溃；
- [x] `--probe` 正确选择 Openterface 摄像头；帧等待/帧率/尺寸统计与 PPM 导出正确；
- [ ] 目标画面内容非黑帧与 HDMI 拔插恢复待真机内容复测（不阻塞 W4 预览接线）。

---

### Phase W3 — 音频回环（WASAPI，已完成）

**代码改动**
- [x] `audio::matching`：`AudioDeviceDescriptor` 增加 `vendor_id`/`product_id`（`serde(default)`），`device_vid_pid` 优先使用 USB ID 再回退 `model_uid`/UID；macOS 构造从 `model_uid` 填充；新增 Windows 端点匹配测试（拒绝默认麦克风）。
- [x] `audio::windows`（`cfg(windows)`）：`list_wasapi_devices`（`IMMDeviceEnumerator` 枚举 Capture/Render 活动端点、`GetMixFormat` 解析采样率/声道、MMDevices 注册表 Properties 解析 DeviceDesc/InterfaceFriendlyName/PnP 实例 VID:PID/EnumeratorName，默认输入输出标记）；`WasapiSource`/`WasapiSink`（shared mode 100ms buffer、COM MTA 线程内懒初始化/单一所有者、F32/I16/I32 ↔ I16 转换、silent packet、读超时/帧空闲、渲染缓冲等待写入、设备失效/权限/格式/占用错误映射、`reconnect` 重新打开、`Drop` 停流释放）；`set_log_path`。
- [x] `app/windows_audio.rs`：`fill_and_run`（`--audio` 报告/设备列表/匹配/默认输出/格式协商/回环统计/退出码/`--json`/`--log`）、`present_audio_keys`、`prepare_preview_audio`；`app/audio.rs` 按平台分发（`PreviewAudio`/`prepare_preview_audio` 暂标 `allow(dead_code)` 待 W4 预览启用），`map_audio_error` 权限文案按平台区分，文本渲染 Windows 使用 `audio devices`。

**测试**
- [x] 单元（audio crate）：WAVE 格式解析（plain float/PCM16/PCM32、WAVE_FORMAT_EXTENSIBLE 子格式）、F32/I16/I32 混音↔I16 转换与 NaN/钳位、端点元数据纯函数（endpoint GUID、VID/PID 解析、名称组合、transport 分类）、WASAPI 错误码映射、Windows 端点字段匹配。
- [x] 单元（app）：`windows_audio` 2 个测试（Openterface 端点识别、loopback 选项与失败退出码映射）。
- [ ] 集成（Fake/薄层驱动 loopback golden）：现有 loopback/Fake 测试继续运行；WASAPI 薄层 mock 未单独抽象。
- [x] 真机（Windows + KVM-GO）：`--audio --duration-ms 1500` 枚举 11 个端点，选中 `数字音频接口 (OpenterfaceA)`（`matched:345f:2132`，48kHz 2ch F32 混音→I16）→ 默认输出 `扬声器 (Realtek High Definition Audio)`，`loopback: streaming`，read/write 40800 frames、0 timeout/underrun/overflow/disconnect/error、exit 0；`--mute --volume 50` 生效（480 frames 写入、muted=true、volume=0.50）；`--device <内置麦克风 uid>` 覆盖成功；`--audio --json` `ok: true, exit_code: 0, backend: WASAPI`；`--log` 记录 capture/sink started。
- [ ] target 实际播放声音可闻/非零 peak 验证（本次采集输入为静音，`output_peak=0`）；默认输出切换/拔插重连、Windows 麦克风隐私拒绝路径未做真机测试。

**验收标准**
- [x] Windows 真机 LOOPBACK 稳定 `streaming`，无 underrun/overflow/爆音错误；找不到 Openterface 输入时报错且不回落默认麦克风（单元测试覆盖）。
- [x] `--audio` 文本/JSON/退出码/静音音量/设备覆盖与 `--log` 正常；
- [ ] 可闻输出与热插拔/权限拒绝真机确认待后续；延迟/欠载统计已记录（目标 60ms latency，本次 0 underrun）。

---

### Phase W4 — 预览 UI、键鼠输入与热插拔（对应原 Phase 5/6，已完成基础接线，交互待人工验证）

**代码改动**
- [x] `crates/app/Cargo.toml` 将 `eframe` 依赖从 macOS 扩到 `cfg(any(target_os = "macos", target_os = "windows"))`；`main.rs` 放开 `preview`/`preview_input`/`preview_session`/`preview_theme` 模块与 `run_preview` 到 Windows，`--preview` 在 Windows 可执行。
- [x] `preview_session.rs` 去 macOS 硬依赖：相机热插拔 id 改用 `video::native_camera_ids()`（macOS=AVFoundation、Windows=MF 设备列表）；音频 presence 改用 `audio::present_audio_keys()`（macOS=CoreAudio、Windows=WASAPI）；默认串口改用 `openterface_kvm_essential_platform::default_serial_port()`；预览源重开改用 `video::open_preview_source()`；文档与错误文案平台无关化。
- [x] 光标捕获/相对鼠标：现有 `PointerCapture`（Windows 策略 `Locked`）+ egui `ViewportCommand::CursorGrab/CursorVisible` 在 Windows 编译运行；winit Windows 已支持 `CursorGrabMode::Locked`（ClipCursor 居中）并通过 `DeviceEvent::MouseMotion` 由 eframe 转发为 `Event::MouseMoved`；相对位移经 `InputRouter::motion_relative` 分片为 i8 HID 报告；F9/Esc/失焦释放复用既有逻辑。
- [x] 修饰键：`preview_input::modifier_snapshot` 在 Windows 将 `mac_cmd`（Win 键）映射为 GUI、`command`（Ctrl）映射为 Ctrl；新增 Windows 专项单测。全屏 F10/F11、工具栏/状态栏/诊断栏/错误横幅、音频音量/静音/400ms 首次淡入均复用现有跨平台 UI（预览日志实测首次淡入后 `audio_muted=false`、`audio_status=streaming`）。
- [x] 清理临时 `allow(dead_code)`（`PreviewSource`/`open_preview_source`/`PreviewAudio`/`prepare_preview_audio`/`present_audio_keys` 已由预览路径使用）；Windows `clippy --workspace --all-targets -- -D warnings` 全绿；CLI 互斥/退出码测试继续通过。

**测试**
- [x] 单元：预览相关既有测试（`preview_input` 输入映射/路由/光标命令/相对策略、`preview_session` 设备选择/状态、`preview_theme`、`preview` 帧工具）全部在 Windows 编译并通过；新增 `windows_modifier_mapping_separates_ctrl_and_gui` 测试；`cargo test --workspace` **345 passed / 0 failed**（含无设备占位图状态断言）。
- [x] 集成（假后端编排）：现有 12 个编排器假后端集成场景在 Windows 全部运行通过；`cli.rs` 6 个 Windows CLI 契约测试通过。
- [x] 真机（Windows + KVM-GO，`--preview --log` 运行约 12s）：
  - 窗口创建成功（`MainWindowTitle="Openterface KVM - 0.1.0"`、`Responding=true`）；
  - 日志 `session transition discovering -> ready`，`serial_open=true control_open=true video_started=true audio_started=true`；
  - 视频 `status=streaming`、`delivered/shown` 持续增长、`fps≈29.0`、`frame_age_ms` 个位数、`dropped` 少量正常覆盖；帧哈希 `identical_streak` 较高与目标画面静止一致；
  - 音频 `audio_status=streaming`、`audio_frames_written` 持续增长、0 underrun、`audio_input=...146a655c...`、`audio_output=...fd981983...`、`audio_format=48000Hz 2ch i16`；
  - 芯片/固件 `chip=MS2130S firmware=25.05.22.10`、`hdmi_connected=true 1920x1080 59.98fps`；热插拔日志 `hotplug hid=true serial=true camera=true audio=true devices=1`；
  - `input_connected=true`、attach 后成功发出 2 个 release-all 包（`input_packets_sent=2`）。
- [ ] 真机人工交互（当前自动化会话无可见桌面，截屏为全黑，无法模拟键鼠）：`F9` 捕获鼠标后移动/点击/滚轮到达 target、`Esc`/F9 释放、键盘打字/组合键/自动重复、`F10/F11` 全屏、工具栏点击/USB Host-Target 切换、音量/静音滑块、HDMI/USB 拔插自动重连、退出恢复光标；`--preview` 画面显示（非黑帧）需用户在真实桌面确认。
- [ ] `preview` 相对/绝对鼠标模式在Windows 实机手感（`CursorGrab::Locked` + raw `MouseMoved`）待人工确认；若 egui/winit 焦点/原始鼠标行为异常，再按计划补 Win32 Raw Input 或回退策略。

**验收标准**
- [x] Windows 下 `cargo test --workspace`、`cargo fmt --check`、`cargo clippy -D warnings` 全绿；`--preview` 能启动并进入 `ready/streaming`，视频/音频/串口/控制会话建立无崩溃；
- [ ] 完整交互（键鼠捕获、全屏、工具栏、拔插恢复）与可见画面验收待人工在 Windows 桌面确认。

> W4 进度（2026-12-21）：预览 UI 已在 Windows 编译运行并进入 `ready/streaming`（视频 ~29fps、音频 streaming 0 underrun、芯片/固件/HDMI/串口状态正常）；修复首轮真机反馈：① 窗口图标改用 `AppIcon.png`（`ViewportBuilder::with_icon`，已确认 `WM_GETICON` 非零）且 exe 嵌入 `AppIcon.ico`（`build.rs` + winresource，提取校验为 32x32 Openterface 图标）；② `--preview` 独占控制台时 `ShowWindow(SW_HIDE)+FreeConsole`，从已有终端启动不隐藏，CLI 行为不变（`CREATE_NEW_CONSOLE` 启动后 `AttachConsole(target)` 失败验证控制台已分离）；③ 无设备时预览画布切换为内嵌占位图 `assets/NoDevice.png`（`PreviewBackend::has_current_device()` 判断，保留 Disconnected 的 Retry 按钮与错误横幅），并已 fast-forward 合并远端 `e5fc251`/`fcb26de`；④ USB Host/Target 切换修复：CH32V208 走 `SerialSession::usb_mode/set_usb_mode` 帧解析（跳过键鼠 ACK，避免 ACK/重复 0x97 帧导致 raw transport 读错位，`ch32v208_usb_switch_skips_input_ack_frames` 单测），真机序列 target→target→host→query(host)→target→query(target) 全通过；⑤ 流畅度优化：共享 `default_preferences` 优先 1080p60/50/30 MJPEG → YUY2 → NV12 → BGRA（macOS 同步生效：无 MJPEG 时优先 YUY2 1080p60，`avf_format` 与 CLI 测试已更新），dev 下为 video 设置 opt-level=2、app opt-level=1；真机 release/debug 预览均达 59.98fps（avg wait 16.9ms，原 debug 30fps 时仅 24.8fps 且 UI 循环 ~500/s），输入 1489 包无错误；⑥ 延迟优化：输入事件处理提前到视频纹理上传/绘制之前、绝对鼠标按帧合并为最新一包（`absolute_pointer_moves_are_coalesced_per_frame` 单测）、Windows 串口后端新增后台读线程持续排空设备 ACK（修复输入 ACK 堆积导致驱动缓冲占满/慢一拍，含管道 reader 单测）、MF SourceReader 设置 `MF_LOW_LATENCY`；⑦ 全屏自动隐藏顶部工具栏：进入全屏默认隐藏，指针在顶部 12px 条带持续悬停 500ms 后才显示（覆盖层不挤压视频、不改变视频坐标映射），离开工具栏 700ms 后隐藏，音频弹窗/下拉菜单打开时保持显示，指针捕获时立即隐藏；覆盖层拦截绝对鼠标事件避免工具栏点击泄漏到 target；`FullscreenToolbarState` 3 个状态机单测；⑩ Host Paste（参考 Openterface_MacOS ClipboardManager）：工具栏新增 Paste 按钮，读取主机剪贴板文本（Windows Win32 `CF_UNICODETEXT` / macOS `pbpaste`），通过 `PasteJob` 以 30ms 按下 + 30ms 间隔逐字符发送 US HID 键盘报告（支持 ASCII/Shift/Enter/Tab/CRLF，跳过并统计非 ASCII 字符）；悬浮进度卡片显示进度与 Stop，Esc 可取消，完成/停止显示短暂提示；粘贴期间屏蔽主机键盘转发避免交错，覆盖层拦截指针避免点击泄漏；日志新增 `input_pasting/input_paste_*` 与 `paste started/complete/cancel` 事件；⑨ CH9329 检测到后串口图标/波特率信息块变为可点击项（与音频图标弹出面板风格一致），点击弹出 Serial 面板选择 9600/115200，选择后实时 `SET_PARA_CFG`+RESET 切换并同步 target HID 释放状态，失败显示错误横幅且保留原连接；选择持久化到用户配置（Windows `%APPDATA%\Openterface KVM Essential\settings.json` / macOS `Application Support/Openterface KVM Essential/settings.json`），重连与重启自动沿用；⑧ CH9329 双波特率串口逻辑对齐 QT：探测 9600/115200，连接后自动通过 `SET_PARA_CFG`+50ms flash 等待+`CMD_RESET` 切到 115200 与 mode 0x02 并重新打开校验（失败/被拒时重试并回退保留原 9600 连接）；旧 CH9329 不再发送仅 CH32V208 支持的 `0x17`（避免 5 字节异常响应卡住帧解析）；预览日志新增 `input_serial_baudrate`；真机 Mini-KVM 从 9600/mode 0x82 自动升级到 115200/mode 0x02，`GET_INFO target_connected=true`、键鼠释放包 ACK 正常；`cargo test --workspace` **348 passed / 0 failed**（含无设备占位图与全屏工具栏状态机断言），fmt/clippy 全绿。限制：自动化会话无法看到/操作 GUI（截屏全黑），交互式键鼠/鼠标锁定/全屏/拔插恢复及“慢一拍”主观手感待用户真机确认；下一步 W5 打包与 CI、W6 真机矩阵。

---

### Phase W5 — Windows 打包与发布 CI（对应原 Phase 7，1 天）

**代码改动**
- [ ] `.github/workflows/package-windows.yml`（或统一 CI）：windows-latest MSVC，Rust 1.100.1，submodule，fmt/clippy/test/build --release；上传 portable zip（`openterface.exe` + README/许可证）。
- [ ] Windows 图标/版本信息资源（现有 `crates/app/assets/AppIcon.png` 转换为 `.ico`，用 `winres`/`embed-resource` 可选）；`--version` 输出 app + Core 版本。
- [ ] README 增加 Windows 快速开始、权限说明（摄像头/麦克风隐私设置、CH340 驱动提示）、已知限制（多设备端口链、非 US 布局）；`docs/verification-report.md` 初始表格。

**测试**
- [ ] 干净 Windows 环境按 README 构建/运行；artifact 下载后 exe 可启动并 `--probe`/`--version`；GNU（本机）与 MSVC（CI）均构建成功。
- [ ] CI 全绿；macOS packaged workflow 不受影响。

**验收标准**
- 每次 push/manual 触发产出可运行 Windows zip；三平台构建测试门禁通过。

---

### Phase W6 — 真机矩阵、性能与稳定性（对应原 Phase 8）

**测试矩阵**

| 维度 | 覆盖 |
|---|---|
| 设备 | Mini-KVM（Gen1）、KVM-GO（Gen3，本机已有）、V3 |
| 主机 | Windows 10/11 x64（Windows 10 1809+ 麦克风/摄像头隐私设置） |
| Target | Windows / Linux / macOS |
| 场景 | 视频显示、键鼠绝对/相对、音频回环/音量/静音、HDMI 拔插、USB 拔插、Host/Target 切换、全屏、指针捕获、1 小时长稳、20 次热插拔循环 |

**测试/记录**
- [ ] 1080p30 采集→显示延迟记录（目标 ≤100ms 典型）；CPU 占用（软解 MJPG + 音频）。
- [ ] 音频延迟/underrun/overflow 统计；长稳无连续爆音。
- [ ] 内存 1 小时无持续增长；20 次热插拔全部恢复或给出可复现缺陷记录。
- [ ] `docs/verification-report.md` 完成结果表 + 性能数据 + 已知限制；README 更新支持状态。

---

## 5. 测试矩阵与命令

| 层级 | 内容 | 运行位置 |
|---|---|---|
| 纯逻辑单测（跨平台） | 协议 golden、输入路由、视频格式/转换/MJPEG、音频 DSP/回环、匹配规则、PnP/MF/WASAPI 元数据解析与错误映射表 | 三平台 CI 均运行 |
| 平台单测（`cfg(windows)`） | Win32 报告规范化/句柄表/DCB/端点属性解析等（尽量把纯部分提出来） | Windows CI + 本机 |
| 集成（mock/薄层） | HID/串口后端调用序列与逐字节 golden；视频样本层 pipeline；音频 Fake/薄层回环 hash；编排假后端 | Windows CI + 本机 |
| CLI 契约 | `--probe`/`--hardware`/`--video`/`--audio`/`--preview` 参数校验、退出码、JSON/文本 schema | 本机 + CI |
| 真机 | KVM-GO / Mini-KVM / V3 × Windows，含热插拔/长稳/权限拒绝路径 | 手工验收，记录进 `docs/verification-report.md` |

本机（Git Bash）测试命令：

```bash
cd /e/work/Openterface-KVM-Essential
export PATH="/c/Users/ASUS/.cargo/bin:/c/msys64/mingw64/bin:/c/msys64/mingw64/opt/llvm-21/bin:$PATH"
export LIBCLANG_PATH="C:\\msys64\\mingw64\\opt\\llvm-21\\bin"

cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p openterface-kvm-essential-app -- --probe
cargo run -p openterface-kvm-essential-app -- --probe --all --json
```

基线：当前 Windows 272 passed / 0 failed（macOS 325）；每阶段新增测试数量在阶段完成时记录到本文件对应进度行。

---

## 6. 风险与缓解

| 风险 | 影响 | 缓解 |
|---|---|---|
| Windows HID feature report 行为差异（只读句柄、Report ID、长度不足/超长） | 芯片寄存器读写失败、视频黑帧 | W1 先用本机 KVM-GO 做 spike 验证旧 Qt 的 `GENERIC_READ + OVERLAPPED` 与 0x00/0x01 回退；把规范化/裁剪做成纯函数 + fixture 单测；失败路径逐字节记录日志 |
| MF 摄像头符号链接无法稳定对应 USB VID/PID/location | 选中内置摄像头而非 Openterface | 纯函数解析符号链接；`match_rules` 已按 VID/PID 优先；`--device` 手动覆盖；多设备时按符号链接排序规则固定 |
| WASAPI shared mode 混音格式通常为 float32；端点属性不含 VID/PID | 无音频输出或选错输入 | 扩展 `AudioDeviceDescriptor` 可选 VID/PID（SetupAPI 查父 USB 设备）；`IsFormatSupported`/mix format 转换；只匹配 Openterface，绝不回退默认麦克风；fixture 测试匹配规则 |
| Windows 麦克风/摄像头隐私开关返回 `E_ACCESSDENIED`/拒绝 | 首启失败 | 映射 `PermissionDenied` 与明确提示（Windows 设置 → 隐私和安全性 → 麦克风/相机）；仅音频静音不影响视频；测试允许/拒绝两条路径 |
| 串口独占 / DTR 误复位 / CH340 驱动缺失 | 串口打不开或设备被复位 | 进程内唯一句柄表 + `CreateFile` 独占；打开后清 DTR；`pulse_serial_dtr` 用 `EscapeCommFunction`；README 提示驱动；重连先释放旧句柄 |
| 每轮热插拔 spawn PowerShell 慢且受代码页影响 | 1s 轮询卡顿、中文设备名解析失败 | W1 换 SetupAPI 原生枚举（目标 <50ms/轮）；本次已修复 GBK→UTF-8 作为过渡 |
| eframe/winit 在 Windows 的 `CursorGrab::Locked` 相对位移不达预期 | 相对鼠标模式不可用 | W4 先做最小交互 spike；必要时 Raw Input 补强或按 `RelativePointerPolicy` 回退绝对/Confined（保持 macOS 默认不变） |
| GNU 与 MSVC ABI/库差异（`windows` crate / MF 链接） | 本机能编 CI 编译失败或反之 | 不写 C++ shim；W0 在 GNU + MSVC 都验证最小 FFI；CI 以 MSVC 为准，本机 GNU 回归 |
| 多设备/端口链配对（同一主机多台 Openterface） | 选错设备/串口配对 | 复用现有 `match_rules`（VID/PID + location）；Windows instance id/location 映射补 fixture；多设备唯一配对列为已知限制（与 README 现有说明一致） |

---

## 7. 建议里程碑与下一步

1. **M1（W0 + W1）**：Windows `--probe` 原生枚举 + `--hardware` 真机通过（KVM-GO 本机已连接，可立即验证）——最快建立信心。
2. **M2（W2）**：`--video` 在 Windows 真机采到 1080p30。
3. **M3（W3 + W4）**：`--audio` + `--preview` 完整交互（视频、键鼠、音频、热插拔）。
4. **M4（W5 + W6）**：Windows CI/zip 产物 + 三设备矩阵与稳定性报告。

合计估算约 **10–17 个工作日**（不含等待硬件/真机反馈）；W2 视频与 W3 音频在接口稳定后可并行。

> 进度记录方式：完成某阶段/子项后在本文件勾选 `[x]`，并在阶段末尾追加“进度（日期）：`cargo test --workspace` N passed / 0 failed + 真机结果”。
