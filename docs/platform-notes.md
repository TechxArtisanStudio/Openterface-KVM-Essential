# 平台实测笔记（Phase 0 / Phase 1 / Phase 2 / Phase 3 / Phase 4 / Phase 5 / Phase 6）

> 记录 Phase 0–6 期间在三平台/本机实测得到的结论、环境差异与待真机验证项。
> 计划中的待验证清单编号见 `docs/Openterface-KVM-Essential_Plan.md` §6。

## 1. 本机基线（2026-12-16）

| 项目 | 实测值 |
|---|---|
| 主机 | macOS 26.7.3（Build 25G342），arm64（Apple Silicon） |
| Rust | rustc / cargo 1.100.1（`rust-toolchain.toml` 固定，组件 rustfmt + clippy） |
| C 工具链 | Apple clang 21.0.0（Xcode）；`libclang.dylib` 存在于 Xcode 与 CommandLineTools |
| Core 基线 | `third_party/Openterface_Core` @ `599931189fe50b8d1fdfd6ecbe71e1ebc0345fde` |
| 真机硬件 | 2026-12-16 接入 **KVM-GO（Gen3）**：`345F:2132` MS2130S 视频复合设备 + `1A86:FE0C` CH32V208 串口/控制设备（详见 §3.4） |

本机环境注意事项：

- 当前网络直连官方 Rust 源很慢/超时，安装 1.100.1 使用 `rsproxy.cn` 镜像后成功；`~/.cargo/config.toml` 也配置为 rsproxy。
- 非交互 shell 默认 PATH 不含 `~/.cargo/bin`，脚本/CI 中需显式加 `export PATH="$HOME/.cargo/bin:$PATH"`。
- Windows / Linux 主机本次不可用，**仅 macOS 完成了实际编译、测试与运行**；三平台构建与真机验收待补齐。

## 2. 构建与 FFI 实测结论

- `core-sys` 用 `cc` 直接编译 Core 源清单（不依赖 CMake），以 C17 编译并链接为静态库，链接 `op_core_version()` / `op_core_native_version()` 成功，Core 版本均为 `0.1.0`。
- `bindgen` 需要 libclang；默认会给枚举常量加类型前缀（`op_usb_mode_t_OP_USB_MODE_HOST`），必须 `.prepend_enum_name(false)` 才能得到 `OP_STATUS_OK` / `OP_USB_MODE_TARGET` / `OP_VIDEO_CHIP_MS2109` 这类扁平常量。
- 关键结构体尺寸断言通过（`crates/core/tests/ffi_layout.rs`）：
  - `op_device_info_t` = 2336 bytes
  - `op_version_t` = 12 bytes
  - `op_video_input_status_t` = 16 bytes
  - `op_ch9329_parsed_packet_t` = 264 bytes（5 + 255 + 4）
- backend vtable 桥接实测通过（`crates/core/tests/backend_bridge.rs`）：
  - `HidBackend` / `SerialBackend` 通过进程级类型擦除注册，`op_core_register_platform_backends` 注册成功；
  - Mock HID 驱动 `op_video_chip_controller_*`：检测、寄存器读写产生 `0xB5` / `0xB6` feature report；
  - Mock Serial 驱动 `op_native_transport_init_serial` 与 `UsbModeEndpoint::set/get`：写出 CH9329 `57 AB 00 17` USB 切换包并解析响应；
  - 未注册（`fail_open`）时返回 `Status::Io` / `OP_STATUS_*` 映射符合预期。
- 包体规则已用 golden 测试锁死：`op_input_build_*` 返回的 11/13/14 字节数组即完整包（末尾已带一次 checksum），发送层不得再追加。鼠标相对包实测 `[57 AB 00 05 05 01 01 05 00 00 13]`（Core 自带 `input_test.c` 的 0x12 向量少算了 buttons 字节，别照抄旧注释的求和）。
- `op_ch9329_parse_packet` 要求长度严格匹配，坏校验返回 `IO_ERROR`；`StreamParser` 按此实现前缀垃圾跳过、尾随 `0x57` 保留、按 header len 裁剪、坏校验仍出帧（`valid=false`, `Status::Io`）。
- USB 模式：`UsbModeEndpoint::set` 在 `device.capabilities != 0` 时 Core 会校验 `OP_CAPABILITY_USB_ROLE_SWITCH`（bit 9，即 `1 << 9`）；测试里只设键盘位会被拒绝为 `NotSupported`，构造 DeviceInfo 时须按 profile 能力填全。
- macOS 真实后端 `register_host_backends()` 返回 `iokit+posix`：HID 走 `IOHIDManager/IOHIDDevice` 直接 FFI（feature report），串口走 POSIX termios；`--hardware` 调用真实后端做只读诊断。HID feature report 长度必须匹配 `ReportDescriptor`（见 §3.4）。

## 3. macOS 枚举实测（S2 / S3）

### 3.1 USB 枚举

| 方法 | 本机实测结果 |
|---|---|
| `system_profiler SPUSBDataType -json` | 返回 `{"SPUSBDataType":[]}`（空数组），但本机实际有 USB 设备（见下）；耗时约 4s |
| `ioreg -r -c IOUSBHostDevice -l -w 0` | 正常列出 7 个设备，耗时远低于 1s |

由于 `system_profiler` 在当前环境返回空，`platform` 的 macOS 枚举实现为：先调 `system_profiler` 并解析 JSON；若结果为空则回退解析 `ioreg` 文本。**Phase 6 更新**：`enumerate_usb_devices()` 改为直接 IOKit 枚举 `IOUSBHostDevice`（`IOServiceMatching`/`IOServiceGetMatchingServices`/`IOIteratorNext`，读取 `idVendor`/`idProduct`/`locationID`/名称/厂商/序列号，回退 `IORegistryEntryGetName`，`backend="iokit"`，location 为 8 位十六进制小写如 `"00200000"`），`enumerate()` 优先使用 IOKit 结果，仅在为空/不可用时才回退 `system_profiler`/`ioreg`。真机实测 `--probe` 约 1.2 s（此前 `system_profiler`/`ioreg` 约 4 s），枚举 11 个 USB 设备、2 个匹配、1 个逻辑设备；`--hardware` 34 passed/0 failed（见 §3.10）。

本机 `--probe --all` 实际枚举到的设备（均为无关设备，匹配数为 0）：

```
05ac:800b USB2 Hub / Apple
05ac:110b EarPods / Apple, Inc.
05ac:800c USB3 Gen2 Hub / Apple
05e3:0608 USB2.0 Hub
320f:5055 VXE V87
10c4:0005 USB OPTICAL MOUSE / YSPRINGTECH
343c:0000 USB Type-C Digital AV Adapter
```

结论：

- 纯 VID/PID 设备矩阵匹配逻辑（`platform::identify`）已由单测锁死，三设备（Mini-KVM `534D:2109` + `1A86:7523`、KVM-GO Gen3 `345F:2132` + `1A86:FE0C`、V3 `345F:2109` + `1A86:FE0C`）与干扰设备过滤均通过。
- **未验证**：真机插入后的 macOS 节点/串口名/摄像头映射；`system_profiler` 在正常桌面终端是否仍为空（可能与本机沙盒/远程会话有关，需在实体机上复测）。
- 风险：若后续需要摄像头 ↔ USB VID/PID 映射（S3）或 HID 路径，`system_profiler`/`ioreg` 文本解析不够稳定；Phase 2/3 优先切到 IOKit（`objc2-io-kit`）或 AVFoundation `uniqueID` + IOKit 映射。

### 3.2 串口（S2）

- 本机无硬件时 `/dev/cu.*` 仅 `cu.Bluetooth-Incoming-Port` / `cu.debug-console`。
- 接入 KVM-GO 后 CH32V208 出现 `/dev/cu.usbmodem02615C0D11011`（`/dev/tty.usbmodem02615C0D11011`；旧固件曾为 `usbmodem1201`/`usbmodem11201`），权限 `crw-rw-rw-`；无需 CH340 驱动（CDC-ACM 原生识别）。节点编号由 USB 序列号派生并随重枚举变化，不得缓存路径，运行时按 VID/PID + 枚举重新发现。
- macOS 真实后端（`crates/platform/src/macos.rs`，Phase 1 重写）：POSIX termios 打开 `/dev/cu.*`（`O_RDWR|O_NOCTTY|O_NONBLOCK|O_CLOEXEC`、raw 8N1、`CLOCAL|CREAD`、清 `PARENB|CSTOPB|CRTSCTS`、`VMIN=0/VTIME=0`）；波特率由 `resolve_baudrate` 决定（`device.default_baudrate()` 若为受支持速率则优先，否则按 VID/PID 芯片默认，再回退 9600），KVM-GO 的 profile hint 为 9600，`SerialSession` 对 CH32V208 则显式传 115200（实测真机两档均可用）。打开前后都执行 `TIOCMBIC(TIOCM_DTR)` 清 DTR 防 CDC 复位并 `tcflush(TCIOFLUSH)`。读写为后台读线程 + 写锁架构（见 §3.5）：errno 映射 `ENOENT/ENODEV/ENXIO→NotFound`、`EACCES/EPERM/EBUSY→Busy`、`ETIMEDOUT→Timeout`、其余 `Io`；`read` 首块 1500 ms 超时，随后以 60 ms 帧空闲间隔聚合并返回 pending 数据；`write` 持 `write_lock` 并检测断线（`disconnected` → `Status::Io`）；读线程 `poll(fd, POLLIN, 50 ms)` 在 `POLLHUP/POLLERR/POLLNVAL` 且无数据或不可恢复读错误时置断开并发送一次 `Closed(Status::Io)`。
- 打开 CH32V208 串口时后端内置健康探测与自动恢复：`tcsetattr` 后首条命令可能被固件丢弃，`open` 会以 600 ms 超时重试 `0x17` 查询 2 次；仍无应答则发送 CH9329 软复位 `0x31 CMD_SYSTEM_RESET`（`[57 AB 00 31 00 33]`），等待 USB 重枚举（节点消失后再出现，最多 10 s），重开并最多重试 5 次探测；失败返回超时。详见 §3.4。

### 3.3 摄像头 / 音频（S3 / S14 / S18）

- Phase 0 仅完成 `video`、`audio` crate 的纯逻辑与 Fake 测试；**Phase 3** 完成 macOS AVFoundation 视频后端（见 §3.7）；**Phase 4** 完成 macOS CoreAudio 音频后端与跨平台音频回环逻辑（见 §3.8）；**Phase 5** 完成跨平台输入映射/路由/捕获状态机与 `--preview` 键鼠转发（见 §3.9）；**Phase 6** 完成会话编排/热插拔/基础 UI（见 §3.10）。
- **AVFoundation 实测（本机 KVM-GO + 内建/iPhone 摄像头）**：`AVCaptureDevice` 枚举 `USB3 Video` `uniqueID=0x200000345f2132`（与 platform `camera_path` 一致）与 `Ian的iPhone Camera`；KVM-GO 只有 `yuvs`(YUY2)/`420v`(NV12) 原始格式（无 MJPEG），含 1920x1080@25/30/50/60 等；`availableVideoCVPixelFormatTypes` 含 `2vuy yuvs 420v 420f 0x20 BGRA`，当前 shim 直接要求输出 `kBGRA32`。`AVCaptureDeviceTypeExternal`（macOS 14+）与 `BuiltInWideAngleCamera` 用于枚举。
- **TCC 权限**：本机非交互终端下 `authorizationStatus=0`（not-determined），`requestAccessForMediaType` 返回拒绝（环境限制）；shim 仍保留请求与状态映射（Authorized/NotDetermined/Denied/Restricted/Unknown → `PermissionDenied` 或授权成功），`--video` 实测报告 `authorization=not-determined`、`permission_requested=true`、退出码 3。授权需通过 `scripts/macos-bundle.sh` 生成的 ad-hoc 签名 `target/Openterface KVM Essential.app`（`Info.plist` 含 `NSCameraUsageDescription`），在「系统设置 > 隐私与安全性 > 相机」授权后运行；真机 1080p30 采集/显示与延迟测量待用户授权后验证。
- **CoreAudio 实测（Phase 4，本机 KVM-GO + EarPods）**：见 §3.8（设备枚举/`model_uid` 匹配、48kHz 2ch 输入→默认输出 44.1kHz 2ch 重采样回环、TCC 状态/请求、`NSMicrophoneUsageDescription`）。
- **待验证**：macOS `.app` 首次麦克风授权/拒绝两条路径与可闻回环；Windows/Linux 视频/音频后端。

### 3.4 KVM-GO 真机实测（2026-12-16，macOS arm64）

硬件与枚举：

| 项目 | 实测值 |
|---|---|
| 视频/复合设备 | `345F:2132`，厂商 `MACROSILICON`，名称随接入端口显示 `"USB2 Video"`（经 USB2 Hub，location `01140000`）或 `"USB3 Video"`（直连端口，location `01200000`；当前 `@00200000`，序列号 `20210623`） |
| 视频 HID 接口 | primary usage page `0xFF00`、usage `0x0001`；`--hardware` 时 8 个 HID 设备中过滤出 1 个相关接口，locator `345f:2132@00200000` |
| HID ReportDescriptor | `0600ff0901a1018501150026ff00750895080901b1028502150026ff007508953f0901b1028503150026ff00750896ff0f0901b102c0` → Feature report ID **1/2/3**，总长（含 report ID）**9/64/4096** 字节；**没有 report ID 0**；`MaxFeatureReportSize=4096` |
| 控制/串口设备 | `1A86:FE0C`，厂商 `wch.cn`，`"Openterface Host"`，CH32V208，location `00120000`，USB Address 3；新固件（序列号 `02615C0D1101`）为 6 接口复合设备：IF0 CDC Control（ep 0x81）、IF1 CDC Data（ep 0x05 OUT maxp 16 / ep 0x83 IN maxp 64）、IF2/3 Host CDC-ECM（`en13`，MAC `02:61:5c:0d:11:01`；当前拿到链路本地 `169.254.x.x`，`ping 192.168.30.3` 不通，待单独排查）、IF4/5 Target CDC-ECM（ep 0x07 / ep 0x87）；旧固件为 4 接口 |
| 串口节点 | `/dev/cu.usbmodem02615C0D11011`、`/dev/tty.usbmodem02615C0D11011`（旧固件 `/dev/cu.usbmodem1201`） |
| 代际/芯片识别 | generation `kvm-go-gen3`，video chip `MS2130S`，serial chip `CH32V208`；profile `ms2130s-video`（proto `MS21XX_REGISTER`，caps `0x1b80`）与 `kvm-go-gen3`（proto 串口，caps `0x1fff`，9600） |
| 寄存器映射 | hdmi `0xFA8D`，firmware `0x1FDC..0x1FDF`，width `0x1CFC/0x1CFD`，height `0x1CFE/0x1CFF`，fps `0x1D02/0x1D03`，pclk `0x1D00/0x1D01`，gpio0 `0xDF00`，spdifout `0xDF01` |

**HID 关键发现：Core 固定尝试序列与 macOS IOKit 描述符不匹配**

- Core `video_chip_controller.c` 对 MS2130S 的读取/写入尝试固定为：`(report_id=0x01, len=11)` → `(0x00, 11)` → `(0x00, 65)`（源自 Linux/Windows 传输层）。
- 在 macOS IOKit 上 `IOHIDDeviceSetReport/GetReport` 需要报告长度与设备的 ReportDescriptor 一致。KVM-GO 的描述符只有 ID 1/2/3（总长 9/64/4096），不存在 report ID 0。
- 实测故障：首次运行 `--hardware` 时，第 1 条 11 字节 ID 1 请求侥幸 `send=ok get=ok n=11 value=0xff`；紧接着 Core 回退到 report ID 0 的请求后，设备开始持续返回 `kIOReturnNotResponding (0xE00002ED)`；此后所有 HID 读（包括重开 session）全部 io error。`libusb_reset_device` 与 USB Hub 端口断电再上电均未能让 MS2130S 恢复（端口停在 `conn=1 en=0`），必须**物理拔插重新上电**。结论：不能向该设备发送描述符之外的畸形 feature report / 未知 report ID。
- 官方 macOS 应用（`TechxArtisanStudio/Openterface_MacOS`）的做法可佐证：其 HID 测试使用 9 字节 report `[0x01, 0xB5, hi, lo, 0, 0, 0, 0, 0]`，report ID 1；MS2130S 解析同样取索引 4 的字节（`[reportID=0x01, cmd, addrHi, addrLo, data, ...]`）。
- 修复（`crates/platform/src/macos.rs`）：创建 HID 会话时读取 `ReportDescriptor` 并解析每个 report ID 的 Feature 报告总长；发送前把 Core 的请求裁剪/补零到描述符长度（KVM-GO ID 1：11 → 9 字节），对描述符中不存在的 report ID 直接返回 `Status::InvalidArgument`，**不调用 IOKit**；`get_feature_report` 同样按描述符长度限制。修复后真机 `raw read 0xFA8D`：`report_id=0x01 len=11` 归一化为 9 字节后 `send=ok get=ok n=9 value=0xff`，ID 0 的两条回退请求在平台层被拒绝（`invalid argument`），不再触达设备。
- 风险：该归一化基于运行时解析的 ReportDescriptor，对其它代际/固件同样生效；若未来设备把 protocol 数据放在超过描述符长度的位置，需要重新评估。Core 侧后续最好增加基于 HID 描述符/平台能力的长度协商，而不是固定 11/65 字节。

