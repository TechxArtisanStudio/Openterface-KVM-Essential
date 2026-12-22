# Openterface KVM Essential

用 Rust + [Openterface_Core](../Openterface_QT/third_party/Openterface_Core)（C17 静态库）编写的精简版跨平台 KVM 主机软件，只保留核心功能：

- 视频流采集与显示（UVC，原生后端：Windows Media Foundation / Linux V4L2 / macOS AVFoundation）
- 音频回环播放（target 音频→主机默认扬声器，原生后端：WASAPI / ALSA / CoreAudio）
- 串口（CH9329 / CH32V208）与 HID 输入输出
- 视频芯片 HID 配置（芯片检测、寄存器读写、输入状态轮询）与 USB host/target 模式切换

支持设备：Mini-KVM（Gen1）、KVM-GO（Gen3）、V3。

目标平台：Windows、Linux、macOS。

## 文档

- [计划方案](docs/Openterface-KVM-Essential_Plan.md)
- [Windows 同代码支持计划方案](docs/Windows_Support_Plan.md)
- [平台实测笔记（Phase 0 / Phase 1 / Phase 2 / Phase 3 / Phase 4 / Phase 5 / Phase 6）](docs/platform-notes.md)

## 快速开始（三平台阶段诊断，当前 macOS 后端最完整）

需要 Rust 1.100.1（由 `rust-toolchain.toml` 固定）、C 编译器与 libclang（bindgen 使用）；Core 源码通过 git submodule 固定在 `third_party/Openterface_Core`。

```sh
git submodule update --init --recursive
cargo build --workspace --all-targets
cargo test --workspace
cargo run -p openterface-kvm-essential-app -- --probe          # 版本 + USB 枚举 + 代际匹配
cargo run -p openterface-kvm-essential-app -- --probe --all    # 同时列出无关 USB 设备
cargo run -p openterface-kvm-essential-app -- --probe --json   # JSON 输出

# macOS 真机诊断（只读：HID 读 MS2130S 寄存器 + 串口 0x17 查询，不切换 USB 模式）
cargo run -p openterface-kvm-essential-app -- --hardware
cargo run -p openterface-kvm-essential-app -- --hardware --serial-path /dev/cu.usbmodem02615C0D11011 --json

# Phase 3 macOS 视频诊断与预览（AVFoundation；摄像头需要 TCC 授权）
cargo run -p openterface-kvm-essential-app -- --video --json --frames 30 --timeout-ms 5000 --save-frame /tmp/frame.ppm
cargo run -p openterface-kvm-essential-app -- --preview
cargo run -p openterface-kvm-essential-app -- --preview --keyboard-layout qwertz_de
# Phase 4 macOS 音频回环诊断（CoreAudio；输入自动匹配 Openterface USB 音频，输出走系统默认扬声器）
cargo run -p openterface-kvm-essential-app -- --audio --duration-ms 1500
cargo run -p openterface-kvm-essential-app -- --audio --json --volume 50 --mute
cargo run -p openterface-kvm-essential-app -- --audio --device <audio-input-uid> --log /tmp/op_audio.log
# 需要授权提示/系统设置授权时，构建 ad-hoc 签名 .app（Info.plist 含 NSCameraUsageDescription + NSMicrophoneUsageDescription，图标使用 macOS 版 AppIcon）
scripts/macos-bundle.sh debug
open "target/Openterface KVM Essential.app" --args --preview
# 打未签名 DMG（内部测试用）：.app 保持 ad-hoc 签名（arm64 运行与 TCC 归属所需），DMG 不做 Developer ID 签名/公证
scripts/macos-dmg.sh release
# 产物：dist/Openterface-KVM-Essential-<version>-macos-<arch>.dmg（含 Openterface KVM Essential.app 与 /Applications 链接）
# GitHub Actions：.github/workflows/package-macos.yml（手动触发或推送 v* tag），arm64 + x86_64 两个未签名 DMG 上传为 artifacts
# 排查卡帧/无信号：把 AVFoundation 事件、每秒采集/上屏统计与帧指纹写入日志
open "target/Openterface KVM Essential.app" --args --preview --log /tmp/op_preview.log
# 预览窗口键鼠控制 target：F9 捕获/释放鼠标（相对模式锁定光标），Esc 释放捕获，F10/F11 全屏
# 工具栏（单行，macOS 风格）：会话状态/Retry、多设备选择、Capture、鼠标模式；右侧音频弹出面板、全屏、诊断栏开关、Host/Target 开关、键鼠/串口/分辨率指示
# 诊断栏默认折叠，点工具栏信息图标展开：HDMI、芯片/固件、串口/视频/音频、帧与输入统计；错误以横幅提示
# 运行中拔插 USB/HDMI 由统一 1s 热插拔轮询 + 去抖自动重连并恢复视频/音频/控制
# 多设备限制：按匹配设备列表 + AVFoundation 摄像头选择，未实现完整 Windows 端口链/多户唯一配对
```

