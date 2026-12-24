//! Firmware flashing tool completeness audit.
//!
//! Static checks cover the WCH/MS protocol modules, the egui window and its
//! `--preview` wiring, locale coverage (see [`crate::locales`]) and unit-test
//! presence. Optionally the audit runs `cargo test` for the firmware tests and
//! probes attached hardware without writing to it.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::cargo_tests::{self, TestRun};
use crate::locales;
use crate::probe::{self, ProbeReport};
use crate::report::{Check, VerificationReport};

/// Default `cargo test` name filter used by the audit.
pub const DEFAULT_TEST_FILTER: &str = cargo_tests::DEFAULT_FILTER;
/// Default `cargo test` timeout in seconds.
pub const DEFAULT_TEST_TIMEOUT_SECS: u64 = 300;
/// Maximum accepted `cargo test` timeout in seconds.
pub const MAX_TEST_TIMEOUT_SECS: u64 = 1800;

const FIRMWARE_SOURCE_DIR: &str = "crates/app/src/firmware";
const FIRMWARE_FILES: [&str; 5] = ["mod.rs", "wch.rs", "ms.rs", "net.rs", "ui.rs"];

const MODULE_WIRING: [(&str, &[&str]); 2] = [
    ("crates/app/src/main.rs", &["mod firmware;"]),
    (
        "crates/app/src/firmware/mod.rs",
        &["pub mod ms;", "pub mod net;", "pub mod ui;", "pub mod wch;"],
    ),
];

const WCH_SYMBOLS: &[&str] = &[
    "pub const WCH_VID: u16 = 0x4348;",
    "pub const WCH_PID: u16 = 0x55E0;",
    "pub fn make_packet(",
    "pub fn identify_packet(",
    "pub fn isp_end_packet(",
    "pub fn is_intel_hex(",
    "pub fn parse_firmware_data(",
    "pub fn load_firmware_file(",
    "pub fn scan_devices(",
    "pub struct WchChipReport",
    "pub fn info_text(",
    "pub struct WchFlasher",
    "pub fn flash(",
];

const MS_SYMBOLS: &[&str] = &[
    "pub const MS_ADDR_EEPROM",
    "pub const MS_ADDR_FIRMWARE_VERSION_0",
    "pub trait MsHidTransport",
    "pub struct HidSessionTransport",
    "impl HidSessionTransport {",
    "pub struct FlashOutcome",
    "pub fn is_eeprom_chip(",
    "pub fn read_firmware_version(",
    "pub fn read_eeprom(",
    "pub fn backup_firmware(",
    "pub fn write_eeprom_firmware(",
    "pub fn write_spi_flash_firmware(",
    "pub fn write_firmware(",
];

const NET_SYMBOLS: &[&str] = &[
    "pub const INDEX_URL: &str",
    "pub struct RemoteFirmware",
    "pub enum VersionComparison",
    "pub fn pick_firmware_file_name_from_index(",
    "pub fn firmware_version_from_bin(",
    "pub fn compare_versions(",
    "pub fn fetch_remote_firmware(",
];

const UI_SYMBOLS: &[&str] = &[
    "pub struct FirmwareDeviceInfo",
    "pub struct FirmwareUiEffects",
    "enum FirmwareTab",
    "pub struct FirmwareUi",
    "pub fn is_open(",
    "pub fn toggle(",
    "pub fn pointer_over_window(",
    "pub fn shutdown(",
    "pub fn show(",
    "pub fn launch_pending_ms(",
    "struct FileDialog",
    "burn.title",
    "burn.tab.wch",
    "burn.tab.ms",
];

const PREVIEW_WIRING_SYMBOLS: &[&str] = &[
    "use crate::firmware::ui::{FirmwareDeviceInfo, FirmwareUi};",
    "firmware_ui.show(",
    "IconKind::Firmware",
    "burn.toolbar_tip",
    "firmware_ui.toggle()",
    "firmware_ui.shutdown()",
    "firmware_blocking",
    "firmware_host_suspended",
    "resume_session_after_firmware",
    "FirmwareDeviceInfo {",
    "suspend_host",
    "resume_host",
];

const UI_TEST_HOOKS: [(&str, &[&str]); 2] = [
    (
        "crates/app/src/firmware/ui.rs",
        &[
            "pub(crate) fn open_wch_for_test",
            "pub(crate) fn open_ms_for_test",
        ],
    ),
    (
        "crates/app/src/preview/screenshot.rs",
        &[
            "fn render_firmware_tool_screenshots",
            "open_wch_for_test()",
            "open_ms_for_test(",
            "_firmware_wch",
            "_firmware_ms",
        ],
    ),
];

