//! Firmware flashing tool completeness verification, exposed as an MCP server.
//!
//! The crate reuses the protocol core in `openterface-kvm-essential-mcp`
//! (initialize/version negotiation, JSON-RPC framing, stdio transport) and
//! registers verification tools on a [`McpServer`]:
//!
//! - `verify_firmware_completeness`: static source audit (WCH/MS protocol
//!   modules, UI entry points and `--preview` wiring), locale coverage and
//!   placeholder checks, unit-test coverage, and optional `cargo test` plus
//!   hardware probe
//! - `probe_firmware_device`: read-only probe of attached Openterface hardware
//!   (chip kind and MS21xx firmware version; WCH USB ISP bootloader devices)
//! - `check_firmware_locales`: detailed 13-language `burn.*` catalog audit
//! - `run_firmware_tests`: run `cargo test` for the firmware modules
//!
//! Like the rest of the MCP stack this is a debug-only capability: release
//! builds compile this crate as an empty library and the binary prints a
//! notice instead of serving.
//!
//! [`McpServer`]: openterface_kvm_essential_mcp::protocol::McpServer

#![cfg(debug_assertions)]

pub mod cargo_tests;
pub mod checks;
pub mod locales;
pub mod probe;
pub mod report;
pub mod server;

pub use checks::{verify_firmware_completeness, VerifyOptions};
pub use probe::probe_firmware_device;
pub use report::{Check, CheckStatus, Summary, VerificationReport};
pub use server::{build_server, SERVER_NAME};