## 界面多语言（UI i18n）

`--preview` 界面支持运行时切换语言、跟随系统语言与选择持久化（详见 [多语言方案计划](docs/UI_MultiLanguage_Plan.md)）：

- 当前内置语言（13 种，与 Qt 对齐）：`en`（English）、`zh`（简体中文）、`ja`（日本語）、`ko`（한국어）、`de`（Deutsch）、`fr`（Français）、`es`（Español）、`it`（Italiano）、`pt`（Português）、`ru`（Русский）、`da`（Dansk）、`sv`（Svenska）、`ro`（Română）。全部目录完整覆盖 184 个文案 key 与占位符，均出现在语言菜单并可用 `--language` 选择。
- 工具栏地球图标可即时切换（本族语显示名，无需重启）；"跟随系统"会跟随系统首选语言。选择写入预览设置文件（`ui_language` 字段），旧设置文件自动兼容。
- 命令行：`--preview --language auto|<code>`（仅 `--preview` 有效；非法/缺值退出码 2 并列出支持代码）。优先级：`--language` > 设置文件 > 系统语言 > `en`；`zh-CN`、`zh_Hans`、`se`（映射 `sv`）等 BCP-47/POSIX 标签会归一化。
- 系统语言探测：`LC_ALL`/`LC_MESSAGES`/`LANG`/`LANGUAGE` 环境变量优先，否则用 `sys-locale`（macOS `CFLocaleCopyPreferredLanguages`、Windows `GetUserPreferredUILanguages`）。
- 字体：启动时从系统加载 CJK/西里尔回退字体（macOS：PingFang/Hiragino Sans GB/STHeiti/AppleSDGothicNeo/Arial Unicode；Windows：Microsoft YaHei/Yu Gothic/Malgun Gothic/Segoe UI/Arial），追加到比例/等宽字族末尾，不打包进二进制；缺失或加载失败会跳过并写入 `--log` 的 `fonts loaded=[...] missing=[...] failed=[...]` 行。
- 限制：CLI/JSON/`--log`/`--help` 保持英文稳定接口；底层错误原文（系统/后端详情）不翻译，仅翻译外层模板；不做 RTL/复杂文字整形。
- 贡献翻译：复制 `crates/app/locales/en.json` 为 `crates/app/locales/<code>.json` 并逐键翻译（`{name}` 占位符必须保留），在 `crates/app/src/i18n.rs` 的 `raw_catalog()` 增加 `include_str!` 分支；`Language::available()` 只列出完整覆盖英文 key 的语言，`cargo test -p openterface-kvm-essential-app` 会校验 key/占位符一致性与源码 `t()/tf()` key 扫描。

## 目标键盘布局与多语言输入

`--preview` 支持把本机键盘事件按目标系统的键盘布局翻译成 HID 报告，并支持 Host Paste（将剪贴板文本通过目标布局逐字符输入）（详见 [多键盘布局方案计划](docs/Keyboard_Layout_Plan.md)）：

