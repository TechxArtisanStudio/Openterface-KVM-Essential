//! MCP protocol, tool dispatch and base64 benchmarks.
//!
//! Compiled only with `debug_assertions` and the `mcp` feature (the MCP crate
//! is debug-only), so run these with
//! `cargo run --profile perf -p openterface-kvm-essential-perf --features mcp -- --filter mcp`.

use std::hint::black_box;

use openterface_kvm_essential_mcp::controller::FakeController;
use openterface_kvm_essential_mcp::{base64, McpServer};

use crate::harness::Case;

const INITIALIZE_LINE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"perf","version":"1"}}}"#;

fn initialized_server() -> McpServer {
    let mut server = McpServer::new(Box::new(FakeController::new()));
    let response = server
        .handle_line(INITIALIZE_LINE)
        .expect("initialize response");
    assert!(
        response.get("error").is_none(),
        "initialize failed: {response}"
    );
    server
}

pub fn register(cases: &mut Vec<Case>) {
    register_protocol_cases(cases);
    register_base64_cases(cases);
}

fn register_protocol_cases(cases: &mut Vec<Case>) {
    let mut server = initialized_server();
    let line = r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#;
    cases.push(
        Case::new("mcp", "protocol/ping_line", move || {
            for _ in 0..1_000 {
                black_box(server.handle_line(line));
            }
        })
        .workload("newline-delimited JSON-RPC ping")
        .unit("call")
        .ops_per_run(1_000)
        .budget_us(100.0)
        .note("stdio transport handles one line per request"),
    );

    let mut server = initialized_server();
    let line = r#"{"jsonrpc":"2.0","id":8,"method":"tools/list"}"#;
    cases.push(
        Case::new("mcp", "protocol/tools_list_line", move || {
            for _ in 0..200 {
                black_box(server.handle_line(line));
            }
        })
        .workload("tools/list with the full 16-tool schema")
        .unit("call")
        .ops_per_run(200)
        .budget_us(1_000.0)
        .note("rebuilds the tool schema JSON on every call"),
    );

    let mut server = initialized_server();
    let line = r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"system_status","arguments":{}}}"#;
    cases.push(
        Case::new("mcp", "protocol/tools_call_system_status", move || {
            for _ in 0..200 {
                black_box(server.handle_line(line));
            }
        })
        .workload("tools/call system_status (in-memory controller)")
        .unit("call")
        .ops_per_run(200)
        .budget_us(1_000.0)
        .note("full JSON-RPC dispatch + argument validation + result assembly"),
    );
}

fn register_base64_cases(cases: &mut Vec<Case>) {
    let payload = vec![0xA5_u8; 1_000_000];
    let encoded = base64::encode(&payload);
    cases.push(
        Case::new("mcp", "base64/encode_1mb", move || {
            let encoded = base64::encode(&payload);
            black_box(encoded.len());
        })
        .workload("encode a 1,000,000-byte screenshot payload")
        .unit("MB")
        .budget_ms(10.0)
        .note("hand-written RFC 4648 encoder; budget implies a 100 MB/s floor"),
    );

    cases.push(
        Case::new("mcp", "base64/decode_1mb", move || {
            let decoded = base64::decode(&encoded).expect("valid base64");
            black_box(decoded.len());
        })
        .workload("decode a 1,333,336-char screenshot payload")
        .unit("MB")
        .budget_ms(10.0)
        .note("hand-written RFC 4648 decoder; budget implies a 100 MB/s floor"),
    );
}
