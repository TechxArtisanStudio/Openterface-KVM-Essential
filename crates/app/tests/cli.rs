//! CLI smoke tests for the `openterface` binary.

use std::process::Command;

fn binary() -> Command {
    Command::new(env!("CARGO_BIN_EXE_openterface"))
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
    assert!(stdout.contains(&format!("openterface {}", env!("CARGO_PKG_VERSION"))));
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
    assert!(stdout.contains("Openterface probe"));
    assert!(stdout.contains("core version:"));
    assert!(stdout.contains("usb devices:"));
}