**HID 真机读数（修复后，KVM-GO）**

| 项目 | 实测值 |
|---|---|
| HDMI 状态 `0xFA8D` | `0xFF`，`connected=true` |
| 固件 `0x1FDC..0x1FDF` | `[0x19, 0x05, 0x16, 0x0A]` → `25.05.22.10`，code `25052210` |
| 输入时序 | 2560x1440 @ 59.970 fps，pixel clock 241690 kHz（raw fps=5997，pclk=24169，高字节/低字节分别读取后合成；1080p 输入时曾测得 1920x1080@59.980 / 148490 kHz） |
| SPDIFOUT `0xDF01` | `0xFF` |
| VideoStatusPoller | `connected=true 1920x1080 @ 59.980 fps, pixel clock 148490 kHz` |
| HID 路径 USB 模式 | `target` |

**串口真机结果与固件缺陷根因**

- 首次接入（HID 尚未被畸形报告打挂前）运行 `--hardware`：串口全部通过 —— `serial.open` 成功；`0x17 QUERY` 发送 `tx=[57 AB 00 17 05 00 00 00 00 03 21]`，收到 `rx=[57 AB 00 97 01 01 9B]`，`status=0x01` → `mode=target`；Core `UsbModeEndpoint`（CH32V208 provider）同样返回 `target`。
- 之后串口进入静默：`open`/`write` 成功，但 `0x17`、`0x01 GET_HID_INFO`、`0x08 GET_PARA_CFG` 均超时无返回。已排除：9600/115200 与 DTR/RTS 四组合（cu/tty）、`libusb_reset_device(1a86:fe0c)`、libusb 直连 bulk OUT 0x05 / IN 0x83（OUT ACK、IN 超时）、直接 `SET_LINE_CODING`(9600/115200/57600/230400)+`SET_CONTROL_LINE_STATE`、tty 与 libusb 写 261/300/4096 字节零填充、RTS 拉低 4s/5s 硬件复位、整组 Hub 断电。期间 ECM `en13` 存活、`ping 192.168.30.3` 通，说明 MCU/USB 栈未死，仅 CDC-ACM 协议应答通道停摆。
- **根因定位（对照官方固件 `TechxArtisanStudio/Openterface_KM`）**：
  1. `peripheral_main.c` 启动时 `CH9329_Cmd_GetInfo_Reply(00)` 会把一条 14 字节 `GET_INFO` 启动帧排入响应队列；`km_km_ring.c` 的 `USB_SendFromQueues()` 在 `USBD_Endp3_Busy` 置位时停止发送。
  2. `km_usb_prop.c` 的 `USBD_Status_In()` 处理 `CDC_SET_LINE_CODING`（主机 `tcsetattr` 触发）时执行 `_ClearDTOG_TX(ENDP3); SetEPTxStatus(ENDP3, EP_TX_NAK)`，取消已挂起的 EP3 IN 传输，但**不产生完成中断、也不清 `USBD_Endp3_Busy`**（该标志只在 `EP3_IN_Callback()` 清零）。于是响应队列永久卡住，任何 CH9329 应答都发不出去。只有 `USBD_Reset()` 会清 `USBD_Endp3_Busy`。
  3. `0x31 CMD_SYSTEM_RESET` 在固件 `CH9329_DispatchCommand` 中真实存在：先回状态再 `NVIC_SystemReset()`（BLE 模式延迟 500 ms）。发送 `[57 AB 00 31 00 33]` 后 USB 重枚举（`ioreg sessionID` 变化，`/dev/cu.usbmodem1201` 消失约 3–5 s 后重建），`USBD_Reset()` 清忙标志，重启后 `Main_Circulation` 重新发出启动 `GET_INFO` 帧，`0x17` 恢复应答。实测 libusb 冷探针：复位后初始排空 28 字节即两条启动帧（`57 AB 00 81 08 01 00 00 06 00 00 00 00 92` 与 `... 01 01 ... 93`），随后 `0x17` 得 `57 AB 00 97 01 01 9B`。
  4. 次生现象：即使 EP3 未卡死，macOS tty 在 `tcsetattr` 后**首条 `0x17` 常被丢弃**（`UART2_USB_Init`/`SET_LINE_CODING` 重置队列时序），需重试；刚软复位后首次 `0x17` 可能返回 `status=0x00`（host），紧接着再查即为 `0x01`（target）。此外偶发应答重复两帧，解析器按首帧处理。
- 上游先例 `curtisgalloway/panio#238` / PR #275（同款 `1a86:fe0c` 静默、261 字节零填充）与本机现象一致，但本机证明零填充并非恢复关键（加重试后去掉填充仍稳定通过），且 raw libusb claim 会干扰 macOS `AppleUSBACMData` 状态（先 raw 后 tty 查询 3 次仅 1 次成功），故最终采用纯 tty 方案。
- 供电拓扑：`1A40:0101`（`"USB2.0 HUB"`）`wHubCharacteristics=0x00E0`（ganged 联动供电，不支持按口断电）；整组 `CLEAR_FEATURE(PORT_POWER)` 断电 2 s 再上电曾导致 CH32V208 掉线且不重枚举，需避免。
- macOS 后端实现（`crates/platform/src/macos.rs`）：`MacSerialBackend::open` 打开后先 `probe_ch32v208_with_retries(fd, 2)`（600 ms 超时、间隔 150 ms，按帧解析 `57 AB` 头/长度/校验和，跳过启动帧与噪声）；失败则写 `0x31` 软复位、关闭 fd、`wait_for_serial_node`（最多等节点消失 2 s，再等重建最多 10 s）、重开并重试 5 次；成功才保留 fd。已删除旧 `SERIAL_PARSER_RESYNC_BYTES`/261 字节零填充及 `rusb` 依赖。
- **固件修复与验证（2026-12-16，KVM-GO / `Openterface_KM` mode 7）**：在本地固件中修复三处缺陷并烧录真机验证：
  1. 新增 `USBD_EP3_AbortTx(tx_status)`，在重写 EP3 TX 状态（NAK/DIS）放弃传输时同步清 `USBD_Endp3_Busy=0` 与 `Uart.USB_Up_IngFlag=0`，应用于 `USBD_SetConfiguration`、`USBD_Status_In` 的 `SET_LINE_CODING` 分支、纯 ECM 桥接 `SET_INTERFACE`。
  2. `USBD_Data_Setup()` 的 line coding 条件修正为 `HasHostCdcAcm() || (!HasHostCdcEcm() && !HasHostCdcNcm())`（`f0ca441` 之后条件在 ACM+ECM 模式下误拒 `GET/SET_LINE_CODING`，导致 EP0 STALL；修复后 libusb `SET_LINE_CODING IF0=7`、`GET_LINE_CODING` 返回 7 字节）。
  3. `USBD_Reset()` 的 EP5 初始化条件 `#ifndef USB_WORK_MODE_BRIDGE_NCM` 恒假（模式宏始终有定义），导致 mode 7 下 EP5 RX 永久 DISABLED、bulk OUT 返回 `PIPE`；改为 `#if !USB_WORK_MODE_BRIDGE_NCM` 后 EP5 正常（`GET_STATUS(0x05)` 返回 2 字节，bulk OUT 11 字节收到 14 字节应答）。
- 新固件真机验证：串口节点 `/dev/cu.usbmodem02615C0D11011`，连续 3 次 `./target/debug/openterface-kvm-essential --hardware --serial-path /dev/cu.usbmodem02615C0D11011` 全部 **29 passed, 0 failed (PASS)**（elapsed 4.3–5.3 s），`serial.open` 直接成功、`serial.usb_switch_query: rx=[57 ab 00 97 01 01 9b] status=0x01 mode=target`，不再需要 `0x31` 软复位恢复；macOS 后端仍保留探测重试/软复位以兼容旧固件。新固件 USB 描述符为 6 接口（IF0/1 ACM、IF2/3 Host ECM、IF4/5 Target ECM），ECM `en13` 当前为链路本地 `169.254.x.x`、`ping 192.168.30.3` 不通，属单独问题待查。
- `--hardware` 真机命令（macOS）：`cargo run -p openterface-kvm-essential-app -- --hardware [--serial-path <device>] [--json]`；只做只读查询（`0x17 QUERY`），不会切换 USB 模式。
- 注意：Chrome 等浏览器/串口工具若占用 `Openterface Host` 的串口会导致打开失败。

### 3.5 Phase 1 串口链路与输入包（2026-12-16，macOS）

macOS 串口后端（`crates/platform/src/macos.rs`）重构：

- **读线程 + 聚合**：`MacSerialContext` 持 `fd`、后台 `SerialReader`（`poll(fd, POLLIN, 50 ms)` + 非阻塞 `read`，经 `mpsc::channel<ReadEvent>` 发送 `Data`/`Closed`）、`pending`、`read_timeout`（1500 ms）、`write_lock: Mutex<()>`、`disconnected` 原子标志。`read` 先 `recv_timeout(read_timeout)` 取首块，再以 `SERIAL_FRAME_IDLE=60 ms` 聚合并取 `pending`；空读返回 `Timeout`。读线程遇 `POLLHUP/POLLERR/POLLNVAL` 且无数据或不可恢复读错误时置断开并只发送一次 `Closed(Status::Io)`。
- **写串行化与断线检测**：`write` 先检查 `disconnected()`（断开直接 `Status::Io`），持 `write_lock` 循环写并检查断线；`close`/`destroy_context` 用原子 stop + join 停线程后关 fd。上下文不再需要 `unsafe impl Send`。
- **DTR 与错误映射**：`set_dtr(fd, asserted)` 用 `TIOCMBIC/TIOCMBIS`；打开前后清 DTR；打开错误按 errno 映射为 `NotFound`/`Busy`/`Timeout`/`Io`；波特率表支持 1200..230400，`resolve_baudrate` 优先 device hint（若受支持）→ 芯片默认（CH32V208 115200 / CH9329 9600）→ 9600。
- **真机 115200 验证**：`SerialSession` 对 CH32V208 固定 115200 打开，KVM-GO（固件 25.05.22.10）下成功 `GET_INFO`（version 0x01、target_connected=false、indicators=0x00）、`0x17` 查询 target、发送 14 字节全零 key-release 键盘报告后再次 `GET_INFO` 仍正常；同时原 `--hardware` 以 profile hint 9600 的原始 transport 检查也保持通过。

Core mock 与 `kvm::serial::SerialSession`：

- `MockSerialBackend` 新增 `MockSerialContext { baudrate }`、`open_status`、`disconnected`、`writes`、`device_baudrate`/`configured_baudrate`、`target_connected`、`indicators`、`info_version`；按帧自动回复 `GET_INFO(0x01→0x81)`、`GET_PARA_CFG(0x08→0x88)`、`SET_PARA_CFG(0x09→0x89)`、`CMD_RESET(0x0F→0x8F)`、`0x17→0x97` 与键鼠/媒体命令 ACK（`cmd|0x80 [0]`）；`SET_PARA_CFG` 暂存新波特率，`CMD_RESET` 生效；波特率失配时忽略写入；`read` 为 FIFO 流读取，断开/未开/空分别返回 `Io`/`Uninitialized`/`Timeout`。
- `SerialSession`：VID/PID 识别 CH32V208（`1A86:FE0C`）与 CH9329（`1A86:7523`）；CH9329 按 `ch9329_probe_candidates`（hint 为 9600/115200 则优先 hint，否则先 9600，再试另一档）逐个 `init_serial`+`open`+`GET_PARA_CFG`+`GET_INFO` 探测，端口级错误（`NotFound`/`AccessDenied`）立即返回，`Timeout`/`Protocol` 重试下一档；CH32V208 强制 115200；`set_baudrate` 仅 CH9329 支持 9600/115200（`SET_PARA_CFG(mode=0x02)` → 50 ms → `CMD_RESET` → 关闭并按目标波特率重开 → `GET_PARA_CFG` 校验），CH32V208 仅接受当前 115200；`usb_mode`/`set_usb_mode` 走 `0x17` 并解析 7 字节应答；`send_packet` 严格校验头/长度/校验和后原样发送；`SerialError` 映射 `NotFound/AccessDenied/Timeout/Io/Unsupported/Protocol/NotOpen`。CH9329 无真机，仅 mock + QT 协议参考验证。
- 串口软复位对齐 OpenterfaceQT：`SerialSession::reset()` 仅 CH9329，发送 `CMD_RESET(0x0F)` 后像 Qt `sendSyncCommand(CMD_RESET)` 一样等待 `0x8F` 应答（顺带排空复位前残留帧，状态字节仅参考不强制），150 ms 后最多 4 次 `GET_INFO` 验证（刷新 `ChipInfo`）；若仍无应答则回退到 Qt `restartPort` 等价实现 `SerialSession::restart_port()`（关闭端口 → 500 ms → 按原端口/波特率重开并 `GET_INFO` 确认），`MockSerialState::requires_reopen` 模拟“命令全忽略、重开端口才恢复”的 USB 端点以便单测覆盖。Qt 其余机制保留差异：`CH32V208Strategy::performReset` 为关闭/重开端口（Rust 暂仅 CH9329 开放该命令）、Qt 异步消息失衡 3 s 自动 `sendResetCommand()`（Rust 仍为手动按钮触发）、`CMD_SET_DEFAULT_CFG(0x0C)` 工厂复位 Rust 未提供。
- 输入包与 fixtures：`crates/input/src/media.rs` 新增 `MediaState`/`AppleFnState` 与 `build_media`/`build_apple_fn` 封装，`KeyboardState` 增加 `press_char_with_flags`/`release_char_with_flags`/`press_named_with_flags`/`release_named_with_flags`；仓库根 `tests/fixtures/input_golden.json`（13 键盘含 workaround、2 press-release、6 相对鼠标、3 绝对鼠标、3 媒体、5 Apple Fn）与 `protocol_golden.json`（8 请求帧含 SET_PARA_CFG 9600/115200、12 应答帧含坏校验键盘帧）。旧 QT 仓库缺少计划中提及的 `tst_input_adapter.cpp`/`tst_protocol_adapter.cpp`/`tst_script_packets.cpp`，fixture 由 Core `input_test.c` 参考向量与 Rust/Core 构建器逐字节对齐生成，所有帧测试都验证 checksum 仅追加一次并通过 Core 严格解析（坏校验帧除外）。
- 解析器边界测试：短于 5 字节头保留、逐字节分片、粘包中夹坏校验帧仍继续出帧、垃圾前缀/尾随 `0x57`、最大长度字段 `0xFF`（261 字节总长）完整缓冲后出帧、声明长度大于已收数据时不提前出帧。

`--hardware` 集成与验证结果：