- 内置 14 个布局：`qwerty_us`（默认）、`qwerty_uk`、`qwertz_de`、`qwertz_ch`、`azerty_fr`、`azerty_be`、`azerty_ch_fr`、`qwerty_dk`、`qwerty_es`、`qwerty_fi`、`qwerty_it`、`qwerty_no`、`qwerty_se`、`japanese`；布局 JSON 位于 `crates/input/assets/keyboards/*.json`（编译时嵌入）。
- 自定义布局：在配置目录的 `keyboards/` 下放置 `<id>.json`（macOS `~/Library/Application Support/Openterface KVM Essential/keyboards/`，Windows `%APPDATA%/Openterface KVM Essential/keyboards/`）。同 `id` 覆盖内置布局；损坏/非法 JSON 文件会跳过并向 `--log` 输出告警，不影响启动。
- 工具栏键盘图标可运行时切换布局（立即生效，快捷键/修饰键自动处理）；当前布局同时显示在串口弹出面板、诊断栏与粘贴浮层中。切换会先发送全释放包，正在进行的粘贴会被取消。
- 命令行：`--preview --keyboard-layout <id>`（仅 `--preview` 有效；缺值/非法/与其他模式组合退出码 2 并列出可用 id）。优先级：`--keyboard-layout` > 设置文件（`keyboard_layout` 字段，旧设置文件自动兼容）> `qwerty_us`。
- 布局感知按键路由：逻辑键/`Event::Text` 字符优先，解析不到回退物理 US 键表；目标 Shift/AltGr 修饰由布局的 `need_shift_keys`/`need_altgr_keys` 推导并按物理按下追踪，最多 6 键同时按下，失焦/切布局/释放捕获会清空自动修饰。
- Host Paste：粘贴文本按当前布局拆解为步骤序列（支持死键组合，如法语 `â`/`ü`、西语重音、日语 `¥`/`|`），`\n`/`\r\n` → Enter、`\t` → Tab；无法映射的字符跳过并计入 `skipped_chars`，进度与步数写入状态浮层与 `--log`。

## Linux 开发与运行

Linux 后端已实现 V4L2 视频、ALSA 音频（运行时 `dlopen("libasound.so.2")`，无需 alsa-lib 开发包）、hidraw/termios 平台层与 egui `--preview`（`glow` + X11/Wayland）。构建需要 Rust 1.100.1、gcc 与 libclang；`--preview` 需要 X11/Wayland 及/或系统字体，剪贴板粘贴使用 `wl-paste` / `xclip` / `xsel`。

```sh
cargo build --workspace --all-targets
cargo test --workspace
cargo run -p openterface-kvm-essential-app -- --probe
cargo run -p openterface-kvm-essential-app -- --hardware
cargo run -p openterface-kvm-essential-app -- --video --frames 30
cargo run -p openterface-kvm-essential-app -- --audio --duration-ms 1500
cargo run -p openterface-kvm-essential-app -- --preview
# 无显示器无头启动（软件渲染）
xvfb-run -a env LIBGL_ALWAYS_SOFTWARE=1 cargo run -p openterface-kvm-essential-app -- --preview --log /tmp/op_preview.log
```

运行要点：

- 当前用户需有 `/dev/video*`、`/dev/hidraw*`、`/dev/snd/*` 访问权限；桌面会话由 logind ACL 授权，SSH/无桌面会话请把用户加入 `audio`（及 `video`）组后重新登录：`sudo usermod -aG audio,video $USER`。
- 没有 PipeWire/PulseAudio 会话时，ALSA `default` 播放不可用会自动回退到首个可用的硬件播放 PCM（如 `hw:0,0`），诊断日志写 `[alsa] playback falling back to ...`。
- 音频回环对采集停摆（超过 1.2s 无帧）自动重开设备，`--audio` 若捕获帧数不足预期 75% 会以 `capture_stalled`（退出码 4）报错；MS2109 固件/内核 quirk 相关的长时间稳定性说明见 [平台实测笔记](docs/platform-notes.md) §6。

## Linux 打包（deb / rpm / AppImage / Arch）

打包配置位于 `packaging/linux/`（桌面入口、AppStream metainfo、1024 图标、udev 规则、deb/rpm 模板、AppImage `AppRun` 与 Arch `PKGBUILD`），CI 工作流 `.github/workflows/package-linux.yml` 在手动触发或推送 `v*` tag 时运行：

- `build-shared`（ubuntu-22.04，x86_64）：fmt/clippy/test 后执行 `scripts/linux-package.sh deb rpm appimage`，产出 `openterface-kvm-essential_<version>_amd64.deb`、`openterface-kvm-essential-<version>-1.x86_64.rpm`、`Openterface-KVM-Essential-<version>-linux-x86_64.AppImage`，并做 `dpkg -I/-c`、`rpm -qip/-qlp`、apt 安装后 `openterface-kvm-essential --version` 与 AppImage 冒烟运行验证。
- `build-arch`（`archlinux:latest` 容器）：按 `packaging/linux/archlinux/PKGBUILD` 用 `makepkg -s` 从源码构建 `openterface-kvm-essential-<version>-1-x86_64.pkg.tar.zst`，输出目录用 `pacman -Qip/-Qlp` 与 `--version` 冒烟验证，并附 `namcap` 检查（仅提示）。

