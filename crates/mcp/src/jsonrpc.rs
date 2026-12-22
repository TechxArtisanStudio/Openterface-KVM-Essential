//! JSON-RPC 2.0 message encoding, error codes and single-line framing.
//!
//! Only the subset required by MCP is implemented: requests, notifications and
//! responses (no batch arrays; 2025-06-18 removed them).

use serde_json::{Map, Value};

pub const JSONRPC_VERSION: &str = "2.0";

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
/// MCP extension: request received before `initialize`.
pub const SERVER_NOT_INITIALIZED: i64 = -32002;

/// Maximum accepted JSON line length for stdio framing (4 MiB).
pub const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

/// JSON-RPC error object.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    pub fn parse_error(message: impl Into<String>) -> Self {
        Self::new(PARSE_ERROR, message)
    }

    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(INVALID_REQUEST, message)
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(METHOD_NOT_FOUND, format!("Method not found: {method}"))
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }

    pub fn internal_error(message: impl Into<String>) -> Self {
        Self::new(INTERNAL_ERROR, message)
    }

    pub fn server_not_initialized() -> Self {
        Self::new(
            SERVER_NOT_INITIALIZED,
            "Server not initialized: send initialize first",
        )
    }

    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("code".into(), Value::from(self.code));
        map.insert("message".into(), Value::String(self.message.clone()));
        if let Some(data) = &self.data {
            map.insert("data".into(), data.clone());
        }
        Value::Object(map)
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for RpcError {}

/// One parsed JSON-RPC message.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Request {
        id: Value,
        method: String,
        params: Option<Value>,
    },
    Notification {
        method: String,
        params: Option<Value>,
    },
}

impl Message {
    pub fn method(&self) -> &str {
        match self {
            Message::Request { method, .. } | Message::Notification { method, .. } => method,
        }
    }

    pub fn params(&self) -> Option<&Value> {
        match self {
            Message::Request { params, .. } | Message::Notification { params, .. } => {
                params.as_ref()
            }
        }
    }

    pub fn id(&self) -> Option<&Value> {
        match self {
            Message::Request { id, .. } => Some(id),
            Message::Notification { .. } => None,
        }
    }
}

/// Result of parsing one incoming line; `Err` carries the response id and
/// error object to answer with.
pub type ParseResult = Result<Message, (Value, RpcError)>;

fn invalid(id: Value, message: impl Into<String>) -> ParseResult {
    Err((id, RpcError::invalid_request(message)))
}

/// Parse a single JSON-RPC message from a JSON value.
pub fn parse_value(value: Value) -> ParseResult {
    let Value::Object(object) = value else {
        return invalid(
            Value::Null,
            if value.is_array() {
                "Batch requests are not supported"
            } else {
                "JSON-RPC message must be an object"
            },
        );
    };
    let id = match object.get("id") {
        None => None,
        Some(Value::String(_)) | Some(Value::Number(_)) | Some(Value::Null) => {
            Some(object.get("id").cloned().unwrap_or(Value::Null))
        }
        Some(_) => {
            return invalid(
                Value::Null,
                "Invalid request: 'id' must be a string or number",
            )
        }
    };
    let response_id = id.clone().unwrap_or(Value::Null);
    match object.get("jsonrpc") {
        Some(Value::String(version)) if version == JSONRPC_VERSION => {}
        Some(_) => return invalid(response_id, "Invalid request: 'jsonrpc' must be \"2.0\""),
        None => return invalid(response_id, "Invalid request: missing 'jsonrpc'"),
    }
    let method = match object.get("method") {
        Some(Value::String(method)) if !method.is_empty() => method.clone(),
        Some(Value::String(_)) => return invalid(response_id, "Invalid request: empty 'method'"),
        Some(_) => return invalid(response_id, "Invalid request: 'method' must be a string"),
        None => return invalid(response_id, "Invalid request: missing 'method'"),
    };
    let params = match object.get("params") {
        None | Some(Value::Null) => None,
        Some(Value::Array(_)) | Some(Value::Object(_)) => object.get("params").cloned(),
        Some(_) => {
            return invalid(
                response_id,
                "Invalid request: 'params' must be an object or array",
            )
        }
    };
    Ok(match id {
        Some(id) => Message::Request { id, method, params },
        None => Message::Notification { method, params },
    })
}