- `crates/app/src/hardware.rs` 在原有串口检查（`serial.open`、`serial.usb_switch_query`、`serial.usb_mode`、`serial.close`）之后新增 `run_serial_session_checks`，依次记录 `serial.session_open`、`serial.session_info`、`serial.session_usb_mode`、`serial.session_input_write`、`serial.session_close`，报告新增 `serial_session` JSON 字段与文本行。`serial.session_input_write` 发送 `build_keyboard(0, &[], 0)` 全零键盘报告（释放所有键、不会输入任何字符）后再次 `GET_INFO` 确认链路存活。
- KVM-GO 真机（`/dev/cu.usbmodem02615C0D11011`）连续 3 次：`34 passed, 0 failed (PASS)`，elapsed 5302–5528 ms；`serial session: chip=CH32V208 baudrate=115200 version=0x01 target_connected=false indicators=0x00 usb_mode=target input_write=true`。
- 测试总计：`cargo test --workspace` **127 passed / 0 failed**（app 15、audio 18、core 27、input 20、kvm 21、platform 19、video 7）；`cargo fmt --all -- --check` 通过；`cargo clippy --workspace --all-targets -- -D warnings` 通过。

### 3.6 Phase 2 设备发现/匹配/芯片 HID/USB 模式（2026-12-16，macOS 路径 + 跨平台纯逻辑）

- **纯逻辑匹配规则**（`crates/platform/src/match_rules.rs`，8 个单测）：`match_devices(&usb, &hid, &cameras, &serial_ports)` 将视频复合节点与同芯片族串口配对（Mini-KVM `534D:2109`+`1A86:7523` CH9329；Gen3 `345F:2132`/V3 `345F:2109`+`1A86:FE0C` CH32V208），产出 `MatchedDevice`（`generation`、`profile`、`video_profile`、`serial_profile`、`device_id`、节点、`hid_path`、`serial_path`、`camera_path`、`serial_chip`、`video_chip`、`protocol_flags`、`interface_flags`、`default_baudrate`、`capabilities`）；HID 选择优先 vendor usage page `0xFF00` 再同 USB location；摄像头按 VID/PID+location；串口按 VID/PID+location（无元数据描述符仅作低优先回退）。`video_device_info`/`serial_device_info`/`control_device_info` 复用 Core profile 表构造 `DeviceInfo`，并提供 `supports_serial_usb_switch`/`supports_chip_registers`/`supports_usb_role_switch`。
- **macOS 枚举输入**（`crates/platform/src/lib.rs`）：新增 `enumerate_hid_interfaces()`（IOKit HID 设备映射为 `HidInterface`，`path` 为 `"<vid>:<pid>@<location>"` locator）；`enumerate_serial_ports()`（IOKit `IOSerialBSDClient`→USB 祖先取 VID/PID/location）、`enumerate_cameras()`（`system_profiler SPCameraDataType -json`）与 `match_rules` 的输出字段对齐。
- **`kvm` 芯片会话**（`crates/kvm/src/chip.rs`，单测 2 + 集成 `tests/chip_session.rs` 12）：`ChipSession` 打开 HID 后经 Core `VideoChipController` 检测芯片（MS2109/MS2109S/MS2130S）、取得寄存器表、读取固件（`code` = `a*1e6+b*1e4+c*1e2+d`，任一固件地址为 0 则 `NotSupported`）、启动初始化（读 GPIO0 → 读 SPDIFOUT 目标 → 同值写回，不强制切 host）、连续失败计数降级与 `reset_degradation`、`poll_input_status`（MS2130S 3840x1080→2160、MS2109 pclk>189000 时 width/height×2、无信号回退全零缓存且不计失败）。每次读/写按芯片尝试序列（如 MS2130S 读 `(0x01,11)→(0x00,11)→(0x00,65)`、写同理），`InvalidArgument`/`Uninitialized` 立即停，其余错误继续回退；响应长度不足返回 `Io`。
- **`kvm` 输入状态轮询**（`crates/kvm/src/video_status.rs`，单测 3）：`InputStatusMonitor` 默认 1 s 间隔（可配置），`update` 对比上次状态产生 `VideoStatusEvent::{HdmiChanged, ResolutionChanged, FpsChanged}` 并去重；`VideoChipController` poller 由 Core `op_video_status_poller_*` 驱动。
- **`kvm` USB 模式**（`crates/kvm/src/usb_mode.rs`，单测 5 + 集成 `tests/usb_mode_controller.rs` 7）：`UsbModeController` 绑定 `UsbModeEndpoint`（device/hid session/chip controller/serial transport，`SerialSession::transport()` 暴露借用 transport）；路由优先级：`CH32V208` 串口 `0x17`（`SerialCommand`）→ MS21xx 寄存器 SPDIFOUT 位（`ChipRegister`，固件代码 `< 24081309` 用 bit `0x10`/mask `0xEF`，否则 bit `0x01`/mask `0xFE`；`spdifout==0` 报 `NotSupported`）→ CH9329 寄存器写 + DTR 脉冲（`ChipRegisterWithDtrPulse`，`DtrPulse` trait 可注入，`LEGACY_DTR_PULSE_MS=500`）；Core `get` 在 provider 失败但已有缓存时返回缓存值；能力缺失时 `Status(NotSupported)`；`bind` 无可用路由返回 `Unsupported`。
- **`app --probe` / `--hardware` 接入**：`--probe` 收集四类快照（USB/HID/摄像头/串口）经 `match_devices` 输出每 USB 节点的 `profile`/`device_id`/`hid_path`/`serial_path`/`camera_path`/`protocol_flags`/`capabilities`/`default_baudrate` 及 `logical_devices` 数组（JSON）与文本段；`--hardware` 用 `match_devices` 选择当前设备并取 `video_device_info`/`serial_device_info` 替代硬编码 `ms2130s-video`/`kvm-go-gen3`，`--serial-path` 仍可覆盖，检查名与报告字段保持不变。
- **验证结果**：`cargo test --workspace` **173 passed / 0 failed**（app 16、audio 18、core 27、input 20、kvm 50、platform 35、video 7），`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 通过。KVM-GO 真机 `--probe`：10 个 USB 节点中 2 个匹配、1 个逻辑设备 `device_id=345f:2132@00200000`，`generation=kvm-go-gen3`、`profile=kvm-go-gen3`、`video_profile=ms2130s-video`、`serial_profile=kvm-go-gen3`、`hid_path=345f:2132@00200000`、`serial_path=/dev/cu.usbmodem02615C0D11011`、`camera_path=0x200000345f2132`、`protocol_flags=0x00000006`（CH32V208|MS21XX_REGISTER）、`capabilities=0x0000000000001fff`、`baudrate=9600`（CH32V208 串口会话仍按芯片固定 115200）；`--hardware` **34 passed / 0 failed (PASS)**（固件 25.05.22.10、`usb_mode_hid=target`、`usb_mode_serial=target`、`serial_session.baudrate=115200`、`input_write=true`）。注意 `kvm-go-gen3` profile 的 `default_baudrate` 为 Core 保留的 9600 历史值，`SerialSession` 打开 CH32V208 时强制 115200，两者均通过真机验证。
- 未覆盖：Mini-KVM / V3 真机、CH9329 DTR 路径真机、Windows/Linux 的 HID/串口/摄像头/匹配枚举后端（用户单独验证）。

### 3.7 Phase 3 视频采集与预览（2026-12-17，macOS AVFoundation + 跨平台纯逻辑）

- **`openterface-kvm-essential-video`（单测 43）**：
  - `format.rs`：`VideoFormat`/`PixelFormat::{Yuy2,Nv12,Mjpeg,Bgra}`/`Frame`/`FrameFormat::{Rgba8,Bgra8,Rgb24}`，`select_format` 协商决策表（Windows/macOS 共享，优先 1080p60/50/30：MJPEG → YUY2 → NV12 → BGRA；macOS 无 MJPEG 时优先 YUY2 1080p60），`VideoError` 含 `PermissionDenied/Busy/Disconnected/Timeout/UnsupportedFormat/NotFound/Decode/InvalidFrame`。
  - `avf_format.rs`：AVFoundation 原始格式范围（fourcc+分辨率+fps 区间）展开为常见整数帧率（15/24/25/30/48/50/60/120/144/240）并去重/按分辨率与像素格式排序；无匹配时回退 `round(max_fps*1000)`（支持小数 fps）；`fps_supported` 容差 0.05。
  - `avf.rs` + `native/avf_capture.{h,m}` + `build.rs`：`cc` 以 `-fobjc-arc -fblocks` 编译 Objective-C shim，链接 Foundation/AVFoundation/CoreMedia/CoreVideo/CoreGraphics。`AVCaptureSession`（`sessionPreset=High`）+ `AVCaptureDeviceInput` + `AVCaptureVideoDataOutput`（`alwaysDiscardsLateVideoFrames=YES`，`videoSettings=BGRA`，`activeFormat` 与 `activeVideoMin/MaxFrameDuration` 精确匹配协商 fps）；串行 GCD 投递队列 + `NSCondition` 只保留最新一帧；`AVCaptureSessionRuntimeError`/`AVCaptureDeviceWasDisconnected` 通知映射 `Disconnected`；`AVErrorDeviceAlreadyUsedByAnotherSession(-11804)`→`Busy`、`AVErrorDeviceWasDisconnected(-11808)`→`Disconnected`、`AVErrorApplicationIsNotAuthorizedToUseDevice(-11852)/AVErrorApplicationIsNotAuthorized(-11836)`→`PermissionDenied`。FFI 错误码 1..6 映射到 `VideoError`；`AvfVideoSource` 输出 `Rgba8`（BGRA→RGBA 在 Rust 侧转换，支持行 padding）。
  - `convert.rs`：BTC.601 limited-range 定点 YCbCr→RGB（`y=((Y-16)*298); r=(y+409*(Cr-128)+128)>>8; g=(y-100*(Cb-128)-208*(Cr-128)+128)>>8; b=(y+516*(Cb-128)+128)>>8`）；YUY2/NV12/BGRA/strided BGRA → RGBA/BGRA/RGB24；非法尺寸/奇数宽/截断缓冲返回 `InvalidFrame`。单测含已知颜色 golden。
  - `decode.rs`：`zune-jpeg 0.5`（`ZCursor` 输入 + `jpeg_set_out_colorspace`）解码 MJPEG → RGBA/BGRA/RGB24；24x16 四象限 JPEG fixture golden（尺寸+四角颜色，三输出格式一致）；空/损坏/截断载荷→`VideoError::Decode`。
  - `layout.rs`：`letterbox(source_w, source_h, viewport_w, viewport_h) -> Option<Rect>` 等比居中黑边几何（零/负/非有限返回 None）。
  - `pipeline.rs`：`CapturePipeline::start(Box<dyn VideoSource>, format, PipelineOptions{frame_timeout=100ms,reconnect_delay=100ms,no_signal_after_timeouts=10})` 后台线程拉帧发布到 `SharedFrameSlot`；统计 `frames_delivered/timeouts/disconnects/reconnects/errors/last_frame_wait/total_frame_wait`、`average_fps`/`average_frame_wait`；`PipelineStatus::{Starting,Streaming,Disconnected,NoSignal,Failed,Stopped}`；断线先 `stop` 再延时 `reconnect`（致命错误 `PermissionDenied/Busy/UnsupportedFormat` 直接 `Failed`），连续超时转 `NoSignal`（含 `Starting` 阶段），仅在 `Failed` 时保留错误。单测含 `FakeVideoSource::with_size_limit` 切分辨率、慢消费者只取最新帧、瞬态/致命错误与恢复重试。
  - `slot.rs`/`source.rs`/`format.rs` 既有 7 单测保留；`FakeVideoSource` 新增 `with_size_limit` 用于小分辨率/切分辨率测试。
- **`openterface-kvm-essential-app`（单测 23 + CLI 7）**：
  - `--video [--json] [--device <uid>] [--frames <n>] [--timeout-ms <n>] [--save-frame <path>] [--save-frame-index <n>] [--log <path>]`：平台快照（USB/HID/摄像头/串口 + `match_devices`）、AVF 设备列表、自动选择设备（显式 `--device` > 匹配到摄像头路径的候选经 Gen3/chip_registers 排序 > 第一台）、格式协商、TCC 权限、`CapturePipeline` 采集 N 帧并输出统计；`--save-frame` 写二进制 PPM（P6，RGBA/BGRA/RGB24 归一化）；`--log` 同时开启 shim 诊断日志并把报告追加到该文件；退出码 `0 OK / 1 backend / 2 usage / 3 permission / 4 no-signal·timeout·disconnected / 5 not-found / 6 unsupported`；错误映射含 `permission_denied` 时的系统设置与 bundle 提示。
  - `--preview [--device <uid>] [--log <path>]`：`eframe 0.32.3`（`default-features=false, features=["glow","default_fonts"]`，Rust 1.85 兼容）渲染 egui 纹理，`take()` 只消费最新帧，`ColorImage::from_rgba_unmultiplied` 上传（BGRA/RGB24 预扩展），`letterbox` 等比黑边，F10/F11 切换全屏、Esc 退出全屏，顶栏设备/格式/状态/FPS/平均帧等待，底栏已显示/送达/丢弃/超时/断线/重连/错误与帧尺寸/最后帧等待/`seq`/`identical`/`age`；`--log` 每秒写诊断行（含帧 FNV-1a 抽样指纹、`ui_updates`），顶栏超过 1s 无新帧提示 `no frame for X.Xs`；`NoSignal/Disconnected/Failed` 红色横幅提示；退出时 `stop()` 管道并写 `exit` 行。`prepare_preview` 在开窗前完成设备选择/协商/权限/打开。
  - 依赖：根 `[workspace.dependencies]` 新增 `openterface-kvm-essential-video`、`zune-jpeg 0.5`；app 仅 macOS 依赖 `eframe 0.32`；`crates/video` build-dep `cc 1`。
- **`.app` 打包脚本**：`scripts/macos-bundle.sh [debug|release]` 构建二进制并生成 `target/Openterface KVM Essential.app/Contents/{Info.plist,MacOS/openterface-kvm-essential}`，`Info.plist` 含 bundle id `studio.techxartisan.openterface.kvm-essential`、`NSCameraUsageDescription`，并 `codesign --force --deep --sign -` ad-hoc 签名；`open "target/Openterface KVM Essential.app" --args --preview` 以 LaunchServices 启动便于 TCC 授权。
- **闪退修复（2026-12-17）**：`.app` 首次授权后启动 `--preview` 在采集线程 abort 退出。崩溃报告显示 `SIGABRT` 自 `rust_foreign_exception`（Objective-C NSException 穿越 Rust `thread::spawn` 边界触发 abort）。根因：UVC 1080p30 格式的 `AVFrameRateRange.maxFrameDuration` 为 `1000000/30000030`，而 shim 写入 `activeVideoMaxFrameDuration = CMTimeMake(1,30)`，`CMTimeCompare(1/30, 1000000/30000030) == 1` 略微超出上限，AVFoundation 抛 `NSInvalidArgumentException`。修复：按 `minFrameDuration`/`maxFrameDuration` 精确夹取帧时长后再设置；所有 Objective-C FFI 入口（create/start/stop/next_frame/destroy/list_formats/list_devices/captureOutput/通知回调）加 `@try/@catch`，异常转 `OP_AVF_ERR_BACKEND` 与可读消息（不再 abort）；`stopInternal` 清 delegate 时保留非空串行队列，并检测投递队列避免 `dispatch_sync` 自死锁。已重建 `target/Openterface KVM Essential.app`（debug）。
- **卡第一帧排查（2026-12-17，诊断工具已加）**：用户在已授权 `.app` 中运行 `--preview` 看到画面停在首帧。先在本机用不依赖摄像头的合成 1080p 帧源跑同一套 `CapturePipeline` + `TextureHandle::set` + `request_repaint_after(8ms)` 循环，窗口 8s 内 `updates=574 / shown=99 / status=streaming / fps≈12.8`（debug 构建下合成帧生成与 `ColorImage` 转换是瓶颈），证明 egui 重绘/纹理更新链路本身不会冻结；`~/Library/Logs/DiagnosticReports` 无修复后新崩溃报告（采集线程未 panic/abort）。因本沙盒终端 TCC 无摄像头授权且 `open` 无法启动第三方 bundle，无法直接采 KVM-GO 帧，故新增诊断：`--video`/`--preview` 支持 `--log <path>`；Objective-C shim 通过 `op_avf_set_log_path` 以 `O_APPEND` 单次 `write` 写 `avf:` 行（`start device=... requested=...`、`session running format=... minFps=...`、`error code=...`、`exception in ...`、每 30 帧 `frame pushed count=... seq=... WxH stride=... bytes=...`、`stopped`）；`--video --log` 追加 JSON/文本报告；`--preview --log` 每秒写 `t=... status delivered shown dropped timeouts disconnects reconnects errors fps avg_wait_ms seq hash identical_streak identical_total frame_age_ms ui_updates last_error`，并在底栏新增 `seq`/`identical`/`age`、顶栏超过 1s 无新帧显示 `no frame for X.Xs`。判定方式：`delivered`/`avf: frame pushed` 不涨且 `timeouts` 增长 → 采集/设备侧停流（再看 `disconnected`/异常行）；`delivered` 与 `shown`/`ui_updates` 持续增长而 `identical_streak` 一直增大、`identical_total`≈100% → 采集正常但 HDMI 源画面静止（无信号/静态桌面）；`delivered` 涨但 `shown` 不涨 → UI 侧消费问题。
- **验证结果**：`cargo test --workspace` **224 passed / 0 failed**（app 31、audio 18、core 27、input 20、kvm 50、platform 35、video 43）；`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 通过。KVM-GO 真机 `--video --json`：枚举到 `USB3 Video 0x200000345f2132`、`selected_device=0x200000345f2132`、`selection_reason=matched:345f:2132@00200000`、格式列表含 `1920x1080@30.000 YUY2/NV12` 等、`negotiated_format=1920x1080@30.000 YUY2`；因非交互终端未获 TCC 授权，最终 `ok=false, authorization=not-determined, permission_requested=true, error_kind=permission_denied, exit_code=3`（`--preview` 同样退出码 3 并给出授权提示；`--preview --log` 会把 `preview unavailable (exit 3): ...` 写入日志，`--video --log` 写入完整 JSON 报告），未实际采到帧，故 FPS/延迟/CPU 与无信号/拔插恢复真机数据待授权后测量。
- 未覆盖：Windows MF（含 MJPEG 解码路径）、Linux V4L2 后端；macOS 真机 1080p30 画面/延迟实测；HDMI 未接/拔插与 USB 重插真机恢复；Mini-KVM/V3 真机视频。

