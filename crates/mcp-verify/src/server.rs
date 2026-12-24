//! MCP tool registration for the firmware verification service.
//!
//! The server reuses [`McpServer`] from `openterface-kvm-essential-mcp`
//! (initialize negotiation, JSON-RPC framing, stdio transport) and exposes
//! only the verification tools through a whitelist [`ToolConfig`]; the
//! built-in KVM tools are not listed and cannot be called.

use std::path::{Path, PathBuf};
use std::time::Duration;

use openterface_kvm_essential_mcp::controller::{FakeController, ToolResult};
use openterface_kvm_essential_mcp::protocol::McpServer;
use openterface_kvm_essential_mcp::tools::ToolCallError;
use openterface_kvm_essential_mcp::ToolConfig;
use serde_json::{json, Value};

use crate::cargo_tests;
use crate::checks::{self, VerifyOptions, MAX_TEST_TIMEOUT_SECS};
use crate::locales;
use crate::probe;
use crate::report::VerificationReport;

/// Server name advertised in `initialize`.
pub const SERVER_NAME: &str = "openterface-firmware-verify";

/// Names of every tool exposed by this server, in `tools/list` order.
pub const TOOL_NAMES: [&str; 4] = [
    "verify_firmware_completeness",
    "probe_firmware_device",
    "check_firmware_locales",
    "run_firmware_tests",
];

fn invalid(message: impl Into<String>) -> ToolCallError {
    ToolCallError::InvalidParams(message.into())
}

fn argument_value<'a>(
    arguments: &'a Value,
    name: &str,
) -> Result<Option<&'a Value>, ToolCallError> {
    match arguments {
        Value::Null => Ok(None),
        Value::Object(map) => Ok(map.get(name)),
        _ => Err(invalid("arguments must be an object")),
    }
}

fn optional_str<'a>(arguments: &'a Value, name: &str) -> Result<Option<&'a str>, ToolCallError> {
    match argument_value(arguments, name)? {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(_) => Err(invalid(format!("parameter '{name}' must be a string"))),
    }
}

fn optional_bool(arguments: &Value, name: &str, default: bool) -> Result<bool, ToolCallError> {
    match argument_value(arguments, name)? {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(invalid(format!("parameter '{name}' must be a boolean"))),
    }
}

fn optional_u64(arguments: &Value, name: &str) -> Result<Option<u64>, ToolCallError> {
    match argument_value(arguments, name)? {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| invalid(format!("parameter '{name}' must be a non-negative integer"))),
    }
}

fn resolve_root(arguments: &Value, default: &Path) -> Result<PathBuf, ToolCallError> {
    let root = match optional_str(arguments, "root")? {
        None => default.to_path_buf(),
        Some(value) if value.trim().is_empty() => {
            return Err(invalid("parameter 'root' must not be empty"))
        }
        Some(value) => PathBuf::from(value),
    };
    if !root.is_dir() {
        return Err(invalid(format!(
            "root is not a directory: {}",
            root.display()
        )));
    }
    root.canonicalize()
        .map_err(|error| invalid(format!("cannot resolve root {}: {error}", root.display())))
}

fn timeout_from_secs(secs: u64) -> Result<Duration, ToolCallError> {
    if secs == 0 || secs > MAX_TEST_TIMEOUT_SECS {
        return Err(invalid(format!(
            "timeout_secs must be between 1 and {MAX_TEST_TIMEOUT_SECS}"
        )));
    }
    Ok(Duration::from_secs(secs))
}

fn verify_definition() -> Value {
    json!({
        "name": "verify_firmware_completeness",
        "description": "Audit the firmware flashing tool end to end: WCH control-chip and MS video-chip protocol modules, the egui window and its --preview wiring, 13-language locale coverage and placeholder consistency, and unit-test coverage. Optionally runs cargo test for the firmware modules (run_tests) and probes attached hardware read-only for chip / firmware version (probe_hardware). Returns a structured pass/fail/skip report with evidence; never modifies the repository or flashes a device.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "root": {
                    "type": "string",
                    "description": "Repository root to audit (defaults to the workspace root embedded at build time)."
                },
                "run_tests": {
                    "type": "boolean",
                    "default": false,
                    "description": "Run `cargo test -p openterface-kvm-essential-app --bin openterface-kvm-essential <test_filter>` and include the results."
                },
                "test_filter": {
                    "type": "string",
                    "default": "firmware",
                    "description": "cargo test name filter used when run_tests is true."
                },
                "test_timeout_secs": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_TEST_TIMEOUT_SECS,
                    "default": checks::DEFAULT_TEST_TIMEOUT_SECS,
                    "description": "Timeout for the cargo test run in seconds."
                },
                "probe_hardware": {
                    "type": "boolean",
                    "default": false,
                    "description": "Probe attached Openterface hardware read-only and include chip / firmware version checks."
                }
            }
        }
    })
}

