# Openterface KVM Essential

**English** | [简体中文](README.zh-CN.md)

[![License: AGPL v3](https://img.shields.io/badge/License-AGPL%20v3-blue.svg)](https://www.gnu.org/licenses/agpl-3.0)

A lightweight, cross-platform KVM host application written in Rust on top of [Openterface_Core](third_party/Openterface_Core). Connect an Openterface KVM device between your computer and a target machine to view the target's screen, control its keyboard and mouse, hear its audio, and manage the KVM device — all from one native application.

## Features

- **Live video** — Capture and display the target's screen from the KVM device's UVC video interface, with automatic format negotiation (prefers 1080p60/50, falls back to 30 fps) and aspect-preserving letterboxing.
- **Audio loopback** — Play the target's audio through your computer's default speakers with volume, mute, automatic fade-in and glitch-free hotplug recovery.
- **Keyboard & mouse control** — Forward keyboard, mouse, wheel and media keys through CH9329 / CH32V208 HID, with relative and absolute pointer modes, multi-key handling and modifier synchronization.
- **Target keyboard layouts** — Translate your physical keyboard into HID reports for 14 built-in target layouts (US, UK, German, Swiss, French, Belgian, Canadian French, Danish, Spanish, Finnish, Italian, Norwegian, Swedish, Japanese). Load your own layouts from JSON files.
- **Host Paste** — Paste clipboard text directly into the target through its configured keyboard layout, including dead-key combinations. Newlines become Enter and tabs become Tab; unmapped characters are skipped and reported.
- **Device management** — Detect the KVM generation and video/serial chips, read and write video-chip registers, monitor HDMI input status (resolution, refresh rate, pixel clock), and switch USB host/target mode.
- **Modern preview window** — Session status, Retry, device selector, mouse capture and mode toggles, Host Paste, audio panel, fullscreen, diagnostics panel and error banners, all in one unobtrusive toolbar.
- **Plug and play** — Unified hotplug detection with debouncing automatically reconnects video, audio and control after USB/HDMI unplug and replug.
- **13 interface languages** — English, 简体中文, 日本語, 한국어, Deutsch, Français, Español, Italiano, Português, Русский, Dansk, Svenska and Română. Switch at runtime from the toolbar or choose with `--language`; your choice is remembered.
- **Built-in diagnostics** — Command-line probes for USB devices, hardware registers, video capture, audio loopback and screenshots, with text or JSON output and optional log files for troubleshooting.

## Supported devices

| Device | Generation | Notes |
| --- | --- | --- |
| Mini-KVM | Gen1 | Video, audio, serial/HID control |
| KVM-GO | Gen3 | MS2130S video chip, CH32V208 serial/HID |
| V3 | Gen3 | Video, audio, serial/HID control |

## Supported platforms

| Platform | Video | Audio | Control | Preview UI | Packages |
| --- | --- | --- | --- | --- | --- |
| **macOS** | AVFoundation | CoreAudio | IOKit + POSIX serial/hidraw | Yes (egui / glow) | `.app` bundle, DMG (`arm64` / `x86_64`) |
| **Windows** | Media Foundation | WASAPI | Win32 HID / serial | Yes (egui / glow) | Portable `.exe`, Inno Setup installer (`x64`) |
| **Linux** | V4L2 | ALSA | hidraw / termios | Yes (egui / glow; X11 / Wayland) | `.deb`, `.rpm`, AppImage, Flatpak, Arch package (`x86_64`) |

All three platforms share the same feature set and code base. The macOS backend currently has the most complete real-device validation (KVM-GO Gen3); Windows and Linux builds are available for testing and feedback, and real-device coverage is being expanded. See the [platform notes](docs/platform-notes.md) for details.

## Download & install

Prebuilt packages are produced by GitHub Actions on every push and on release tags. You can download them from the Actions artifacts or the Releases page, or build them locally (see [Build from source](#build-from-source)).

> **Note:** Current macOS and Windows packages are unsigned internal-testing builds. On macOS, if Gatekeeper blocks the first launch, open **System Settings → Privacy & Security** and click **Open Anyway**. On Windows, SmartScreen may ask you to confirm running the installer.

### macOS

Open the DMG and drag **Openterface KVM Essential.app** into **Applications**. On the first launch with `--preview` or `--audio`, macOS asks for camera and microphone permission — click **Allow**.

If you previously declined permission, reset it and relaunch:

```sh
tccutil reset Camera studio.techxartisan.openterface.kvm-essential
tccutil reset Microphone studio.techxartisan.openterface.kvm-essential
open "/Applications/Openterface KVM Essential.app" --args --preview
```

Or grant access later in **System Settings → Privacy & Security → Camera / Microphone**.

The DMG is built locally with:

```sh
scripts/macos-bundle.sh release    # produces target/Openterface KVM Essential.app
scripts/macos-dmg.sh release       # produces dist/Openterface-KVM-Essential-<version>-macos-<arch>.dmg
```

### Windows

Run `Openterface-KVM-Essential-<version>-windows-x64-setup.exe` (installs per-user to `%LOCALAPPDATA%\Programs\Openterface KVM Essential`), or download the standalone `Openterface-KVM-Essential-<version>-windows-x64-portable.exe` and double-click it to open the preview window (no installation, no extraction, and no arguments required — the same as the installer shortcuts which pass `--preview`). The Windows package statically links the C runtime, so the Visual C++ Redistributable is not required. If the preview cannot start (for example no capture device is connected), a message box shows the error and the details are appended to `%APPDATA%\Openterface KVM Essential\crash.log`. Note that release builds are not code-signed yet, so Windows SmartScreen may ask for confirmation before the first launch. From a terminal, run the executable with `--preview` (for example `Openterface-KVM-Essential-<version>-windows-x64-portable.exe --preview`); CLI diagnostics such as `--probe` or `--help` must be started from a terminal with explicit arguments.

### Linux

Install the package for your distribution from `dist/linux/`:

- Debian / Ubuntu: `sudo apt install ./openterface-kvm-essential_<version>_amd64.deb`
- Fedora / RHEL: `sudo dnf install ./openterface-kvm-essential-<version>-1.x86_64.rpm`
- Arch Linux: `sudo pacman -U openterface-kvm-essential-<version>-1-x86_64.pkg.tar.zst`
- AppImage: `chmod +x Openterface-KVM-Essential-<version>-linux-x86_64.AppImage && ./Openterface-KVM-Essential-<version>-linux-x86_64.AppImage`
- Flatpak: `flatpak install --user ./Openterface-KVM-Essential-<version>-linux-x86_64.flatpak`, then launch it from the application menu or with `flatpak run com.openterface.kvm-essential --preview`. The bundle targets the Freedesktop `25.08` runtime, which Flatpak pulls from Flathub on first install, bundles a Chinese fallback font, and requests device access (`--device=all`) for USB/HID, video capture and serial ports. Host Paste inside Flatpak needs a clipboard tool such as `wl-clipboard`/`xclip` available in the sandbox; use the `.deb`, `.rpm` or AppImage package if you rely on it.

Packages install desktop entry, icon, metainfo and udev rules that grant non-root access to Openterface USB/HID/video/audio and serial devices. When using the AppImage or the Flatpak bundle, copy the bundled udev rules if device access is denied (the Flatpak sandbox cannot install udev rules on the host):

```sh
# Extract the AppImage, then:
sudo cp usr/lib/udev/rules.d/99-openterface-kvm-essential.rules /etc/udev/rules.d/
sudo udevadm control --reload-rules && sudo udevadm trigger
```

Make sure your user can access audio and video devices (on desktops with logind ACL this is usually automatic; for SSH or headless sessions add yourself to the groups and log in again):

```sh
sudo usermod -aG audio,video $USER
```

Host Paste requires `wl-paste`, `xclip` or `xsel` to read the clipboard on Linux. The preview window needs an X11 or Wayland session (in a headless environment you can test with `xvfb-run`).

## Quick start

Launch the preview window:

```sh
openterface-kvm-essential --preview
```

On macOS you can also launch the app bundle:

```sh
open "/Applications/Openterface KVM Essential.app" --args --preview --log /tmp/op_preview.log
```

Useful options (only valid with `--preview`):

- `--device <unique-id>` — choose a specific matched device or camera.
- `--keyboard-layout <id>` — target keyboard layout, e.g. `qwertz_de`.
- `--language auto|<code>` — interface language; `auto` follows the system language.
- `--log <path>` — append video, audio and input diagnostics to a log file.

### Preview window controls

| Control | Action |
| --- | --- |
| `F9` | Capture / release the mouse |
| `Esc` | Cancel an active Host Paste, or release mouse capture |
| `F10` / `F11` | Toggle fullscreen |
| Mouse / Capture buttons | Switch between absolute and relative pointer modes |
| Host Paste | Paste clipboard text into the target using the current keyboard layout |
| Keyboard icon | Switch target keyboard layout at runtime |
| Audio panel | Volume slider and Mute / Unmute |
| Diagnostics icon | Expand or collapse the live diagnostics bar (HDMI, chip/firmware, serial, video, audio, frame and input statistics) |
| USB Host/Target switch | Toggle the device's USB host/target role |

Errors and connection problems appear as banners at the top of the window; the session status and Retry button are always visible in the toolbar.

### Keyboard layouts

Built-in layouts (JSON files in `crates/input/assets/keyboards/`):

`qwerty_us` (default), `qwerty_uk`, `qwertz_de`, `qwertz_ch`, `azerty_fr`, `azerty_be`, `azerty_ch_fr`, `qwerty_dk`, `qwerty_es`, `qwerty_fi`, `qwerty_it`, `qwerty_no`, `qwerty_se`, `japanese`.

To add or override a layout, place `<id>.json` in the `keyboards/` folder of the configuration directory:

- macOS: `~/Library/Application Support/Openterface KVM Essential/keyboards/`
- Windows: `%APPDATA%\Openterface KVM Essential\keyboards/`

Same `id` overrides a built-in layout. Invalid or corrupted JSON files are skipped with a warning in `--log`. The selected layout is saved in the settings file and shown in the keyboard panel, diagnostics bar and paste overlay.

### Interface languages

13 languages are bundled: `en`, `zh`, `ja`, `ko`, `de`, `fr`, `es`, `it`, `pt`, `ru`, `da`, `sv`, `ro`.

Switch instantly from the toolbar globe menu (no restart required), or use `--language auto|<code>`. Priority: `--language` > saved setting > system language > `en`. System language is detected from `LC_ALL` / `LC_MESSAGES` / `LANG` / `LANGUAGE`, or the OS preferred-language API when those are not set.

## Command-line diagnostics

The same binary also provides non-GUI commands for setup verification and troubleshooting:

| Command | Purpose |
| --- | --- |
| `--probe [--all] [--json]` | Print version info, enumerate USB devices and list matched logical devices |
| `--hardware [--serial-path <dev>] [--json]` | Test real HID feature reports and serial communication, read chip registers, firmware and HDMI status |
| `--video [--device <id>] [--frames <n>] [--save-frame <path>] [--json] [--log <path>]` | Run video capture diagnostics and optionally save a frame |
| `--audio [--device <uid>] [--duration-ms <n>] [--volume <0-100>] [--mute] [--json] [--log <path>]` | Run audio loopback diagnostics |
| `--screenshot [--output <path>] [--format png\|jpg] [--quality <1-100>] [--region x,y,w,h] [--max-width <px>]` | Save a single video frame without opening a window |
| `--preview` | Open the interactive preview window |

Exit codes: `0` success, `2` invalid usage, `3` permission denied, `4` no signal / timeout, `5` device not found, `6` unsupported. Run `openterface-kvm-essential --help` for the full option list.

## Build from source

Requirements: Rust 1.100.1 (pinned by `rust-toolchain.toml`), a C compiler and libclang (used by bindgen). The C17 core library is vendored via the `third_party/Openterface_Core` submodule.

```sh
git submodule update --init --recursive
cargo build --workspace --all-targets
cargo test --workspace
cargo run -p openterface-kvm-essential-app -- --probe
cargo run -p openterface-kvm-essential-app -- --preview
```

Platform-specific build notes:

- **macOS**: `scripts/macos-bundle.sh debug|release` packages an ad-hoc signed `.app` with camera/microphone usage descriptions.
- **Windows**: install Rust, a C compiler (MSYS2 gcc or MSVC) and libclang. With Git Bash + MSYS2, set `LIBCLANG_PATH` to the LLVM `bin` directory before building.
- **Linux**: install X11/Wayland development libraries (and OpenGL) for the preview UI. Build and packaging scripts live in `scripts/linux-package.sh`, `scripts/flatpak-package.sh` and `packaging/`; `packaging/docker/build-in-docker.sh` reproduces the CI packaging environment in Docker.

Developer tooling:

- **Performance suite** — `cargo run --release -p openterface-kvm-essential-perf` runs allocation- and microsecond-budgeted benchmarks for protocol parsing, input mapping, video conversion, audio processing and frame-slot handoff. See [Performance Tests](docs/Performance_Tests.md).
- **Formatting & lints** — `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings`.

## Documentation

- [Project plan](docs/Openterface-KVM-Essential_Plan.md)
- [Platform notes and real-device test log](docs/platform-notes.md)
- [Keyboard layout plan](docs/Keyboard_Layout_Plan.md)
- [UI multi-language plan](docs/UI_MultiLanguage_Plan.md)
- [Windows support plan](docs/Windows_Support_Plan.md)
- [Performance tests and budgets](docs/Performance_Tests.md)
- [Firmware verification MCP service](docs/MCP_Firmware_Verify.md)

## License

This project is licensed under **AGPL-3.0** (GNU Affero General Public License v3.0).

- Free to use, modify, and distribute
- Source code must be made available to recipients
- Modifications must be released under AGPL-3.0
- No warranty provided

**For full license details**, see the [LICENSE](LICENSE) file in this repository.
