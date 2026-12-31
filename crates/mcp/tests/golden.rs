//! Golden snapshots pinning the wire shape of `initialize` and `tools/list`.
//!
//! `serverInfo.version` is pinned to `<version>` in the fixtures and checked
//! against `CARGO_PKG_VERSION` at runtime, so workspace version bumps do not
//! invalidate the snapshots.
//!
//! Regenerate intentionally with `UPDATE_GOLDEN=1 cargo test -p openterface-kvm-essential-mcp --test golden`.

use std::path::PathBuf;

use openterface_kvm_essential_mcp::controller::FakeController;
use openterface_kvm_essential_mcp::protocol::{McpServer, PROTOCOL_VERSIONS};
use openterface_kvm_essential_mcp::ToolConfig;
use serde_json::{json, Value};

fn golden_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden")
        .join(name)
}

fn check_golden(name: &str, actual: &Value) {
    let path = golden_path(name);
    let mut normalized = actual.clone();
    if let Some(version) = normalized.pointer_mut("/result/serverInfo/version") {
        assert_eq!(
            version,
            env!("CARGO_PKG_VERSION"),
            "serverInfo.version must match the package version"
        );
        // Keep the wire-shape snapshot stable across version bumps.
        *version = json!("<version>");
    }
    let text = format!(
        "{}\n",
        serde_json::to_string_pretty(&normalized).expect("serialize golden value")
    );
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::create_dir_all(path.parent().expect("golden dir")).expect("create golden dir");
        std::fs::write(&path, &text).expect("write golden file");
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("missing golden {}: {error}", path.display()));
    // Windows checkouts may convert the checked-in fixtures to CRLF while the
    // server always emits LF-delimited JSON; normalize before comparing.
    let expected = expected.replace("\r\n", "\n");
    assert_eq!(
        text, expected,
        "golden mismatch for {name}: review the diff and rerun with UPDATE_GOLDEN=1"
    );
}

fn initialize_response(version: &str) -> Value {
    let mut server = McpServer::new(Box::new(FakeController::new()));
    let line = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": version,
            "capabilities": {},
            "clientInfo": {"name": "golden-test", "version": "0.1.0"}
        }
    })
    .to_string();
    server.handle_line(&line).expect("initialize response")
}

fn tools_list(server: &mut McpServer) -> Value {
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "golden-test", "version": "0.1.0"}}
    })
    .to_string();
    server
        .handle_line(&initialize)
        .expect("initialize response");
    let list = server
        .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#)
        .expect("tools/list response");
    list["result"].clone()
}

#[test]
fn initialize_golden_for_each_supported_version() {
    for version in PROTOCOL_VERSIONS {
        let response = initialize_response(version);
        assert_eq!(response["result"]["protocolVersion"], json!(version));
        check_golden(&format!("initialize_{version}.json"), &response);
    }
    let fallback = initialize_response("2099-01-01");
    check_golden("initialize_unknown.json", &fallback);
}

#[test]
fn tools_list_golden_default_and_with_usb_tools() {
    let mut server = McpServer::new(Box::new(FakeController::new()));
    check_golden("tools_list.json", &tools_list(&mut server));

    let mut with_usb = McpServer::with_config(
        Box::new(FakeController::new()),
        ToolConfig::new().with_usb_tools(true),
    );
    check_golden("tools_list_usb.json", &tools_list(&mut with_usb));
}
