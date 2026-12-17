# Openterface_Rust

用 Rust + [Openterface_Core](../Openterface_QT/third_party/Openterface_Core)（C17 静态库）编写的精简版跨平台 KVM 主机软件，只保留核心功能：

- 视频流采集与显示（UVC，原生后端：Windows Media Foundation / Linux V4L2 / macOS AVFoundation）
- 音频回环播放（target 音频→主机默认扬声器，原生后端：WASAPI / ALSA / CoreAudio）
- 串口（CH9329 / CH32V208）与 HID 输入输出
- 视频芯片 HID 配置（芯片检测、寄存器读写、输入状态轮询）与 USB host/target 模式切换

支持设备：Mini-KVM（Gen1）、KVM-GO（Gen3）、V3。

目标平台：Windows、Linux、macOS。

## 文档

- [计划方案](docs/Openterface_Rust_Plan.md)
- [平台实测笔记（Phase 0 / Phase 1）](docs/platform-notes.md)

## 快速开始（Phase 0/1 诊断）

需要 Rust 1.100.1（由 `rust-toolchain.toml` 固定）、C 编译器与 libclang（bindgen 使用）；Core 源码通过 git submodule 固定在 `third_party/Openterface_Core`。

```sh
git submodule update --init --recursive
cargo build --workspace --all-targets
cargo test --workspace
cargo run -p openterface-app -- --probe          # 版本 + USB 枚举 + 代际匹配
cargo run -p openterface-app -- --probe --all    # 同时列出无关 USB 设备
cargo run -p openterface-app -- --probe --json   # JSON 输出

# macOS 真机诊断（只读：HID 读 MS2130S 寄存器 + 串口 0x17 查询，不切换 USB 模式）
cargo run -p openterface-app -- --hardware
cargo run -p openterface-app -- --hardware --serial-path /dev/cu.usbmodem02615C0D11011 --json
```

## 状态

Phase 0 基础框架与 **Phase 1（macOS）串口链路与输入包**已完成：Core FFI 编译链接、backend vtable 桥接（mock HID/串口）、`MockSerialBackend` 全命令应答（`GET_INFO`/`GET_PARA_CFG`/`SET_PARA_CFG`/`CMD_RESET`/`0x17`/键鼠媒体 ACK）、`kvm::serial::SerialSession`（CH9329 9600/115200 探测切换、CH32V208 固定 115200、错误映射、USB 模式查询/切换）、`input` 键鼠/媒体/Apple Fn 状态与包构建（含 CH9329 workaround flag）、`StreamParser` 容错解析（半包/粘包/垃圾前缀/坏校验/最大长度字段）、`tests/fixtures` golden 字节，以及 `--probe` 与 macOS 真实后端（IOKit HID + POSIX termios 读线程/写锁/DTR/断线检测）`--hardware` 真机诊断。

已在 KVM-GO（Gen3）真机验证（macOS）：`--probe` 识别 `345F:2132`（MS2130S）+ `1A86:FE0C`（CH32V208）；`--hardware` 连续 3 次 **34 passed/0 failed**（原 29 项 + `SerialSession` 5 项：CH32V208 以 115200 打开、`GET_INFO` version=0x01、`0x17` 查询 target、写入 14 字节全零 key-release 报告后链路仍存活），读通 MS2130S 寄存器与串口 `0x17` 查询（`rx=[57 ab 00 97 01 01 9b] mode=target`）。已定位并修复官方固件 `Openterface_KM` 的三处缺陷（补丁后 kvmgo 镜像真机连续通过）：`USBD_Status_In()` 处理 `SET_LINE_CODING` 时取消 EP3 但不清 `USBD_Endp3_Busy`；`USBD_Data_Setup()` 在 ACM+ECM 模式错误拒绝 `GET/SET_LINE_CODING`（EP0 STALL）；`USBD_Reset()` 的 EP5 初始化被 `#ifndef USB_WORK_MODE_BRIDGE_NCM` 恒假排除导致 bulk OUT 端点永久 DISABLED。新固件串口节点由 UID 派生为 `/dev/cu.usbmodem02615C0D11011`，USB 描述符为 6 接口（IF0/1 ACM、IF2/3 Host ECM、IF4/5 Target ECM）；macOS 串口后端仍保留 `0x17` 探测重试 + `0x31 CMD_SYSTEM_RESET` 软复位重枚举，用于兼容未升级的旧固件。本机 `cargo test --workspace` 为 **127 passed / 0 failed**，`cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings` 全绿。Windows/Linux 串口后端与构建、CH9329 真机、Mini-KVM/V3 真机验证待补齐，详细分阶段计划、测试矩阵和进度见计划文档。注意：macOS IOKit 要求 feature report 长度匹配 HID 描述符，macOS 后端会按设备 ReportDescriptor 裁剪/拒绝畸形报告（参见 `docs/platform-notes.md` §3.4）。
