# Openterface KVM Essential

[English](README.md) | **简体中文**

[![License: AGPL v3](https://img.shields.io/badge/License-AGPL%20v3-blue.svg)](https://www.gnu.org/licenses/agpl-3.0)

一款用 Rust 编写的轻量跨平台 KVM 主机软件，基于 [Openterface_Core](third_party/Openterface_Core)。将 Openterface KVM 设备连接在你的电脑与目标机之间，即可在一个原生应用里查看目标机画面、控制键盘鼠标、回放目标机音频并管理 KVM 设备。

## 功能特性

- **实时视频** — 通过 KVM 设备的 UVC 视频接口采集并显示目标机画面，自动协商最佳格式（优先 1080p60/50，不支持时回退 30 fps），保持比例并加黑边显示。
- **音频回环** — 将目标机音频播放到本机默认扬声器，支持音量调节、静音、首次淡入以及拔插无爆音恢复。
- **键鼠控制** — 通过 CH9329 / CH32V208 HID 转发键盘、鼠标、滚轮与媒体键，支持相对/绝对指针模式、多键同时按下与修饰键同步。
- **目标键盘布局** — 将本机键盘事件按目标系统的布局翻译为 HID 报告，内置 14 种目标布局（美式、英式、德式、瑞士、法语、比利时、加拿大法语、丹麦、西班牙、芬兰、意大利、挪威、瑞典、日语），并可通过 JSON 文件加载自定义布局。
- **Host Paste（主机粘贴）** — 将剪贴板文本按当前目标布局逐字符输入目标机，支持死键组合；换行转为 Enter，制表符转为 Tab；无法映射的字符会跳过并给出统计。
- **设备管理** — 识别 KVM 代际与视频/串口芯片，读写视频芯片寄存器，监控 HDMI 输入状态（分辨率、刷新率、像素时钟），并切换 USB Host/Target 模式。
- **现代预览窗口** — 单行工具栏集中提供会话状态、Retry、设备选择、鼠标捕获与指针模式、Host Paste、音频面板、全屏、诊断栏开关及错误横幅。
- **即插即用** — 统一的 1 秒热插拔轮询与去抖，运行中拔插 USB/HDMI 后自动重连并恢复视频、音频与控制。
- **13 种界面语言** — English、简体中文、日本語、한국어、Deutsch、Français、Español、Italiano、Português、Русский、Dansk、Svenska、Română。可在工具栏运行时切换，或通过 `--language` 指定并记住选择。
- **内置诊断** — 提供 USB 设备探测、硬件寄存器测试、视频采集、音频回环与截图等命令行工具，支持文本/JSON 输出和诊断日志。

## 支持设备

| 设备 | 代际 | 说明 |
| --- | --- | --- |
| Mini-KVM | Gen1 | 视频、音频、串口/HID 控制 |
| KVM-GO | Gen3 | MS2130S 视频芯片、CH32V208 串口/HID |
| V3 | Gen3 | 视频、音频、串口/HID 控制 |

## 支持平台

| 平台 | 视频 | 音频 | 控制 | 预览界面 | 安装包 |
| --- | --- | --- | --- | --- | --- |
| **macOS** | AVFoundation | CoreAudio | IOKit + POSIX 串口/hidraw | 支持（egui / glow） | `.app` 应用包、DMG（`arm64` / `x86_64`） |
| **Windows** | Media Foundation | WASAPI | Win32 HID / 串口 | 支持（egui / glow） | 便携 `.exe`、Inno Setup 安装包（`x64`） |
| **Linux** | V4L2 | ALSA | hidraw / termios | 支持（egui / glow；X11 / Wayland） | `.deb`、`.rpm`、AppImage、Flatpak、Arch 包（`x86_64`） |

三平台共用同一套功能与代码库。macOS 后端目前的真机验证最完整（KVM-GO Gen3）；Windows 与 Linux 版本可供测试和反馈，真机覆盖正在持续补充。详情见[平台实测笔记](docs/platform-notes.md)。

## 下载与安装

GitHub Actions 会在每次推送和发布标签时生成各平台安装包。可从 Actions 产物或 Releases 页面下载，也可以本地构建（见[从源码构建](#从源码构建)）。

> **提示：** 当前 macOS 与 Windows 安装包为未签名的内部测试版本。macOS 首次打开若被 Gatekeeper 拦截，请前往**系统设置 → 隐私与安全性**点击**仍要打开**；Windows 的 SmartScreen 可能会要求确认运行安装程序。

### macOS

打开 DMG，将 **Openterface KVM Essential.app** 拖入**应用程序**文件夹。首次以 `--preview` 或 `--audio` 启动时，系统会请求摄像头和麦克风权限，请点击**允许**。

如果之前拒绝过权限，可重置后重新启动：

```sh
tccutil reset Camera studio.techxartisan.openterface.kvm-essential
tccutil reset Microphone studio.techxartisan.openterface.kvm-essential
open "/Applications/Openterface KVM Essential.app" --args --preview
```

也可以稍后在**系统设置 → 隐私与安全性 → 摄像头/麦克风**中开启授权。

本地构建 DMG：

```sh
scripts/macos-bundle.sh release    # 生成 target/Openterface KVM Essential.app
scripts/macos-dmg.sh release       # 生成 dist/Openterface-KVM-Essential-<version>-macos-<arch>.dmg
```

### Windows

运行 `Openterface-KVM-Essential-<version>-windows-x64-setup.exe`（按当前用户安装到 `%LOCALAPPDATA%\Programs\Openterface KVM Essential`），或直接下载独立可执行的 `Openterface-KVM-Essential-<version>-windows-x64-portable.exe` 并双击运行即可打开预览窗口（无需安装、无需解压、无需参数，与安装器创建的 `--preview` 快捷方式行为一致）。Windows 包已静态链接 C 运行时，无需安装 Visual C++ Redistributable。若预览无法启动（例如未连接采集设备），会弹出对话框显示错误，并将详情写入 `%APPDATA%\Openterface KVM Essential\crash.log`。当前发布构建尚未进行代码签名，首次运行时 Windows SmartScreen 可能会弹出确认提示。在终端中请带 `--preview` 运行该可执行文件（例如 `Openterface-KVM-Essential-<version>-windows-x64-portable.exe --preview`）；`--probe`、`--help` 等命令行诊断工具需要在终端中带参数运行。

### Linux

从 `dist/linux/` 中选择对应发行版的安装包：

- Debian / Ubuntu：`sudo apt install ./openterface-kvm-essential_<version>_amd64.deb`
- Fedora / RHEL：`sudo dnf install ./openterface-kvm-essential-<version>-1.x86_64.rpm`
- Arch Linux：`sudo pacman -U openterface-kvm-essential-<version>-1-x86_64.pkg.tar.zst`
- AppImage：`chmod +x Openterface-KVM-Essential-<version>-linux-x86_64.AppImage && ./Openterface-KVM-Essential-<version>-linux-x86_64.AppImage`
- Flatpak：`flatpak install --user ./Openterface-KVM-Essential-<version>-linux-x86_64.flatpak`，安装后可从应用菜单启动，或运行 `flatpak run com.openterface.kvm-essential --preview`。该包使用 Freedesktop `25.08` 运行时（首次安装时 Flatpak 会从 Flathub 自动拉取），内置中文字体回退，并申请 `--device=all` 以访问 USB/HID、视频采集和串口设备。Flatpak 沙箱内使用 Host Paste 需要沙箱中提供 `wl-clipboard`/`xclip` 等剪贴板工具，若依赖此功能请使用 `.deb`、`.rpm` 或 AppImage 包。

安装包会安装桌面入口、图标、metainfo 与 udev 规则，允许非 root 用户访问 Openterface 的 USB/HID/视频/音频及串口设备。使用 AppImage 或 Flatpak 包时若无法访问设备，可手动安装随包附带的 udev 规则（Flatpak 沙箱无法在宿主机安装 udev 规则）：

```sh
# 解包 AppImage 后：
sudo cp usr/lib/udev/rules.d/99-openterface-kvm-essential.rules /etc/udev/rules.d/
sudo udevadm control --reload-rules && sudo udevadm trigger
```

请确保当前用户有音频和视频设备访问权限（桌面会话通常由 logind ACL 自动授权；SSH 或无桌面会话请将用户加入相应组后重新登录）：

```sh
sudo usermod -aG audio,video $USER
```

Linux 上的 Host Paste 需要 `wl-paste`、`xclip` 或 `xsel` 来读取剪贴板。预览窗口需要 X11 或 Wayland 会话（无头环境可用 `xvfb-run` 测试）。

## 快速开始

启动预览窗口：

```sh
openterface-kvm-essential --preview
```

macOS 也可以直接启动应用包：

```sh
open "/Applications/Openterface KVM Essential.app" --args --preview --log /tmp/op_preview.log
```

常用选项（仅对 `--preview` 有效）：

- `--device <unique-id>` — 选择指定的已匹配设备或摄像头。
- `--keyboard-layout <id>` — 目标键盘布局，例如 `qwertz_de`。
- `--language auto|<code>` — 界面语言；`auto` 跟随系统语言。
- `--log <path>` — 将视频、音频与输入诊断信息追加到日志文件。

### 预览窗口操作

| 控件 | 作用 |
| --- | --- |
| `F9` | 捕获/释放鼠标 |
| `Esc` | 取消正在进行的 Host Paste，或释放鼠标捕获 |
| `F10` / `F11` | 切换全屏 |
| 鼠标 / Capture 按钮 | 在绝对与相对指针模式间切换 |
| Host Paste | 按当前键盘布局将剪贴板文本粘贴到目标机 |
| 键盘图标 | 运行时切换目标键盘布局 |
| 音频面板 | 音量滑块与静音/取消静音 |
| 诊断图标 | 展开或收起实时诊断栏（HDMI、芯片/固件、串口、视频、音频、帧与输入统计） |
| USB Host/Target 开关 | 切换设备的 USB 主/从角色 |

错误与连接异常会以横幅形式显示在窗口顶部；会话状态与 Retry 按钮始终显示在工具栏中。

### 键盘布局

内置布局（JSON 位于 `crates/input/assets/keyboards/`）：

`qwerty_us`（默认）、`qwerty_uk`、`qwertz_de`、`qwertz_ch`、`azerty_fr`、`azerty_be`、`azerty_ch_fr`、`qwerty_dk`、`qwerty_es`、`qwerty_fi`、`qwerty_it`、`qwerty_no`、`qwerty_se`、`japanese`。

如需添加或覆盖布局，将 `<id>.json` 放入配置目录下的 `keyboards/` 文件夹：

- macOS：`~/Library/Application Support/Openterface KVM Essential/keyboards/`
- Windows：`%APPDATA%\Openterface KVM Essential\keyboards/`

相同 `id` 会覆盖内置布局。损坏或非法的 JSON 文件会被跳过，并在 `--log` 中输出告警。当前选择的布局会保存到设置文件，并显示在键盘面板、诊断栏与粘贴浮层中。

### 界面语言

内置 13 种语言：`en`、`zh`、`ja`、`ko`、`de`、`fr`、`es`、`it`、`pt`、`ru`、`da`、`sv`、`ro`。

可在工具栏地球图标菜单中即时切换（无需重启），或使用 `--language auto|<code>`。优先级：`--language` > 设置文件 > 系统语言 > `en`。系统语言优先读取 `LC_ALL` / `LC_MESSAGES` / `LANG` / `LANGUAGE`，未设置时使用系统首选语言接口。

## 命令行诊断

同一个可执行文件也提供无界面的检测与排障命令：

| 命令 | 用途 |
| --- | --- |
| `--probe [--all] [--json]` | 输出版本信息，枚举 USB 设备并列出已匹配的逻辑设备 |
| `--hardware [--serial-path <dev>] [--json]` | 测试真实 HID 特性报告与串口通信，读取芯片寄存器、固件与 HDMI 状态 |
| `--video [--device <id>] [--frames <n>] [--save-frame <path>] [--json] [--log <path>]` | 运行视频采集诊断，可保存一帧画面 |
| `--audio [--device <uid>] [--duration-ms <n>] [--volume <0-100>] [--mute] [--json] [--log <path>]` | 运行音频回环诊断 |
| `--screenshot [--output <path>] [--format png\|jpg] [--quality <1-100>] [--region x,y,w,h] [--max-width <px>]` | 不打开窗口，保存单帧截图 |
| `--preview` | 打开交互式预览窗口 |

退出码：`0` 成功、`2` 用法错误、`3` 权限不足、`4` 无信号/超时、`5` 未找到设备、`6` 不支持。完整选项请运行 `openterface-kvm-essential --help`。

## 从源码构建

环境要求：Rust 1.100.1（由 `rust-toolchain.toml` 固定）、C 编译器与 libclang（bindgen 使用）。C17 Core 库通过 `third_party/Openterface_Core` 子模块引入。

```sh
git submodule update --init --recursive
cargo build --workspace --all-targets
cargo test --workspace
cargo run -p openterface-kvm-essential-app -- --probe
cargo run -p openterface-kvm-essential-app -- --preview
```

各平台构建说明：

- **macOS**：`scripts/macos-bundle.sh debug|release` 生成带摄像头/麦克风用途说明的 ad-hoc 签名 `.app`。
- **Windows**：需要安装 Rust、C 编译器（MSYS2 gcc 或 MSVC）与 libclang。使用 Git Bash + MSYS2 时，构建前将 `LIBCLANG_PATH` 指向 LLVM 的 `bin` 目录。
- **Linux**：预览界面需要安装 X11/Wayland 与 OpenGL 开发库。构建与打包脚本位于 `scripts/linux-package.sh`、`scripts/flatpak-package.sh` 和 `packaging/`；`packaging/docker/build-in-docker.sh` 可在 Docker 中复现 CI 打包环境。

开发者工具：

- **性能测试** — `cargo run --release -p openterface-kvm-essential-perf` 运行带分配与微秒预算断言的基准，覆盖协议解析、输入映射、视频转换、音频处理与帧槽传递。详见[性能测试与预算](docs/Performance_Tests.md)。
- **格式与静态检查** — `cargo fmt --all -- --check` 与 `cargo clippy --workspace --all-targets -- -D warnings`。

## 文档

- [项目总体方案](docs/Openterface-KVM-Essential_Plan.md)
- [平台实测笔记与真机测试记录](docs/platform-notes.md)
- [多键盘布局方案](docs/Keyboard_Layout_Plan.md)
- [界面多语言方案](docs/UI_MultiLanguage_Plan.md)
- [Windows 支持方案](docs/Windows_Support_Plan.md)
- [性能测试与预算](docs/Performance_Tests.md)
- [烧录工具完整性校验 MCP 服务](docs/MCP_Firmware_Verify.md)

## 许可证

本项目基于 **AGPL-3.0**（GNU Affero 通用公共许可证 v3.0）开源。

- 可自由使用、修改和分发
- 向接收者分发时必须提供源代码
- 修改后的作品必须以 AGPL-3.0 发布
- 不提供任何担保

完整条款见仓库中的 [LICENSE](LICENSE) 文件。