日常改动由统一 CI 工作流 `.github/workflows/ci.yml` 在 push 到 `main`、PR 与手动触发时执行：三平台并行编译（Linux/Windows 跑 fmt/clippy/test；macOS 跑 fmt + release 构建）并打包全部格式（Linux 的 deb/rpm/AppImage/Arch、Windows zip/Inno Setup 安装包、macOS arm64/x86_64 DMG），完成冒烟校验后以 artifacts 上传，最后在 job summary 汇总各平台结果；tag `v*` 发版打包仍由 `package-linux.yml` / `package-windows.yml` / `package-macos.yml` 负责。

本地也可直接打包（Ubuntu 22.04 上已用于 CI；需要 `dpkg-dev`、`rpm`、`squashfs-tools`、`curl` 与 Rust 1.100.1）：

```sh
scripts/linux-package.sh                # 输出到 dist/linux/：.deb、.rpm、.AppImage
scripts/linux-package.sh deb appimage   # 只构建指定格式
OPENTERFACE_KVM_ESSENTIAL_SKIP_BUILD=1 scripts/linux-package.sh deb   # 复用已有 target/release/openterface-kvm-essential
```

### 用 Docker 复现打包环境

`packaging/docker/` 提供与 CI 等价的本地容器化打包环境（在装有 Docker 的 Linux 主机上运行，源码只读挂载、缓存与产物在宿主机）：

```sh
packaging/docker/build-in-docker.sh all      # 依次跑 Ubuntu 22.04 与 Arch 两个容器
packaging/docker/build-in-docker.sh ubuntu   # 只出 .deb / .rpm / .AppImage
packaging/docker/build-in-docker.sh arch     # 只出 Arch .pkg.tar.zst
OPENTERFACE_KVM_ESSENTIAL_RUN_TESTS=1 packaging/docker/build-in-docker.sh ubuntu   # 先跑 fmt/clippy/test
```

- `Dockerfile.ubuntu`（`ubuntu:22.04`，Rust 1.100.1 + `clang`/`libclang-dev`、X11/Wayland/GL 开发库、`dpkg-dev`/`rpm`/`squashfs-tools`）运行 `build-ubuntu-in-container.sh`：可选 fmt/clippy/test，调用 `scripts/linux-package.sh deb rpm appimage`，再在容器内做 `dpkg-deb -I/-c`、`rpm -qip/-qlp`、`dpkg -i` 后 `openterface-kvm-essential --version` 与 udev/desktop/metainfo/图标文件检查、AppImage `--appimage-extract-and-run --version` 冒烟。
- `Dockerfile.arch`（`archlinux:latest`）以 `builder` 用户运行 `makepkg -s`，按 `PKGBUILD` 构建并用 `pacman -Qip/-Qlp`、解包后 `--version` 与文件检查验证。PKGBUILD 显式设置 `options=('!lto')`：makepkg 默认的 `lto` 选项会把 `-flto` 注入 `CFLAGS/CXXFLAGS/LDFLAGS`，使 `cc` 编译的 `Openterface_Core` 静态库变成 GCC LTO 字节码，rustc 的 `ld.lld` 链接时无法解析 `op_*` 符号（Rust 自身的 thin LTO 仍由 `[profile.release]` 控制）。
- 产物写入 `dist/linux/`；`OPENTERFACE_KVM_ESSENTIAL_DOCKER_CACHE` 可改缓存根目录（默认 `~/.cache/openterface-kvm-essential-docker`），`OPENTERFACE_KVM_ESSENTIAL_DOCKER="sudo docker"` 适配当前用户不在 `docker` 组的情况，`--rebuild` 强制重建镜像。`OPENTERFACE_KVM_ESSENTIAL_RUN_TESTS=1` 时 Ubuntu 镜像需可访问 crates.io 下载依赖。宿主启用 SELinux（`getenforce` 为 `Enforcing`）时脚本会自动给容器加 `--security-opt label=disable`，否则只读挂载 `$HOME` 下的源码会被拒绝。
- 受限网络下可用环境变量替换各下载源（均为可选，默认走官方源）：`OPENTERFACE_KVM_ESSENTIAL_RUSTUP_DIST_SERVER` / `OPENTERFACE_KVM_ESSENTIAL_RUSTUP_UPDATE_ROOT`（构建 Ubuntu 镜像时的 Rustup 工具链源，如 `https://rsproxy.cn` 与 `https://rsproxy.cn/rustup`）、`OPENTERFACE_KVM_ESSENTIAL_CARGO_MIRROR`（crates 稀疏索引镜像，如 `https://mirrors.ustc.edu.cn/crates.io-index/`，写入缓存目录的 `cargo/config.toml`，取消该变量再次运行会自动移除）、`OPENTERFACE_KVM_ESSENTIAL_APPIMAGETOOL_URL` / `OPENTERFACE_KVM_ESSENTIAL_APPIMAGE_RUNTIME_URL`（appimagetool 与 type2 runtime 下载地址，可配合 `https://gh-proxy.com/` 前缀）、`OPENTERFACE_KVM_ESSENTIAL_ARCH_MIRROR`（构建 Arch 镜像时的 pacman 镜像，如 `https://mirrors.aliyun.com/archlinux`）。Docker 拉取基础镜像受限时需在宿主机 `/etc/docker/daemon.json` 配置 `registry-mirrors`。

