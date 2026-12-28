//! `openterface-kvm-essential` binary entry point.
//!
//! Phase 0 exposes diagnostic subcommands only:
//! - `--probe [--json] [--all]`: Core version + USB enumeration + generation matching
//! - `--hardware [--json] [--serial-path <dev>]`: real HID/serial backend test (macOS/Windows)
//! - `--video [--json] [--device <uid>] [--frames <n>] [--timeout-ms <n>]
//!   [--save-frame <path>] [--save-frame-index <n>]`: AVFoundation capture diagnostics (macOS)
//! - `--audio [--json] [--device <uid>] [--duration-ms <n>] [--volume <0-100>]
//!   [--mute] [--log <path>]`: CoreAudio loopback diagnostics (macOS)
//! - `--version`, `--help`
//!
//! The egui preview window (`--preview`) is added on top of the same video backend.

mod audio;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod clipboard;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod firmware;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod hardware;
mod i18n;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod kvm_host;
#[cfg(target_os = "linux")]
mod linux_audio;
#[cfg(target_os = "linux")]
mod linux_video;
#[cfg(target_os = "macos")]
mod macos_audio;
#[cfg(target_os = "macos")]
mod macos_video;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod preview;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod preview_fonts;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod preview_input;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod preview_session;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod preview_settings;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod preview_theme;
mod probe;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod screenshot_mode;
mod snapshots;
mod video;
#[cfg(target_os = "windows")]
mod windows_audio;
#[cfg(target_os = "windows")]
mod windows_video;

use std::path::Path;
use std::process::ExitCode;

use openterface_kvm_essential_core::{core_native_version, core_version, core_version_string};
use openterface_kvm_essential_input::LayoutCatalog;
use openterface_kvm_essential_platform::{
    enumerate_cameras, enumerate_hid_interfaces, enumerate_serial_ports, enumerate_usb,
};
use openterface_kvm_essential_video::{SnapshotFormat, SnapshotRegion};

use crate::i18n::LanguagePreference;
use crate::probe::{build_report, render_json, render_text};

const HELP: &str = "\
openterface-kvm-essential - minimal cross-platform KVM host (Openterface-KVM-Essential)

USAGE:
    openterface-kvm-essential --probe [--json] [--all]
    openterface-kvm-essential --hardware [--json] [--serial-path <device>]
    openterface-kvm-essential --video [--json] [--device <unique-id>] [--frames <n>]
                        [--timeout-ms <n>] [--save-frame <path>]
                        [--save-frame-index <n>] [--log <path>]
    openterface-kvm-essential --audio [--json] [--device <input-uid>] [--duration-ms <n>]
                        [--volume <0-100>] [--mute] [--log <path>]
    openterface-kvm-essential --screenshot [--json] [--device <unique-id>]
                        [--output <path>] [--format <png|jpg>]
                        [--quality <1-100>] [--region <x,y,w,h>]
                        [--max-width <px>] [--timeout-ms <n>] [--log <path>]
    openterface-kvm-essential --preview [--device <unique-id>] [--log <path>]
                        [--language <auto|code>] [--keyboard-layout <id>]
    openterface-kvm-essential --version
    openterface-kvm-essential --help