fn probe_definition() -> Value {
    json!({
        "name": "probe_firmware_device",
        "description": "Read-only probe of attached Openterface hardware: matched KVM devices, the detected video chip and MS21xx firmware version read through the HID chip session, and any WCH control chip exposed in USB ISP bootloader mode (VID 0x4348 / PID 0x55E0). No register writes, erases or resets are performed.",
        "inputSchema": {
            "type": "object",
            "properties": {}
        }
    })
}

fn locales_definition() -> Value {
    json!({
        "name": "check_firmware_locales",
        "description": "Audit the 13 UI locale catalogs for the firmware burn.* keys: valid JSON, key parity with English, non-empty translations, {placeholder} consistency per key, include_str! embedding in i18n.rs, and that every burn.* key referenced from the firmware UI sources exists in en.json.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "root": {
                    "type": "string",
                    "description": "Repository root to audit (defaults to the workspace root embedded at build time)."
                }
            }
        }
    })
}

fn run_tests_definition() -> Value {
    json!({
        "name": "run_firmware_tests",
        "description": "Run the firmware module unit tests with cargo test and return the parsed summary (passed/failed/ignored), exit code, timeout flag and output tail. Defaults to the name filter 'firmware', which covers the wch, ms, net and ui modules.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "root": {
                    "type": "string",
                    "description": "Repository root to run cargo test in (defaults to the workspace root embedded at build time)."
                },
                "filter": {
                    "type": "string",
                    "default": "firmware",
                    "description": "cargo test name filter."
                },
                "timeout_secs": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_TEST_TIMEOUT_SECS,
                    "default": checks::DEFAULT_TEST_TIMEOUT_SECS,
                    "description": "Timeout for the cargo test run in seconds."
                }
            }
        }
    })
}