包内统一安装 `/usr/bin/openterface-kvm-essential`、`/usr/share/applications/com.openterface.kvm-essential.desktop`（`Exec=openterface-kvm-essential --preview`）、`/usr/share/icons/hicolor/1024x1024/apps/openterface-kvm-essential.png`、`/usr/share/metainfo/com.openterface.kvm-essential.metainfo.xml`、`/usr/share/doc/openterface-kvm-essential/README.md` 与 `/usr/lib/udev/rules.d/99-openterface-kvm-essential.rules`（Openterface `345f`/`534d` 的 USB/hidraw/video4linux/sound 与 `1a86` 串口 `uaccess`）。deb/rpm/Arch 包安装时脚本会自动重载 udev 规则；使用 AppImage 时如需免 root 访问设备，将 AppImage 内 `usr/lib/udev/rules.d/99-openterface-kvm-essential.rules` 复制到 `/etc/udev/rules.d/` 并执行 `sudo udevadm control --reload-rules && sudo udevadm trigger`，必要时将用户加入 `audio,video` 组（`sudo usermod -aG audio,video $USER` 后重新登录）。

## Windows 开发与测试环境

Windows 原生后端按 [Windows 支持计划](docs/Windows_Support_Plan.md) 分阶段补齐（当前 W0–W4：原生枚举 + HID/串口 + Media Foundation 视频 + WASAPI 音频 + `--preview` egui UI；打包 CI 与真机矩阵待 W5/W6）。Windows 与 macOS 共用 `openterface-kvm-essential-video::default_preferences()`，优先协商 1080p60/50（MJPEG → YUY2 → NV12 → BGRA），不支持时回退 30fps。本地构建需要 Rust 1.100.1（`rust-toolchain.toml`）、C 编译器（MSYS2 gcc 或 MSVC）与 libclang（bindgen）。Git Bash 示例：

```sh
git submodule update --init --recursive
export PATH="$USERPROFILE/.cargo/bin:/c/msys64/mingw64/bin:/c/msys64/mingw64/opt/llvm-21/bin:$PATH"
export LIBCLANG_PATH='C:\msys64\mingw64\opt\llvm-21\bin'

cargo build --workspace --all-targets
cargo test --workspace
cargo run -p openterface-kvm-essential-app -- --probe
cargo run -p openterface-kvm-essential-app -- --hardware
cargo run -p openterface-kvm-essential-app -- --video --frames 30
cargo run -p openterface-kvm-essential-app -- --audio --duration-ms 1500
cargo run -p openterface-kvm-essential-app -- --preview
```

CI：`.github/workflows/package-windows.yml`（windows-latest，fmt/clippy/test/release，产出 `Openterface-KVM-Essential-<version>-windows-x64-portable.zip` 与 Inno Setup 安装包 `Openterface-KVM-Essential-<version>-windows-x64-setup.exe`，均未签名；安装包脚本位于 `packaging/windows/installer.iss`，按用户安装到 `%LOCALAPPDATA%\Programs\Openterface KVM Essential`）。