### 3.8 Phase 4 音频回环（2026-12-17，macOS CoreAudio + 跨平台纯逻辑）

- **本机 CoreAudio 实测（`system_profiler SPAudioDataType` + 自写 HAL 探测）**：8 个设备；KVM-GO 音频输入 `USB2 Digital Audio`（`uid=AppleUSBAudioEngine:MACROSILICON:USB3 Video:20210623:3`、`model_uid=USB3 Digital Audio:345F:2132`、`manufacturer=MACROSILICON`、`transport=usb`、2ch 输入/0ch 输出、48000Hz）；默认输出 EarPods（`uid=AppleUSBAudioEngine:Apple, Inc.:EarPods:FCC63476YV:1`、`model_uid=EarPods:05AC:110B`、44100Hz/2ch）；默认输入 EarPods Microphone（1ch）；另有 Mac mini Speakers（`BuiltInSpeakerDevice`/`bltn` 48000Hz 2ch）、HDMI 显示器 PHL275E9、Background Music（`virt`）、iPhone Mic（`ccwd`）。结论：`model_uid` 末尾 `VID:PID`（`345F:2132`）匹配 Openterface 复合设备最可靠，其次名称/UID/manufacturer 含 `Openterface`；输出取系统默认输出设备。本机终端 TCC 麦克风状态为 `authorized`。
- **`openterface-kvm-essential-audio`（单测 28 + 集成 4）**：
  - `matching.rs`：`AudioDeviceDescriptor`/`AudioInputSelection`/`AudioMatchError`；`parse_model_uid_vid_pid`、`is_openterface_usb_id`（`534D:2109`/`345F:2132`/`345F:2109`）、`device_mentions_openterface`；`match_audio_input`（显式 `--device` 优先且必须含输入通道；否则仅匹配 Openterface USB 音频输入，找不到返回错误保持静音、绝不使用系统默认麦克风）；`select_audio_output`（系统默认输出且有输出通道）；`negotiate_device_format`（设备标称采样率 8k–192kHz + 1–2 声道 I16，否则 48k→44.1k 回退）；`default_latency_ms()=60`；7 单测含 KVM-GO fixture、legacy 名称、`--device` 覆盖/缺失/仅输出设备、格式协商表。
  - `loopback.rs`：`LoopbackProcessor`（`AudioRingBuffer::for_latency` 有界环→`GainStage` 音量/静音/淡入淡出→`convert_channels`→`resample_linear`，`process_chunk` 固定输出块长，欠载补零/溢出丢最旧，统计 underrun/overflow/dropped/peak）；`AudioLoopback::start(Box<dyn AudioSource>, Box<dyn AudioSink>, LoopbackOptions)` 后台线程 `openterface-kvm-essential-audio-loopback` 为 source/sink 唯一所有者，`stop()/Drop` 置停止标志并 `join` 由该线程释放设备；source 断开（`Disconnected/NotStarted`）清环+`GainStage::reset`+`reconnect` 重试并重新淡入，sink 断开同理，`PermissionDenied` 直接 `Failed`；`LoopbackOptions{latency_ms=60, chunk_frames=480, volume=0.8, muted=false, read_timeout_ms=50, reconnect_delay_ms=150, fade_frames=480, max_reconnect_attempts=0}`；`LoopbackStats/LoopbackStatus{Starting,Streaming,Reconnecting,Stopped,Failed}`；7 单测：同格式恒等/静音与音量/欠载补零与溢出丢最旧/48k 立体声→44.1k 单声道块长 441 与 FNV-1a golden `0xc1961427bfcb72ab`/正弦回环 golden `0x427225d32b4c2d75`/线程回环静音与音量/断线→重连→`stop()` 终态。
  - `native/audio_capture.{h,m}` + `build.rs`：`cc` `-fobjc-arc -fblocks -Wall -Wno-deprecated-declarations` 编译 Objective-C ARC shim，链接 `Foundation/CoreFoundation/CoreAudio/AudioToolbox/AVFoundation`。`collect_devices` 枚举 `kAudioHardwarePropertyDevices` 读取名称/UID/model_uid/manufacturer/transport 四字符码/标称采样率/StreamConfiguration 输入输出通道/默认输入输出标志；`find_device_by_uid` 枚举设备列表比较 `kAudioDevicePropertyDeviceUID`（见下方修复）；`op_audio_authorization_status`/`op_audio_request_permission` 走 `AVCaptureDevice`（信号量限时）；`OpAudioSource` 用 `kAudioUnitSubType_HALOutput`（EnableIO input bus1=1/output bus0=0、`CurrentDevice`、`kAudioUnitScope_Output,1` 设 I16 interleaved ASBD、输入回调 `AudioUnitRender`→单生产者单消费者原子 FIFO 65536 样本），`op_audio_source_read` 轮询 pop 超时返回 `TIMEOUT`、设备不存活返回 `DISCONNECTED`；`OpAudioSink` 默认输出 render callback 从 FIFO 取样本不足补零计 underrun；所有 ObjC 入口 `@try/@catch` 转错误码（1 NOT_FOUND/2 PERMISSION/3 BUSY/4 DISCONNECTED/5 TIMEOUT/6 UNSUPPORTED_FORMAT/7 NOT_STARTED/8 BACKEND）；日志 `%.3f audio:` 追加写入（`op_audio_set_log_path`）。
  - `macos.rs`：`list_coreaudio_devices`/`default_output_uid`/`authorization_status`/`request_permission`/`set_log_path`；`CoreAudioSource::open(uid, format)`、`CoreAudioSink::open(uid|None, format)`（仅 I16，`None` 用默认输出）、`native_stats`、`reconnect`（先释放旧句柄再重开）、`Drop` 释放；`source.rs` trait 增加 `reconnect` 默认方法（Fake 实现重新打开）、`gain.rs` 增加 `GainStage::reset`。
- **`openterface-kvm-essential-kvm`（单测 +8）**：`kvm::audio::AudioSession` 状态机 `Idle/Connecting/Streaming/Reconnecting/Failed/Stopped`，事件 `DevicesAvailable/DevicesLost/StreamStarted/StreamError/PermissionDenied/FadeInDue/SetMuted/SetVolume/Stop`，状态 `audio_ok/muted/volume_percent/permission_denied/input_uid/output_uid/reconnect_attempts/last_error`；首次连接默认静音→`FadeInDue` 淡入、用户静音优先、断线淡出→重连→重连后重新淡入、重试上限、权限拒绝仅音频静音（`Failed("microphone permission denied")`，不影响视频/串口）、`Stop` 终态（后续 loopback 错误不复活）、`sync_from_stats` 镜像 `LoopbackStatus/LoopbackStats`；8 单测。
- **`openterface-kvm-essential-app`（单测 32 + CLI 8）**：`audio.rs` `AudioOptions/AudioReport/AudioDeviceView/AudioCounters` 文本/JSON/`map_audio_error`/`prepare_preview_audio`/`PreviewAudio`；`macos_audio.rs` `fill_and_run`（枚举→`match_audio_input`→`select_audio_output`→`negotiate_device_format`→TCC 状态/请求→`CoreAudioSource`/`CoreAudioSink`→`AudioLoopback` 运行 `duration_ms`→统计；`Failed`/0 帧写回退退出码 4）与 `prepare_preview_audio`（首次连接静音）。`--audio [--json] [--device <input-uid>] [--duration-ms <n>] [--volume <0-100>] [--mute] [--log <path>]` 与 `--probe/--hardware/--video/--preview` 互斥，`--duration-ms/--volume/--mute` 仅 `--audio` 可用，`--frames/--timeout-ms/--save-frame` 仅 `--video`。`--preview`：best-effort 启动音频回环（失败显示 `audio silent: ...` 不影响视频），首次连接静音 400ms 后淡入，底栏 `audio:` 状态 + 音量滑块 0–100% + Mute/Unmute + `written/peak/underruns/reconnects`/错误，`--log` 每秒追加 `audio_status/audio_frames_written/audio_peak/audio_underruns/audio_reconnects/audio_volume/audio_muted`，退出 `stop()`。
- **打包**：`scripts/macos-bundle.sh` `Info.plist` 增加 `NSMicrophoneUsageDescription`（`Openterface captures audio from the connected KVM device USB audio input and plays it on your speakers.`），重建 debug `target/Openterface KVM Essential.app`，`codesign --verify --deep --strict` 通过。
- **真机 `--audio`（KVM-GO + EarPods，macOS）**：`authorization=authorized`；8 设备枚举；`selected_input=AppleUSBAudioEngine:MACROSILICON:USB3 Video:20210623:3 (matched:345f:2132)`、`selected_output=AppleUSBAudioEngine:Apple, Inc.:EarPods:FCC63476YV:1 (default-output)`、`input_format=48000Hz 2ch i16`、`output_format=44100Hz 2ch i16`、`target latency: 60 ms`；`--duration-ms 500`：`loopback: streaming`、读 24480 帧/48960 样本（51 chunks）、写 22491 帧/44982 样本、`resampled_chunks=51`、`timeouts=0 underruns=0 overflows=0 disconnects=0 reconnects=0`、`ring capacity=5760 samples`、`output peak=0`（测试时 target 未播放声音）、退出码 0；shim 日志 `source started ... rate=48000 channels=2`、`sink started ... rate=44100 channels=2`、`sink stopped`、`source stopped`；`--mute --volume 50 --duration-ms 200 --json`：`ok=true`、`muted=true`、`volume=0.5`、`frames_written=8820`、`resampled_chunks=20`。
- **修复（2026-12-17）**：`kAudioHardwarePropertyTranslateUIDToDevice` 在本机 macOS 对 USB 设备返回 `561211770`，`find_device_by_uid` 返回 `kAudioObjectUnknown` 导致 `--audio` 报 `device not found`（退出码 5）；改为枚举 `kAudioHardwarePropertyDevices` 并用 `kAudioDevicePropertyDeviceUID` 字符串比较（`copy_device_uid` + `find_device_by_uid`），修复后正常打开 KVM-GO 输入与 EarPods 输出。
- **验证结果**：`cargo test --workspace` **255 passed / 0 failed**（app 40、audio 32、core 27、input 20、kvm 58、platform 35、video 43）；`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 通过。
- 未覆盖：Windows WASAPI（`windows` crate，S16）、Linux ALSA/PulseAudio（S17）后端与真机；target 实际播放声音→扬声器可闻、热插拔/输出切换无爆音、macOS `.app` 首次授权/拒绝两条路径、端到端延迟与 CPU 实测；Mini-KVM/V3 音频设备匹配真机；`--preview` 音频 UI 在已授权 `.app` 中的实际交互（当前非交互终端摄像头 TCC 拒绝，`--preview` 在开窗前退出码 3，无法进入窗口）。

### 3.9 Phase 5 键鼠输入捕获与映射（2026-12-17，macOS 路径 + 跨平台纯逻辑）

- **`openterface-kvm-essential-input`（单测 38 + 集成 11）**：
  - `physical.rs`：`PhysicalKey` 枚举（KeyA..KeyZ、Digit1..Digit0、Enter/Escape/Backspace/Tab/Space、标点、F1..F24、导航/编辑键、小键盘、左右 Ctrl/Shift/Alt/Meta 共 8 个修饰键），`label()`、`hid_usage()`（US 布局表）、`MODIFIER_KEYS`、`modifier_bit()`（左 Ctrl/Shift/Alt/Meta→LCTRL/LSHIFT/LALT/LGUI，右→RSHIFT 等，Meta 即 GUI）、`is_modifier()`。
  - `capture.rs`：`MouseMode{Absolute,Relative}`、`GrabMode{None,Locked,Confined}`、`HostPlatform{MacOs,Windows,LinuxX11,LinuxWayland,Other}` + `current()`（Linux 由 `WAYLAND_DISPLAY`/`XDG_SESSION_TYPE` 判定）+ 可测纯函数 `detect_linux_session()`；`RelativePointerPolicy`/`relative_pointer_policy()`：macOS/Windows `Locked` 支持相对、Linux X11 仅 `Confined` 但原始位移可用、Wayland 不支持并自动回退 Absolute（S12）；`PointerCapture` 状态机（`activate/deactivate/toggle/set_relative/grab_failed/clear_grab_failure/focus_lost`，初始 `want_relative=true`，不支持时 `fallback_active=true` 且有效模式保持 Absolute）。
  - `router.rs`：`ModifierSnapshot{ctrl,shift,alt,gui}`（`bits()` 映射左手位、`gui`→LGUI）；`InputPacket::{Keyboard([u8;14]),MouseAbsolute([u8;13]),MouseRelative([u8;11]),Media([u8;10]),AppleFn([u8;8])}`（`as_bytes()`/`kind()`）；`InputStats{keyboard_packets,mouse_absolute_packets,mouse_relative_packets,keys_pressed,repeats_ignored,relative_dropped_pixels,release_all_count}`；`InputRouter`（`handle_key` 自动重复/重复按下只计数不重发、6 键上限、`sync_modifiers`、`pointer_move` 绝对坐标去重且保留按钮、`pointer_button`、`wheel` 分片、`motion_relative`/`flush_relative`、`switch_mode` 先释放旧模式、`release_all` 键盘全释放 14B + 当前模式鼠标释放）。
  - `mouse.rs` 扩展：`MouseButton{Left,Right,Middle}`（`bit`/`label`）、`MouseState::{set_mouse_button,is_button_down}`、`RelativeMotion`（小数余量、±127 分片、默认每帧 8 包限速、丢弃像素统计）、`Viewport` + `map_absolute_to_range`（letterbox/pillarbox 黑边钳制 0..=4096）。
  - `keymap.rs` 增加 `KeyboardState::set_modifier_bits`。
  - `tests/router_golden.rs` + `tests/fixtures/input_golden.json`（4 测试）：物理键与合成修饰键、CH9329 workaround flags、绝对鼠标、相对鼠标逐字节 golden。
- **`openterface-kvm-essential-kvm`（`tests/input_forwarding.rs`，2 测试）**：`InputRouter` 事件→`MockSerialBackend` 写出字节与所有 `InputPacket::as_bytes()` 拼接逐字节一致并用 `parse_ch9329_packet` 严格校验；`PointerCapture` 切换模式与 grab 策略断言。
- **`openterface-kvm-essential-app`（`preview_input.rs`，新增 11 单测；总计 43 单测 + 8 CLI）**：egui 0.32 事件路由到 `InputRouter` 并写入 `SerialSession`。`physical_key_from_egui`（Shift 标点回退物理位置，拒绝 F25–F35/Copy/Cut/Paste 等无 US HID 映射键）、`modifier_snapshot`（macOS `mac_cmd || command`→GUI）、`WheelAccumulator`（Line 四舍五入、Page×10、Point 按 40 点/行累积保留余量）、`VideoGeometry`（面板内映射，黑边钳制，面板外忽略）、`HostInput`（`connect/reconnect/close_serial` 经 `match_devices` 选择串口并 `SerialSession::open`，失败仅记录 `serial_error` 不阻塞视频/音频；重连先发全释放；`F9` 捕获/释放、`Esc` 释放、`F10/F11` 不转发；拖出视频面板仍释放按钮；失焦一次性全释放；`switch_mode` 先释放旧模式；相对模式按帧 flush；`cursor_commands` 映射 `CursorGrab`/`CursorVisible`；`snapshot()`/`log_fields()` 输出状态与统计）。`preview.rs` 底栏新增 `input:` 行（connected/capture/mouse 模式/grab/fallback 原因/统计/错误 + Capture/Release、Mouse 模式、Reconnect input 按钮；捕获中禁用全屏与音量控件），`--log` 每秒与退出追加 `input_*` 字段，`on_exit` 释放并关闭串口；`main.rs` HELP 补充预览快捷键。端到端 mock 串口单测验证 app→router→serial 包字节与 `parse_ch9329_packet` 严格解析。
- **真机**：KVM-GO `--hardware` **34 passed / 0 failed (PASS)**（elapsed 5623 ms），含 `serial.session_input_write`（写入 14 字节全零键盘释放报告后 `GET_INFO` 确认链路存活）。
- **验证结果**：`cargo test --workspace` **297 passed / 0 failed**（app 51、audio 32、core 27、input 49、kvm 60、platform 35、video 43；较 Phase 4 新增 42：input +29、kvm +2、app +11）；`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 通过，`cargo build --workspace` 通过。
- 未覆盖：target 实际打字/鼠标移动/点击/拖动/滚轮/捕获释放的 `.app` 交互验证（当前非交互终端摄像头 TCC 拒绝，`--preview` 在开窗前退出码 3，无法进入窗口）；真实指针锁定下相对 Y 方向与滚轮方向/速度手感；egui 无法区分主键盘与小键盘键位（映射主键位置，留待 winit 物理键层扩展）；Windows/Linux 输入后端与真机。

