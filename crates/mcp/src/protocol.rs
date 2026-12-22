//! MCP protocol layer: initialize/version negotiation, ping, notifications,
//! `tools/list` and `tools/call` dispatch over JSON-RPC 2.0 messages.

use serde_json::{json, Value};

use crate::controller::KvmController;
use crate::jsonrpc::{error_response, parse_line, parse_value, result_response, Message, RpcError};
use crate::tools::{self, ToolCallError, ToolConfig};

/// Server name advertised in `initialize`.
pub const SERVER_NAME: &str = "openterface-kvm-essential";
/// Server version advertised in `initialize`.
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Protocol revisions this server speaks, oldest to newest.
pub const PROTOCOL_VERSIONS: [&str; 3] = ["2024-11-05", "2025-03-26", "2025-06-18"];
/// Latest supported protocol revision; returned when a client requests an
/// unknown revision.
pub const LATEST_PROTOCOL_VERSION: &str = "2025-06-18";

/// MCP server state machine and request dispatcher.
pub struct McpServer {
    controller: Box<dyn KvmController>,
    config: ToolConfig,
    initialized: bool,
    negotiated_version: Option<String>,
    client_info: Option<Value>,
}

impl McpServer {
    pub fn new(controller: Box<dyn KvmController>) -> Self {
        Self::with_config(controller, ToolConfig::new())
    }

    pub fn with_config(controller: Box<dyn KvmController>, config: ToolConfig) -> Self {
        Self {
            controller,
            config,
            initialized: false,
            negotiated_version: None,
            client_info: None,
        }
    }

    pub fn config(&self) -> &ToolConfig {
        &self.config
    }

    pub fn config_mut(&mut self) -> &mut ToolConfig {
        &mut self.config
    }

    pub fn controller_mut(&mut self) -> &mut dyn KvmController {
        self.controller.as_mut()
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    pub fn negotiated_version(&self) -> Option<&str> {
        self.negotiated_version.as_deref()
    }

    pub fn client_info(&self) -> Option<&Value> {
        self.client_info.as_ref()
    }

    /// Handle one newline-delimited JSON text line. Returns the response to
    /// send, or `None` for notifications and blank lines.
    pub fn handle_line(&mut self, line: &str) -> Option<Value> {
        if line.trim().is_empty() {
            return None;
        }
        match parse_line(line) {
            Ok(message) => self.handle_message(message),
            Err((id, error)) => Some(error_response(id, &error)),
        }
    }

    /// Handle one already-parsed JSON value (used by HTTP transports).
    pub fn handle_value(&mut self, value: Value) -> Option<Value> {
        match parse_value(value) {
            Ok(message) => self.handle_message(message),
            Err((id, error)) => Some(error_response(id, &error)),
        }
    }

    /// Handle a parsed message.
    pub fn handle_message(&mut self, message: Message) -> Option<Value> {
        match message {
            Message::Request { id, method, params } => {
                let response = match self.handle_request(&method, params) {
                    Ok(result) => result_response(id, result),
                    Err(error) => error_response(id, &error),
                };
                Some(response)
            }
            Message::Notification { method, params } => {
                self.handle_notification(&method, params.as_ref());
                None
            }
        }
    }

    fn handle_notification(&mut self, method: &str, params: Option<&Value>) {
        match method {
            "notifications/initialized" => {
                // The client acknowledges initialization; nothing to send.
                let _ = params;
            }
            _ => {
                // Unknown notifications are ignored per JSON-RPC/MCP.
            }
        }
    }

    fn handle_request(&mut self, method: &str, params: Option<Value>) -> Result<Value, RpcError> {
        match method {
            "initialize" => self.initialize(params),
            "ping" => Ok(json!({})),
            "notifications/initialized" => Ok(json!({})),
            "tools/list" => {
                self.require_initialized()?;
                self.require_no_params(method, params)?;
                Ok(self.config.list_result())
            }
            "tools/call" => {
                self.require_initialized()?;
                self.call_tool(params)
            }
            _ => Err(RpcError::method_not_found(method)),
        }
    }

    fn require_initialized(&self) -> Result<(), RpcError> {
        if self.initialized {
            Ok(())
        } else {
            Err(RpcError::server_not_initialized())
        }
    }

    fn require_no_params(&self, method: &str, params: Option<Value>) -> Result<(), RpcError> {
        match params {
            None | Some(Value::Null) | Some(Value::Object(_)) => Ok(()),
            Some(_) => Err(RpcError::invalid_params(format!(
                "{method} params must be an object"
            ))),
        }
    }

    fn initialize(&mut self, params: Option<Value>) -> Result<Value, RpcError> {
        let params = match params {
            Some(Value::Object(params)) => params,
            Some(_) => {
                return Err(RpcError::invalid_params(
                    "initialize params must be an object",
                ))
            }
            None => {
                return Err(RpcError::invalid_params(
                    "initialize requires params with protocolVersion",
                ))
            }
        };
        let requested = match params.get("protocolVersion") {
            Some(Value::String(version)) if !version.is_empty() => version.clone(),
            Some(Value::String(_)) => {
                return Err(RpcError::invalid_params(
                    "parameter 'protocolVersion' must not be empty",
                ))
            }
            Some(_) => {
                return Err(RpcError::invalid_params(
                    "parameter 'protocolVersion' must be a string",
                ))
            }
            None => {
                return Err(RpcError::invalid_params(
                    "missing parameter 'protocolVersion'",
                ))
            }
        };
        let negotiated = if PROTOCOL_VERSIONS.contains(&requested.as_str()) {
            requested
        } else {
            LATEST_PROTOCOL_VERSION.to_string()
        };
        self.initialized = true;
        self.negotiated_version = Some(negotiated.clone());
        self.client_info = params.get("clientInfo").cloned();
        Ok(json!({
            "protocolVersion": negotiated,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION}
        }))
    }

