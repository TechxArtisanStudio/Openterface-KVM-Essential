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
//! Phase 2 adds the host-independent building blocks:
//!
//! - [`chip::ChipSession`]: HID chip session (detect, firmware decode,
//!   counted register access with degradation, startup GPIO0/SPDIFOUT sync,
//!   video input status polling)
//! - [`video_status::InputStatusMonitor`]: change events (HDMI, resolution,
//!   FPS) derived from polled [`VideoInputStatus`](openterface_core::VideoInputStatus)
//! - [`usb_mode::UsbModeController`]: CH32V208 serial vs MS21xx register USB
//!   role switching (plus legacy DTR pulse hook)
//!
//! Device orchestration (transport, video, audio, hot-plug polling) is wired
//! into [`session::SessionMachine`] in later phases; the transition table
//! itself is host-independent and unit tested.

pub mod audio;
pub mod chip;
pub mod serial;
pub mod session;
pub mod usb_mode;
pub mod video_status;

pub use audio::{
    AudioSession, AudioSessionConfig, AudioSessionEvent, AudioSessionState, AudioSessionStatus,
};
pub use chip::{
    ChipError, ChipOptions, ChipSession, FirmwareVersion, StartupState,
    DEFAULT_MAX_CONSECUTIVE_FAILURES, LEGACY_USB_SWITCH_THRESHOLD,
};
pub use serial::{
    build_set_para_cfg, ChipInfo, ParamConfig, SerialError, SerialSession, CH32V208_BAUDRATE,
    CMD_GET_INFO, CMD_GET_PARA_CFG, CMD_RESET,
};
pub use session::{SessionConfig, SessionEvent, SessionMachine, SessionState};
pub use usb_mode::{
    select_route, DtrPulse, UsbModeChange, UsbModeController, UsbModeError, UsbModeRoute,
    LEGACY_DTR_PULSE_MS,
};
pub use video_status::{InputStatusMonitor, VideoStatusEvent, DEFAULT_POLL_INTERVAL};
