//! Standard input/output transport (`--mcp-stdio`).
//!
//! Newline-delimited JSON-RPC frames are read from stdin and answered on
//! stdout. In stdio mode stdout must carry protocol frames only: diagnostics
//! belong on stderr or a log file.

use std::io;

use crate::jsonrpc::MAX_MESSAGE_BYTES;
use crate::protocol::McpServer;
use crate::transport::serve;

/// Serve `server` on the process standard input/output until stdin closes.
pub fn run_stdio(server: &mut McpServer) -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut stdout = stdout.lock();
    serve(server, stdin, &mut stdout, MAX_MESSAGE_BYTES)
}