/// Required minimum unit-test counts per firmware module.
const TEST_MINIMUMS: [(&str, usize); 4] = [
    ("crates/app/src/firmware/wch.rs", 10),
    ("crates/app/src/firmware/ms.rs", 10),
    ("crates/app/src/firmware/net.rs", 5),
    ("crates/app/src/firmware/ui.rs", 2),
];

/// Workspace root embedded at compile time (`<repo>/crates/mcp-verify` -> `<repo>`).
pub fn default_repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Options for [`verify_firmware_completeness`].
#[derive(Debug, Clone)]
pub struct VerifyOptions {
    pub root: PathBuf,
    pub run_tests: bool,
    pub test_filter: String,
    pub test_timeout: Duration,
    pub probe_hardware: bool,
}

impl VerifyOptions {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            run_tests: false,
            test_filter: DEFAULT_TEST_FILTER.to_string(),
            test_timeout: Duration::from_secs(DEFAULT_TEST_TIMEOUT_SECS),
            probe_hardware: false,
        }
    }

    pub fn with_run_tests(mut self, run_tests: bool) -> Self {
        self.run_tests = run_tests;
        self
    }

    pub fn with_test_filter(mut self, filter: impl Into<String>) -> Self {
        self.test_filter = filter.into();
        self
    }

    pub fn with_test_timeout(mut self, timeout: Duration) -> Self {
        self.test_timeout = timeout;
        self
    }

    pub fn with_probe_hardware(mut self, probe_hardware: bool) -> Self {
        self.probe_hardware = probe_hardware;
        self
    }
}

/// Run the full firmware flashing tool completeness audit.
pub fn verify_firmware_completeness(options: &VerifyOptions) -> VerificationReport {
    let root = &options.root;
    let mut checks = source_checks(root);
    checks.extend(locales::audit_locales(root));
    checks.push(test_coverage_check(root));

    let mut tests_value = None;
    if options.run_tests {
        let run = cargo_tests::run_cargo_tests(root, &options.test_filter, options.test_timeout);
        checks.push(cargo_test_check(&run));
        tests_value = Some(serde_json::to_value(&run).unwrap_or(Value::Null));
    } else {
        checks.push(Check::skip(
            "tests.unit",
            "tests",
            "Firmware unit tests pass",
            format!(
                "not executed (run_tests=false); call run_firmware_tests or pass run_tests=true to run `cargo test -p openterface-kvm-essential-app --bin openterface-kvm-essential {}`",
                options.test_filter
            ),
        ));
    }

    let mut hardware_value = None;
    if options.probe_hardware {
        let probe = probe::probe_firmware_device();
        checks.extend(probe_checks(&probe));
        hardware_value = Some(serde_json::to_value(&probe).unwrap_or(Value::Null));
    } else {
        checks.push(Check::skip(
            "hardware.probe",
            "hardware",
            "Openterface device detected",
            "not probed (probe_hardware=false); call probe_firmware_device or pass probe_hardware=true",
        ));
    }

    let mut report = VerificationReport::new(root, checks);
    report.tests = tests_value;
    report.hardware = hardware_value;
    report
}

fn read_source(root: &Path, relative: &str) -> Result<String, String> {
    fs::read_to_string(root.join(relative)).map_err(|error| format!("{relative}: {error}"))
}

fn source_checks(root: &Path) -> Vec<Check> {
    vec![
        firmware_files_check(root),
        file_groups_check(
            root,
            "sources.module_wiring",
            "sources",
            "Firmware modules declared and wired into the app",
            &MODULE_WIRING,
        ),
        symbol_check(
            root,
            "protocol.wch",
            "protocol",
            "WCH CH32 USB ISP flashing engine",
            "crates/app/src/firmware/wch.rs",
            WCH_SYMBOLS,
        ),
        symbol_check(
            root,
            "protocol.ms",
            "protocol",
            "MS21xx EEPROM / SPI flash flashing engine",
            "crates/app/src/firmware/ms.rs",
            MS_SYMBOLS,
        ),
        symbol_check(
            root,
            "updates.net",
            "protocol",
            "Remote firmware index, download and version compare",
            "crates/app/src/firmware/net.rs",
            NET_SYMBOLS,
        ),
        symbol_check(
            root,
            "ui.window",
            "ui",
            "Firmware window with WCH and MS tabs",
            "crates/app/src/firmware/ui.rs",
            UI_SYMBOLS,
        ),
        symbol_check(
            root,
            "ui.preview_wiring",
            "ui",
            "Firmware tool wired into the --preview app",
            "crates/app/src/preview.rs",
            PREVIEW_WIRING_SYMBOLS,
        ),
        file_groups_check(
            root,
            "ui.test_hooks",
            "ui",
            "Firmware UI opened by screenshot tests",
            &UI_TEST_HOOKS,
        ),
    ]
}