    fn call_tool(&mut self, params: Option<Value>) -> Result<Value, RpcError> {
        let params = match params {
            Some(Value::Object(params)) => params,
            Some(_) => {
                return Err(RpcError::invalid_params(
                    "tools/call params must be an object",
                ))
            }
            None => {
                return Err(RpcError::invalid_params(
                    "tools/call requires params with name",
                ))
            }
        };
        let name = match params.get("name") {
            Some(Value::String(name)) if !name.is_empty() => name.clone(),
            Some(Value::String(_)) => {
                return Err(RpcError::invalid_params(
                    "parameter 'name' must not be empty",
                ))
            }
            Some(_) => {
                return Err(RpcError::invalid_params(
                    "parameter 'name' must be a string",
                ))
            }
            None => return Err(RpcError::invalid_params("missing parameter 'name'")),
        };
        let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
        if !arguments.is_object() && !arguments.is_null() {
            return Err(RpcError::invalid_params(
                "parameter 'arguments' must be an object",
            ));
        }
        match tools::call_tool(self.controller.as_mut(), &self.config, &name, &arguments) {
            Ok(result) => Ok(result.to_json()),
            Err(ToolCallError::UnknownTool(name)) => {
                Err(RpcError::invalid_params(format!("Unknown tool: {name}")))
            }
            Err(ToolCallError::InvalidParams(message)) => Err(RpcError::invalid_params(message)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::{FakeController, ToolError};
    use serde_json::json;

    fn initialized_server() -> McpServer {
        let mut server = McpServer::new(Box::new(FakeController::new()));
        let response = server
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1.0"}}}"#)
            .unwrap();
        assert_eq!(response["result"]["protocolVersion"], json!("2024-11-05"));
        server
    }

    fn request(server: &mut McpServer, id: i64, method: &str, params: Value) -> Value {
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        server.handle_value(message).unwrap()
    }

    #[test]
    fn initialize_golden_per_protocol_version() {
        for version in PROTOCOL_VERSIONS {
            let mut server = McpServer::new(Box::new(FakeController::new()));
            let response = request(
                &mut server,
                1,
                "initialize",
                json!({
                    "protocolVersion": version,
                    "capabilities": {},
                    "clientInfo": {"name": "claude-code", "version": "1.0.0"}
                }),
            );
            assert_eq!(
                response,
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": {
                        "protocolVersion": version,
                        "capabilities": {"tools": {}},
                        "serverInfo": {
                            "name": "openterface-kvm-essential",
                            "version": SERVER_VERSION
                        }
                    }
                })
            );
            assert_eq!(server.negotiated_version(), Some(version));
            assert_eq!(
                server.client_info().and_then(|info| info["name"].as_str()),
                Some("claude-code")
            );
        }
    }