## 状态

**Phase 6（macOS 路径 + 跨平台纯逻辑）** 已完成：`openterface-kvm-essential-kvm` 新增 `hotplug`（统一 1s 轮询、`DevicePresence`/`PresenceDelta`、`HotplugTracker` 去抖：Linux ≥1500ms、其他 400ms）与 `orchestrator`（`SessionOrchestrator<SessionBackend>` 完整生命周期 Discovering→Opening→Initializing→Ready→Reconnecting→Disconnected、打开/关闭固定顺序、串口单句柄、重连间隔与预算耗尽终态、错误分类、仅摄像头/仅音频热插拔不打断会话、音频失败不阻断、Ready 下视频失败 `restart_video`、`restart()/shutdown()` 有序释放；14 单测 + 12 个假后端集成场景），`session.rs` 补全重连周期计数与转换表穷举测试；`openterface-kvm-essential-platform` macOS USB 枚举切到 IOKit `IOUSBHostDevice`（`backend="iokit"`，`--probe` 约 1.2s）；`openterface-kvm-essential-app` 新增 `preview_session.rs`（后台 `openterface-hotplug` 统一热插拔发现、`PreviewBackend` 实现 `SessionBackend`：串口所有权移交、ChipSession/HDMI 轮询、CapturePipeline 视频重开、CoreAudio 回环与首次淡入、USB Host/Target 切换与 DTR 仅限 legacy CH9329）并重写 `preview.rs` 为由编排器驱动的视频窗口（工具栏：会话状态/Retry/错误分类、多设备选择、USB 模式、全屏、鼠标捕获/模式、音量/静音；状态栏：HDMI/芯片/固件/串口/视频/音频/profile/帧/输入/设备与选择原因；多行错误横幅；紧凑/展开诊断日志）。`cargo test --workspace` **325 passed / 0 failed**（app 55、audio 32、core 27、input 49、kvm 84、platform 35、video 43），fmt/clippy/build 全绿；KVM-GO 真机 `--probe`（`usb backend: iokit`，11 设备/2 匹配）与 `--hardware` **34 passed / 0 failed**（elapsed 1546 ms）通过。**限制/未覆盖**：多设备选择仅按匹配设备列表 + AVFoundation 摄像头（未实现完整 Windows 端口链/多户唯一配对）；音频 presence 暂取全部 Openterface 音频输入（单设备精确）；`--preview` 真机 UI 交互、运行中拔插 USB/HDMI、host/target 实际切换与 30 分钟稳定性需在已授权 `.app` 中验证（当前非交互终端摄像头 TCC 拒绝，`--preview` 开窗前退出码 3）；Windows/Linux 后端与真机由用户单独验证。

**Phase 5（macOS 路径 + 跨平台纯逻辑）** 已完成：`openterface-kvm-essential-input` 新增 `physical`（物理键→US HID usage 表、左右修饰键位、macOS Command→GUI）、`capture`（`PointerCapture` 状态机与 `RelativePointerPolicy`：macOS/Windows `Locked`、Linux X11 `Confined`、Wayland 自动回退绝对模式）、`router`（`InputRouter`/`InputPacket`/`InputStats`：重复按下与自动重复不重发、6 键上限、修饰键同步、绝对坐标黑边钳制/同坐标去重/拖动保持按钮、滚轮分片、相对位移 ±127 分片与限速、切换模式先释放旧模式、失焦/全释放）、`mouse` 扩展 `MouseButton`/`Viewport`/`RelativeMotion`；`tests/router_golden.rs` 逐字节 golden。`openterface-kvm-essential-app` `--preview` 新增键鼠转发：egui 事件/修饰键经 `InputRouter` 生成完整 CH9329 包逐字节写入 `SerialSession`（`F9` 捕获/释放、`Esc` 释放、`F10/F11` 全屏），底栏 `input:` 状态/统计/错误与 Capture/Release、Mouse 模式、Reconnect input 按钮，`--log` 每秒与退出追加 `input_*` 统计；`openterface-kvm-essential-kvm` 新增 mock 串口逐字节转发测试。`cargo test --workspace` **297 passed / 0 failed**（app 51、audio 32、core 27、input 49、kvm 60、platform 35、video 43），fmt/clippy 全绿；KVM-GO 真机 `--hardware` **34 passed / 0 failed**（含 14 字节键盘释放报告写入与链路存活校验）。target 实际打字/鼠标/捕获交互、真实指针锁定手感与 Windows/Linux 输入后端待用户在对应环境验证。

