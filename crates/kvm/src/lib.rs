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
//!   FPS) derived from polled [`VideoInputStatus`](openterface_kvm_essential_core::VideoInputStatus)
//! - [`usb_mode::UsbModeController`]: CH32V208 serial vs MS21xx register USB
//!   role switching (plus legacy DTR pulse hook)
//!
//! Phase 6 wires those building blocks into the host-independent session
//! layer:
//!
//! - [`session::SessionMachine`]: transition engine with reconnect-cycle
//!   accounting, retry budget and [`ErrorClass`] classification
//! - [`hotplug::HotplugTracker`] / [`hotplug::DevicePresence`]: unified 1 s
//!   hot-plug snapshots with OS-specific debounce (1.5 s Linux, 400 ms others)
//! - [`orchestrator::SessionOrchestrator`]: drives open/close ordering, single
//!   serial handle, subsystem-only video/audio restarts and bounded retries
//!   through a host-provided [`SessionBackend`]
//!
//! Hosts implement [`SessionBackend`] with their native backends
//! (`openterface-kvm-essential-app` does this for macOS); tests inject a recording fake.

pub mod audio;
pub mod chip;
pub mod hotplug;
pub mod orchestrator;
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
pub use hotplug::{DevicePresence, HotplugTracker, PresenceDelta, Subsystem};
pub use orchestrator::{LinkPresence, SessionBackend, SessionOrchestrator};
pub use serial::{
    build_set_para_cfg, ChipInfo, ParamConfig, SerialError, SerialSession, CH32V208_BAUDRATE,
    CMD_GET_INFO, CMD_GET_PARA_CFG, CMD_RESET,
};
pub use session::{
    classify_session_error, ErrorClass, SessionConfig, SessionEvent, SessionMachine, SessionState,
};
pub use usb_mode::{
    select_route, DtrPulse, UsbModeChange, UsbModeController, UsbModeError, UsbModeRoute,
    LEGACY_DTR_PULSE_MS,
};
pub use video_status::{InputStatusMonitor, VideoStatusEvent, DEFAULT_POLL_INTERVAL};