### 3.10 Phase 6 会话编排、热插拔与基础 UI（2026-12-17，macOS 路径 + 跨平台纯逻辑）

- **`openterface-kvm-essential-kvm`**（单测 54 + 集成 30；较 Phase 5 新增 24 单测）：
  - `session.rs`：补全 `SessionMachine` 重连周期语义（`ReconnectSucceeded`→`Opening` 并置 `reconnect_cycle=true`，周期内 `OpenFailed`/`InitFailed` 累计 `reconnect_attempts`，达到 `max_reconnect_attempts`→`Disconnected` 并写 `last_error="reconnect attempts exhausted"`，`InitSucceeded`→`Ready` 清零 attempts/cycle/error；`Reconnecting` 下 `ReconnectFailed` 直接计数；`DeviceLost` 进入 `Reconnecting` 清 budget；`Shutdown` 任意状态→`Disconnected` 终态）。`ErrorClass::{Transient,Unplugged,Permission,Unsupported}` 与 `classify_session_error`（permission/denied/not authorized→Permission；not found/no such/no matched/disconnected/unplugged/no video capture device→Unplugged；unsupported/no supported→Unsupported；其余 Transient），仅作 UI/日志/策略标注，编排器按预算重试。`SessionConfig` 增加 `hotplug_poll_ms=1000` 与 `debounce_for_current_os()`（Linux `linux_reenumerate_ms=1500`，其他 `debounce_ms=400`）；新增状态机转换表穷举、重连周期累计/成功清零、错误分类、默认配置单测。
  - `hotplug.rs`（新，6 单测）：`Subsystem::{Hid,Serial,Camera,Audio}`（`ALL`/`label`）、`DevicePresence{pub hid,serial,camera,audio: BTreeSet<String>}`（`set/contains/has/is_empty`、`diff(&next)->PresenceDelta{added,removed}`、`PresenceDelta::touches/added_in/removed_in`）、`HotplugTracker::{new(config),with_timings(poll_interval_ms,debounce_ms),poll_interval,debounce,stable,pending,poll_due(now,last_poll),reset,observe(now,snapshot)->Option<PresenceDelta>}`：与 stable 相同清 pending；变更需持续 `debounce` 才提交并返回 diff；窗口内换值重置计时、回退回 stable 取消；`debounce==0` 立即提交；首次 poll 总到期，之后 `>= poll_interval`。单测覆盖 diff、400ms 边界提交、抖动取消/重置、Linux ≥1500ms、1s 轮询节奏、reset 重新发现。
  - `orchestrator.rs`（新，14 单测含 12 个 FakeBackend 集成场景）：`LinkPresence{hid,serial,camera,audio}` 与 `SessionBackend` trait（`release_input/close_serial/close_control/stop_video/stop_audio/open_serial/open_control/start_video/start_audio`）。`SessionOrchestrator<B>`：`poll(now, snapshot)` 观察去抖后 `step` 只读 `stable`；`tick(now)` 仅在 Reconnecting 且 `next_retry_at` 到期时重试（无操作无风暴）；`pending_presence()` 供宿主在两次 1s 轮询间重观察以按时提交去抖。打开顺序 `open_serial→open_control→start_video`（若相机在场）`→start_audio`（若音频在场，best-effort 失败只记 `audio_error` 不阻断 Ready）`→Ready`；关闭 `teardown()` 顺序 `release_input→close_serial→close_control→stop_video→stop_audio`（仅在资源活动时执行）；`open_serial` 失败/`open_control` 失败/`begin_init` 视频失败均分类错误+`after_failure`（Reconnecting 设 `next_retry_at=now+reconnect_interval_ms=1000`，否则 teardown）；Ready 下 `!serial || (hid_expected && !hid)`→`DeviceLost`+teardown+重连；仅摄像头丢失→`stop_video`，回来且 `video_expected`→`start_video`；仅音频丢失→`stop_audio` 并重置 `audio_attempted`，回来重试一次（失败置 attempted 避免每 tick 重试）；`restart_video()` 在 Ready 下只 stop/start 视频并记录 `video_error`；`restart()` teardown+重建 state machine+`tracker.reset()`；`shutdown()` 进入终态并 teardown。测试断言操作序列、串口 `opens==closes`、无重复打开/关闭、重连预算耗尽终态、无设备时去抖、restart/shutdown 及新增 `restart_video`/`pending_presence` 场景。
  - 串口单句柄与无 DTR 复位风暴：`SerialTransport` `Drop` 调 `op_native_transport_release`、`SerialSession::close()` 关闭并释放；`UsbModeController::bind` 不触发 DTR，仅 legacy CH9329 `ChipRegisterWithDtrPulse` 在 `set` 成功后脉冲一次 500ms（KVM-GO CH32V208 走串口 `0x17`），恢复重试不会触发 DTR/RTS 循环。
- **`openterface-kvm-essential-platform`**：macOS `enumerate_usb_devices()` 新增 IOKit `IOUSBHostDevice` 直接枚举并接入 `enumerate()`（见 §3.1），真机 `--probe` 输出 `usb backend: iokit`、`usb devices: 11 total, 2 matched`、逻辑设备 `345f:2132@00200000` 与 Phase 2 一致；单测仍 35（IOKit 路径为真机实测，解析/匹配回退路径已有 fixture 单测）。
- **`openterface-kvm-essential-app`**（仅 macOS 编译的新增/重写部分；单测 47 + CLI 8 = 55）：
  - `macos_video.rs` 新增 `open_preview_source(device_unique_id)`（`list_avf_formats`→`select_format(None,..)`→TCC→`AvfVideoSource::open`，用于相机热插拔恢复/切换设备重建视频）。
  - `macos_audio.rs` 新增 `present_audio_keys()`（枚举 CoreAudio 设备，过滤 `has_input && is_openterface_device`，返回 UID 列表供 1s 存在性轮询）。
  - `preview_input.rs`：`HostInput` 不再自行打开串口（移除 `connect/reconnect/select_serial_device/open_serial_session`），改为 `HostInput::detached(platform)` + `attach_serial(session)`/`close_serial()`/`serial_transport()`/`release_input()`，串口所有权归编排器后端 `PreviewBackend`，保证单句柄；`emit()` 无串口时只维护路由状态不写包；`shutdown()` 改为 `release_input()+close_serial()`（测试兼容保留）；原有 11 单测全部通过。
  - `preview_session.rs`（新，4 单测）：`spawn_discovery_poll(interval_ms)` 启动 `openterface-hotplug` 后台线程，先 `register_host_backends()`，初始枚举摄像头（`system_profiler`）与 AVF 设备 id 列表，此后每周期枚举 IOKit USB/HID/serial callout、AVF 相机 id（仅变化时重跑 `system_profiler` 相机枚举）与 CoreAudio Openterface 音频输入并 `match_devices`，发送 `RawSnapshot{matched,audio_keys}`；`PreviewDeviceInfo`/`device_entries` 过滤有视频能力的匹配设备、同 device_id 取最完整条目、按 KVM-GO 优先排序；`presence_for_device` 只把目标设备的 `hid_path`/`serial_path`/`camera_path` 与音频 key 写入 `DevicePresence`；`PreviewBackend::new(prepared)` 持有初始 `PreviewSource`，`update_discovery`/`refresh_target` 刷新目标设备与显示信息（目标暂时消失保留最后一次显示信息供 UI），`select_device` 切换设备并清空 HDMI/USB 缓存，`presence()` 供编排器消费。`SessionBackend` 实现：`open_serial` 取目标设备 `serial_path`（回退默认 callout）→`SerialSession::open`→`input.attach_serial`；`open_control` 依次尝试 `control_device_info`/`video_device_info`（按 profile 去重）`ChipSession::open_initialized`；`start_video` 优先消费 `pending_source`，否则 `open_preview_source(device_unique_id)`→`CapturePipeline::start`；`start_audio` `prepare_preview_audio` 并应用音量/静音（默认 80%/静音，首次运行 400ms 后自动取消静音，用户手动切换后不再自动）；`close_*`/`stop_*` 释放资源；`poll_hdmi_status`/`query_usb_mode`/`set_usb_mode` 通过 `UsbModeController::bind`（借用 `control_device`/`control`/`input.serial_transport()`/`serial_port`/`pulse_serial_dtr` DTR hook），失败记录 `usb_error` 不清空会话。测试覆盖设备列表过滤排序、presence 目标/音频、选择设备与拔出保留显示、首次淡入仅一次。
  - `preview.rs`（重写）：`PreviewApp` 持有 `SessionOrchestrator<PreviewBackend>` 与 `DiscoveryPoller`；`update` 每帧排空快照→`update_discovery`→记录 hotplug/discovery 日志→`session.poll(now,presence)`；存在 `pending_presence` 时每帧重观察以按时提交 400ms 去抖；`tick(now)` 处理重连；状态转换日志；Ready 且 control 打开时每 1s `poll_hdmi_status()`、进入 Ready 首次 `query_usb_mode()`；Ready 下 `PipelineStatus::Failed` 自动 `restart_video()`（记录日志）；音频首次淡入同步 UI；Ready 且串口已连接才向 `HostInput::handle_frame` 转发输入。UI：顶部工具栏两行（`session: <状态>`/尝试次数/错误分类/Disconnected 时 Retry；`devices.len()>1` 时 ComboBox 设备选择否则显示 `名称 [代际]`；USB Host/Target 切换按钮（Ready+control+支持角色切换且未捕获时可用）与当前 `mode:`、不支持/控制离线提示、usb_error；全屏 F10 按钮；Capture mouse (F9)/释放提示、Relative/Absolute 切换、当前 mouse 模式/回退原因、音频状态/音量滑块 0–100%/Mute-Unmute 与 audio/video/send/device 错误、快捷键提示）；底部状态栏两行（HDMI 连接/分辨率/fps 或无信号、chip/降级、firmware、serial open/closed、video 状态+fps、audio 状态、profile 与芯片组合；帧尺寸/格式/seq/identical、shown/delivered/dropped、协商格式、input connected/sent、device unique id、selection 原因、Reconnecting/Disconnected 红色错误）；视频区黑底 letterbox 绘制纹理，无帧按会话状态显示提示，多行红底错误横幅（Reconnecting/Disconnected 详情、视频管道错误、输入串口/发送错误、设备选择错误）；`on_exit` 调用 `session.shutdown()` 按序 teardown 并写退出日志。`--log` 每秒保留原帧/音频字段并追加 `audio_input/output/format`、`session_state/error/error_class/attempts/serial_open/control_open/video_started/audio_started/session_video_error/session_audio_error/device_count/device_id/generation/profile/chip/firmware/hdmi_*/usb_mode/usb_error` 与 `input_*`；另记录 `hotplug`/`discovery`/`session transition`/`video pipeline failed`/`device selected`/`usb mode set|failed`/`session restart` 等事件行。窗口最小尺寸 960x600。
  - `main.rs`：注册 `mod preview_session;`；`HELP` 更新 `--preview`（工具栏/状态栏/错误横幅/热插拔/USB 切换/快捷键与多设备限制）与 `--device` 说明。
- **验证结果**：`cargo test --workspace` **325 passed / 0 failed**（app 55（47+8 CLI）、audio 32（28+4）、core 27、input 49（38+7+4）、kvm 84（54 单测+12+2+4+5+7 集成）、platform 35、video 43；较 Phase 5 新增 28：kvm +24、app +4），`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo build --workspace` 全绿。KVM-GO 真机 `--probe`：`usb backend: iokit`、`11 total, 2 matched`，逻辑设备 `device_id=345f:2132@00200000`、`generation=kvm-go-gen3`、`profile=kvm-go-gen3`、`video_chip=MS2130S`、`serial_chip=CH32V208`、`serial_path=/dev/cu.usbmodem02615C0D11011`、`camera_path=0x200000345f2132`、`chip_registers=true`/`serial_usb_switch=true`/`usb_role_switch=true`；`--hardware` **34 passed / 0 failed (PASS)**（elapsed 1546 ms，`hid.usb_mode: target`、`serial.usb_mode: host`）。本机 `target/debug/openterface-kvm-essential --preview --log /tmp/phase6-preview.log` 因非交互终端摄像头 TCC 状态 `not-determined` 在开窗前返回 `preview unavailable (exit 3)`（与 Phase 3/4/5 相同），因此窗口 UI、运行中拔插 USB/HDMI 与 host/target 实际切换未能在本会话真机实测。
- **限制与未覆盖**：多设备选择仅按 `MatchedDevice` 列表 + AVFoundation 设备列表（未实现完整 Windows 端口链/多户唯一配对）；`presence_for_device` 的音频集合取全部 Openterface 音频输入（单设备精确，多设备待按设备过滤）；`ErrorClass::Unsupported` 目前仍按重连预算重试而非立即放弃；Windows/Linux 的后端、热插拔与打包待验证；`.app` 中 30 分钟稳定性、真实拔插恢复与串口单句柄运行日志需用户实测。

### 3.11 键鼠捕获/映射问题排查与修复（2026-12-17）

用户反馈 `--preview` 中移动鼠标与键盘输入未正确映射到 target。排查结论与修复：

