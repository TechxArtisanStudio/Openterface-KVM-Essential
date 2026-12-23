//! Real-device keyboard layout verification over a connected KVM-GO.
//!
//! This debug-only example drives the full Host-Paste path end to end:
//!
//! 1. match the connected KVM-GO via `openterface-kvm-essential-platform`;
//! 2. open its CH32V208 serial session (`kvm::serial::SerialSession`);
//! 3. for each built-in layout, switch the remote target's input source with
//!    `gsettings set org.gnome.desktop.input-sources sources`, start a GTK
//!    capture window on the target (`capture.py`), inject the layout's full
//!    character set through the real HID reports and compare the text the
//!    target actually produced with the expected text.
//!
//! Requirements on the target (passed via `--host`):
//! - `capture.py` in `--remote-dir` (see `hw_keyboard_layout_capture.py`);
//! - an active GNOME session for the logged-in user (gsettings + Wayland);
//! - `python3-gobject` + GTK 3, `xkeyboard-config` layouts and
//!   `libxkbcommon.so.0`;
//! - `sshpass` on the host and `TARGET_PASS` (or `--password`) for ssh auth.
//!
//! Usage:
//! ```text
//! TARGET_PASS=<password> cargo run -p openterface-kvm-essential-app \
//!     --example hw_keyboard_layout -- --host user@target-host
//! ```
//! Optional flags: `--remote-dir`, `--layouts a,b`, `--serial`,
//! `--hold-ms`, `--gap-ms`, `--dry-run`.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use openterface_kvm_essential_core::input::build_keyboard;
use openterface_kvm_essential_core::SerialChipKind;
use openterface_kvm_essential_input::{
    plan_text, KeyboardLayout, LayoutCatalog, PASTE_KEY_GAP, PASTE_KEY_HOLD,
};
use openterface_kvm_essential_kvm::serial::SerialSession;
use openterface_kvm_essential_platform::{
    default_serial_port, enumerate_cameras, enumerate_hid_interfaces, enumerate_serial_ports,
    enumerate_usb, match_devices, register_host_backends, Generation, MatchedDevice,
};

/// HID usage for F12, used as the capture stop sentinel (never in test text).
const HID_F12: u8 = 0x45;

struct LayoutTarget {
    id: &'static str,
    xkb_layout: &'static str,
    xkb_variant: &'static str,
}

const TARGETS: &[LayoutTarget] = &[
    LayoutTarget {
        id: "azerty_be",
        xkb_layout: "be",
        xkb_variant: "",
    },
    LayoutTarget {
        id: "azerty_ch_fr",
        xkb_layout: "ch",
        xkb_variant: "fr",
    },
    LayoutTarget {
        id: "azerty_fr",
        xkb_layout: "fr",
        xkb_variant: "",
    },
    // The built-in Japanese layout maps Key_Yen to HID 0x89 (X keycode 132,
    // <AE13>). XKB's default `jp` (106-key) variant puts backslash on that
    // key; the JIS 109-key variant is the one that produces yen.
    LayoutTarget {
        id: "japanese",
        xkb_layout: "jp",
        xkb_variant: "OADG109A",
    },
    LayoutTarget {
        id: "qwerty_dk",
        xkb_layout: "dk",
        xkb_variant: "",
    },
    LayoutTarget {
        id: "qwerty_es",
        xkb_layout: "es",
        xkb_variant: "",
    },
    LayoutTarget {
        id: "qwerty_fi",
        xkb_layout: "fi",
        xkb_variant: "",
    },
    LayoutTarget {
        id: "qwerty_it",
        xkb_layout: "it",
        xkb_variant: "",
    },
    LayoutTarget {
        id: "qwerty_no",
        xkb_layout: "no",
        xkb_variant: "",
    },
    LayoutTarget {
        id: "qwerty_se",
        xkb_layout: "se",
        xkb_variant: "",
    },
    LayoutTarget {
        id: "qwerty_uk",
        xkb_layout: "gb",
        xkb_variant: "",
    },
    LayoutTarget {
        id: "qwerty_us",
        xkb_layout: "us",
        xkb_variant: "",
    },
    LayoutTarget {
        id: "qwertz_ch",
        xkb_layout: "ch",
        xkb_variant: "",
    },
    LayoutTarget {
        id: "qwertz_de",
        xkb_layout: "de",
        xkb_variant: "",
    },
];

struct Options {
    host: String,
    password: String,
    remote_dir: String,
    layouts: Vec<String>,
    serial: Option<String>,
    hold: Duration,
    gap: Duration,
    dry_run: bool,
}

