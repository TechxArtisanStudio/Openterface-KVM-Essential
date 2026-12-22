//! USB host/target mode switching wrappers.

use openterface_kvm_essential_core_sys as sys;

use crate::chip::VideoChipController;
use crate::device::DeviceInfo;
use crate::hid::HidSession;
use crate::status::{check, CoreResult};
use crate::transport::SerialTransport;

/// USB role (`op_usb_mode_t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbMode {
    Unknown,
    Host,
    Target,
}

impl UsbMode {
    pub(crate) fn from_raw_value(raw: sys::op_usb_mode_t) -> Self {
        match raw {
            sys::OP_USB_MODE_HOST => UsbMode::Host,
            sys::OP_USB_MODE_TARGET => UsbMode::Target,
            _ => UsbMode::Unknown,
        }
    }

    pub(crate) fn to_raw(self) -> sys::op_usb_mode_t {
        match self {
            UsbMode::Unknown => sys::OP_USB_MODE_UNKNOWN,
            UsbMode::Host => sys::OP_USB_MODE_HOST,
            UsbMode::Target => sys::OP_USB_MODE_TARGET,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            UsbMode::Unknown => "unknown",
            UsbMode::Host => "host",
            UsbMode::Target => "target",
        }
    }
}

/// Safe wrapper around `op_usb_mode_endpoint_t`.
///
/// Binding stores raw pointers to the device/session/transport/controller
/// inside Core; callers must keep all bound objects alive for the lifetime
/// of the endpoint.
#[derive(Debug)]
pub struct UsbModeEndpoint {
    raw: sys::op_usb_mode_endpoint_t,
    cached_mode: UsbMode,
}

impl Default for UsbModeEndpoint {
    fn default() -> Self {
        Self::new()
    }
}

impl UsbModeEndpoint {
    pub fn new() -> Self {
        let mut raw = unsafe { std::mem::zeroed::<sys::op_usb_mode_endpoint_t>() };
        unsafe { sys::op_usb_mode_endpoint_init(&mut raw) };
        Self {
            raw,
            cached_mode: UsbMode::Unknown,
        }
    }

    pub fn as_mut_ptr(&mut self) -> *mut sys::op_usb_mode_endpoint_t {
        &mut self.raw
    }

    /// Bind the device metadata (must outlive this endpoint).
    pub fn bind_device(&mut self, device: &DeviceInfo) -> CoreResult<()> {
        check(unsafe { sys::op_usb_mode_endpoint_bind_device(&mut self.raw, device.as_ptr()) })
    }

    /// Bind an open HID session (must outlive this endpoint).
    pub fn bind_hid_session(&mut self, session: &HidSession) -> CoreResult<()> {
        check(unsafe {
            sys::op_usb_mode_endpoint_bind_hid_session(&mut self.raw, session.as_ptr())
        })
    }

    /// Bind a serial transport (must outlive this endpoint).
    pub fn bind_transport(&mut self, transport: &SerialTransport) -> CoreResult<()> {
        check(unsafe {
            sys::op_usb_mode_endpoint_bind_transport(self.raw_mut_ptr(), transport.as_mut_ptr())
        })
    }

    /// Bind a chip controller (must outlive this endpoint).
    pub fn bind_chip_controller(&mut self, controller: &VideoChipController) -> CoreResult<()> {
        check(unsafe {
            sys::op_usb_mode_endpoint_bind_chip_controller(self.raw_mut_ptr(), controller.as_ptr())
        })
    }

    fn raw_mut_ptr(&mut self) -> *mut sys::op_usb_mode_endpoint_t {
        &mut self.raw
    }

    /// Current cached mode as tracked by Core's endpoint struct is not
    /// directly readable as a Rust enum; `get` queries the provider instead.
    pub fn get(&mut self) -> CoreResult<UsbMode> {
        let mut mode: sys::op_usb_mode_t = sys::OP_USB_MODE_UNKNOWN;
        check(unsafe { sys::op_usb_mode_get(&mut self.raw, &mut mode) })?;
        self.cached_mode = UsbMode::from_raw_value(mode);
        Ok(self.cached_mode)
    }

    pub fn set(&mut self, mode: UsbMode) -> CoreResult<()> {
        check(unsafe { sys::op_usb_mode_set(&mut self.raw, mode.to_raw()) })?;
        self.cached_mode = mode;
        Ok(())
    }

    /// Last mode observed through [`UsbModeEndpoint::get`] / [`UsbModeEndpoint::set`].
    pub fn last_mode(&self) -> UsbMode {
        self.cached_mode
    }
}