- **设备 USB 角色为 Host**：真机 `--hardware` 实测 `serial.usb_switch_query` 回复 `57 ab 00 97 01 00 9a`（`mode=host`、`target_connected=false`），而 Phase 2/5 记录为 `target`；KVM-GO 在 Host 角色下不作为 target 的 HID 键鼠设备，导致键盘和鼠标同时无反应。已通过 CH32V208 串口 `0x17` `TARGET` 请求切回 target（回复 `57 ab 00 97 01 01 9b`，`mode=target`），`--hardware` **34 passed / 0 failed**（`hid.usb_mode: target`、`serial.usb_mode: target`）。
- **旧 `.app`**：`target/Openterface KVM Essential.app` 仍是 Phase 4 构建（15:13，不含 `Capture mouse (F9)` 字符串），已用 `scripts/macos-bundle.sh debug` 重建为当前二进制（含 Capture/Relative/USB 工具栏）。
- **代码修复**（`crates/app`）：
  - `preview.rs`：`handle_frame` 移到 `draw_video` 之后，绝对鼠标映射使用当帧 `video_geometry`（消除首帧 `None` 丢弃与 resize 一帧滞后）；`sync_viewport` 移到输入处理后；Ready 且 `usb_mode == Host` 时错误横幅提示 `USB role is Host: target keyboard and mouse are disabled. Click USB: Target to forward input.`。
  - `preview_input.rs`：处理 egui-winit 将 Cmd/Ctrl+C/X/V 转成的 `Event::Copy/Cut/Paste`（按物理键 C/X/V 发送按下，释放仍由 `Event::Key` 清除）；`--log` 与启动 `summary` 新增 `input_focused`、`input_events` 便于诊断焦点与事件到达；新增单测 `clipboard_shortcut_events_forward_physical_keys`。
- **验证**：`cargo test --workspace` **326 passed / 0 failed**（app 56（48 单测+8 CLI）、audio 32、core 27、input 49、kvm 84、platform 35、video 43），`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 全绿；`.app` 重建成功。本机仍因非交互终端 TCC 无法打开 `--preview` 窗口，真机键鼠到 target 的实际效果需用户在已授权 `.app` 中确认（确认工具栏 `USB: Target`，日志关注 `input_focused=true`、`input_events` 增长、`input_packets_sent` 增长、`usb_mode=target`）。

### 3.12 捕获事件路径复查与再次修复（2026-12-21）

用户复测反馈键鼠仍不能正确使用，要求确认是否为捕获（capture）事件路径问题。排查与修复：

- **设备再次处于 USB Host 角色（主因，不是 capture 门控）**：复测开始时 `--hardware` 再次出现 `serial.usb_switch_query: rx=[57 ab 00 97 01 00 9a] mode=host`（HID 寄存器仍为 `target`，两者不一致），Host 角色下 KVM-GO 不作为 target 的 HID 键鼠设备，因此键盘与鼠标**同时**失效。用 Python termios（115200 原始模式，`/dev/cu.usbmodem02615C0D11011`）发送 `0x17 TARGET` 包 `57 ab 00 17 05 00 00 00 00 01 1f`（角色切换触发 USB 重枚举，应答可能在端口重置时丢失，未读到）；随后多次 `--hardware` 均 **34 passed / 0 failed (PASS)**，`serial.usb_switch_query: rx=[57 ab 00 97 01 01 9b] mode=target`、`hid.usb_mode: target`、`serial.usb_mode: target`，角色保持 target。`GET_INFO` 的 `target_connected` 在该固件下 target 角色仍为 `false`，不能作为连接判据。`--probe`：`10 total, 2 matched`。
- **捕获事件路径核对（egui 0.32.3 / egui-winit 0.32.3 / eframe 0.32.3 / winit 0.30.13 源码）**：
  - 相对移动：winit macOS `maybe_dispatch_device_event` 将 `NSEvent` `deltaX/deltaY` 原样作为 `DeviceEvent::MouseMotion`，eframe `device_event` 仅在 `focused_viewport` 为 `Some`（由 `WindowEvent::Focused` 维护）时转成 `egui::Event::MouseMoved`；egui 坐标系 y 向下，HID 相对鼠标 `+dy` 向下，方向一致，未做取反。`RelativeMotion` 已保留小数余量（`split_fraction`），不会因逐帧截断丢失慢速移动。
  - 按键：`Event::PointerButton` 仅在 egui-winit `pointer_pos_in_points` 为 `Some`（收到过 `CursorMoved` 且未 `CursorLeft`）时生成；`WindowEvent::Focused` 同时写入 `InputState.focused` 与 `Event::WindowFocused`。键盘路由不依赖 `capture.active`，只在 `Ready && input.connected()` 且 `ctx.input.focused` 时转发，所以「键盘也失效」指向 Host 角色 / 失焦 / 串口未连，而非捕获状态。
  - macOS `CursorGrabMode::Locked` 在 winit 0.30.13 中只是 `CGDisplay::associate_mouse_and_mouse_cursor_position(false)`（全局状态，不会自动居中或验证焦点），`CursorGrab::Confined` 返回 `NotSupported`。
- **本轮代码修复**（`crates/app`）：
  - `preview_input.rs`：新增 `suppress_next_pointer_frame()` 与单帧抑制——点击工具栏 `Capture mouse (F9)` / `Mouse:` 切换按钮时由 `preview.rs` 调用，屏蔽该帧的 `PointerMoved/PointerButton/MouseMoved/MouseWheel`，避免触发按钮的那次点击/移动在新模式下泄漏给 target（此前点 Capture 会多发一次点击、切 Relative 的同帧点击会带动 target 光标）；`--log` 新增 `input_motion_events`、`input_button_events` 计数；新增单测 `toolbar_toggle_suppresses_pointer_events_for_one_frame`、`log_fields_count_motion_and_button_events`。
  - `preview.rs`：Ready 且串口连接时每帧末 `surrender_focus` 清除 egui 键盘焦点，防止 `Space/Enter`（或滑块方向键）重新激活上次点击的工具栏控件（egui 按钮聚焦时参与 `FAKE_PRIMARY_CLICKED`）而误切模式/全屏；窗口 `close_requested` 且捕获激活时在关闭帧内 `release_input` + `sync_viewport`，恢复 macOS 光标关联与可见性并释放按键（否则捕获中退出会留下系统级光标锁定）；USB Host/Target 按钮 tooltip 说明两种角色对键鼠转发的影响。
- **验证**：`cargo test --workspace` **328 passed / 0 failed**（app 58（50 单测+8 CLI）、audio 32、core 27、input 49、kvm 84、platform 35、video 43），`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 全绿；`.app` 重建（`target/Openterface KVM Essential.app/Contents/MacOS/openterface-kvm-essential`，13,158,400 字节）。
- **待用户确认**：设备复插/上电后若工具栏 `mode: host` 或出现红条提示，先点 `USB: Target`（本机 `--hardware` 已确认当前为 target）；运行 `open "/Users/txa/project/Openterface_Rust/target/Openterface KVM Essential.app" --args --preview --log /tmp/op_preview.log`，日志关注 `usb_mode=target`、`input_focused=true`、`input_events`/`input_motion_events`/`input_button_events` 增长、`input_packets_sent` 增长、`input_error=false`，以及 host 模式下 `input_mode`/`input_grab`。若在 Host 与 Target 间自行切换，请确认选择 Target 后键鼠恢复。

### 3.13 固件根因确认：上次烧录的 KVM-GO 固件为 mode 7，target 侧描述符与端点配置不一致（2026-12-21）

用户指出「应该是固件的问题，上次修改固件后 target 不可用」。核查 `/Users/txa/project/Openterface_KM`（main @ `cc985e2`，本地修改 `usb_prop.c`）与已烧录产物，确认问题真实存在且来自固件构建配置而非 Rust 应用层：

- **应用层→串口链路已排除**：`HostInput::handle_frame` → `InputRouter`（14B 键盘 / 13B 绝对鼠标 / 11B 相对鼠标）→ `SerialSession::send_packet` 校验后原样写串口，包格式与 Core `input_packet.c` 逐字节一致；2026-12-21 直接用 Python termios（115200 原始模式）向 `/dev/cu.usbmodem02615C0D11011` 发包实测：键盘 `0x02` 回 `57 ab 00 82 01 00 85`、绝对鼠标 `0x04` 回 `57 ab 00 84 01 00 87`、相对鼠标 `0x05` 回 `57 ab 00 85 01 00 88`（ACK `status=0x00`），`0x08 GET_PARA_CFG` 与 `0x17 QUERY`（target）正常。说明固件 ACM 串口接收/应答层正常，问题在固件之后的 target 侧 HID。
- **已烧录固件（2026-12-16 18:45，`output/openterface-km-firmware-kvmgo.bin` 236,652 B，md5 `7944c4379a0a944ed1efb739694cb752`）是 mode 7**：`.build-config.stamp` 为 `USB_WORK_MODE=hid_acm_ecm_bridge`（mode 7）。main HEAD 的 `build/makefile` 产品表把 `PRODUCT=kvmgo` 默认设为 mode 7（`8437ef38` 2026-10-29 起），而官方 KVM-GO 固件（`output/openterface-km-firmware-kvmgo-bin-new.bin`，197,192 B）实测是 **mode 1 `hid_acm`**：host 侧 USBD 配置描述符 75 B/2 接口（仅 CDC-ACM），target 侧 USBFS 配置描述符 109 B/4 接口（仅 4 个 HID：键盘/相对鼠标/绝对鼠标/媒体）。上次「修复串口 EP3 忙标志/line coding/EP5 初始化」时直接运行 `./build.sh kvmgo`，无意中把 KVM-GO 从官方 mode 1 升到了 main 的 mode 7。
- **mode 7 固件的 target 侧描述符与硬件端点配置自相矛盾**（在编译产物中已验证）：`APP/usbd_desc.c` 在 `USB_WORK_MODE_HAS_HOST_ACM_AND_ECM` 分支下、`USB_WORK_MODE_RUNTIME_PROFILES=0`（build.sh/CI 固定为 0）时返回静态 `MyCfgDescr`：269 B / **8 接口**（配置字节 `09 02 0D 01 08`，位于 `output/...bin@0x387d8`）——2 个 HID（IF0 键盘 EP1 IN、IF1 鼠标 EP2 IN；绝对鼠标/媒体接口被 `#if !...HAS_HOST_ACM_AND_ECM` 排除）+ CDC-ACM（IF2/3：EP5 IN、EP6 OUT/IN）+ CDC-ECM（IF4/5：EP3 OUT、EP4 IN）+ Target ECM（IF6/7：EP7 OUT/IN）。而 `APP/ch32v20x_usbfs_device.c::USBFS_Device_Endp_Init` 在 mode 7 实际配置的是 EP1~EP4 为 HID TX、EP5 为 Target ECM 通知、EP7 为 Target ECM 双向，**EP6 未启用**，EP3/EP4 被描述符声明为 ECM bulk 却实际是 HID；且与仓库文档 `docs/usb-endpoint-map-mode7.md`（目标端应为 6 接口/188 B：4 HID + Target ECM）不一致。target 侧因此拿不到一致的 USB 复合设备（缺失绝对鼠标/媒体 HID，端点声明错配），target 无法正常枚举/绑定 HID，与 `GET_INFO` 返回 `target_connected=false`（`USBFS_TargetIsOnline()` 由 `USBFS_Connect` 枚举 + 总线存活计算）吻合；macOS 侧该 mode 7 固件还多出 IF4/5 重复 Target ECM（host 描述符 226 B/6 接口 `09 02 E2 00 06`），与 mode 7 文档的 host 4 接口也不符。应用层 `HostInput` 只能决定「发不发包/发什么包」，无法修复 target 侧 USB 枚举失败。
- **修复与重编（固件侧）**：
  - 根因是构建模式选错 + mode 7 静态描述符缺陷。为立即恢复 target 功能，改按官方 KVM-GO 拓扑 **mode 1 `hid_acm`** 重编并保留此前三处串口修复：`./build.sh --make-arg USB_WORK_MODE=hid_acm kvmgo`。
  - mode 1 编译需补一个条件编译缺失：`APP/include/ecm_ip_config.h` 的非 ECM 桩分支缺少 `#define ECM_IP_CONFIG_OK 0x00`（`usbd_compostie_km.c` 的 CH9329 `0x15` 命令分支无条件引用），已在该桩分支补上（本地修改，未提交固件仓库）。
  - 新产物：`/Users/txa/project/Openterface_KM/output/openterface-km-firmware-kvmgo.bin`，**207,924 B**，md5 `9aa267b3f9d921cb54a8c1bf485291fb`，FLASH 207,924 B (46.15%) / RAM 29,360 B (44.80%)。二进制校验：target 侧 `09 02 6D 00 04`（109 B/4 HID：键盘、相对鼠标、绝对鼠标 EP3、媒体 EP4）@`0x317c0`，host 侧 `09 02 4B 00 02`（75 B/2 接口 ACM）@`0x31890`，两者与官方 KVM-GO 固件逐字节一致；mode 7 的 `09 02 0D 01 08` 与 `09 02 E2 00 06` 已不存在；`build/openterface-km-firmware.lst` 中可见 `USBD_EP3_AbortTx()` 已编入（EP3 忙标志修复）。原 mode 7 产物备份在 `/tmp/km-fw-backup/kvmgo-mode7-269if8.{bin,hex}`。
- **待用户执行/确认**：用新 `output/openterface-km-firmware-kvmgo.bin` 重新烧录后才生效（本机当前未连接 KVM-GO：无 `/dev/cu.usbmodem*`、`ioreg` 无 `1a86:fe0c`/`345f:2132`）。烧录后 Mac 侧应恢复为 `Openterface Host` 2 接口（CDC-ACM）+ `USB3 Video`；target 侧应重新出现 4 个 HID 接口（键盘/相对鼠标/绝对鼠标/媒体）。随后用 `--hardware` 验证串口与 `0x17`（必要时先切回 target），再运行 `.app --preview` 测试键鼠；`GET_INFO.target_connected` 应随 target 接入与枚举变为 `true`（若仍 `false`，先查 target 与 KVM-GO target 口的物理连接/供电，再看 target 端是否枚举到键盘鼠标）。后续若要使用 mode 7（ACM+ECM 网络功能），需另行修复 `APP/usbd_desc.c` mode 7 静态描述符并对照 `docs/usb-endpoint-map-mode7.md` 实测后再烧录，不能直接使用当前默认 `./build.sh kvmgo` 产物。

### 3.14 预览窗口 UI 风格优化（2026-12-21，macOS）

- 新增 `crates/app/src/preview_theme.rs`：集中定义深色蓝调 + 琥珀强调色（`palette`：`BG_DEEP/BG_PANEL/BG_PANEL_ALT/BG_ELEVATED/BG_HOVER/BORDER/TEXT/TEXT_MUTED/TEXT_FAINT/ACCENT/SUCCESS/WARNING/DANGER`），`install()` 通过 `Visuals`/`Style` 统一圆角（按钮/输入 7px、面板 8–12px）、控件四态填充与描边、滑块轨道填充、文本字号（Body 13 / Button 12.5 / Small 11 / Monospace 11.5）与选中态高亮；提供 `pill()` 状态胶囊、`primary_button()` 主操作按钮、`soft_button()` 语义色按钮、`ghost_button()` 次级按钮、`chip()` 分段开关、`meta()` 键值对、`kbd_hint()` 快捷键提示、`brand()` 品牌标识与 `tint()` 半透明色工具。
- `PreviewApp::new` 改调用 `preview_theme::install(&cc.egui_ctx)`；`status_color/session_color/audio_color` 改用调色板常量。
- 工具栏重排：面板 `BG_PANEL` + 1px `BORDER` 描边 + 14/10 内边距；第一行品牌块（琥珀圆角方块 + `Openterface PREVIEW`）→ Session 状态胶囊（重连次数并入文本，错误类别独立警告胶囊）→ `Retry` 语义按钮 → 设备下拉/键值对 → `USB` Host/Target 磁贴 + mode 键值对 → 右对齐 `Fullscreen` 按钮与 `F10` 提示；第二行 `Capture mouse · F9` 主按钮（捕获中改为 `Mouse captured · F9 / Esc to release` 危险色胶囊）、Relative/Absolute 磁贴、策略理由警告胶囊、audio 状态键值对 + 无标签滑块 + Mute/Unmute 次级按钮、内联错误与右对齐快捷键提示。
- 状态栏两行改为 `horizontal_wrapped` 自动换行 + 小号等宽键值：第一行 HDMI/串口 状态胶囊、chip/firmware/video/audio/profile 键值；第二行 frame/frames/format/input/device/selection 与错误。语义色：Streaming/Ready/已连接 = 绿色，NoSignal/Reconnecting = 琥珀色，Failed/Disconnected = 红色。
- 视频区背景 `BG_DEEP`；有画面时给视频矩形加 1px 边框；无画面时居中显示圆角卡片（标题 + 分状态副标题：Ready/Discovering/Reconnecting/Disconnected/Opening）；错误横幅改为圆角深红卡片 + 左侧 3px 红色强调条；指针捕获时底部居中显示半透明胶囊提示 `Pointer captured · press F9 or Esc to release`。
- 验证：`cargo fmt --all`、`cargo clippy --workspace --all-targets -- -D warnings` 全绿；`cargo test --workspace` **330 passed / 0 failed**（较上轮 +2：`preview_theme` 的 `tint` 与调色板单测）；`scripts/macos-bundle.sh debug` 重建 `target/Openterface KVM Essential.app`（11:06，13,246,096 B）。真机窗口观感仍待已授权摄像头权限的 `.app` 由用户确认。