fn firmware_files_check(root: &Path) -> Check {
    let mut present = 0usize;
    let mut total_bytes = 0u64;
    let mut missing = Vec::new();
    let mut files = Map::new();
    for file in FIRMWARE_FILES {
        let relative = format!("{FIRMWARE_SOURCE_DIR}/{file}");
        match fs::metadata(root.join(&relative)) {
            Ok(metadata) if metadata.is_file() => {
                present += 1;
                total_bytes += metadata.len();
                files.insert(
                    file.to_string(),
                    json!({"present": true, "bytes": metadata.len()}),
                );
            }
            Ok(_) => {
                missing.push(format!("{relative} (not a file)"));
                files.insert(
                    file.to_string(),
                    json!({"present": false, "error": "not a file"}),
                );
            }
            Err(error) => {
                missing.push(format!("{relative}: {error}"));
                files.insert(
                    file.to_string(),
                    json!({"present": false, "error": error.to_string()}),
                );
            }
        }
    }
    let evidence = json!({"directory": FIRMWARE_SOURCE_DIR, "files": files});
    if missing.is_empty() {
        Check::pass(
            "sources.firmware_files",
            "sources",
            "Firmware source modules exist",
            format!(
                "{present}/{} firmware modules present ({total_bytes} bytes)",
                FIRMWARE_FILES.len()
            ),
        )
        .with_evidence(evidence)
    } else {
        Check::fail(
            "sources.firmware_files",
            "sources",
            "Firmware source modules exist",
            format!("missing firmware sources: {}", missing.join("; ")),
        )
        .with_evidence(evidence)
    }
}

fn file_groups_check(
    root: &Path,
    id: &str,
    category: &str,
    title: &str,
    groups: &[(&str, &[&str])],
) -> Check {
    let mut missing = Vec::new();
    let mut evidence = Map::new();
    let mut checked_symbols = 0usize;
    for (relative, symbols) in groups {
        checked_symbols += symbols.len();
        match read_source(root, relative) {
            Ok(text) => {
                let absent: Vec<&str> = symbols
                    .iter()
                    .copied()
                    .filter(|symbol| !text.contains(symbol))
                    .collect();
                for symbol in &absent {
                    missing.push(format!("{relative}: {symbol}"));
                }
                evidence.insert(
                    (*relative).to_string(),
                    json!({"missing": absent, "required": symbols.len()}),
                );
            }
            Err(error) => {
                missing.push(error.clone());
                evidence.insert(
                    (*relative).to_string(),
                    json!({"error": error, "required": symbols.len()}),
                );
            }
        }
    }
    let evidence = Value::Object(evidence);
    if missing.is_empty() {
        Check::pass(
            id,
            category,
            title,
            format!("{checked_symbols} required symbols/markers present"),
        )
        .with_evidence(evidence)
    } else {
        Check::fail(
            id,
            category,
            title,
            format!(
                "{} missing marker(s): {}",
                missing.len(),
                missing.join(", ")
            ),
        )
        .with_evidence(evidence)
    }
}

fn symbol_check(
    root: &Path,
    id: &str,
    category: &str,
    title: &str,
    relative: &str,
    symbols: &[&str],
) -> Check {
    match read_source(root, relative) {
        Err(error) => Check::fail(id, category, title, format!("cannot read source: {error}")),
        Ok(text) => {
            let missing: Vec<&str> = symbols
                .iter()
                .copied()
                .filter(|symbol| !text.contains(symbol))
                .collect();
            let evidence = json!({
                "file": relative,
                "required_symbols": symbols,
                "missing": missing,
            });
            if missing.is_empty() {
                Check::pass(
                    id,
                    category,
                    title,
                    format!(
                        "all {} required symbols present in {relative}",
                        symbols.len()
                    ),
                )
                .with_evidence(evidence)
            } else {
                Check::fail(
                    id,
                    category,
                    title,
                    format!("missing in {relative}: {}", missing.join(", ")),
                )
                .with_evidence(evidence)
            }
        }
    }
}