/// Build the verification MCP server with `default_root` used when a tool call
/// omits its `root` argument.
pub fn build_server(default_root: PathBuf) -> McpServer {
    let config = ToolConfig::new().with_allowed(TOOL_NAMES);
    let mut server = McpServer::with_config(Box::new(FakeController::new()), config)
        .with_server_name(SERVER_NAME);

    let verify_root = default_root.clone();
    server
        .register_tool(verify_definition(), move |arguments| {
            let root = resolve_root(arguments, &verify_root)?;
            let mut options = VerifyOptions::new(root);
            options.run_tests = optional_bool(arguments, "run_tests", false)?;
            if let Some(filter) = optional_str(arguments, "test_filter")? {
                let trimmed = filter.trim();
                if trimmed.is_empty() {
                    return Err(invalid("parameter 'test_filter' must not be empty"));
                }
                options.test_filter = trimmed.to_string();
            }
            if let Some(secs) = optional_u64(arguments, "test_timeout_secs")? {
                options.test_timeout = timeout_from_secs(secs)?;
            }
            options.probe_hardware = optional_bool(arguments, "probe_hardware", false)?;
            let report = checks::verify_firmware_completeness(&options);
            Ok(ToolResult::text(&report.to_value()))
        })
        .expect("register verify_firmware_completeness");

    server
        .register_tool(probe_definition(), |_arguments| {
            let report = probe::probe_firmware_device();
            let value = serde_json::to_value(&report).unwrap_or(Value::Null);
            Ok(ToolResult::text(&value))
        })
        .expect("register probe_firmware_device");

    let locales_root = default_root.clone();
    server
        .register_tool(locales_definition(), move |arguments| {
            let root = resolve_root(arguments, &locales_root)?;
            let checks = locales::audit_locales(&root);
            let report = VerificationReport::new(&root, checks);
            Ok(ToolResult::text(&report.to_value()))
        })
        .expect("register check_firmware_locales");

    let tests_root = default_root;
    server
        .register_tool(run_tests_definition(), move |arguments| {
            let root = resolve_root(arguments, &tests_root)?;
            let filter = match optional_str(arguments, "filter")? {
                None => cargo_tests::DEFAULT_FILTER.to_string(),
                Some(value) if value.trim().is_empty() => {
                    return Err(invalid("parameter 'filter' must not be empty"))
                }
                Some(value) => value.trim().to_string(),
            };
            let timeout_secs = optional_u64(arguments, "timeout_secs")?
                .unwrap_or(checks::DEFAULT_TEST_TIMEOUT_SECS);
            let timeout = timeout_from_secs(timeout_secs)?;
            let run = cargo_tests::run_cargo_tests(&root, &filter, timeout);
            let value = serde_json::to_value(&run).unwrap_or(Value::Null);
            Ok(ToolResult::text(&value))
        })
        .expect("register run_firmware_tests");

    server
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn request(server: &mut McpServer, id: i64, method: &str, params: Value) -> Value {
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        server.handle_value(message).expect("response")
    }

    fn initialized_server() -> McpServer {
        let mut server = build_server(checks::default_repo_root());
        let response = request(
            &mut server,
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "mcp-verify-test", "version": "1.0"}
            }),
        );
        assert_eq!(response["result"]["serverInfo"]["name"], json!(SERVER_NAME));
        server
    }

    fn call_tool(server: &mut McpServer, id: i64, name: &str, arguments: Value) -> Value {
        let response = request(
            server,
            id,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        );
        assert!(
            response.get("error").is_none(),
            "tool {name} returned a protocol error: {response}"
        );
        assert_eq!(response["result"]["isError"], json!(false));
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap())
            .expect("tool content is JSON")
    }

    #[test]
    fn lists_only_the_verification_tools_and_hides_kvm_tools() {
        let mut server = initialized_server();
        let list = request(&mut server, 2, "tools/list", json!({}));
        let tools = list["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, TOOL_NAMES.to_vec());
        for tool in tools {
            assert_eq!(tool["inputSchema"]["type"], json!("object"));
            assert!(tool["description"].as_str().is_some_and(|d| !d.is_empty()));
        }
        // Built-in KVM tools are not callable on this server.
        let builtin = request(
            &mut server,
            3,
            "tools/call",
            json!({"name": "system_status", "arguments": {}}),
        );
        assert_eq!(builtin["error"]["code"], json!(-32602));
        let unknown = request(
            &mut server,
            4,
            "tools/call",
            json!({"name": "no_such_tool", "arguments": {}}),
        );
        assert_eq!(unknown["error"]["code"], json!(-32602));
    }

    #[test]
    fn verify_tool_passes_static_audit_of_this_repository() {
        let mut server = initialized_server();
        let report = call_tool(&mut server, 10, "verify_firmware_completeness", json!({}));
        assert_eq!(report["ok"], json!(true), "{report}");
        assert_eq!(report["summary"]["failed"], json!(0));
        assert_eq!(report["summary"]["skipped"], json!(2));
        let ids: Vec<&str> = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|check| check["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"protocol.wch"));
        assert!(ids.contains(&"protocol.ms"));
        assert!(ids.contains(&"ui.preview_wiring"));
        assert!(ids.contains(&"locales.burn_keys"));
        assert!(ids.contains(&"tests.unit"));
        assert!(ids.contains(&"hardware.probe"));
    }

    #[test]
    fn locale_tool_reports_catalog_counts() {
        let mut server = initialized_server();
        let report = call_tool(&mut server, 11, "check_firmware_locales", json!({}));
        assert_eq!(report["ok"], json!(true), "{report}");
        let burn = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["id"] == "locales.burn_keys")
            .expect("burn_keys check");
        assert_eq!(burn["evidence"]["burn_key_count"], json!(89));
    }

    #[test]
    fn probe_tool_returns_structured_report() {
        let mut server = initialized_server();
        let report = call_tool(&mut server, 12, "probe_firmware_device", json!({}));
        assert!(report["ok"].is_boolean());
        assert!(report["devices"].is_array());
        assert!(report["wch_isp_devices"].is_array());
        assert!(report["summary"].is_string());
        assert!(report["usb_device_count"].is_u64());
    }

    #[test]
    fn invalid_arguments_are_protocol_errors() {
        let mut server = initialized_server();
        let cases = [
            ("verify_firmware_completeness", json!({"run_tests": "yes"})),
            ("verify_firmware_completeness", json!({"root": 5})),
            (
                "verify_firmware_completeness",
                json!({"root": "/definitely/not/a/repo/root"}),
            ),
            (
                "verify_firmware_completeness",
                json!({"run_tests": true, "test_filter": "  "}),
            ),
            (
                "verify_firmware_completeness",
                json!({"run_tests": true, "test_timeout_secs": 0}),
            ),
            (
                "verify_firmware_completeness",
                json!({"run_tests": true, "test_timeout_secs": 99999}),
            ),
            ("check_firmware_locales", json!({"root": ""})),
            ("run_firmware_tests", json!({"filter": ""})),
            ("run_firmware_tests", json!({"timeout_secs": -5})),
            ("probe_firmware_device", json!(["not-an-object"])),
        ];
        for (index, (name, arguments)) in cases.iter().enumerate() {
            let response = request(
                &mut server,
                100 + index as i64,
                "tools/call",
                json!({"name": name, "arguments": arguments}),
            );
            assert_eq!(
                response["error"]["code"],
                json!(-32602),
                "{name} {arguments} -> {response}"
            );
        }
    }

    #[test]
    fn verify_tool_reports_missing_files_for_empty_root() {
        let root = std::env::temp_dir().join(format!(
            "openterface-mcp-verify-server-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mut server = initialized_server();
        let report = call_tool(
            &mut server,
            20,
            "verify_firmware_completeness",
            json!({"root": root.display().to_string()}),
        );
        assert_eq!(report["ok"], json!(false));
        assert!(report["summary"]["failed"].as_u64().unwrap() >= 8);
        let files = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["id"] == "sources.firmware_files")
            .unwrap();
        assert_eq!(files["status"], json!("fail"));
        let _ = fs::remove_dir_all(&root);
    }
}