OPTIONS:
    --probe            Print Core version, enumerate USB devices and identify
                       supported Openterface generations
    --hardware         Run real HID feature-report and serial tests against an
                       attached device (macOS/Windows Phase 1 backends)
    --video            Capture video frames through AVFoundation (macOS) or
                       Media Foundation (Windows), negotiate the best format
                       and report FPS and frame-wait statistics
    --audio            Loop target audio from the matched Openterface USB audio
                       input to the system default output and report loopback
                       statistics (CoreAudio on macOS, WASAPI on Windows)
    --screenshot       Capture one video frame without opening a window and
                       save it as PNG or JPEG. Default output is
                       <Pictures>/Openterface KVM Essential/openterface_kvm_essential_<YYYYMMDD-HHMMSS-mmm>.png
                       (or the configured screenshot_dir). Exit codes follow
                       --video: 0 success, 2 usage, 3 permission, 4 no signal /
                       timeout, 5 device not found, 6 unsupported
    --output           Explicit output file path for --screenshot (overwritten
                       atomically). A .jpg/.jpeg extension selects JPEG unless
                       --format is given
    --format           Screenshot image format for --screenshot: png or jpg
                       (default: png, or inferred from the --output extension)
    --quality          JPEG quality for --screenshot: 1-100 (default: 85)
    --region           Crop region for --screenshot in video pixels:
                       x,y,width,height (default: the full frame)
    --max-width        Scale the --screenshot output down to at most this
                       width in pixels (preserves aspect ratio, never upscales)
    --preview          Open the egui preview window streaming the captured video
                       (AVFoundation on macOS, Media Foundation on Windows) with a toolbar (session state,
                       Retry, device selector, CH9329 baudrate selector, USB host/target switch, mouse
                       capture, relative/absolute pointer, Host Paste, volume/mute,
                       fullscreen, firmware flash tool), status bar
                       (HDMI/resolution, chip, firmware, serial/video/audio state),
                       error banners, and live hotplug/reconnect handling. The
                       firmware flash tool opens one window with two pages: WCH
                       control chip (CH32 USB ISP scan/connect/flash/verify/reset)
                       and MS video chip (MS2109/MS2109S EEPROM and MS2130S SPI
                       Flash firmware update, backup and write). Keyboard: F9
                       captures/releases the mouse, Esc cancels Host Paste /
                       releases capture, F10/F11 toggles fullscreen. Device
                       selection lists matched Openterface devices and AVFoundation
                       cameras on macOS; the full Windows port-chain / multi-user
                       unique pairing is not implemented yet (see README)
    --language         Interface language for --preview: 'auto' follows the
                       system language, or one of the supported language codes
                       (en, zh, ja, ko, de, fr, es, it, pt, ru, da, sv, ro).
                       Overrides the saved preference; 'auto' keeps following
                       the system language (default: saved preference, then
                       system language, then en). Runtime switching is also
                       available from the toolbar language button
    --keyboard-layout  Target keyboard layout for --preview: one of the
                       built-in layout ids (azerty_be, azerty_ch_fr, azerty_fr,
                       japanese, qwerty_dk, qwerty_es, qwerty_fi, qwerty_it,
                       qwerty_no, qwerty_se, qwerty_uk, qwerty_us, qwertz_ch,
                       qwertz_de) or a user layout from
                       <config>/keyboards/<id>.json. Overrides the saved
                       preference (default: saved preference, then qwerty_us).
                       Runtime switching is also available from the toolbar
                       keyboard layout button
    --device           Video device unique id / camera path for
                       --video/--preview/--screenshot, or audio input unique id
                       for --audio (default: the matched Openterface device;
                       audio never falls back to the default microphone)
    --frames           Number of frames to measure with --video (default: 30)
    --timeout-ms       Overall capture deadline for --video/--screenshot in
                       milliseconds (default: 5000)
    --duration-ms      How long --audio runs the loopback before reporting
                       (default: 1500)
    --volume           Output volume percentage for --audio (0-100, default: 80)
    --mute             Start --audio muted (output stays silent)
    --save-frame       Write one captured frame as a binary PPM (P6) image
    --save-frame-index Zero-based captured frame saved by --save-frame (default: 0)
    --log              Append video/audio/input diagnostics to this file: native
                       shim exceptions/session events and pushed-frame counters,
                       the --video/--audio report, and one status line per second
                       from --preview (video + audio + input packets/counters)
    --serial-path      Override the serial port used by --hardware
                       (default: first /dev/cu.usbmodem* on macOS, first
                       /dev/ttyUSB*/ttyACM* on Linux, or COM on Windows)
    --json             JSON output (with --probe, --hardware, --video,
                       --screenshot or --audio)
    --all              Include unrelated USB devices in --probe output
    -V, --version      Print app and Core versions
    -h, --help         Print this help";

const EXIT_USAGE: u8 = 2;