**Phase 4（macOS 路径 + 跨平台纯逻辑）** 已完成：`openterface-kvm-essential-audio` 新增 CoreAudio 后端（`cc` 编译 Objective-C ARC shim，CoreAudio HAL 设备枚举/`model_uid` VID:PID 匹配、AUHAL 输入/默认输出播放、单生产者单消费者原子 FIFO、麦克风 TCC 状态/请求、日志）、`matching`（只匹配 Openterface USB 音频输入、绝不回退默认麦克风、默认输出选择、格式协商）、`loopback`（有界环→音量/静音/淡入淡出→声道转换/线性重采样、`AudioLoopback` 后台线程单一所有者停流/释放、断线重连、统计，正弦与 48k→44.1k golden hash）、`openterface-kvm-essential-kvm::audio::AudioSession` 状态机（首次连接静音后淡入、断线重连、权限拒绝仅音频静音、`audio_ok/muted/permission_denied` 状态上报）；`openterface-kvm-essential-app` 新增 `--audio [--json] [--device] [--duration-ms] [--volume] [--mute] [--log]` 诊断（退出码 0/1/2/3/4/5/6）与 `--preview` 音频控制（音量滑块 0–100%、Mute/Unmute、状态/统计、400ms 后首次淡入、best-effort 失败仅静音不影响视频）；`scripts/macos-bundle.sh` 的 `Info.plist` 增加 `NSMicrophoneUsageDescription`。`cargo test --workspace` **255 passed / 0 failed**（app 40、audio 32、core 27、input 20、kvm 58、platform 35、video 43），fmt/clippy 全绿；KVM-GO + EarPods 真机 `--audio` 选中 `USB2 Digital Audio (matched:345f:2132)` → 默认输出 EarPods（48kHz 2ch→44.1kHz 2ch 重采样），`streaming` 无 underrun/overflow、退出码 0，`--mute --volume 50` 生效；target 可闻输出、`.app` 首次授权/拒绝两条路径、热插拔无爆音与 Windows WASAPI / Linux ALSA 后端待用户在对应环境验证。

**Phase 3（macOS 路径 + 跨平台纯逻辑）** 已完成：`openterface-kvm-essential-video` 新增 AVFoundation 后端（`cc` 编译 Objective-C ARC shim，`AVCaptureSession`/`AVCaptureVideoDataOutput` BGRA、GCD 串行队列 + 只保留最新帧、TCC 状态与请求、断线/占用/权限错误映射）、格式协商（AVF 原始格式范围展开与 `select_format` 决策表）、统一像素转换（YUYV/NV12/BGRA/strided BGRA→RGBA/BGRA/RGB24，BT.601 定点）、MJPEG 解码（`zune-jpeg` + 24x16 fixture golden）、`letterbox` 等比黑边布局、`CapturePipeline`（后台采集线程、断线重连、无信号超时状态、FPS/帧等待/丢帧统计）与 `FakeVideoSource` 测试；`openterface-kvm-essential-app` 新增 `--video` 诊断（设备/格式/权限/采集统计、PPM 导出、退出码 0/1/2/3/4/5/6）与 `--preview` egui 窗口（`eframe 0.32.3` `glow` 纹理、等比黑边、F10 全屏、状态栏与无信号/断线错误横幅），`scripts/macos-bundle.sh` 生成带 `NSCameraUsageDescription` 的签名 `.app`。`cargo test --workspace` **224 passed / 0 failed**（app 31、audio 18、core 27、input 20、kvm 50、platform 35、video 43），fmt/clippy 全绿；KVM-GO 真机 `--video` 正确枚举并协商 `1920x1080@30.000 YUY2`，但当前非交互终端未获 TCC 摄像头授权（报告 `permission_denied`、退出码 3），真机 1080p30 显示/延迟/无信号恢复与 Windows MF / Linux V4L2 后端待用户在对应环境验证。另新增 `--log <path>` 诊断日志（shim 异常/会话事件/推帧计数 + `--video` 报告 + `--preview` 每秒 `delivered/shown/fps/帧指纹/ui_updates`），用于区分「采集停住」与「源画面本身静止」。