fn parse_args() -> Result<Options, String> {
    let mut host = None;
    let mut password = std::env::var("TARGET_PASS").ok();
    let mut remote_dir = "/home/bot/kvm_layout_test".to_string();
    let mut layouts: Vec<String> = Vec::new();
    let mut serial = None;
    let mut hold_ms = PASTE_KEY_HOLD.as_millis() as u64;
    let mut gap_ms = PASTE_KEY_GAP.as_millis() as u64;
    let mut dry_run = false;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        let mut next = |name: &str| -> Result<String, String> {
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| format!("missing value for {name}"))
        };
        match arg {
            "--host" => host = Some(next("--host")?),
            "--password" => password = Some(next("--password")?),
            "--remote-dir" => remote_dir = next("--remote-dir")?,
            "--layouts" => {
                layouts = next("--layouts")?
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
            }
            "--serial" => serial = Some(next("--serial")?),
            "--hold-ms" => {
                hold_ms = next("--hold-ms")?
                    .parse()
                    .map_err(|_| "invalid --hold-ms".to_string())?;
            }
            "--gap-ms" => {
                gap_ms = next("--gap-ms")?
                    .parse()
                    .map_err(|_| "invalid --gap-ms".to_string())?;
            }
            "--dry-run" => dry_run = true,
            "-h" | "--help" => {
                println!(
                    "usage: hw_keyboard_layout --host user@target [--password pass] \
                     [--remote-dir dir] [--layouts a,b] [--serial path] \
                     [--hold-ms 30] [--gap-ms 30] [--dry-run]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        index += 1;
    }

    let host = host.ok_or_else(|| "missing --host user@target".to_string())?;
    let password = password.ok_or_else(|| "missing --password or TARGET_PASS env".to_string())?;
    if layouts.is_empty() {
        layouts = TARGETS.iter().map(|t| t.id.to_string()).collect();
    }
    for id in &layouts {
        if !TARGETS.iter().any(|t| t.id == id) {
            return Err(format!("unknown layout id in --layouts: {id}"));
        }
    }

    Ok(Options {
        host,
        password,
        remote_dir,
        layouts,
        serial,
        hold: Duration::from_millis(hold_ms),
        gap: Duration::from_millis(gap_ms),
        dry_run,
    })
}

/// Full test text for a layout: printable ASCII plus every mapped character,
/// sorted and de-duplicated (same set as the MCP completeness test).
fn test_text(layout: &KeyboardLayout) -> String {
    let mut chars: BTreeSet<char> = BTreeSet::new();
    for code in 0x20u8..=0x7E {
        chars.insert(code as char);
    }
    for &ch in layout.char_mapping.keys() {
        if !ch.is_control() {
            chars.insert(ch);
        }
    }
    for &ch in layout.unicode_map.keys() {
        if !ch.is_control() {
            chars.insert(ch);
        }
    }
    chars.into_iter().collect()
}

fn open_kvm_serial(serial_override: Option<&str>) -> Result<SerialSession, String> {
    register_host_backends().map_err(|err| format!("register_host_backends: {err}"))?;
    let usb = enumerate_usb();
    let hid = enumerate_hid_interfaces();
    let cameras = enumerate_cameras();
    let ports = enumerate_serial_ports();
    let matched = match_devices(&usb, &hid, &cameras, &ports);

    let mut candidates: Vec<&MatchedDevice> = matched
        .iter()
        .filter(|device| device.serial_node.is_some())
        .collect();
    candidates.sort_by_key(|device| {
        (
            u8::from(device.serial_chip != Some(SerialChipKind::Ch32v208)),
            u8::from(device.generation != Generation::KvmGoGen3),
            device.device_id.clone(),
        )
    });
    let device = candidates
        .first()
        .ok_or_else(|| "no KVM serial device matched (is the KVM-GO connected?)".to_string())?;
    let mut info = device
        .serial_device_info()
        .ok_or_else(|| "matched device has no serial DeviceInfo".to_string())?;
    let path = serial_override
        .map(str::to_string)
        .or_else(|| device.serial_path.clone())
        .or_else(default_serial_port)
        .ok_or_else(|| "no serial port path found".to_string())?;
    info.set_serial_path(&path);
    println!(
        "device: {} profile={} serial_chip={} path={path}",
        device.device_id,
        device.profile,
        device.serial_chip.map(|chip| chip.label()).unwrap_or("-")
    );
    SerialSession::open(&info).map_err(|err| format!("SerialSession::open({path}): {err}"))
}

fn send_report(session: &mut SerialSession, modifiers: u8, keys: &[u8]) -> Result<(), String> {
    let packet =
        build_keyboard(modifiers, keys, 0).map_err(|err| format!("build_keyboard: {err}"))?;
    session
        .send_packet(&packet)
        .map_err(|err| format!("send_packet: {err}"))
}

struct InjectStats {
    chars: usize,
    steps: usize,
    packets: usize,
    elapsed: Duration,
}

fn type_text(
    session: &mut SerialSession,
    layout: &KeyboardLayout,
    text: &str,
    hold: Duration,
    gap: Duration,
) -> Result<InjectStats, String> {
    let started = Instant::now();
    let plan = plan_text(text, layout, 0, Instant::now());
    if plan.skipped_chars > 0 || !plan.unsupported.is_empty() {
        return Err(format!(
            "layout engine skipped {} char(s): {:?}",
            plan.skipped_chars, plan.unsupported
        ));
    }
    let mut job = plan.job;
    let mut packets = 0usize;
    loop {
        let now = Instant::now();
        if let Some(packet) = job.poll(now) {
            session
                .send_packet(&packet)
                .map_err(|err| format!("send_packet: {err}"))?;
            packets += 1;
            let pressed = packet[7] != 0;
            std::thread::sleep(if pressed { hold } else { gap });
        } else if job.is_finished() {
            break;
        } else {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let progress = job.progress();
    Ok(InjectStats {
        chars: progress.typed_chars,
        steps: progress.total_steps,
        packets,
        elapsed: started.elapsed(),
    })
}

fn release_all(session: &mut SerialSession) -> Result<(), String> {
    send_report(session, 0, &[])?;
    std::thread::sleep(Duration::from_millis(80));
    Ok(())
}

fn send_f12_sentinel(session: &mut SerialSession) -> Result<(), String> {
    send_report(session, 0, &[HID_F12])?;
    std::thread::sleep(Duration::from_millis(80));
    send_report(session, 0, &[])?;
    std::thread::sleep(Duration::from_millis(150));
    Ok(())
}

fn ssh_command(options: &Options) -> Command {
    let mut command = Command::new("sshpass");
    command
        .arg("-p")
        .arg(&options.password)
        .arg("ssh")
        .arg("-o")
        .arg("StrictHostKeyChecking=no")
        .arg("-o")
        .arg("ConnectTimeout=8")
        .arg(&options.host);
    command
}

/// Run `capture.py` on the target for one layout. Returns the captured result
/// JSON once the remote capture exits after receiving the F12 sentinel.
fn run_remote_capture(
    options: &Options,
    target: &LayoutTarget,
    session: &mut SerialSession,
    text: &str,
    layout: &KeyboardLayout,
) -> Result<(serde_json::Value, InjectStats), String> {
    let remote_cmd = format!(
        "XDG_RUNTIME_DIR=/run/user/1000 \
         DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus \
         python3 {}/capture.py {} {}",
        options.remote_dir, target.xkb_layout, target.xkb_variant
    );
    let mut child = ssh_command(options)
        .arg(&remote_cmd)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|err| format!("spawn sshpass/ssh: {err}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "capture stdout unavailable".to_string())?;
    let mut reader = BufReader::new(stdout);

    // Wait for the capture window to be focused and ready.
    let mut ready = false;
    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .map_err(|err| format!("read capture stdout: {err}"))?;
        if read == 0 {
            break;
        }
        if line.starts_with("READY") {
            ready = true;
            break;
        }
        if let Some(rest) = line.strip_prefix("RESULT ") {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("capture exited before READY: {rest}"));
        }
    }
    if !ready {
        let _ = child.kill();
        let _ = child.wait();
        return Err("capture never printed READY".to_string());
    }

    // Give the X server a brief moment to settle focus after the window map.
    std::thread::sleep(Duration::from_millis(150));

    release_all(session)?;
    let stats = type_text(session, layout, text, options.hold, options.gap)?;
    send_f12_sentinel(session)?;

    let mut result_line = None;
    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .map_err(|err| format!("read capture stdout: {err}"))?;
        if read == 0 {
            break;
        }
        if let Some(rest) = line.strip_prefix("RESULT ") {
            result_line = Some(rest.trim().to_string());
            break;
        }
    }
    let _ = child.wait();
    let result_line = result_line.ok_or_else(|| "capture ended without RESULT".to_string())?;
    let value: serde_json::Value = serde_json::from_str(&result_line)
        .map_err(|err| format!("parse capture RESULT json: {err}: {result_line}"))?;
    Ok((value, stats))
}

fn describe_diff(expected: &str, actual: &str) -> String {
    let exp: Vec<char> = expected.chars().collect();
    let act: Vec<char> = actual.chars().collect();
    let mut index = 0;
    while index < exp.len() && index < act.len() && exp[index] == act[index] {
        index += 1;
    }
    let exp_tail: String = exp[index..].iter().take(12).collect();
    let act_tail: String = act[index..].iter().take(12).collect();
    format!(
        "first diff at char {index}: expected {exp_tail:?} (U+{:04X}), got {act_tail:?} (U+{:04X}); \
         expected_len={} actual_len={}",
        exp.get(index).copied().unwrap_or('\0') as u32,
        act.get(index).copied().unwrap_or('\0') as u32,
        exp.len(),
        act.len()
    )
}

fn main() {
    if !cfg!(debug_assertions) {
        eprintln!("hw_keyboard_layout is a local debug-only test harness");
        std::process::exit(2);
    }
    let options = match parse_args() {
        Ok(options) => options,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };
    let catalog = LayoutCatalog::builtin();

    if options.dry_run {
        for id in &options.layouts {
            let layout = catalog.get(id).expect("validated layout id");
            let text = test_text(layout);
            let plan = plan_text(&text, layout, 0, Instant::now());
            let progress = plan.job.progress();
            println!(
                "dry-run {id}: chars={} steps={} skipped={} unsupported={:?}",
                progress.total_chars,
                progress.total_steps,
                progress.skipped_chars,
                plan.unsupported
            );
        }
        return;
    }

    let mut session = match open_kvm_serial(options.serial.as_deref()) {
        Ok(session) => session,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(1);
        }
    };
    println!(
        "serial: chip={} baudrate={} target_connected={:?}",
        session.chip().label(),
        session.baudrate(),
        session.info().map(|info| info.target_connected)
    );

    let mut passed = 0usize;
    let mut failed = Vec::new();
    let total = options.layouts.len();

    for id in &options.layouts {
        let target = TARGETS
            .iter()
            .find(|target| target.id == id)
            .expect("validated layout id");
        let layout = catalog.get(id).expect("validated layout id");
        let text = test_text(layout);
        let plan = plan_text(&text, layout, 0, Instant::now());
        let expected_steps = plan.job.progress().total_steps;
        let expected_chars = text.chars().count();
        println!(
            "\n=== {id} (xkb {}{}) chars={expected_chars} steps={expected_steps}",
            target.xkb_layout,
            if target.xkb_variant.is_empty() {
                String::new()
            } else {
                format!("-{}", target.xkb_variant)
            }
        );
        match run_remote_capture(&options, target, &mut session, &text, layout) {
            Ok((result, stats)) => {
                let actual = result
                    .get("text")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default();
                let reason = result
                    .get("reason")
                    .and_then(|value| value.as_str())
                    .unwrap_or("?");
                let events = result
                    .get("events")
                    .and_then(|value| value.as_array())
                    .map(Vec::len)
                    .unwrap_or(0);
                let matched = actual == text && reason == "f12";
                println!(
                    "  injected chars={} steps={} packets={} in {:.1}s; captured events={} chars={} reason={reason}",
                    stats.chars,
                    stats.steps,
                    stats.packets,
                    stats.elapsed.as_secs_f32(),
                    events,
                    actual.chars().count()
                );
                if matched {
                    println!("  PASS");
                    passed += 1;
                } else {
                    let diff = describe_diff(&text, actual);
                    println!("  FAIL: {diff}");
                    println!("  expected: {text:?}");
                    println!("  actual:   {actual:?}");
                    let dump_path = format!("/tmp/kvm_layout_test/{id}.json");
                    if let Ok(json) = serde_json::to_string_pretty(&result) {
                        let _ = std::fs::write(&dump_path, json);
                        println!("  result json: {dump_path}");
                    }
                    failed.push(format!("{id}: {diff}"));
                }
            }
            Err(err) => {
                println!("  FAIL: {err}");
                failed.push(format!("{id}: {err}"));
            }
        }
    }

    let _ = session.close();
    println!("\n=== summary: {passed}/{total} layouts passed");
    for line in &failed {
        println!("  failed {line}");
    }
    if !failed.is_empty() {
        std::process::exit(1);
    }
}
