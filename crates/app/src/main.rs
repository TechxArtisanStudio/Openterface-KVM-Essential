//! `openterface` binary entry point.
//!
//! Phase 0 exposes diagnostic subcommands only:
//! - `--probe [--json] [--all]`: Core version + USB enumeration + generation matching
//! - `--hardware [--json] [--serial-path <dev>]`: real HID/serial backend test (macOS)
//! - `--version`, `--help`
//!
//! The egui UI is added in Phase 3+.

#[cfg(target_os = "macos")]
mod hardware;
mod probe;

use std::process::ExitCode;

use openterface_core::{core_native_version, core_version, core_version_string};
use openterface_platform::{
    enumerate_cameras, enumerate_hid_interfaces, enumerate_serial_ports, enumerate_usb,
};

use crate::probe::{build_report, render_json, render_text};

const HELP: &str = "\
openterface - minimal cross-platform KVM host (Openterface_Rust)

USAGE:
    openterface --probe [--json] [--all]
    openterface --hardware [--json] [--serial-path <device>]
    openterface --version
    openterface --help

OPTIONS:
    --probe          Print Core version, enumerate USB devices and identify
                     supported Openterface generations
    --hardware       Run real HID feature-report and serial tests against an
                     attached device (macOS Phase 1 backend)
    --serial-path    Override the serial callout device used by --hardware
                     (default: first /dev/cu.usbmodem*)
    --json           JSON output (with --probe or --hardware)
    --all            Include unrelated USB devices in --probe output
    -V, --version    Print app and Core versions
    -h, --help       Print this help";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }

    let mut probe_mode = false;
    #[allow(unused_mut)]
    let mut hardware_mode = false;
    let mut json = false;
    let mut all = false;
    let mut serial_path: Option<String> = None;

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--probe" => probe_mode = true,
            "--hardware" => hardware_mode = true,
            "--json" => json = true,
            "--all" => all = true,
            "--serial-path" => match iter.next() {
                Some(value) => serial_path = Some(value.clone()),
                None => {
                    eprintln!("--serial-path requires a device path");
                    return ExitCode::from(2);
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
                return ExitCode::from(2);
            }
        }
    }

    if probe_mode && hardware_mode {
        eprintln!("--probe and --hardware are mutually exclusive");
        return ExitCode::from(2);
    }

    if !probe_mode && !hardware_mode {
        eprintln!("no command given; try --probe, --hardware or --help");
        return ExitCode::from(2);
    }

    if probe_mode {
        if serial_path.is_some() {
            eprintln!("--serial-path only applies to --hardware");
            return ExitCode::from(2);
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

    #[cfg(target_os = "macos")]
    {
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
    #[cfg(not(target_os = "macos"))]
    {
        let _ = serial_path;
        eprintln!("--hardware is only implemented on macOS in Phase 0");
        ExitCode::from(2)
    }
}

fn print_version() {
    println!("openterface {}", env!("CARGO_PKG_VERSION"));
    println!("Openterface_Core {}", core_version());
    println!("Openterface_Core native {}", core_native_version());
    let version_string = core_version_string();
    if !version_string.is_empty() {
        println!("Openterface_Core version string {version_string}");
    }
}
