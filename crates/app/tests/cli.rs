//! CLI smoke tests for the `openterface-kvm-essential` binary.

use std::process::Command;

fn binary() -> Command {
    Command::new(env!("CARGO_BIN_EXE_openterface-kvm-essential"))
}

#[test]
fn help_and_version_succeed() {
    let help = binary().arg("--help").output().expect("run --help");
    assert!(help.status.success());
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("USAGE:"));
    assert!(stdout.contains("--probe"));

    let version = binary().arg("--version").output().expect("run --version");
    assert!(version.status.success());
    let stdout = String::from_utf8_lossy(&version.stdout);
    assert!(stdout.contains(&format!(
        "openterface-kvm-essential {}",
        env!("CARGO_PKG_VERSION")
    )));
    assert!(stdout.contains("Openterface_Core"));
}

#[test]
fn no_args_prints_help_and_unknown_flag_fails() {
    let empty = binary().output().expect("run with no args");
    assert!(empty.status.success());
    assert!(String::from_utf8_lossy(&empty.stdout).contains("USAGE:"));

    let unknown = binary()
        .arg("--definitely-not-a-flag")
        .output()
        .expect("run unknown");
    assert_eq!(unknown.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("unknown argument"));

    let json_only = binary().arg("--json").output().expect("run --json alone");
    assert_eq!(json_only.status.code(), Some(2));
}

#[test]
fn probe_json_output_is_machine_readable() {
    let output = binary()
        .args(["--probe", "--json"])
        .output()
        .expect("run --probe --json");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("probe JSON output");
    assert_eq!(value["app_version"], env!("CARGO_PKG_VERSION"));
    assert!(value["core_version"].is_string());
    assert!(value["core_native_version"].is_string());
    assert!(value["usb_backend"].is_string());
    assert!(value["total_usb_devices"].is_number());
    assert!(value["matched_devices"].is_number());
    assert!(value["devices"].is_array());
}

#[test]
fn probe_text_output_mentions_versions() {
    let output = binary()
        .args(["--probe", "--all"])
        .output()
        .expect("run --probe --all");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Openterface KVM Essential probe"));
    assert!(stdout.contains("core version:"));
    assert!(stdout.contains("usb devices:"));
}