    #[test]
    fn initialize_falls_back_to_latest_for_unknown_version() {
        let mut server = McpServer::new(Box::new(FakeController::new()));
        let response = request(
            &mut server,
            7,
            "initialize",
            json!({"protocolVersion": "2099-01-01"}),
        );
        assert_eq!(response["id"], json!(7));
        assert_eq!(
            response["result"]["protocolVersion"],
            json!(LATEST_PROTOCOL_VERSION)
        );
        assert_eq!(LATEST_PROTOCOL_VERSION, "2025-06-18");

        let empty = request(&mut server, 8, "initialize", json!({"protocolVersion": ""}));
        assert_eq!(empty["error"]["code"], json!(-32602));
        let missing = request(&mut server, 9, "initialize", json!({}));
        assert_eq!(missing["error"]["code"], json!(-32602));
        assert!(missing["error"]["message"]
            .as_str()
            .unwrap()
            .contains("protocolVersion"));
        let wrong_type = request(&mut server, 10, "initialize", json!([]));
        assert_eq!(wrong_type["error"]["code"], json!(-32602));
        let no_params = server
            .handle_value(json!({
                "jsonrpc": "2.0", "id": 11, "method": "initialize"
            }))
            .unwrap();
        assert_eq!(no_params["error"]["code"], json!(-32602));
    }

    #[test]
    fn requests_before_initialize_get_server_not_initialized() {
        let mut server = McpServer::new(Box::new(FakeController::new()));
        assert!(!server.is_initialized());
        let list = request(&mut server, 1, "tools/list", json!({}));
        assert_eq!(list["error"]["code"], json!(-32002));
        let call = request(
            &mut server,
            2,
            "tools/call",
            json!({"name": "system_status", "arguments": {}}),
        );
        assert_eq!(call["error"]["code"], json!(-32002));
        // ping is allowed before initialization.
        let ping = request(&mut server, 3, "ping", json!({}));
        assert_eq!(ping["result"], json!({}));
        // Unknown methods still report method not found.
        let unknown = request(&mut server, 4, "resources/list", json!({}));
        assert_eq!(unknown["error"]["code"], json!(-32601));
    }

    #[test]
    fn initialize_then_tools_list_has_stable_shape() {
        let mut server = initialized_server();
        let response = server
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .unwrap();
        assert_eq!(response["jsonrpc"], json!("2.0"));
        assert_eq!(response["id"], json!(2));
        let tools = response["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 17);
        assert_eq!(tools[0]["name"], json!("system_status"));
        assert_eq!(tools[1]["name"], json!("capture_screen"));
        assert_eq!(tools[16]["name"], json!("keyboard_set_layout"));
        let capture = &tools[1]["inputSchema"]["properties"];
        assert_eq!(capture["format"]["default"], json!("jpeg"));
        assert_eq!(capture["quality"]["default"], json!(85));
        assert_eq!(capture["fresh"]["default"], json!(true));
        assert_eq!(capture["timeout_ms"]["default"], json!(1500));
        // usb_switch is hidden unless explicitly enabled.
        assert!(tools.iter().all(|tool| tool["name"] != "usb_switch"));
    }

    #[test]
    fn tools_list_respects_tool_config() {
        let config = ToolConfig::new()
            .with_allowed(["system_status", "capture_screen"])
            .with_usb_tools(true);
        let mut server = McpServer::with_config(Box::new(FakeController::new()), config);
        request(
            &mut server,
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18"}),
        );
        let list = request(&mut server, 2, "tools/list", json!({}));
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["system_status", "capture_screen"]);
        let hidden = request(
            &mut server,
            3,
            "tools/call",
            json!({"name": "usb_switch", "arguments": {"target": "host"}}),
        );
        assert_eq!(hidden["error"]["code"], json!(-32602));
        assert!(hidden["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Unknown tool"));
    }