Phase 0 基础框架、**Phase 1（macOS）串口链路与输入包**、**Phase 2（macOS 路径 + 跨平台纯逻辑）设备发现/匹配/芯片 HID/USB 模式**已完成：Core FFI 编译链接、backend vtable 桥接（mock HID/串口）、`MockSerialBackend` 全命令应答（`GET_INFO`/`GET_PARA_CFG`/`SET_PARA_CFG`/`CMD_RESET`/`0x17`/键鼠媒体 ACK）、`kvm::serial::SerialSession`（CH9329 9600/115200 探测切换、CH32V208 固定 115200、错误映射、USB 模式查询/切换）、`input` 键鼠/媒体/Apple Fn 状态与包构建（含 CH9329 workaround flag）、`StreamParser` 容错解析、`tests/fixtures` golden 字节；Phase 2 新增 `platform::match_rules`（`match_devices`/`MatchedDevice`/`select_hid_interface`/`select_camera`/`select_serial_port`）与 macOS 枚举输入（IOKit HID/串口、`system_profiler` 摄像头），`kvm::chip::ChipSession`（三芯片检测/MS2109·MS2109S·MS2130S 寄存器表/固件解码/GPIO0→SPDIFOUT 启动初始化/连续失败降级）、`kvm::video_status::InputStatusMonitor`、`kvm::usb_mode::UsbModeController`（CH32V208 `0x17`、MS21xx SPDIFOUT 位含固件阈值 `24081309`、CH9329 寄存器+DTR 脉冲钩子）；`--probe`/`--hardware` 均改走匹配规则，`--probe` 输出逻辑设备 `logical_devices`（profile、HID/串口/摄像头路径、能力），`--hardware` 由匹配解析 profile 替代硬编码。

已在 KVM-GO（Gen3）真机验证（macOS）：`--probe` 正确匹配 `device_id=345f:2132@00200000`（`generation=kvm-go-gen3`、`profile=kvm-go-gen3`、`video_profile=ms2130s-video`、`serial_profile=kvm-go-gen3`、`hid_path=345f:2132@00200000`、`serial_path=/dev/cu.usbmodem02615C0D11011`、`camera_path=0x200000345f2132`、`protocol_flags=0x00000006`、`capabilities=0x0000000000001fff`）；`--hardware` 真机 **34 passed/0 failed**（固件 25.05.22.10，`usb_mode_hid=target`、`usb_mode_serial=target`、`serial_session.baudrate=115200`、`input_write=true`）。已定位并修复官方固件 `Openterface_KM` 的三处缺陷（补丁后 kvmgo 镜像真机连续通过）：`USBD_Status_In()` 处理 `SET_LINE_CODING` 时取消 EP3 但不清 `USBD_Endp3_Busy`；`USBD_Data_Setup()` 在 ACM+ECM 模式错误拒绝 `GET/SET_LINE_CODING`（EP0 STALL）；`USBD_Reset()` 的 EP5 初始化被 `#ifndef USB_WORK_MODE_BRIDGE_NCM` 恒假排除导致 bulk OUT 端点永久 DISABLED。新固件串口节点由 UID 派生为 `/dev/cu.usbmodem02615C0D11011`，USB 描述符为 6 接口（IF0/1 ACM、IF2/3 Host ECM、IF4/5 Target ECM）；macOS 串口后端仍保留 `0x17` 探测重试 + `0x31 CMD_SYSTEM_RESET` 软复位重枚举，用于兼容未升级的旧固件。本机 `cargo test --workspace` 为 **173 passed / 0 failed**，`cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings` 全绿。Windows/Linux 的 HID/串口/摄像头后端与构建、CH9329 与 Mini-KVM/V3 真机验证待补齐，详细分阶段计划、测试矩阵和进度见计划文档。注意：macOS IOKit 要求 feature report 长度匹配 HID 描述符，macOS 后端会按设备 ReportDescriptor 裁剪/拒绝畸形报告（参见 `docs/platform-notes.md` §3.4）；`kvm-go-gen3` profile 的 `default_baudrate=9600` 为 Core 历史值，CH32V208 会话仍固定 115200。