/// Parse one line of JSON text.
///
/// `Err` carries `(id, RpcError)`: parse errors use a null id.
pub fn parse_line(line: &str) -> ParseResult {
    let trimmed = line.trim();
    let value: Value = serde_json::from_str(trimmed).map_err(|error| {
        (
            Value::Null,
            RpcError::parse_error(format!("Parse error: {error}")),
        )
    })?;
    if value.is_array() {
        return Err((
            Value::Null,
            RpcError::invalid_request("Batch requests are not supported"),
        ));
    }
    parse_value(value)
}

/// Build a successful response object.
pub fn result_response(id: Value, result: Value) -> Value {
    let mut map = Map::new();
    map.insert("jsonrpc".into(), Value::String(JSONRPC_VERSION.into()));
    map.insert("id".into(), id);
    map.insert("result".into(), result);
    Value::Object(map)
}

/// Build an error response object.
pub fn error_response(id: Value, error: &RpcError) -> Value {
    let mut map = Map::new();
    map.insert("jsonrpc".into(), Value::String(JSONRPC_VERSION.into()));
    map.insert("id".into(), id);
    map.insert("error".into(), error.to_value());
    Value::Object(map)
}

/// Frame events produced by [`LineDecoder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineEvent {
    /// One complete line with the trailing `\n` (and optional `\r`) removed.
    Line(Vec<u8>),
    /// A line exceeded the configured limit and was discarded.
    TooLong,
}

/// Incremental newline-delimited framing tolerant of partial reads and
/// multiple lines per chunk, with an upper bound per line.
#[derive(Debug, Clone)]
pub struct LineDecoder {
    buffer: Vec<u8>,
    discarding: bool,
    max_bytes: usize,
}