/// True when the process owns the only console attached to it: this is how a
/// console-subsystem binary looks when launched by double-clicking it in
/// Explorer or from the Run dialog. When started from cmd/PowerShell the shell
/// process shares the console, so CLI output stays visible.
#[cfg(target_os = "windows")]
fn console_is_isolated() -> bool {
    use windows::Win32::System::Console::{GetConsoleProcessList, GetConsoleWindow};
    unsafe {
        let hwnd = GetConsoleWindow();
        if hwnd.0.is_null() {
            return false;
        }
        let mut processes = [0u32; 2];
        GetConsoleProcessList(&mut processes) == 1
    }
}

/// Set once the console has been hidden and detached for a GUI launch, so
/// later startup errors or panics can be surfaced with a message box instead
/// of disappearing together with the hidden console.
#[cfg(target_os = "windows")]
static CONSOLE_HIDDEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Hide the console window created for a double-clicked console-subsystem
/// binary when opening the GUI preview. If the console is shared with a
/// parent shell (started from cmd/PowerShell) it is left untouched so CLI
/// output stays visible.
#[cfg(target_os = "windows")]
fn hide_own_console_for_gui() {
    use windows::Win32::System::Console::{FreeConsole, GetConsoleWindow};
    use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
    if !console_is_isolated() {
        return;
    }
    unsafe {
        let hwnd = GetConsoleWindow();
        let _ = ShowWindow(hwnd, SW_HIDE);
        let _ = FreeConsole();
    }
    CONSOLE_HIDDEN.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Path of the crash/startup-error log written by the Windows GUI build.
#[cfg(target_os = "windows")]
fn crash_log_path() -> Option<std::path::PathBuf> {
    crate::preview_settings::PreviewSettings::config_dir().map(|dir| dir.join("crash.log"))
}

#[cfg(target_os = "windows")]
fn write_crash_log(message: &str) {
    use std::io::Write;
    let Some(path) = crash_log_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(file, "[{timestamp}] {message}");
    }
}

#[cfg(target_os = "windows")]
fn show_error_dialog(message: &str) {
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND,
    };
    let text: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
    let caption: Vec<u16> = "Openterface KVM Essential"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(caption.as_ptr()),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

/// Report a fatal GUI startup error: always append it to the crash log, and
/// show a blocking message box when the console is hidden (nothing would be
/// visible otherwise).
#[cfg(target_os = "windows")]
fn report_gui_failure(message: &str) {
    write_crash_log(message);
    if CONSOLE_HIDDEN.load(std::sync::atomic::Ordering::Relaxed) {
        let mut text = message.to_string();
        if let Some(path) = crash_log_path() {
            text.push_str(&format!("\n\nCrash log: {}", path.display()));
        }
        show_error_dialog(&text);
    }
}

#[cfg(not(target_os = "windows"))]
fn report_gui_failure(_message: &str) {}

/// Turn panics in the Windows GUI build into a visible message box plus a
/// crash log entry; without this a double-clicked preview exits silently
/// because its console is already hidden.
#[cfg(target_os = "windows")]
fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        let payload = info
            .payload()
            .downcast_ref::<&str>()
            .map(|text| (*text).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown panic".to_string());
        let location = info
            .location()
            .map(|location| {
                format!(
                    "{}:{}:{}",
                    location.file(),
                    location.line(),
                    location.column()
                )
            })
            .unwrap_or_else(|| "unknown location".to_string());
        let message = format!("Panic at {location}: {payload}");
        if std::thread::current().name() == Some("main") {
            report_gui_failure(&message);
        } else {
            write_crash_log(&message);
        }
    }));
}
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
const EXIT_VIDEO_UNSUPPORTED: u8 = 6;

fn parse_u32_arg(flag: &str, value: Option<&String>) -> Result<u32, ()> {
    let Some(value) = value else {
        eprintln!("{flag} requires a number");
        return Err(());
    };
    match value.parse::<u32>() {
        Ok(parsed) => Ok(parsed),
        Err(_) => {
            eprintln!("{flag} expects a non-negative integer, got '{value}'");
            Err(())
        }
    }
}

