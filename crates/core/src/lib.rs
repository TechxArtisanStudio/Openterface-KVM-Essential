//! Safe wrappers, backend bridging and device helpers for `Openterface_Core`.
//!
//! Layout:
//! - [`status`] / [`version`]: status mapping and Core version queries
//! - [`device`]: owned `DeviceInfo` builder, profiles and chip/serial enums
//! - [`backend`]: `HidBackend` / `SerialBackend` traits and vtable bridge
//! - [`hid`], [`chip`], [`video_status`], [`usb_mode`], [`transport`]:
//!   RAII wrappers around Core native APIs
//! - [`input`] / [`protocol`] / [`stream`]: packet builders and CH9329 parsing
//! - [`mock`]: in-process mock backends for tests (Phase 0+ integration tests)

pub mod backend;
pub mod chip;
pub mod device;
pub mod hid;
pub mod input;
pub mod mock;
pub mod protocol;
pub mod status;
pub mod stream;
pub mod transport;
pub mod usb_mode;
pub mod version;
pub mod video_status;

pub use backend::{register_backends, BackendRegistration, HidBackend, SerialBackend};
pub use chip::{ChipRegisters, VideoChipController, VideoChipKind};
pub use device::{
    capability, interface, protocol_flags, DeviceFamily, DeviceInfo, ProfileInfo, SerialChipKind,
};
pub use hid::HidSession;
pub use status::{check, CoreError, CoreResult, Status};
pub use transport::SerialTransport;
pub use usb_mode::{UsbMode, UsbModeEndpoint};
pub use version::{core_native_version, core_version, core_version_string, Version};
pub use video_status::{VideoInputStatus, VideoStatusPoller};

// Re-export raw bindgen types for crates that need low-level access.
pub use openterface_kvm_essential_core_sys as sys;
