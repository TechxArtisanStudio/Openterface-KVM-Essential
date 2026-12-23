//! MCP (Model Context Protocol) protocol core for Openterface KVM.
//!
//! This crate is pure protocol logic with no platform or hardware dependency
//! (only `serde` / `serde_json`), so it builds and tests identically on macOS,
//! Linux and Windows. The application wires a concrete [`KvmController`]
//! implementation and chooses a transport:
//!
//! - [`jsonrpc`]: JSON-RPC 2.0 message parsing, error codes, response builders
//!   and the newline-delimited [`jsonrpc::LineDecoder`]
//! - [`protocol`]: [`McpServer`] — `initialize` version negotiation, `ping`,
//!   notifications, `tools/list`, `tools/call`
//! - [`tools`]: the tool schema table (16 tools + opt-in `usb_switch`),
//!   argument validation and text/image content assembly
//! - [`controller`]: [`KvmController`] trait decoupling tools from the KVM host,
//!   request/response types and the in-memory [`controller::FakeController`]
//! - [`base64`]: minimal RFC 4648 base64 for inline image content
//! - [`transport`]: stdio framing and serial request handling
//!
//! [`KvmController`]: controller::KvmController
//! [`McpServer`]: protocol::McpServer

// MCP is a local debug-only capability. Release builds compile this crate as
// an empty library even if a feature graph still references it; release
// packaging/CI additionally builds the app with `--no-default-features` so
// `crates/mcp` is not compiled at all.
#![cfg(debug_assertions)]

pub mod base64;
pub mod controller;
pub mod jsonrpc;
pub mod protocol;
pub mod tools;
pub mod transport;

pub use controller::KvmController;
pub use protocol::{McpServer, LATEST_PROTOCOL_VERSION, PROTOCOL_VERSIONS, SERVER_NAME};
pub use tools::ToolConfig;
