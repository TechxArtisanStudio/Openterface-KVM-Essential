//! End-to-end protocol flow over the stdio-style line transport with the
//! in-memory fake controller.

use std::io::{self, Read};

use openterface_kvm_essential_mcp::controller::{FakeController, ToolError};
use openterface_kvm_essential_mcp::jsonrpc::MAX_MESSAGE_BYTES;
use openterface_kvm_essential_mcp::protocol::McpServer;
use openterface_kvm_essential_mcp::transport::serve;
use serde_json::{json, Value};

/// Reader yielding at most one queued chunk per `read` to simulate pipe reads
/// that split requests and pack several lines together.
struct ScriptedReader {
    chunks: std::collections::VecDeque<Vec<u8>>,
}

impl ScriptedReader {
    fn new(chunks: Vec<Vec<u8>>) -> Self {
        Self {
            chunks: chunks.into(),
        }
    }
}

impl Read for ScriptedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(chunk) = self.chunks.pop_front() else {
            return Ok(0);
        };
        let count = chunk.len().min(buf.len());
        buf[..count].copy_from_slice(&chunk[..count]);
        if count < chunk.len() {
            self.chunks.push_front(chunk[count..].to_vec());
        }
        Ok(count)
    }
}

fn run(server: &mut McpServer, input: &str) -> Vec<Value> {
    let bytes = input.as_bytes();
    // Fixed 11-byte chunks exercise both half-lines and several lines per
    // read; the final line has no newline to check EOF flushing.
    let chunks: Vec<Vec<u8>> = bytes.chunks(11).map(|part| part.to_vec()).collect();
    let mut output = Vec::new();
    serve(
        server,
        ScriptedReader::new(chunks),
        &mut output,
        MAX_MESSAGE_BYTES,
    )
    .expect("serve succeeds");
    let text = String::from_utf8(output).expect("utf-8 output");
    if text.is_empty() {
        return Vec::new();
    }
    assert!(text.ends_with('\n'), "every response is newline-terminated");
    text.lines()
        .map(|line| serde_json::from_str(line).expect("response line is JSON"))
        .collect()
}

#[test]
fn full_session_flow_returns_ordered_responses() {
    let mut server = McpServer::new(Box::new(FakeController::new()));
    let input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"flow","version":"1.0"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
        "\n",
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"capture_screen","arguments":{}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"mouse_click","arguments":{"x":100,"y":200}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"keyboard_type_text","arguments":{"text":"hello"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"system_status","arguments":{}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"no_such_tool","arguments":{}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"mouse_click","arguments":{"x":-1}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"capture_last_image","arguments":{}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":11,"method":"ping"}"#
    );
    let responses = run(&mut server, input);
    assert_eq!(
        responses.len(),
        11,
        "notification and blank line are silent"
    );
    let ids: Vec<Value> = responses.iter().map(|r| r["id"].clone()).collect();
    assert_eq!(
        ids,
        (1..=11).map(|id| json!(id)).collect::<Vec<_>>(),
        "responses are in request order"
    );

    // tools/list before initialize.
    assert_eq!(responses[0]["error"]["code"], json!(-32002));

    // initialize negotiates the requested revision.
    let init = &responses[1]["result"];
    assert_eq!(init["protocolVersion"], json!("2025-03-26"));
    assert_eq!(
        init["serverInfo"]["name"],
        json!("openterface-kvm-essential")
    );
    assert_eq!(init["capabilities"], json!({"tools": {}}));

    // tools/list returns 17 tools by default (usb_switch is opt-in).
    let tools = responses[2]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 17);
    assert!(tools.iter().all(|tool| tool["name"] != "usb_switch"));

    // capture_screen: image content (base64) followed by JSON metadata.
    let capture = &responses[3]["result"];
    assert_eq!(capture["isError"], json!(false));
    let content = capture["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], json!("image"));
    assert_eq!(content[0]["mimeType"], json!("image/jpeg"));
    assert_eq!(content[0]["data"], json!("ZmFrZS1qcGc=")); // "fake-jpg"
    let metadata: Value = serde_json::from_str(content[1]["text"].as_str().unwrap()).unwrap();
    assert_eq!(metadata["ok"], json!(true));
    assert_eq!(metadata["video_width"], json!(1920));
    assert_eq!(metadata["video_height"], json!(1080));

    // Actions report ok and echo the fake controller's result fields.
    for index in [4usize, 5] {
        let payload: Value = serde_json::from_str(
            responses[index]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(responses[index]["result"]["isError"], json!(false));
        assert_eq!(payload["ok"], json!(true));
        assert_eq!(payload["packets"], json!(1));
    }

    // system_status returns controller JSON wrapped with ok.
    let status: Value = serde_json::from_str(
        responses[6]["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(status["ok"], json!(true));
    assert_eq!(status["session_state"], json!("ready"));

    // Unknown tool and invalid arguments are JSON-RPC parameter errors.
    assert_eq!(responses[7]["error"]["code"], json!(-32602));
    assert_eq!(responses[8]["error"]["code"], json!(-32602));

    // capture_last_image also returns image content plus metadata.
    let last = &responses[9]["result"];
    assert_eq!(last["content"][0]["mimeType"], json!("image/png"));
    let last_meta: Value =
        serde_json::from_str(last["content"][1]["text"].as_str().unwrap()).unwrap();
    assert_eq!(last_meta["path"], json!("/tmp/openterface/last.png"));

    // ping after initialization.
    assert_eq!(responses[10]["result"], json!({}));
}

#[test]
fn framing_and_protocol_errors_are_reported_without_killing_the_session() {
    let mut fake = FakeController::new();
    fake.action_error = Some(ToolError::backend("serial link closed"));
    let mut server = McpServer::new(Box::new(fake));
    let input = concat!(
        "not json\n",
        r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"bogus/method"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":3,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"c","version":"1"}}}"#,
        "\r\n",
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"keyboard_press_key","arguments":{"key":"NotAKey"}}}"#
    );
    let responses = run(&mut server, input);
    assert_eq!(
        responses.len(),
        5,
        "unknown notification produces no response"
    );
    assert_eq!(responses[0]["id"], Value::Null);
    assert_eq!(responses[0]["error"]["code"], json!(-32700));
    assert_eq!(responses[1]["error"]["code"], json!(-32600));
    assert_eq!(responses[2]["error"]["code"], json!(-32601));
    assert_eq!(
        responses[3]["result"]["protocolVersion"],
        json!("2024-11-05")
    );
    // Controller failures become tool error results, not protocol errors.
    assert_eq!(responses[4]["result"]["isError"], json!(true));
    let payload: Value = serde_json::from_str(
        responses[4]["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(payload["ok"], json!(false));
    assert_eq!(payload["error"]["code"], json!("backend_error"));
}
