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

## 状态

仓库处于初始阶段，详细分阶段计划、测试矩阵和进度见计划文档。