#[test]
fn video_usage_errors_exit_with_code_two() {
    let cases: &[&[&str]] = &[
        &["--probe", "--video"],
        &["--video", "--preview"],
        &["--video", "--frames", "0"],
        &["--video", "--frames", "abc"],
        &["--video", "--timeout-ms", "0"],
        &["--video", "--frames"],
        &["--probe", "--device", "foo"],
        &["--video", "--serial-path", "/dev/null"],
        &["--preview", "--json"],
        &["--preview", "--frames", "10"],
        &["--preview", "--log"],
        &["--probe", "--log", "/tmp/openerface-probe.log"],
        &["--hardware", "--log", "/tmp/openerface-hw.log"],
        &["--audio", "--video"],
        &["--probe", "--audio"],
        &["--audio", "--frames", "10"],
        &["--audio", "--timeout-ms", "100"],
        &["--audio", "--save-frame", "/tmp/frame.ppm"],
        &["--audio", "--duration-ms", "0"],
        &["--audio", "--duration-ms", "abc"],
        &["--audio", "--duration-ms"],
        &["--audio", "--volume", "101"],
        &["--audio", "--volume", "abc"],
        &["--audio", "--volume"],
        &["--audio", "--serial-path", "/dev/null"],
        &["--video", "--volume", "50"],
        &["--video", "--mute"],
        &["--preview", "--volume", "50"],
        &["--preview", "--mute"],
        &["--hardware", "--duration-ms", "100"],
        &["--preview", "--language"],
        &["--preview", "--language", "klingon"],
        &["--probe", "--language", "zh"],
        &["--video", "--language", "zh"],
        &["--hardware", "--language", "auto"],
        &["--audio", "--language", "en"],
        &["--preview", "--keyboard-layout"],
        &["--preview", "--keyboard-layout", ""],
        &["--preview", "--keyboard-layout", "not-a-layout"],
        &["--probe", "--keyboard-layout", "qwerty_us"],
        &["--video", "--keyboard-layout", "qwertz_de"],
        &["--hardware", "--keyboard-layout", "qwerty_uk"],
        &["--audio", "--keyboard-layout", "azerty_fr"],
    ];
    for args in cases {
        let output = binary().args(*args).output().expect("run usage error");
        assert_eq!(
            output.status.code(),
            Some(2),
            "expected exit 2 for {args:?}, stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn help_mentions_video_and_preview_modes() {
    let help = binary().arg("--help").output().expect("run --help");
    assert!(help.status.success());
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("--video"));
    assert!(stdout.contains("--preview"));
    assert!(stdout.contains("--save-frame"));
    assert!(stdout.contains("--log"));
    assert!(stdout.contains("--audio"));
    assert!(stdout.contains("--duration-ms"));
    assert!(stdout.contains("--volume"));
    assert!(stdout.contains("--mute"));
    assert!(stdout.contains("--language"));
    assert!(stdout.contains("--keyboard-layout"));
    assert!(stdout.contains("--screenshot"));
    assert!(stdout.contains("--output"));
    assert!(stdout.contains("--format"));
    assert!(stdout.contains("--quality"));
    assert!(stdout.contains("--region"));
    assert!(stdout.contains("--max-width"));
}

#[test]
fn screenshot_usage_errors_exit_with_code_two() {
    let cases: &[&[&str]] = &[
        &["--screenshot", "--video"],
        &["--screenshot", "--output"],
        &["--screenshot", "--output", "   "],
        &["--screenshot", "--format", "gif"],
        &["--screenshot", "--format"],
        &["--screenshot", "--quality", "0"],
        &["--screenshot", "--quality", "101"],
        &["--screenshot", "--quality", "abc"],
        &["--screenshot", "--quality"],
        &["--screenshot", "--region", "1,2,3"],
        &["--screenshot", "--region", "1,2,0,4"],
        &["--screenshot", "--region", "-1,0,2,2"],
        &["--screenshot", "--region", "a,b,c,d"],
        &["--screenshot", "--region"],
        &["--screenshot", "--max-width", "0"],
        &["--screenshot", "--max-width", "999999"],
        &["--screenshot", "--max-width", "abc"],
        &["--screenshot", "--max-width"],
        &["--video", "--output", "/tmp/x.png"],
        &["--preview", "--format", "jpg"],
        &["--probe", "--region", "0,0,1,1"],
        &["--audio", "--max-width", "100"],
        &["--screenshot", "--frames", "1"],
        &["--screenshot", "--save-frame", "/tmp/x.ppm"],
        &["--screenshot", "--duration-ms", "100"],
        &["--screenshot", "--volume", "50"],
        &["--screenshot", "--serial-path", "/dev/null"],
        &["--hardware", "--output", "/tmp/x.png"],
        &["--screenshot", "--language", "zh"],
        &["--screenshot", "--keyboard-layout", "qwerty_us"],
    ];
    for args in cases {
        let output = binary().args(*args).output().expect("run usage error");
        assert_eq!(
            output.status.code(),
            Some(2),
            "expected exit 2 for {args:?}, stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn screenshot_json_report_is_machine_readable_and_exit_code_matches() {
    // Short timeout keeps the smoke test fast when permission is denied or no
    // Openterface camera/signal is available.
    let output = binary()
        .args([
            "--screenshot",
            "--json",
            "--timeout-ms",
            "150",
            "--device",
            "openterface-test-missing-camera",
        ])
        .output()
        .expect("run --screenshot --json");
    let code = output.status.code().expect("exit code");
    assert_ne!(code, 2, "unexpected usage error: {:?}", output.stderr);
    assert!(!output.stdout.is_empty(), "expected JSON on stdout");
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("screenshot JSON output");
    assert!(value["ok"].is_boolean());
    assert_eq!(value["exit_code"], code);
    if !value["ok"].as_bool().unwrap() {
        assert!(value["error_kind"].is_string());
        assert!(value["error"].is_string());
    }
}

#[test]
fn language_option_lists_supported_codes_on_usage_errors() {
    let missing = binary()
        .args(["--preview", "--language"])
        .output()
        .expect("run --preview --language");
    assert_eq!(missing.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(stderr.contains("--language"));
    assert!(stderr.contains("auto, en, zh, ja, ko, de, fr, es, it, pt, ru, da, sv, ro"));

    let invalid = binary()
        .args(["--preview", "--language", "klingon"])
        .output()
        .expect("run --preview --language klingon");
    assert_eq!(invalid.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&invalid.stderr);
    assert!(stderr.contains("klingon"));
    assert!(stderr.contains("auto, en, zh, ja, ko, de, fr, es, it, pt, ru, da, sv, ro"));
}

#[test]
fn keyboard_layout_option_lists_available_ids_on_usage_errors() {
    let missing = binary()
        .args(["--preview", "--keyboard-layout"])
        .output()
        .expect("run --preview --keyboard-layout");
    assert_eq!(missing.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(stderr.contains("--keyboard-layout"));
    for id in [
        "qwerty_us",
        "qwertz_de",
        "azerty_fr",
        "qwerty_uk",
        "japanese",
    ] {
        assert!(stderr.contains(id), "missing layout id {id} in: {stderr}");
    }

    let empty = binary()
        .args(["--preview", "--keyboard-layout", "   "])
        .output()
        .expect("run --preview --keyboard-layout blank");
    assert_eq!(empty.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&empty.stderr);
    assert!(stderr.contains("--keyboard-layout"));
    assert!(stderr.contains("qwertz_de"));

    let invalid = binary()
        .args(["--preview", "--keyboard-layout", "not-a-layout"])
        .output()
        .expect("run --preview --keyboard-layout not-a-layout");
    assert_eq!(invalid.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&invalid.stderr);
    assert!(stderr.contains("--keyboard-layout"));
    assert!(stderr.contains("not-a-layout"));
    assert!(stderr.contains("qwertz_de"));

    let wrong_mode = binary()
        .args(["--probe", "--keyboard-layout", "qwerty_us"])
        .output()
        .expect("run --probe --keyboard-layout qwerty_us");
    assert_eq!(wrong_mode.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&wrong_mode.stderr).contains("--preview"));
}

#[cfg(target_os = "macos")]
#[test]
fn video_json_report_is_machine_readable_and_exit_code_matches() {
    // Short timeout and a single frame keep the smoke test fast when the
    // environment has no camera permission or no video signal.
    let output = binary()
        .args(["--video", "--json", "--timeout-ms", "300", "--frames", "1"])
        .output()
        .expect("run --video --json");
    let code = output.status.code().expect("exit code");
    assert_ne!(code, 2, "unexpected usage error");
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("video JSON output");
    assert_eq!(value["app_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(value["backend"], "AVFoundation");
    assert!(value["ok"].is_boolean());
    assert_eq!(value["exit_code"], code);
    assert!(value["platform_cameras"].is_array());
    assert!(value["avf_devices"].is_array());
    assert!(value["formats"].is_array());
    if !value["ok"].as_bool().unwrap() {
        assert!(value["error_kind"].is_string());
        assert!(value["error"].is_string());
    }
    // The selected device and negotiated format are decided before the
    // permission/capture step, so they should be present on a camera host.
    if !value["avf_devices"].as_array().unwrap().is_empty() {
        assert!(value["selected_device"].is_string());
        let negotiated = value["negotiated_format"]
            .as_str()
            .expect("negotiated format string");
        let formats: Vec<&str> = value["formats"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|format| format.as_str())
            .collect();
        assert!(
            formats.contains(&negotiated),
            "negotiated format {negotiated} should be one of the advertised formats"
        );
        // Mini-KVM caps at 1080p30 while KVM-GO offers 1080p60; assert the
        // preferred resolution when the device advertises it. Devices with
        // only non-preferred modes (V3 MS2109S portrait 1088x1920 /
        // 1200x1600 NV12) fall back to one of their advertised formats.
        if formats
            .iter()
            .any(|format| format.starts_with("1920x1080@"))
        {
            assert!(
                negotiated.starts_with("1920x1080@"),
                "expected preferred 1080p format, got {negotiated}"
            );
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn audio_json_report_is_machine_readable_and_exit_code_matches() {
    // Short run keeps the smoke test fast when permission is denied or no
    // Openterface audio input is attached.
    let output = binary()
        .args(["--audio", "--json", "--duration-ms", "300"])
        .output()
        .expect("run --audio --json");
    let code = output.status.code().expect("exit code");
    assert_ne!(code, 2, "unexpected usage error");
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("audio JSON output");
    assert_eq!(value["app_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(value["backend"], "CoreAudio");
    assert!(value["ok"].is_boolean());
    assert_eq!(value["exit_code"], code);
    assert!(value["devices"].is_array());
    assert!(value["permission_requested"].is_boolean());
    if !value["ok"].as_bool().unwrap() {
        assert!(value["error_kind"].is_string());
        assert!(value["error"].is_string());
    }
    // When a default output exists and an input was selected, the formats are
    // decided before the permission step.
    if value["selected_output"].is_string() {
        assert!(value["output_format"].is_string());
    }
    if value["selected_input"].is_string() {
        assert!(value["selection_reason"].is_string());
        assert!(value["input_format"].is_string());
    }
    if value["counters"].is_object() {
        assert!(value["counters"]["frames_written"].is_number());
        assert!(value["counters"]["ring_capacity_samples"].is_number());
    }
}