fn parse_u64_arg(flag: &str, value: Option<&String>) -> Result<u64, ()> {
    let Some(value) = value else {
        eprintln!("{flag} requires a number");
        return Err(());
    };
    match value.parse::<u64>() {
        Ok(parsed) => Ok(parsed),
        Err(_) => {
            eprintln!("{flag} expects a non-negative integer, got '{value}'");
            Err(())
        }
    }
}

/// Layout catalog available to the CLI: built-in layouts plus user layouts in
/// `<config>/keyboards/*.json` (same-id files override built-in layouts).
fn available_layout_catalog() -> LayoutCatalog {
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "linux", target_os = "windows")),
        allow(unused_mut)
    )]
    let mut catalog = LayoutCatalog::builtin();
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        if let Some(dir) = preview_settings::PreviewSettings::keyboards_dir() {
            catalog.load_from_dir(&dir);
        }
    }
    catalog
}

fn layout_ids(catalog: &LayoutCatalog) -> String {
    catalog.ids().collect::<Vec<_>>().join(", ")
}

fn main() -> ExitCode {
    #[cfg(target_os = "windows")]
    install_panic_hook();
    #[allow(unused_mut)]
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(target_os = "windows")]
    if args.is_empty() && console_is_isolated() {
        // Double-clicking the portable exe gives the console-subsystem binary
        // a private console and no arguments; launch the preview GUI instead
        // of printing help and closing the window immediately.
        args.push("--preview".to_string());
    }
    if args.is_empty() {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }

    let mut probe_mode = false;
    #[allow(unused_mut)]
    let mut hardware_mode = false;
    let mut video_mode = false;
    let mut audio_mode = false;
    let mut preview_mode = false;
    let mut screenshot_mode = false;
    let mut json = false;
    let mut all = false;
    let mut serial_path: Option<String> = None;
    let mut device: Option<String> = None;
    let mut frames: u32 = 30;
    let mut timeout_ms: u64 = 5_000;
    let mut save_frame: Option<String> = None;
    let mut save_frame_index: u32 = 0;
    let mut output: Option<String> = None;
    let mut format: Option<SnapshotFormat> = None;
    let mut quality: u32 = 85;
    let mut region: Option<SnapshotRegion> = None;
    let mut max_width: Option<u32> = None;
    let mut duration_ms: u64 = 1_500;
    let mut volume: u32 = 80;
    let mut mute = false;
    let mut log_path: Option<String> = None;
    let mut language: Option<LanguagePreference> = None;
    let mut keyboard_layout: Option<String> = None;

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--probe" => probe_mode = true,
            "--hardware" => hardware_mode = true,
            "--video" => video_mode = true,
            "--audio" => audio_mode = true,
            "--preview" => preview_mode = true,
            "--screenshot" => screenshot_mode = true,
            "--mute" => mute = true,
            "--json" => json = true,
            "--all" => all = true,
            "--serial-path" => match iter.next() {
                Some(value) => serial_path = Some(value.clone()),
                None => {
                    eprintln!("--serial-path requires a device path");
                    return ExitCode::from(EXIT_USAGE);
                }
            },
            "--device" => match iter.next() {
                Some(value) => device = Some(value.clone()),
                None => {
                    eprintln!("--device requires a device unique id");
                    return ExitCode::from(EXIT_USAGE);
                }
            },
            "--frames" => match parse_u32_arg("--frames", iter.next()) {
                Ok(value) if value > 0 => frames = value,
                Ok(_) => {
                    eprintln!("--frames must be at least 1");
                    return ExitCode::from(EXIT_USAGE);
                }
                Err(()) => return ExitCode::from(EXIT_USAGE),
            },
            "--timeout-ms" => match parse_u64_arg("--timeout-ms", iter.next()) {
                Ok(value) if value > 0 => timeout_ms = value,
                Ok(_) => {
                    eprintln!("--timeout-ms must be at least 1");
                    return ExitCode::from(EXIT_USAGE);
                }
                Err(()) => return ExitCode::from(EXIT_USAGE),
            },
            "--save-frame" => match iter.next() {
                Some(value) => save_frame = Some(value.clone()),
                None => {
                    eprintln!("--save-frame requires an output path");
                    return ExitCode::from(EXIT_USAGE);
                }
            },
            "--save-frame-index" => match parse_u32_arg("--save-frame-index", iter.next()) {
                Ok(value) => save_frame_index = value,
                Err(()) => return ExitCode::from(EXIT_USAGE),
            },
            "--output" => match iter.next() {
                Some(value) if !value.trim().is_empty() => output = Some(value.clone()),
                Some(_) => {
                    eprintln!("--output requires a non-empty file path");
                    return ExitCode::from(EXIT_USAGE);
                }
                None => {
                    eprintln!("--output requires a file path");
                    return ExitCode::from(EXIT_USAGE);
                }
            },
            "--format" => match iter.next() {
                Some(value) => match SnapshotFormat::parse(value) {
                    Some(parsed) => format = Some(parsed),
                    None => {
                        eprintln!("--format expects png or jpg (got '{value}')");
                        return ExitCode::from(EXIT_USAGE);
                    }
                },
                None => {
                    eprintln!("--format requires a value (png or jpg)");
                    return ExitCode::from(EXIT_USAGE);
                }
            },
            "--quality" => match parse_u32_arg("--quality", iter.next()) {
                Ok(value) if (1..=100).contains(&value) => quality = value,
                Ok(_) => {
                    eprintln!("--quality must be between 1 and 100");
                    return ExitCode::from(EXIT_USAGE);
                }
                Err(()) => return ExitCode::from(EXIT_USAGE),
            },
            "--region" => match iter.next() {
                Some(value) => match crate::snapshots::parse_region(value) {
                    Ok(parsed) => region = Some(parsed),
                    Err(error) => {
                        eprintln!("--region: {error}");
                        return ExitCode::from(EXIT_USAGE);
                    }
                },
                None => {
                    eprintln!("--region requires x,y,width,height");
                    return ExitCode::from(EXIT_USAGE);
                }
            },
            "--max-width" => match parse_u32_arg("--max-width", iter.next()) {
                Ok(value)
                    if (1..=openterface_kvm_essential_video::MAX_SNAPSHOT_MAX_WIDTH)
                        .contains(&value) =>
                {
                    max_width = Some(value)
                }
                Ok(value) => {
                    eprintln!(
                        "--max-width must be between 1 and {} (got {value})",
                        openterface_kvm_essential_video::MAX_SNAPSHOT_MAX_WIDTH
                    );
                    return ExitCode::from(EXIT_USAGE);
                }
                Err(()) => return ExitCode::from(EXIT_USAGE),
            },
            "--duration-ms" => match parse_u64_arg("--duration-ms", iter.next()) {
                Ok(value) if value > 0 => duration_ms = value,
                Ok(_) => {
                    eprintln!("--duration-ms must be at least 1");
                    return ExitCode::from(EXIT_USAGE);
                }
                Err(()) => return ExitCode::from(EXIT_USAGE),
            },
            "--volume" => match parse_u32_arg("--volume", iter.next()) {
                Ok(value) if value <= 100 => volume = value,
                Ok(_) => {
                    eprintln!("--volume must be between 0 and 100");
                    return ExitCode::from(EXIT_USAGE);
                }
                Err(()) => return ExitCode::from(EXIT_USAGE),
            },
            "--log" => match iter.next() {
                Some(value) => log_path = Some(value.clone()),
                None => {
                    eprintln!("--log requires a file path");
                    return ExitCode::from(EXIT_USAGE);
                }
            },
            "--language" => match iter.next() {
                Some(value) => match LanguagePreference::parse(value) {
                    Some(preference) => language = Some(preference),
                    None => {
                        eprintln!(
                            "--language expects one of: {} (got '{value}')",
                            LanguagePreference::supported_codes()
                        );
                        return ExitCode::from(EXIT_USAGE);
                    }
                },
                None => {
                    eprintln!(
                        "--language requires a value (one of: {})",
                        LanguagePreference::supported_codes()
                    );
                    return ExitCode::from(EXIT_USAGE);
                }
            },
            "--keyboard-layout" => match iter.next() {
                Some(value) => {
                    let catalog = available_layout_catalog();
                    let trimmed = value.trim();
                    if trimmed.is_empty() {
                        eprintln!(
                            "--keyboard-layout requires a layout id (one of: {})",
                            layout_ids(&catalog)
                        );
                        return ExitCode::from(EXIT_USAGE);
                    }
                    if catalog.contains(trimmed) {
                        keyboard_layout = Some(trimmed.to_string());
                    } else {
                        eprintln!(
                            "--keyboard-layout expects one of: {} (got '{value}')",
                            layout_ids(&catalog)
                        );
                        return ExitCode::from(EXIT_USAGE);
                    }
                }
                None => {
                    let catalog = available_layout_catalog();
                    eprintln!(
                        "--keyboard-layout requires a layout id (one of: {})",
                        layout_ids(&catalog)
                    );
                    return ExitCode::from(EXIT_USAGE);
                }
            },
            "-h" | "--help" => {
                println!("{HELP}");
                return ExitCode::SUCCESS;
            }
            "-V" | "--version" => {
                print_version();
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("unknown argument: {other}\n\n{HELP}");
                return ExitCode::from(EXIT_USAGE);
            }
        }
    }

    let modes = [
        probe_mode,
        hardware_mode,
        video_mode,
        preview_mode,
        audio_mode,
        screenshot_mode,
    ];
    if modes.iter().filter(|selected| **selected).count() > 1 {
        eprintln!(
            "--probe, --hardware, --video, --preview, --audio and --screenshot are mutually exclusive"
        );
        return ExitCode::from(EXIT_USAGE);
    }

    if !probe_mode
        && !hardware_mode
        && !video_mode
        && !preview_mode
        && !audio_mode
        && !screenshot_mode
    {
        eprintln!(
            "no command given; try --probe, --hardware, --video, --audio, --preview, --screenshot or --help"
        );
        return ExitCode::from(EXIT_USAGE);
    }

    if !preview_mode && language.is_some() {
        eprintln!("--language only applies to --preview");
        return ExitCode::from(EXIT_USAGE);
    }

    if !preview_mode && keyboard_layout.is_some() {
        eprintln!("--keyboard-layout only applies to --preview");
        return ExitCode::from(EXIT_USAGE);
    }

    let audio_option_used = duration_ms != 1_500 || volume != 80 || mute;
    let screenshot_option_used = output.is_some()
        || format.is_some()
        || quality != 85
        || region.is_some()
        || max_width.is_some();
    let video_option_used = device.is_some()
        || frames != 30
        || timeout_ms != 5_000
        || save_frame.is_some()
        || save_frame_index != 0
        || log_path.is_some()
        || audio_option_used
        || screenshot_option_used;
    let audio_only_used = audio_option_used;

    if probe_mode {
        if serial_path.is_some() {
            eprintln!("--serial-path only applies to --hardware");
            return ExitCode::from(EXIT_USAGE);
        }
        if video_option_used {
            eprintln!(
                "--device/--frames/--timeout-ms/--save-frame/--duration-ms/--volume/--mute/--log/--output/--format/--quality/--region/--max-width only apply to --video, --preview, --audio or --screenshot"
            );
            return ExitCode::from(EXIT_USAGE);
        }
        let usb = enumerate_usb();
        let hid = enumerate_hid_interfaces();
        let cameras = enumerate_cameras();
        let serial_ports = enumerate_serial_ports();
        let report = build_report(usb, &hid, &cameras, &serial_ports, all);
        if json {
            println!("{}", render_json(&report));
        } else {
            print!("{}", render_text(&report));
        }
        return ExitCode::SUCCESS;
    }

    if hardware_mode {
        if video_option_used {
            eprintln!(
                "--device/--frames/--timeout-ms/--save-frame/--duration-ms/--volume/--mute/--log/--output/--format/--quality/--region/--max-width only apply to --video, --preview, --audio or --screenshot"
            );
            return ExitCode::from(EXIT_USAGE);
        }
        return run_hardware(hardware_mode, serial_path, json);
    }

    if video_mode {
        if serial_path.is_some() {
            eprintln!("--serial-path only applies to --hardware");
            return ExitCode::from(EXIT_USAGE);
        }
        if audio_only_used {
            eprintln!("--duration-ms/--volume/--mute only apply to --audio");
            return ExitCode::from(EXIT_USAGE);
        }
        if screenshot_option_used {
            eprintln!(
                "--output/--format/--quality/--region/--max-width only apply to --screenshot"
            );
            return ExitCode::from(EXIT_USAGE);
        }
        if let Some(path) = log_path.as_deref() {
            video::set_diagnostic_log_path(Some(Path::new(path)));
        }
        let options = video::VideoOptions {
            device,
            frames,
            timeout_ms,
            save_frame,
            save_frame_index,
        };
        let outcome = video::run(&options);
        let rendered = if json {
            video::render_json(&outcome.report)
        } else {
            video::render_text(&outcome.report)
        };
        if let Some(path) = log_path.as_deref() {
            if let Err(error) = video::append_log(Path::new(path), &rendered) {
                eprintln!("warning: {error}");
            }
        }
        if json {
            println!("{rendered}");
        } else {
            print!("{rendered}");
        }
        return ExitCode::from(outcome.exit_code);
    }

    if screenshot_mode {
        if serial_path.is_some() {
            eprintln!("--serial-path only applies to --hardware");
            return ExitCode::from(EXIT_USAGE);
        }
        if frames != 30 || save_frame.is_some() || save_frame_index != 0 {
            eprintln!("--frames/--save-frame/--save-frame-index only apply to --video");
            return ExitCode::from(EXIT_USAGE);
        }
        if audio_only_used {
            eprintln!("--duration-ms/--volume/--mute only apply to --audio");
            return ExitCode::from(EXIT_USAGE);
        }
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        {
            if let Some(path) = log_path.as_deref() {
                video::set_diagnostic_log_path(Some(Path::new(path)));
            }
            let options = screenshot_mode::ScreenshotOptions {
                device,
                timeout_ms,
                output,
                format,
                quality: quality as u8,
                region,
                max_width,
            };
            let outcome = screenshot_mode::run(&options);
            let rendered = if json {
                screenshot_mode::render_json(&outcome.report)
            } else {
                screenshot_mode::render_text(&outcome.report)
            };
            if let Some(path) = log_path.as_deref() {
                if let Err(error) = video::append_log(Path::new(path), &rendered) {
                    eprintln!("warning: {error}");
                }
            }
            if json {
                println!("{rendered}");
            } else {
                print!("{rendered}");
            }
            return ExitCode::from(outcome.exit_code);
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            let _ = (
                device, timeout_ms, output, format, quality, region, max_width, log_path, json,
            );
            eprintln!("--screenshot is only implemented on macOS, Linux and Windows in this phase");
            return ExitCode::from(video::EXIT_UNSUPPORTED);
        }
    }

    if audio_mode {
        if serial_path.is_some() {
            eprintln!("--serial-path only applies to --hardware");
            return ExitCode::from(EXIT_USAGE);
        }
        if frames != 30 || timeout_ms != 5_000 || save_frame.is_some() || save_frame_index != 0 {
            eprintln!("--frames/--timeout-ms/--save-frame only apply to --video");
            return ExitCode::from(EXIT_USAGE);
        }
        if screenshot_option_used {
            eprintln!(
                "--output/--format/--quality/--region/--max-width only apply to --screenshot"
            );
            return ExitCode::from(EXIT_USAGE);
        }
        if let Some(path) = log_path.as_deref() {
            audio::set_diagnostic_log_path(Some(Path::new(path)));
        }
        let options = audio::AudioOptions {
            device,
            duration_ms,
            volume: volume as u8,
            muted: mute,
        };
        let outcome = audio::run(&options);
        let rendered = if json {
            audio::render_json(&outcome.report)
        } else {
            audio::render_text(&outcome.report)
        };
        if let Some(path) = log_path.as_deref() {
            if let Err(error) = audio::append_log(Path::new(path), &rendered) {
                eprintln!("warning: {error}");
            }
        }
        if json {
            println!("{rendered}");
        } else {
            print!("{rendered}");
        }
        return ExitCode::from(outcome.exit_code);
    }

    // --preview
    if serial_path.is_some() {
        eprintln!("--serial-path only applies to --hardware");
        return ExitCode::from(EXIT_USAGE);
    }
    if json {
        eprintln!("--json is not supported with --preview");
        return ExitCode::from(EXIT_USAGE);
    }
    if frames != 30 || timeout_ms != 5_000 || save_frame.is_some() || save_frame_index != 0 {
        eprintln!("--frames/--timeout-ms/--save-frame only apply to --video");
        return ExitCode::from(EXIT_USAGE);
    }
    if screenshot_option_used {
        eprintln!("--output/--format/--quality/--region/--max-width only apply to --screenshot");
        return ExitCode::from(EXIT_USAGE);
    }
    if audio_only_used {
        eprintln!("--duration-ms/--volume/--mute only apply to --audio");
        return ExitCode::from(EXIT_USAGE);
    }
    #[cfg(target_os = "windows")]
    hide_own_console_for_gui();
    if let Some(path) = log_path.as_deref() {
        video::set_diagnostic_log_path(Some(Path::new(path)));
        audio::set_diagnostic_log_path(Some(Path::new(path)));
    }
    match video::prepare_preview(device.as_deref()) {
        Ok(prepared) => run_preview(prepared, log_path.as_deref(), language, keyboard_layout),
        Err(error) => {
            eprintln!("preview unavailable: {}", error.message);
            if let Some(path) = log_path.as_deref() {
                let _ = video::append_log(
                    Path::new(path),
                    &format!(
                        "preview unavailable (exit {}): {}",
                        error.exit_code, error.message
                    ),
                );
            }
            report_gui_failure(&format!(
                "Openterface KVM Essential could not start the preview.\n\n{}",
                error.message
            ));
            ExitCode::from(error.exit_code)
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn run_hardware(hardware_mode: bool, serial_path: Option<String>, json: bool) -> ExitCode {
    let _ = hardware_mode;
    let options = hardware::HardwareOptions { serial_path };
    let report = hardware::run(&options);
    if json {
        println!("{}", hardware::render_json(&report));
    } else {
        print!("{}", hardware::render_text(&report));
    }
    if report.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn run_hardware(_hardware_mode: bool, _serial_path: Option<String>, _json: bool) -> ExitCode {
    eprintln!("--hardware is only implemented on macOS, Linux and Windows");
    ExitCode::from(EXIT_USAGE)
}

fn run_preview(
    prepared: video::PreviewSource,
    log_path: Option<&str>,
    language: Option<LanguagePreference>,
    keyboard_layout: Option<String>,
) -> ExitCode {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        match preview::run(prepared, log_path.map(Path::new), language, keyboard_layout) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("preview failed: {error}");
                report_gui_failure(&format!(
                    "Openterface KVM Essential preview failed.\n\n{error}"
                ));
                ExitCode::from(1)
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (prepared, log_path, language, keyboard_layout);
        eprintln!("--preview is only implemented on macOS, Linux and Windows in this phase");
        ExitCode::from(EXIT_VIDEO_UNSUPPORTED)
    }
}

fn print_version() {
    println!("openterface-kvm-essential {}", env!("CARGO_PKG_VERSION"));
    println!("Openterface_Core {}", core_version());
    println!("Openterface_Core native {}", core_native_version());
    let version_string = core_version_string();
    if !version_string.is_empty() {
        println!("Openterface_Core version string {version_string}");
    }
}
