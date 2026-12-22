//! Transports serving [`McpServer`] over byte streams.
//!
//! [`serve`] reads newline-delimited JSON lines from a reader thread and
//! handles them serially on the calling thread, writing each response as a
//! single JSON line. Responses are never interleaved because only one thread
//! writes, and ordering follows the input order. [`stdio`] wires this to the
//! process standard streams.

pub mod stdio;

use std::io::{self, Read, Write};
use std::sync::mpsc;
use std::thread;

use serde_json::Value;

use crate::jsonrpc::{error_response, LineDecoder, LineEvent, RpcError};
use crate::protocol::McpServer;

/// Size of each raw read from the input stream.
pub const READ_CHUNK_BYTES: usize = 8 * 1024;
/// Maximum number of decoded chunks buffered between reader and handler.
pub const READ_QUEUE_CHUNKS: usize = 16;

/// Serialize `response` as one JSON line and flush it.
pub fn write_response<W: Write>(writer: &mut W, response: &Value) -> io::Result<()> {
    let line = serde_json::to_string(response)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    writer.write_all(line.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()
}

/// Convert one framing event into an optional response and write it.
///
/// Notifications and blank lines produce no response and nothing is written.
fn handle_event<W: Write>(
    server: &mut McpServer,
    event: &LineEvent,
    writer: &mut W,
    max_line_bytes: usize,
) -> io::Result<()> {
    let response = match event {
        LineEvent::Line(bytes) => match std::str::from_utf8(bytes) {
            Ok(line) => server.handle_line(line),
            Err(_) => Some(error_response(
                Value::Null,
                &RpcError::parse_error("Parse error: message is not valid UTF-8"),
            )),
        },
        LineEvent::TooLong => Some(error_response(
            Value::Null,
            &RpcError::invalid_request(format!(
                "Request exceeds maximum message size of {max_line_bytes} bytes"
            )),
        )),
    };
    if let Some(response) = response {
        write_response(writer, &response)?;
    }
    Ok(())
}

/// Serve MCP requests from `reader` to `writer` until EOF.
///
/// A dedicated reader thread performs blocking reads and forwards chunks; the
/// calling thread decodes lines, runs the server serially and writes responses.
/// Lines longer than `max_line_bytes` are discarded and answered with a
/// JSON-RPC error. Returns when the input reaches EOF and all buffered lines
/// have been answered, or on the first I/O error.
pub fn serve<R, W>(
    server: &mut McpServer,
    mut reader: R,
    mut writer: W,
    max_line_bytes: usize,
) -> io::Result<()>
where
    R: Read + Send + 'static,
    W: Write,
{
    let (sender, receiver) = mpsc::sync_channel::<io::Result<Vec<u8>>>(READ_QUEUE_CHUNKS);
    let reader_handle = thread::Builder::new()
        .name("mcp-reader".to_string())
        .spawn(move || {
            let mut buf = vec![0u8; READ_CHUNK_BYTES];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(read) => {
                        if sender.send(Ok(buf[..read].to_vec())).is_err() {
                            // Handler stopped (writer closed); stop reading.
                            break;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        let _ = sender.send(Err(error));
                        break;
                    }
                }
            }
        })?;

    let mut decoder = LineDecoder::new(max_line_bytes);
    let mut result = Ok(());
    'outer: loop {
        match receiver.recv() {
            Ok(Ok(chunk)) => {
                for event in decoder.push(&chunk) {
                    if let Err(error) = handle_event(server, &event, &mut writer, max_line_bytes) {
                        result = Err(error);
                        break 'outer;
                    }
                }
            }
            Ok(Err(error)) => {
                result = Err(error);
                break;
            }
            // Reader reached EOF (or exited after an error was reported).
            Err(mpsc::RecvError) => break,
        }
    }
    if result.is_ok() {
        for event in decoder.finish() {
            if let Err(error) = handle_event(server, &event, &mut writer, max_line_bytes) {
                result = Err(error);
                break;
            }
        }
    }
    // Dropping the receiver unblocks a reader thread waiting to enqueue more
    // input after the writer failed.
    drop(receiver);
    let _ = reader_handle.join();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::FakeController;
    use crate::jsonrpc::{INVALID_REQUEST, PARSE_ERROR};
    use serde_json::json;
    use std::collections::VecDeque;

    /// Reader that returns at most one configured chunk per `read` call so
    /// partial reads and packed lines can be exercised deterministically.
    struct ChunkedReader {
        chunks: VecDeque<Vec<u8>>,
    }

    impl ChunkedReader {
        fn new(chunks: &[&[u8]]) -> Self {
            Self {
                chunks: chunks.iter().map(|chunk| chunk.to_vec()).collect(),
            }
        }
    }

    impl Read for ChunkedReader {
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

    fn responses(bytes: &[u8]) -> Vec<Value> {
        let text = std::str::from_utf8(bytes).expect("utf-8 output");
        assert!(text.ends_with('\n') || text.is_empty(), "trailing newline");
        text.lines()
            .map(|line| serde_json::from_str(line).expect("valid response line"))
            .collect()
    }

    #[test]
    fn serves_handshake_and_tool_call_across_partial_and_packed_chunks() {
        let mut server = McpServer::new(Box::new(FakeController::new()));
        let input: &[&[u8]] = &[
            br#"{"jsonrpc":"2.0","id":1,"method":"init"#,
            b"ialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"t\",\"version\":\"1\"}}}\r\n",
            b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n",
            b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"keyboard_type_text\",\"arguments\":{\"text\":\"hi\"}}}",
        ];
        let mut output = Vec::new();
        serve(
            &mut server,
            ChunkedReader::new(input),
            &mut output,
            crate::jsonrpc::MAX_MESSAGE_BYTES,
        )
        .unwrap();
        let responses = responses(&output);
        assert_eq!(
            responses.len(),
            3,
            "notification must not produce a response"
        );
        assert_eq!(responses[0]["id"], json!(1));
        assert_eq!(
            responses[0]["result"]["serverInfo"]["name"],
            json!("openterface-kvm-essential")
        );
        assert_eq!(
            responses[1],
            json!({"jsonrpc": "2.0", "id": 2, "result": {}})
        );
        assert_eq!(responses[2]["id"], json!(3));
        assert_eq!(responses[2]["result"]["isError"], json!(false));
    }

    #[test]
    fn reports_parse_errors_invalid_utf8_and_overlong_lines() {
        let mut server = McpServer::new(Box::new(FakeController::new()));
        let long_line = "x".repeat(80);
        let tail = format!("{long_line}\n{{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"ping\"}}\n");
        let mut output = Vec::new();
        serve(
            &mut server,
            ChunkedReader::new(&[
                b"not json\n\n[1,2]\n",
                &[0xFF, 0xFE],
                b"\n",
                tail.as_bytes(),
            ]),
            &mut output,
            64,
        )
        .unwrap();
        let responses = responses(&output);
        assert_eq!(responses.len(), 5, "blank line must be ignored");
        assert_eq!(responses[0]["error"]["code"], json!(PARSE_ERROR));
        assert_eq!(responses[0]["id"], Value::Null);
        assert_eq!(responses[1]["error"]["code"], json!(INVALID_REQUEST));
        assert!(responses[1]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Batch"));
        assert_eq!(responses[2]["error"]["code"], json!(PARSE_ERROR));
        assert!(responses[2]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("UTF-8"));
        assert_eq!(responses[3]["error"]["code"], json!(INVALID_REQUEST));
        assert!(responses[3]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("maximum message size"));
        // The server stays usable after framing errors; ping is allowed before initialize.
        assert_eq!(responses[4]["result"], json!({}));
    }

    #[test]
    fn flushes_trailing_line_without_newline_at_eof() {
        let mut server = McpServer::new(Box::new(FakeController::new()));
        let mut output = Vec::new();
        serve(
            &mut server,
            ChunkedReader::new(&[b"{\"jsonrpc\":\"2.0\",\"id\":\"last\",\"method\":\"ping\"}"]),
            &mut output,
            crate::jsonrpc::MAX_MESSAGE_BYTES,
        )
        .unwrap();
        let responses = responses(&output);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["id"], json!("last"));
        assert_eq!(responses[0]["result"], json!({}));
    }

    #[test]
    fn stops_with_error_when_writer_fails() {
        struct FailingWriter;
        impl Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut server = McpServer::new(Box::new(FakeController::new()));
        let error = serve(
            &mut server,
            ChunkedReader::new(&[b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n"]),
            FailingWriter,
            crate::jsonrpc::MAX_MESSAGE_BYTES,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }
}