impl LineDecoder {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            buffer: Vec::new(),
            discarding: false,
            max_bytes: max_bytes.max(1),
        }
    }

    pub fn with_default_limit() -> Self {
        Self::new(MAX_MESSAGE_BYTES)
    }

    /// Feed a read chunk and collect any completed frames.
    pub fn push(&mut self, data: &[u8]) -> Vec<LineEvent> {
        let mut events = Vec::new();
        for &byte in data {
            if byte == b'\n' {
                if self.discarding {
                    self.discarding = false;
                    self.buffer.clear();
                    events.push(LineEvent::TooLong);
                } else {
                    if self.buffer.last() == Some(&b'\r') {
                        self.buffer.pop();
                    }
                    events.push(LineEvent::Line(std::mem::take(&mut self.buffer)));
                }
            } else if self.discarding {
                // Drop bytes until the overlong line ends.
            } else if self.buffer.len() >= self.max_bytes {
                self.buffer.clear();
                self.discarding = true;
            } else {
                self.buffer.push(byte);
            }
        }
        events
    }

    /// Flush at EOF: a trailing incomplete line is still delivered, an
    /// overlong line that never saw a newline is reported once.
    pub fn finish(&mut self) -> Vec<LineEvent> {
        if self.discarding {
            self.discarding = false;
            self.buffer.clear();
            vec![LineEvent::TooLong]
        } else if self.buffer.is_empty() {
            Vec::new()
        } else {
            if self.buffer.last() == Some(&b'\r') {
                self.buffer.pop();
            }
            vec![LineEvent::Line(std::mem::take(&mut self.buffer))]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_requests_notifications_and_preserves_ids() {
        let req = parse_value(json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/list",
            "params": {}
        }))
        .unwrap();
        assert_eq!(
            req,
            Message::Request {
                id: json!(7),
                method: "tools/list".into(),
                params: Some(json!({})),
            }
        );
        let notification = parse_value(json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
        .unwrap();
        assert!(notification.id().is_none());
        assert_eq!(notification.method(), "notifications/initialized");
        let string_id = parse_value(json!({
            "jsonrpc": "2.0",
            "id": "abc",
            "method": "ping"
        }))
        .unwrap();
        assert_eq!(string_id.id(), Some(&json!("abc")));
    }

    #[test]
    fn rejects_malformed_messages_with_matching_codes() {
        let (id, error) = parse_line("{not json").unwrap_err();
        assert_eq!(id, Value::Null);
        assert_eq!(error.code, PARSE_ERROR);
        assert!(
            error.message.starts_with("Parse error:"),
            "{}",
            error.message
        );

        let (id, error) = parse_line("[{\"jsonrpc\":\"2.0\"}]").unwrap_err();
        assert_eq!(id, Value::Null);
        assert_eq!(error.code, INVALID_REQUEST);
        assert!(error.message.contains("Batch"));

        for bad in [
            json!("text"),
            json!({"id": 1, "method": "ping"}),
            json!({"jsonrpc": "1.0", "id": 2, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": 3}),
            json!({"jsonrpc": "2.0", "id": 4, "method": 12}),
            json!({"jsonrpc": "2.0", "id": {}, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": 5, "method": "ping", "params": "x"}),
        ] {
            let (id, error) = parse_value(bad).unwrap_err();
            assert_eq!(error.code, INVALID_REQUEST, "{error}");
            assert!(id.is_null() || id.is_number(), "unexpected id {id}");
        }
        let (id, error) =
            parse_value(json!({"jsonrpc": "1.0", "id": 9, "method": "ping"})).unwrap_err();
        assert_eq!(id, json!(9));
        assert_eq!(error.code, INVALID_REQUEST);
    }

    #[test]
    fn response_builders_have_jsonrpc_shape() {
        let ok = result_response(json!(1), json!({"ok": true}));
        assert_eq!(
            ok,
            json!({"jsonrpc": "2.0", "id": 1, "result": {"ok": true}})
        );
        let err = error_response(json!("x"), &RpcError::invalid_params("bad x"));
        assert_eq!(err["jsonrpc"], json!("2.0"));
        assert_eq!(err["id"], json!("x"));
        assert_eq!(err["error"]["code"], json!(-32602));
        assert_eq!(err["error"]["message"], json!("bad x"));
        assert!(err["error"].get("data").is_none());
        let with_data = RpcError::internal_error("boom").with_data(json!({"detail": 1}));
        assert_eq!(with_data.to_value()["data"], json!({"detail": 1}));
        assert_eq!(RpcError::method_not_found("x").code, METHOD_NOT_FOUND);
        assert_eq!(
            RpcError::server_not_initialized().code,
            SERVER_NOT_INITIALIZED
        );
    }

    #[test]
    fn line_decoder_handles_partials_packing_and_crlf() {
        let mut decoder = LineDecoder::new(64);
        // Half line then rest joined with a second line in one chunk.
        assert!(decoder.push(br#"{"a":"#).is_empty());
        let events = decoder.push(b"1}\r\n{\"b\":2}\n");
        assert_eq!(
            events,
            vec![
                LineEvent::Line(br#"{"a":1}"#.to_vec()),
                LineEvent::Line(br#"{"b":2}"#.to_vec()),
            ]
        );
        // Trailing line without newline is delivered at EOF.
        assert!(decoder.push(b"{\"c\":3}").is_empty());
        assert_eq!(
            decoder.finish(),
            vec![LineEvent::Line(br#"{"c":3}"#.to_vec())]
        );
        assert!(decoder.finish().is_empty());
    }

    #[test]
    fn line_decoder_caps_line_length() {
        let mut decoder = LineDecoder::new(8);
        let events = decoder.push(b"123456789");
        assert!(events.is_empty());
        // More data and newline end the discarded line; the next line works.
        let events = decoder.push(b"xxx\nok\n");
        assert_eq!(
            events,
            vec![LineEvent::TooLong, LineEvent::Line(b"ok".to_vec())]
        );
        // EOF while discarding reports the overlong line once.
        let events = decoder.push(b"0123456789");
        assert!(events.is_empty());
        assert_eq!(decoder.finish(), vec![LineEvent::TooLong]);
        assert!(decoder.finish().is_empty());
    }

    #[test]
    fn error_codes_match_jsonrpc_table() {
        assert_eq!(PARSE_ERROR, -32700);
        assert_eq!(INVALID_REQUEST, -32600);
        assert_eq!(METHOD_NOT_FOUND, -32601);
        assert_eq!(INVALID_PARAMS, -32602);
        assert_eq!(INTERNAL_ERROR, -32603);
    }
}