### 3.15 预览窗口按 Openterface_MacOS 布局重构（2026-12-21，macOS）

- 参考 `Openterface_MacOS`（`ContentView.swift`、`Views/ToolBar/ToolbarContentView.swift`、`ToolBarComponents.swift`）重写 `preview_theme.rs` 与 `preview.rs` 的绘制层：
  - 调色板由琥珀强调改为 macOS 风格中性灰 + 系统蓝：`BG_DEEP(10,10,11)`、`BG_PANEL(30,30,32)`、`BG_PANEL_ALT(23,23,25)`、`BG_ELEVATED(48,48,52)`、`BG_HOVER(64,64,68)`、`BORDER(58,58,62)`、`BORDER_STRONG(92,92,96)`、`TEXT(242,242,245)`、`TEXT_MUTED(168,168,174)`、`TEXT_FAINT(112,112,118)`、`ACCENT(10,132,255)`、`ACCENT_BRIGHT(74,158,255)`、`ON_ACCENT`、`SUCCESS(124,205,124)`、`WARNING(255,159,10)`、`DANGER(255,69,58)`；`install()` 圆角 6、`item_spacing (6,4)`、`button_padding (9,4)`、`interact_size (32,24)`、Body 12.5 / Button 12 / Small 10.5 / Monospace 10.5。
  - 矢量图标 `IconKind { Display, DisplayWarning, Keyboard, Mouse, Speaker { muted }, Fullscreen, Info, Cable, Warning }` + `paint_icon(painter, rect, kind, color)`；新增 `icon()`、`icon_button()`、`two_line_info()`、`toggle_switch()`（30×16 药丸轨道，on 灰 / off 橙）、`truncate_mid()`；`brand()` 改为 22px 蓝色圆角块 + `Openterface`。
  - `draw_status_bar` 改为单行工具栏：左侧 → 品牌、会话状态胶囊（hover 含设备/profile/selection/错误）、错误类别警告胶囊、Disconnected 时 `Retry`、多设备下拉（宽 176，捕获时禁用）、`Capture` 主按钮（捕获中为危险色胶囊 `Captured · F9 / Esc`）、鼠标模式 chip（Relative/Absolute）、fallback 警告胶囊；右侧（`Layout::right_to_left`，按 `right_space = ui.available_width()` 渐进显示）→ USB `toggle_switch`（Target/Host/USB，Host↔Target 切换）、音频喇叭 `icon_button`（开启绿 / 静音红）、全屏、诊断信息按钮；`>=305` 键盘/鼠标连接指示图标（连接绿 / 断开灰 / 缺相对模式橙）；`>=520` 串口两行块（端口基名 + `baud bps` / `closed`）；`>=370` 分辨率两行块（`WxH` + `Hz` / `no signal` + `HDMI`）。
  - 音频弹出面板：`egui::Area`（Foreground，锚在喇叭按钮右下 +6px，宽 220，圆角 10 `BG_PANEL`），含标题 + 状态胶囊、Volume 滑块、Mute/Unmute、音量百分比、peak/underruns/reconnects 与音频错误；点面板外或 Esc 关闭，进入鼠标捕获时自动关闭。
  - 原常显的两行诊断状态栏移入 `diagnostics_open` 可折叠栏（默认关闭），由工具栏 `Info` 按钮切换；字段与顺序保持（HDMI/串口/chip/firmware/video/audio/profile + frame/frames/format/input/device/selection/错误）。
  - 视频区去掉 1px 边框；无画面时改为无卡片居中覆盖层（48px 图标 + 16pt 标题 + 12pt 副标题）；`Disconnected` 显示 `Device Disconnected` / `Reconnect your Openterface KVM device` + 居中蓝色 `Retry` 按钮（92×28）；`Reconnecting` 副标题带 `attempt n/max`。错误横幅与捕获提示胶囊配色随新调色板调整。
  - 窗口标题改为 `Openterface KVM - <版本>`（`env!("CARGO_PKG_VERSION")`，与 macOS 应用一致）；新增 `PreviewInput::serial_baudrate()`、`PreviewSession::serial_port()/serial_baudrate()` 供工具栏串口块读取。
- 验证：`cargo fmt --all`、`cargo clippy --workspace --all-targets -- -D warnings` 全绿；`cargo test --workspace` **331 passed / 0 failed**（新增 `truncate_mid_keeps_ends_within_limit`，`tint` 断言改为 ACCENT 40 alpha）；`scripts/macos-bundle.sh debug` 重建 `target/Openterface KVM Essential.app`（11:20，13,378,800 B）。非交互终端 TCC 摄像头权限仍为 `not-determined`（`--preview` 退出码 3），窗口观感与交互待用户以已授权 `.app` 执行 `open "target/Openterface KVM Essential.app" --args --preview` 确认。

### 3.16 应用图标换成 macOS 版 AppIcon（2026-12-21，macOS）

- 来源：`Openterface_MacOS/openterface/Assets.xcassets/AppIcon.appiconset`（`icon_v2_{16,32,64,128,256,512,1024}.png`，深青圆角方块 + 橙色狐猴与笔记本）。用 `iconutil -c icns` 从 10 项 `.iconset`（16/32/128/256/512 的 1x/2x，32/256/512 1x 与 2x 尺寸相同复用同图）打包为 `crates/app/assets/AppIcon.icns`（180,543 B），并保留 1024 源图 `crates/app/assets/AppIcon.png`（58,876 B）。
- `scripts/macos-bundle.sh`：新增 `ICON_SRC="$ROOT/crates/app/assets/AppIcon.icns"`（缺失即报错退出），复制到 `target/Openterface KVM Essential.app/Contents/Resources/AppIcon.icns`；`Info.plist` 新增 `CFBundleIconFile = AppIcon` 与 `CFBundleIconName = AppIcon`；输出提示与脚本头注释补充 icon 行。
- 验证：`bash -n scripts/macos-bundle.sh`、`scripts/macos-bundle.sh debug` 成功；`Contents/Resources/AppIcon.icns` 与源文件 sha1 一致（`da32d733…`）；`iconutil -c iconset` 往返解包含全部尺寸（16x16–512x512@2x，1024×1024 校验通过），提取图与 macOS 版一致；`plutil -p Info.plist` 显示两个 icon 键；`codesign --verify --deep --strict` 通过（ad-hoc 重签）。
- 说明：图标只随 `.app` 生效（Finder/Dock/⌘Tab 由 bundle 图标决定）；直接 `cargo run -- --preview` 或运行裸二进制时 Dock 仍为默认可执行图标，这是 macOS 正常行为。若此前系统图标缓存未刷新，可 `touch target/Openterface KVM Essential.app` 或重新拷贝 `.app`。

### 3.17 工具栏右侧两行信息块错位修复（2026-12-21，macOS）

- 现象（用户实机截图）：分辨率块竖向逐字换行（`2/0/x/1/0/8/0/…`）并撑高工具栏盖住视频区；串口块折行并叠在左侧 `Relative` 芯片上，右侧图标与左侧之间出现大片空白。
- 根因：`two_line_info()` 内部使用 `ui.horizontal` + `ui.vertical` + `ui.label`；该函数被放在 `Layout::right_to_left` 的工具栏右区中，egui 的 `horizontal_with_main_wrap_dyn` 在 `placer.prefer_right_to_left()` 时继承右到左布局并取 `available_size_before_wrap().x` 作为初始宽度，导致子区域宽度异常且标签被压到极窄后逐字折行；`allocate_exact_size` 的控件（`toggle_switch`、`icon_button`、`icon`、`divider`）不受影响。
- 修复：`preview_theme::two_line_info()` 改为纯绘制实现——`painter().layout_no_wrap()` 生成 11pt 标题与 9.5pt 次行 galley（`Title`/副标题不再依赖 `RichText::strong`，原实现 `strong()` 只影响颜色，显式 `.color()` 后原本也不加粗），按 `icon 15 + gap 5 + max(标题, 次行宽度)` 计算精确尺寸并 `allocate_exact_size`，左侧居中绘制图标，右侧按 `(标题高 + 1 + 次行高)` 垂直居中绘制两行；无嵌套布局，在右到左布局中按精确宽度参与排布。
- 验证：`cargo fmt --all`、`cargo clippy --workspace --all-targets -- -D warnings` 全绿；`cargo test --workspace` **331 passed / 0 failed**；`scripts/macos-bundle.sh debug` 重建 `target/Openterface KVM Essential.app`（11:25，含 `AppIcon.icns`）。仍需用户以已授权 `.app` 目视确认工具栏恢复单行、右侧分辨率/串口完整显示。

### 3.18 未签名 DMG 打包脚本与 GitHub Actions（2026-12-21，macOS）

- 新增 `scripts/macos-dmg.sh [debug|release]`：调用 `scripts/macos-bundle.sh` 生成 `.app`（保留 ad-hoc 签名：arm64 运行与 TCC 归属所需），校验 `codesign --verify --deep --strict` 与 `AppIcon.icns` 存在；`ditto` 拷贝到临时目录 + `/Applications` 符号链接，`hdiutil create -volname Openterface -fs HFS+ -format UDZO` 生成 `dist/Openterface-KVM-Essential-<version>-macos-<arch>.dmg`，`hdiutil verify` 校验并输出大小/sha256；DMG 本身**不做** Developer ID 签名、公证或 staple（支持 `OPENTERFACE_KVM_ESSENTIAL_DIST_DIR` 覆盖输出目录）。
- 新增 `.github/workflows/package-macos.yml`：`workflow_dispatch` 与 `v*` tag 触发；矩阵 `macos-15`（arm64）+ `macos-15-intel`（x86_64），`actions/checkout@v4`（`submodules: recursive`）、`dtolnay/rust-toolchain@master`（1.100.1 + rustfmt/clippy）、`Swatinem/rust-cache@v2`、执行 `scripts/macos-dmg.sh release`，并用 `actions/upload-artifact@v4` 上传 `dist/*.dmg`（artifact 名 `Openterface-macos-<arch>-unsigned-dmg`，保留 14 天；`permissions: contents: read`）。
- 验证：`bash -n scripts/macos-dmg.sh`、Ruby YAML 解析通过；本机 `scripts/macos-dmg.sh debug` 生成 `dist/Openterface-KVM-Essential-0.1.0-macos-arm64.dmg`（4,393,708 B，sha256 `186352dd…`），`hdiutil verify` VALID；只读挂载核对包含 `Openterface KVM Essential.app`（`codesign` ad-hoc 有效、Identifier `studio.techxartisan.openterface.kvm-essential`、TeamIdentifier not set、含 `AppIcon.icns`）与 `Applications -> /Applications` 符号链接；`codesign -dv <dmg>` 确认 DMG 未签名，`spctl` 对未签名 DMG 拒绝（符合预期）。GitHub Actions 实跑通过：run `50721494302`（`d9862c6`，checkout@v4/upload-artifact@v4）与 run `50722279069`（`e5fc251`，action 升至 v5）均 `success`，arm64 job 46s、x86_64 约 6min，产物 `Openterface-KVM-Essential-macos-arm64-unsigned-dmg`（3,075,555 B）/ `Openterface-KVM-Essential-macos-x86_64-unsigned-dmg`（3,163,259 B）；仅余 `upload-artifact@v5` 的 Node.js 20 弃用提示（非致命，可后续升 v6）。

## 4. Spike 结论清单（P0 相关项）

| 编号 | 待验证项 | 当前状态 | 结论 / 风险 / 替代方案 |
|---|---|---|---|
| S1 | Windows HID feature report 实现选型 | 待验证（无 Windows 主机） | 计划按旧实现用 `windows-sys`：`CreateFileW(GENERIC_READ, FILE_FLAG_OVERLAPPED)` + `HidD_SetFeature/GetFeature`，失败回退 report id 0/1；风险是 `hidapi` 不满足只读+OVERLAPPED，替代即直接 `windows-sys` |
| S2 | macOS CH340/CH9329 驱动与 `/dev/cu.*` 命名、`serialport` VID/PID | **KVM-GO 真机验证（macOS Phase 1）** | KVM-GO CH32V208 为原生 CDC-ACM，节点 `/dev/cu.usbmodem02615C0D11011`，POSIX termios 9600（原 `--hardware`）与 115200（`SerialSession`）打开/读写 `0x17`、`GET_INFO` 均正常；固件三处缺陷已修复并真机连续 3 次 `--hardware` 34 passed/0 failed；后端保留探测重试 + `0x31` 软复位重枚举以兼容旧固件（见 §3.4/§3.5）；MINI-KVM 的 CH340/CH9329 尚未验证（仅 mock + QT 协议参考） |
| S3 | macOS 摄像头 ↔ USB VID/PID 映射、TCC 权限 | **Phase 2/3 已实现**：`system_profiler` 解析 + AVFoundation `uniqueID` 列表均匹配到 KVM-GO `0x200000345f2132` 并协商 `1920x1080@30 YUY2`；TCC 权限请求/拒绝提示与 `.app` bundle 脚本已实现 | 当前非交互环境 TCC 仍拒绝（`authorization=not-determined`、退出码 3）；需用户通过 `scripts/macos-bundle.sh` 生成并授权的 `.app` 完成真机采集/显示验证 |
| S4 | Linux 复合设备多 hidraw 节点选择与 udev 权限 | 待验证（无 Linux 主机） | 计划读 `/sys/class/hidraw/*/device/uevent` + USB interface 描述选 vendor-defined 接口；权限由 udev 规则解决 |
| S14 | `egui/wgpu` 三平台构建与运行 | **macOS 已验证**：`eframe/egui 0.32.3`（`default-features=false` + `glow`/`default_fonts`）兼容 Rust 1.85，`--preview` 窗口代码随 workspace 通过编译与 clippy；窗口显示待授权后实测 | Linux 需要 X11/Wayland 开发库（默认特性）；Windows 未实测；CI 预装依赖 |
| S16 | Windows WASAPI 端点匹配 Openterface 设备 | 待验证（Windows 后端未实现） | 计划 endpoint/实例 ID 或名称含 `Openterface`；跨平台纯逻辑（匹配规则/格式协商/环形缓冲/增益淡入淡出/回环线程）已完成并有单测 |
| S17 | Linux ALSA 设备匹配与 `audio` 组权限 | 待验证（Linux 后端未实现） | 计划 `/proc/asound/card*/usb` VID/PID + PCM 名称；Pulse/PipeWire 环境待实测；跨平台纯逻辑已完成并有单测 |
| S18 | macOS CoreAudio 枚举/匹配 + 麦克风 TCC | **Phase 4 已实现并实测** | CoreAudio HAL 枚举 + `model_uid` 尾 `VID:PID`（KVM-GO `345F:2132`）/名称匹配；AUHAL 输入 + 默认输出播放；`NSMicrophoneUsageDescription` 与 TCC 状态/请求/拒绝降级；KVM-GO `--audio` 回环 `streaming`（48k 2ch→44.1k 2ch）；`.app` 首次授权/拒绝两条路径待真机验证 |

## 5. Phase 0 / Phase 1 验证记录（macOS）

在 macOS 上执行的命令与结果：