fn test_coverage_check(root: &Path) -> Check {
    let mut evidence = Map::new();
    let mut problems = Vec::new();
    let mut total_tests = 0usize;
    for (relative, minimum) in TEST_MINIMUMS {
        match read_source(root, relative) {
            Ok(text) => {
                let tests = text.matches("#[test]").count();
                let has_test_module = text.contains("mod tests");
                total_tests += tests;
                evidence.insert(
                    relative.rsplit('/').next().unwrap_or(relative).to_string(),
                    json!({
                        "tests": tests,
                        "minimum": minimum,
                        "has_test_module": has_test_module,
                    }),
                );
                if tests < minimum || !has_test_module {
                    problems.push(format!(
                        "{relative}: {tests} test(s), minimum {minimum}, test module: {has_test_module}"
                    ));
                }
            }
            Err(error) => problems.push(error),
        }
    }
    let evidence = Value::Object(evidence);
    if problems.is_empty() {
        Check::pass(
            "tests.coverage",
            "tests",
            "Unit tests cover every firmware module",
            format!(
                "{total_tests} #[test] functions across firmware modules (per-module minima met)"
            ),
        )
        .with_evidence(evidence)
    } else {
        Check::fail(
            "tests.coverage",
            "tests",
            "Unit tests cover every firmware module",
            format!("insufficient test coverage: {}", problems.join("; ")),
        )
        .with_evidence(evidence)
    }
}

fn cargo_test_check(run: &TestRun) -> Check {
    let evidence = serde_json::to_value(run).unwrap_or(Value::Null);
    if run.ok {
        Check::pass(
            "tests.unit",
            "tests",
            "Firmware unit tests pass",
            run.describe(),
        )
        .with_evidence(evidence)
    } else {
        Check::fail(
            "tests.unit",
            "tests",
            "Firmware unit tests pass",
            format!("{}; see tests.output_tail", run.describe()),
        )
        .with_evidence(evidence)
    }
}

