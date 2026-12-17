//! KVM session orchestration.
//!
//! Phase 0 provides the pure connection state machine skeleton from the plan:
//!
//! ```text
//! Discovering -> Opening -> Initializing -> Ready
//!                    |           |            |
//!                    +-------> Reconnecting <--+
//!                                  |
//!                             Disconnected
//! ```
//!
//! Device orchestration (serial/transport, chip HID, video, audio, USB mode)
//! and hot-plug polling are wired into [`session::SessionMachine`] in later
//! phases; the transition table itself is host-independent and unit tested.

pub mod serial;
pub mod session;

pub use serial::{
    build_set_para_cfg, ChipInfo, ParamConfig, SerialError, SerialSession, CH32V208_BAUDRATE,
    CMD_GET_INFO, CMD_GET_PARA_CFG, CMD_RESET,
};
pub use session::{SessionConfig, SessionEvent, SessionMachine, SessionState};