    #[test]
    fn full_tool_flow_initialize_list_call_status_and_actions() {
        let mut server = initialized_server();
        let notification =
            server.handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        assert!(notification.is_none());
        assert!(server.is_initialized());

        let status = request(
            &mut server,
            10,
            "tools/call",
            json!({"name": "system_status", "arguments": {}}),
        );
        let status_text = status["result"]["content"][0]["text"].as_str().unwrap();
        let status_json: Value = serde_json::from_str(status_text).unwrap();
        assert_eq!(status_json["ok"], json!(true));
        assert_eq!(status_json["session_state"], json!("ready"));
        assert_eq!(status["result"]["isError"], json!(false));

        let click = request(
            &mut server,
            11,
            "tools/call",
            json!({"name": "mouse_click", "arguments": {"x": 100, "y": 200}}),
        );
        assert_eq!(click["result"]["isError"], json!(false));
        let payload: Value =
            serde_json::from_str(click["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload["ok"], json!(true));
        assert_eq!(payload["packets"], json!(1));

        let capture = request(
            &mut server,
            12,
            "tools/call",
            json!({"name": "capture_screen", "arguments": {}}),
        );
        let content = capture["result"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], json!("image"));
        assert_eq!(content[0]["mimeType"], json!("image/jpeg"));
        assert_eq!(content[0]["data"], json!("ZmFrZS1qcGc="));
        assert_eq!(content[1]["type"], json!("text"));
        assert_eq!(capture["result"]["isError"], json!(false));

        let typed = request(
            &mut server,
            13,
            "tools/call",
            json!({"name": "keyboard_type_text", "arguments": {"text": "hi"}}),
        );
        assert_eq!(typed["result"]["isError"], json!(false));

        // String ids are echoed back unchanged.
        let string_id = server
            .handle_value(json!({
                "jsonrpc": "2.0", "id": "abc", "method": "ping"
            }))
            .unwrap();
        assert_eq!(string_id["id"], json!("abc"));
    }

    #[test]
    fn tool_call_errors_follow_jsonrpc_vs_tool_error_split() {
        let mut server = initialized_server();
        // Unknown tool -> invalid params.
        let unknown = request(
            &mut server,
            1,
            "tools/call",
            json!({"name": "no_such_tool", "arguments": {}}),
        );
        assert_eq!(unknown["error"]["code"], json!(-32602));
        assert!(unknown["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Unknown tool"));

        // Missing/bad params.
        for params in [
            json!({}),
            json!({"name": ""}),
            json!({"name": 5}),
            json!({"name": "capture_screen", "arguments": []}),
            json!({"name": "mouse_click", "arguments": {"button": "side"}}),
            json!({"name": "keyboard_type_text", "arguments": {"text": ""}}),
        ] {
            let response = request(&mut server, 2, "tools/call", params.clone());
            assert_eq!(
                response["error"]["code"],
                json!(-32602),
                "params {params} -> {response}"
            );
        }
        // Missing params entirely.
        let no_params = server
            .handle_value(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call"}))
            .unwrap();
        assert_eq!(no_params["error"]["code"], json!(-32602));

        // Backend failure is a tool result with isError true, not a protocol error.
        let mut server = McpServer::new(Box::new(FakeController {
            action_error: Some(
                ToolError::not_ready("device not ready").with_details(json!({"state": "opening"})),
            ),
            ..FakeController::new()
        }));
        request(
            &mut server,
            1,
            "initialize",
            json!({"protocolVersion": "2025-03-26"}),
        );
        let failed = request(
            &mut server,
            4,
            "tools/call",
            json!({"name": "mouse_move_absolute", "arguments": {"x": 1, "y": 2}}),
        );
        assert!(failed.get("error").is_none(), "{failed}");
        assert_eq!(failed["result"]["isError"], json!(true));
        let payload: Value =
            serde_json::from_str(failed["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload["ok"], json!(false));
        assert_eq!(payload["error"]["code"], json!("not_ready"));
        assert_eq!(payload["error"]["details"]["state"], json!("opening"));
    }

    #[test]
    fn unknown_methods_notifications_and_malformed_lines() {
        let mut server = initialized_server();
        let unknown = request(&mut server, 1, "resources/list", json!({}));
        assert_eq!(unknown["error"]["code"], json!(-32601));
        assert!(unknown["error"]["message"]
            .as_str()
            .unwrap()
            .contains("resources/list"));

        // Unknown notifications are ignored without responses.
        assert!(server
            .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{}}"#)
            .is_none());
        // A notification naming a tool or initialize must not run it or reply.
        assert!(server
            .handle_line(
                r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"system_status"}}"#
            )
            .is_none());
        // Blank lines are ignored.
        assert!(server.handle_line("   ").is_none());
        assert!(server.handle_line("").is_none());

        // Parse errors keep the connection usable.
        let parse_error = server.handle_line("{broken").unwrap();
        assert_eq!(parse_error["id"], Value::Null);
        assert_eq!(parse_error["error"]["code"], json!(-32700));
        let batch = server
            .handle_line(r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#)
            .unwrap();
        assert_eq!(batch["id"], Value::Null);
        assert_eq!(batch["error"]["code"], json!(-32600));
        let invalid = server
            .handle_line(r#"{"jsonrpc":"2.0","id":5,"method":5}"#)
            .unwrap();
        assert_eq!(invalid["id"], json!(5));
        assert_eq!(invalid["error"]["code"], json!(-32600));

        // Still responsive after errors.
        let ping = server
            .handle_line(r#"{"jsonrpc":"2.0","id":6,"method":"ping"}"#)
            .unwrap();
        assert_eq!(ping["result"], json!({}));
    }
}
