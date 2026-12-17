//! Device enumeration and pure matching rules.
//!
//! Phase 0 spike implementations:
//! - macOS: parses `system_profiler SPUSBDataType -json` (replaced by IOKit in
//!   Phase 2 if needed; see `docs/platform-notes.md`)
//! - Linux: sysfs `/sys/bus/usb/devices`
//! - Windows: PowerShell `Win32_PnPEntity` CIM query
//!
//! The VID/PID classification logic in [`identify`] is pure and covered by
//! host-independent unit tests.

pub mod enumerate;
pub mod identify;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod usb_parse;

pub use enumerate::{backend_name, enumerate_usb, UsbDevice};
pub use identify::{identify, DeviceIdentity, DeviceRole, Generation};

/// Register the host OS's real HID and serial backends with Core.
///
/// Returns the enumeration backend label on success (e.g. `"iokit+posix"`).
/// Non-macOS hosts currently have no real backend implementation in Phase 0.
pub fn register_host_backends() -> openterface_core::CoreResult<&'static str> {
    #[cfg(target_os = "macos")]
    {
        macos::register()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(openterface_core::CoreError::Status(
            openterface_core::Status::NotSupported,
        ))
    }
}