| 命令 | 结果 |
|---|---|
| `cargo build --workspace --all-targets` | 通过（debug） |
| `cargo test --workspace` | **93 个测试全部通过**，0 失败（app 11+4、audio 14+4、core 3+7+8、input 12、kvm 8、platform 15、video 7） |
| `cargo fmt --all -- --check` | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过，无警告 |
| `cargo run -p openterface-kvm-essential-app -- --probe --all` | 无硬件时打印 7 个 USB 设备、匹配 0 个；接入 KVM-GO 后识别 2 个匹配设备（`345F:2132` + `1A86:FE0C`） |
| `cargo run -p openterface-kvm-essential-app -- --hardware` | KVM-GO 真机（修复后固件）：**29 passed, 0 failed (PASS)**，连续 3 次通过（HID 检测/寄存器/轮询/USB 模式与串口 `0x17` 全部通过，elapsed 约 4.3–5.3 s，见 §3.4） |
| `cargo test --workspace`（Phase 1） | **127 passed / 0 failed**（app 15、audio 18、core 27、input 20、kvm 21、platform 19、video 7，含 golden fixtures、workaround/mock 串口/`SerialSession`/解析器边界） |
| `cargo fmt --all -- --check`（Phase 1） | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings`（Phase 1） | 通过，无警告 |
| `./target/debug/openterface-kvm-essential --hardware --serial-path /dev/cu.usbmodem02615C0D11011`（Phase 1） | KVM-GO 真机：**34 passed, 0 failed (PASS)**，连续 3 次通过（新增 `serial.session_open/info/usb_mode/input_write/close`；CH32V208 以 115200 打开并完成 `GET_INFO`/`0x17`/零报告写入，elapsed 5302–5528 ms，见 §3.5） |
| `cargo test --workspace`（Phase 2） | **173 passed / 0 failed**（app 16、audio 18、core 27、input 20、kvm 50、platform 35、video 7，新增 `match_rules`、`chip_session`、`usb_mode_controller`、`--probe` 匹配输出测试） |
| `cargo fmt --all -- --check`（Phase 2） | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings`（Phase 2） | 通过，无警告 |
| `./target/debug/openterface-kvm-essential --probe [--json]`（Phase 2） | KVM-GO 真机：10 USB 节点、2 匹配、1 逻辑设备 `345f:2132@00200000`（`kvm-go-gen3`，`ms2130s-video`/`kvm-go-gen3`，HID/串口/摄像头路径与协议能力），JSON 含 `logical_devices` |
| `./target/debug/openterface-kvm-essential --hardware --json`（Phase 2） | KVM-GO 真机：**34 passed, 0 failed (PASS)**（固件 25.05.22.10，`usb_mode_hid=target`、`usb_mode_serial=target`、`serial_session.baudrate=115200`、`input_write=true`，见 §3.6） |
| `cargo test --workspace`（Phase 3） | **223 passed / 0 failed**（app 30、audio 18、core 27、input 20、kvm 50、platform 35、video 43；新增 video 36、app 14，覆盖格式协商/AVF 格式范围/转换 golden/MJPEG fixture/letterbox/帧管道断线恢复/CLI 退出码） |
| `cargo fmt --all -- --check`（Phase 3） | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings`（Phase 3） | 通过，无警告 |
| `./target/debug/openterface-kvm-essential --video --json`（Phase 3） | KVM-GO 真机：设备/格式枚举与协商成功（`0x200000345f2132`、`matched:345f:2132@00200000`、`1920x1080@30.000 YUY2`）；TCC 未授权环境 `ok=false, exit_code=3`（`permission_denied`），`--preview` 退出码 3 并提示授权路径 |
| `scripts/macos-bundle.sh debug`（Phase 3） | 生成 `target/Openterface KVM Essential.app`（`Info.plist` 13 项含 `NSCameraUsageDescription`，ad-hoc `codesign` 通过），bundle 内二进制 `--video` 行为一致 |
| `cargo test --workspace`（Phase 4） | **255 passed / 0 failed**（app 40、audio 32、core 27、input 20、kvm 58、platform 35、video 43；较 Phase 3 新增 31：audio +14、kvm +8、app +9） |
| `cargo fmt --all -- --check`（Phase 4） | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings`（Phase 4） | 通过，无警告 |
| `./target/debug/openterface-kvm-essential --audio --duration-ms 500`（Phase 4） | KVM-GO + EarPods 真机：8 设备枚举，`matched:345f:2132` 选中 `USB2 Digital Audio`，默认输出 EarPods；`48000Hz 2ch i16`→`44100Hz 2ch i16` 重采样，`streaming`，读 24480 帧/写 22491 帧，0 underrun/overflow，退出码 0 |
| `./target/debug/openterface-kvm-essential --audio --mute --volume 50 --duration-ms 200 --json`（Phase 4） | `ok=true`、`muted=true`、`volume=0.5`、`frames_written=8820`、`resampled_chunks=20`，退出码 0 |
| `scripts/macos-bundle.sh debug`（Phase 4） | 重建 `target/Openterface KVM Essential.app`（`Info.plist` 含 `NSCameraUsageDescription` + `NSMicrophoneUsageDescription`，`codesign --verify --deep --strict` 通过） |
| `cargo test --workspace`（Phase 5） | **297 passed / 0 failed**（app 51（43+8 CLI）、audio 32、core 27、input 49（38+7+4）、kvm 60（30+12+2+4+5+7）、platform 35、video 43；较 Phase 4 新增 42：input +29、kvm +2、app +11） |
| `cargo fmt --all -- --check`（Phase 5） | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings`（Phase 5） | 通过，无警告 |
| `./target/debug/openterface-kvm-essential --hardware`（Phase 5） | KVM-GO 真机：**34 passed, 0 failed (PASS)**，elapsed 5623 ms，含 `serial.session_input_write`（14 字节键盘释放报告写入 + `GET_INFO` 链路存活），见 §3.9 |
| `cargo test --workspace`（Phase 6） | **325 passed / 0 failed**（app 55（47+8 CLI）、audio 32、core 27、input 49、kvm 84（54+12+2+4+5+7）、platform 35、video 43；较 Phase 5 新增 28：kvm +24、app +4） |
| `cargo fmt --all -- --check`（Phase 6） | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings`（Phase 6） | 通过，无警告 |
| `cargo build --workspace`（Phase 6） | 通过（debug） |
| `./target/debug/openterface-kvm-essential --probe`（Phase 6） | KVM-GO 真机：`usb backend: iokit`，11 USB 设备/2 匹配，逻辑设备 `345f:2132@00200000`（`kvm-go-gen3`/`MS2130S`/`CH32V208`/`chip_registers=true`/`serial_usb_switch=true`/`usb_role_switch=true`），约 1.2 s，见 §3.10 |
| `./target/debug/openterface-kvm-essential --hardware`（Phase 6） | KVM-GO 真机：**34 passed, 0 failed (PASS)**，elapsed 1546 ms（`hid.usb_mode: target`、`serial.usb_mode: host`），见 §3.10 |
| `./target/debug/openterface-kvm-essential --preview --log /tmp/phase6-preview.log`（Phase 6） | 非交互终端摄像头 TCC `not-determined`，开窗前退出码 3（`preview unavailable ...`），UI/拔插/角色切换真机交互待已授权 `.app` 验证 |

未完成 / 待后续阶段：

- Windows、Linux 的 `cargo build --all-targets` 与 `cargo test` 尚未在对应主机/CI 上运行（当前仅 macOS；Windows/Linux 串口/HID/摄像头后端与 Phase 1/2 验证由用户在对应系统单独验证）。
- 真机验证：KVM-GO 的 macOS HID feature 读寄存器、串口 `0x17` 查询、`GET_INFO` 及 `SerialSession` 115200 链路、Phase 2 匹配规则/芯片会话/USB 模式均已通过（`--hardware` 34 项，见 §3.4/§3.5/§3.6）；CH9329（`1A86:7523`）与 Mini-KVM / V3 设备无真机，仅 mock/单元/集成覆盖；Windows/Linux 真机输入验证待做。
- CI workflow（`.github/workflows/ci.yml`）按计划在 Phase 7 落地；建议提前补齐三平台构建以尽早关闭 S1/S4 等平台差异项。
- Phase 6 `--preview` UI 交互（多设备选择、USB Host/Target 切换后实际枚举状态、运行中拔插 USB/HDMI 自动恢复、串口单句柄日志、无 DTR/RTS 循环、30 分钟稳定性）需在已授权 `.app` 中由用户验证；本会话因终端 TCC 限制未进入窗口。


## 后续同步：macOS 60fps 格式偏好

- `default_preferences()` 由 Windows/macOS 共享：1080p/720p 的 60/50/30 fps，按 MJPEG → YUY2 → NV12 → BGRA 优先级；Windows 移除专用 helper，直接复用 `select_format`。
- AVFoundation shim 已按协商 fps 设置 `activeVideoMinFrameDuration`/`activeVideoMaxFrameDuration`；KVM-GO fixture 无 MJPEG 时协商 `1920x1080@60.000 YUY2`（`avf_format`、`cli.rs` 测试已更新）。
- 本机为 Windows，macOS 运行时 60fps 实际帧率/CPU 需在 macOS 真机复核。

- CH9329 双波特率：`SerialSession::open` 自动协商 115200（`SET_PARA_CFG` mode 0x02 + `CMD_RESET` + 重开验证，失败回退原波特率）；旧 CH9329 不使用 CH32V208 的串口 `0x17`。

- CH9329 工具栏 Baud 下拉框：9600/115200 实时切换并持久化到用户设置；`SerialSession::open_with_ch9329_preference` 供重启/重连沿用用户选择。

- Host Paste：工具栏 Paste 读取主机剪贴板并通过 `openterface-kvm-essential-input::paste::PasteJob` 逐字键入 target（30ms hold + 30ms gap，支持换行/Tab，跳过非 ASCII），带进度/Stop/Esc 取消；Windows 使用 Win32 剪贴板 API（UTF-16，已实际验证中文文本），macOS 使用 `pbpaste`。

- CH9329 波特率选择合并进串口图标弹出面板（点击工具栏串口信息块，类似音频图标弹出音量面板），移除独立 Baud 下拉框。

## 6. Linux 平台适配与稳定性记录（2026-12-22）

远端环境：Fedora 42（内核 `6.19.14-108.fc42.x86_64`，Celeron N5105），Rust 1.100.1（crates.io 走 USTC sparse 镜像），gcc + libclang（`LIBCLANG_PATH=.../libclang-18.1.1.data/platlib/clang/native`、`BINDGEN_EXTRA_CLANG_ARGS="-isystem .../clang-21-include"`）。

已实现的 Linux 后端：

- 平台层 `crates/platform/src/linux.rs`：hidraw + POSIX termios（CH32V208 固定 115200）、sysfs USB 枚举与 hidraw ioctl、USB ancestor 查询；`--probe`/`--hardware` 真机通过（`--hardware` 32/32 PASS）。
- 视频 `crates/video/src/v4l2.rs`：V4L2 mmap 4 buffers、poll + DQBUF/QBUF、MJPEG（zune-jpeg）/YUY2/NV12/BGRA 转换；`VIDIOC_REQBUFS` 结构体须为 20 字节（否则 EINVAL）；MS2109 真机 `--video` 30/30 帧。
- 音频 `crates/audio/src/alsa.rs`：运行时 `dlopen("libasound.so.2")` + `dlsym`（无 alsa-lib 编译期依赖）；`AlsaSource` 打开 `hw:<card>,<dev>` 硬件 PCM（非阻塞 read + 显式 `snd_pcm_start` 解决 PREPARED 不启动），`AlsaSink` 播放 `default` PCM（经 PipeWire/PulseAudio）；设备枚举只读 `/proc/asound` 与 `/sys/class/sound`。
- `--preview` Linux：eframe 0.32.3 开启 `glow` + `x11` + `wayland`；剪贴板 `wl-paste`→`xclip`→`xsel`；CJK 字体（Noto CJK 等）回退；配置目录走 XDG；Linux 热插拔去抖 1500ms；可用 `xvfb-run -a` + `LIBGL_ALWAYS_SOFTWARE=1` 无头启动验证（MS2109 接入时约 24fps、HDMI 1920x1080@59.99、firmware 25.02.27.13）。

Linux 运行注意事项：

- 设备权限：当前用户需能访问 `/dev/video*`、`/dev/hidraw*`、`/dev/snd/*`（桌面登录会话由 logind ACL 授权；SSH/无桌面会话需加入 `audio` 组并重新登录：`sudo usermod -aG audio $USER`）。权限不足时 `--audio` 返回退出码 3 并提示检查 `/dev/snd` 与 `audio` 组。
- 无 PipeWire/PulseAudio（headless SSH）时 ALSA `default` PCM 无法配置：`AlsaSink::open("default")` 自动回退到首个可配置的硬件播放 PCM（如 `hw:0,0`），并写入 `[alsa] playback falling back to ...` 诊断日志。

本轮音频稳定性修复：

- 播放改为非阻塞句柄 + `snd_pcm_wait` 有界等待（单次 write 预算 1.5s），声卡服务卡死不再阻塞回环线程；超时映射为 `Disconnected` 触发 sink 重连；`reconnect` 复用 `open` 以再次应用 `default` 回退。`EPIPE`/`ESTRPIPE` 通过 `snd_pcm_recover` 恢复。
- 采集停摆检测：`AlsaSource` 记录最后收到帧的时间，超过 1.2s 无帧即返回 `Disconnected`（日志 `capture ... stalled ... reopening`）由回环线程重新打开设备（`close_pcm` 先 `snd_pcm_drop` 再 close 以释放 USB alt-setting）；`EIO`/`EBADFD`/`ESHUTDOWN` 等映射为 `Disconnected`。
- 重复诊断（xrun 恢复、reopen 失败、`snd_pcm_open/set_params` 失败）限频：相同消息每 5s 最多一条并附带被抑制计数，避免长时间预览刷屏。
- `--audio` 判定修正：回环欠载会用静音填充播放，原 `frames_written == 0` 成功条件无法识别“采集无帧”；现要求 `frames_read > 0` 且捕获帧数 ≥ 预期（时长×采样率）75%，否则 `ok=false`（`timeout` 或 `capture_stalled`，退出码 4）；新增纯函数 `capture_is_continuous` 单测。

MS2109 USB 音频实测发现（未完全解决）：

- 设备 `534d:2109`（Openterface Mini-KVM）USB 描述符：AC 输入端子 2ch，AS 接口 3 alt1 声明 1ch/S16/96kHz，EP 0x82 ISO ASYNC `wMaxPacketSize=256`、`bInterval=4`；Linux `snd-usb-audio` 实际暴露 2ch/48kHz（12 URBs、period 4×24000B），内核对 `534d:0021/2109` 有 `stream_offset_adj=2` 与 `QUIRK_FLAG_ALIGN_TRANSFER` 等 quirk。
- 现象：开始采集约 3.5s 内每 1ms 交付 192B（48 帧 2ch S16），随后设备仅发送 0 长度包，约 5.5s 后内核 `wait_for_avail()` 超时返回 `-EIO`；`hw_ptr` 冻结、状态仍 RUNNING；`drop/prepare/start`、close+reopen、USB `authorized` 重枚举、PipeWire `parecord` 均无法恢复；排除 autosuspend。播放 HDMI 测试音（`plughw:1,3` 440Hz）与 HDMI ELD/DRM connected/`IEC958` 控件均正常，但 MS2109 采集数据全为 0。软件侧已通过停流检测 + 自动 reopen 兜底。
- 排查期间该设备（内部 hub `1-2` + CH340 `1-2.2`）曾从主机 USB 总线消失（`device descriptor read/64, error -71`），xHCI unbind/bind、端口断电与主机重启均未恢复，需物理重新插拔 Openterface 设备；因此 MS2109 真机长时间音频稳定性复测待硬件恢复后进行。

远端验证结果（2026-12-22）：

- `cargo build --workspace --all-targets` 通过；`cargo test -p openterface-kvm-essential-audio` **35+4 passed**，`openterface-kvm-essential-app` 的 `linux_audio` 3 项单测通过；完整 `cargo test --workspace` 在同步副本上通过（0 failed）。
- 无 MS2109 时 `--audio` 自动匹配返回退出码 5（`not_found`，不会误用系统默认麦克风）。
- 以板载 CSCTEK USB Audio（`hw:0,0`，1ch 捕获/2ch 播放）作为回环测试源（主机重启后 `bot` 加入 `audio` 组、无 PipeWire）：`default` 播放 PCM 配置失败自动回退 `hw:0,0`，`--audio --device hw:0,0 --duration-ms 5000` 连续两次均 `ok=true`、`streaming`、`frames_read=240480`、`frames_written=240000`、`timeouts=0`、`underruns=0`、`disconnects=0`、`reconnects=0`，退出码 0；1500ms/3000ms 同样 0 underrun。
- 无视频设备时 `xvfb-run -a ... --preview` 以退出码 5 干净退出并提示无可用的视频采集设备（无崩溃）。