fn probe_checks(probe: &ProbeReport) -> Vec<Check> {
    let device_present = !probe.devices.is_empty() || !probe.wch_isp_devices.is_empty();
    let device_evidence = json!({
        "usb_device_count": probe.usb_device_count,
        "matched_device_count": probe.matched_device_count,
        "summary": probe.summary,
        "devices": probe.devices.iter().map(|device| json!({
            "device_id": device.device_id,
            "profile": device.profile,
            "video_chip": device.video_chip,
            "detected_chip": device.detected_chip,
            "firmware_version": device.firmware_version,
            "probe_error": device.probe_error,
        })).collect::<Vec<_>>(),
        "wch_isp_devices": probe.wch_isp_devices,
    });
    let device_check = if device_present {
        Check::pass(
            "hardware.device",
            "hardware",
            "Openterface device detected",
            probe.summary.clone(),
        )
        .with_evidence(device_evidence)
    } else {
        Check::fail(
            "hardware.device",
            "hardware",
            "Openterface device detected",
            probe.summary.clone(),
        )
        .with_evidence(device_evidence)
    };

    let firmware_evidence = json!({
        "devices": probe.devices.iter().map(|device| json!({
            "device_id": device.device_id,
            "chip": device.detected_chip,
            "video_chip": device.video_chip,
            "firmware_version": device.firmware_version,
            "firmware_numeric": device.firmware_numeric,
            "firmware_code": device.firmware_code,
            "probe_error": device.probe_error,
        })).collect::<Vec<_>>(),
    });
    let firmware_check = if probe.devices.is_empty() {
        if probe.wch_isp_devices.is_empty() {
            Check::fail(
                "hardware.firmware",
                "hardware",
                "MS chip firmware version readable",
                "no Openterface device available to probe",
            )
            .with_evidence(firmware_evidence)
        } else {
            Check::pass(
                "hardware.firmware",
                "hardware",
                "MS chip firmware version readable",
                "WCH USB ISP bootloader device present; video-chip firmware is not applicable in bootloader mode",
            )
            .with_evidence(firmware_evidence)
        }
    } else if probe
        .devices
        .iter()
        .all(|device| device.firmware_version.is_some() && device.probe_error.is_none())
    {
        let versions: Vec<String> = probe
            .devices
            .iter()
            .map(|device| {
                format!(
                    "{}: {} ({})",
                    device.device_id,
                    device.firmware_version.as_deref().unwrap_or("-"),
                    device
                        .detected_chip
                        .as_deref()
                        .unwrap_or(device.video_chip.as_str())
                )
            })
            .collect();
        Check::pass(
            "hardware.firmware",
            "hardware",
            "MS chip firmware version readable",
            versions.join("; "),
        )
        .with_evidence(firmware_evidence)
    } else {
        let errors: Vec<String> = probe
            .devices
            .iter()
            .filter_map(|device| {
                device
                    .probe_error
                    .as_ref()
                    .map(|error| format!("{}: {error}", device.device_id))
            })
            .collect();
        Check::fail(
            "hardware.firmware",
            "hardware",
            "MS chip firmware version readable",
            if errors.is_empty() {
                "firmware version unreadable".to_string()
            } else {
                errors.join("; ")
            },
        )
        .with_evidence(firmware_evidence)
    };

    vec![device_check, firmware_check]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::CheckStatus;

    fn status_of<'a>(report: &'a VerificationReport, id: &str) -> &'a Check {
        report
            .checks
            .iter()
            .find(|check| check.id == id)
            .unwrap_or_else(|| panic!("missing check {id}"))
    }

    #[test]
    fn repository_firmware_tool_passes_static_audit() {
        let options = VerifyOptions::new(default_repo_root());
        let report = verify_firmware_completeness(&options);
        let failures: Vec<String> = report
            .checks
            .iter()
            .filter(|check| check.status == CheckStatus::Fail)
            .map(|check| format!("{}: {}", check.id, check.detail))
            .collect();
        assert!(failures.is_empty(), "failed checks: {failures:#?}");
        assert!(report.ok);
        assert_eq!(report.summary.failed, 0);
        assert_eq!(report.summary.skipped, 2, "tests.unit and hardware.probe");
        for id in [
            "sources.firmware_files",
            "sources.module_wiring",
            "protocol.wch",
            "protocol.ms",
            "updates.net",
            "ui.window",
            "ui.preview_wiring",
            "ui.test_hooks",
            "locales.files",
            "locales.key_parity",
            "locales.burn_keys",
            "locales.placeholders",
            "locales.i18n_embedding",
            "locales.ui_keys",
            "tests.coverage",
        ] {
            assert_eq!(
                status_of(&report, id).status,
                CheckStatus::Pass,
                "{}: {}",
                id,
                status_of(&report, id).detail
            );
        }
        assert_eq!(status_of(&report, "tests.unit").status, CheckStatus::Skip);
        assert_eq!(
            status_of(&report, "hardware.probe").status,
            CheckStatus::Skip
        );
    }

    #[test]
    fn empty_root_fails_source_locale_and_test_checks() {
        let root = std::env::temp_dir().join(format!(
            "openterface-mcp-verify-empty-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let report = verify_firmware_completeness(&VerifyOptions::new(root.clone()));
        assert!(!report.ok);
        for id in [
            "sources.firmware_files",
            "sources.module_wiring",
            "protocol.wch",
            "protocol.ms",
            "updates.net",
            "ui.window",
            "ui.preview_wiring",
            "ui.test_hooks",
            "tests.coverage",
            "locales.files",
            "locales.ui_keys",
        ] {
            assert_eq!(
                status_of(&report, id).status,
                CheckStatus::Fail,
                "{id} should fail on an empty root"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn symbol_check_reports_missing_markers_with_evidence() {
        let root = std::env::temp_dir().join(format!(
            "openterface-mcp-verify-symbols-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("partial.rs"), "pub fn present() {}\n").unwrap();
        let ok = symbol_check(
            &root,
            "t.ok",
            "tests",
            "present symbol",
            "partial.rs",
            &["pub fn present("],
        );
        assert_eq!(ok.status, CheckStatus::Pass);
        let fail = symbol_check(
            &root,
            "t.fail",
            "tests",
            "missing symbol",
            "partial.rs",
            &["pub fn present(", "pub fn absent("],
        );
        assert_eq!(fail.status, CheckStatus::Fail);
        assert!(fail.detail.contains("pub fn absent("));
        let evidence = fail.evidence.unwrap();
        assert_eq!(evidence["missing"], json!(["pub fn absent("]));
        let unreadable = symbol_check(&root, "t.missing", "tests", "no file", "absent.rs", &[]);
        assert_eq!(unreadable.status, CheckStatus::Fail);
        let _ = fs::remove_dir_all(&root);
    }
}
