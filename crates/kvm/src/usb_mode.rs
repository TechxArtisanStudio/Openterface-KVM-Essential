//! USB host/target role switching.
//!
//! Wraps Core's `op_usb_mode_endpoint_*` / `op_usb_mode_get/set` providers
//! and chooses the route the legacy host did:
//!
//! - **CH32V208** (`1A86:FE0C`, KVM-GO family): serial command `0x17`
//!   through Core's serial provider (`device` + `transport` bound, no chip
//!   controller so the serial provider is selected first).
//! - **MS21xx register**: HID `SPDIFOUT` bit through Core's MS21xx provider
//!   (`chip_controller` bound; bit `0x10` for firmware `< 24081309`,
//!   otherwise `0x01`).
//! - **Legacy CH9329** (Mini-KVM): the MS21xx register switch followed by a
//!   DTR pulse (`DTR` asserted for 500 ms then released, mirroring
//!   `SerialPortManager::restartSwitchableUSB`). The Core transport vtable
//!   has no modem-line control, so the pulse is delegated to a
//!   platform-provided [`DtrPulse`] hook.

use std::marker::PhantomData;
use std::sync::Arc;

use openterface_kvm_essential_core::{
    protocol_flags, CoreError, DeviceInfo, SerialTransport, Status, UsbMode, UsbModeEndpoint,
    VideoChipKind,
};
use thiserror::Error;

use crate::chip::ChipSession;

/// Hold time for the legacy DTR pulse (matches the Qt `restartSwitchableUSB`
/// 500 ms timer).
pub const LEGACY_DTR_PULSE_MS: u64 = 500;

/// Platform hook toggling DTR on a serial callout device.
pub trait DtrPulse: Send + Sync {
    /// Assert DTR, wait `hold_ms`, then deassert DTR. Returns `true` when
    /// both transitions succeeded.
    fn pulse(&self, serial_path: &str, hold_ms: u64) -> bool;
}

impl<F> DtrPulse for F
where
    F: Fn(&str, u64) -> bool + Send + Sync,
{
    fn pulse(&self, serial_path: &str, hold_ms: u64) -> bool {
        self(serial_path, hold_ms)
    }
}

/// Selected USB role-switch transport path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbModeRoute {
    /// CH32V208 serial command `0x17` via Core's serial provider.
    SerialCommand,
    /// MS21xx SPDIFOUT register via Core's HID register provider.
    ChipRegister,
    /// MS21xx register switch followed by a legacy serial DTR pulse.
    ChipRegisterWithDtrPulse,
    /// No matching Core provider / capability.
    Unsupported,
}

impl UsbModeRoute {
    pub fn label(self) -> &'static str {
        match self {
            UsbModeRoute::SerialCommand => "serial_command",
            UsbModeRoute::ChipRegister => "chip_register",
            UsbModeRoute::ChipRegisterWithDtrPulse => "chip_register+dtr_pulse",
            UsbModeRoute::Unsupported => "unsupported",
        }
    }
}

/// Result of a successful [`UsbModeController::set`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbModeChange {
    pub mode: UsbMode,
    pub route: UsbModeRoute,
    /// `Some(success)` for [`UsbModeRoute::ChipRegisterWithDtrPulse`],
    /// `None` for routes without a DTR pulse.
    pub dtr_pulsed: Option<bool>,
}

/// USB mode operation failure.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum UsbModeError {
    #[error("USB role switching is not supported for this device")]
    Unsupported,
    #[error("missing chip session for MS21xx USB switch")]
    MissingChipSession,
    #[error("missing serial transport for CH32V208 USB switch")]
    MissingTransport,
    #[error("invalid USB mode: {0}")]
    InvalidMode(String),
    #[error("USB mode operation failed: {0}")]
    Status(Status),
    #[error("ffi invariant violated: {0}")]
    Ffi(&'static str),
}

impl From<CoreError> for UsbModeError {
    fn from(error: CoreError) -> Self {
        match error {
            CoreError::Status(status) => UsbModeError::Status(status),
            CoreError::InvalidArgument(message) => UsbModeError::InvalidMode(message),
            CoreError::Ffi(message) => UsbModeError::Ffi(message),
        }
    }
}

/// Choose the role-switch route from device metadata and available handles.
///
/// CH32V208 with an open serial transport wins even when a chip session is
/// also available (legacy app preference); otherwise the MS21xx register
/// path is used, with a DTR pulse only for CH9329 devices that have both a
/// serial path and a pulse hook.
pub fn select_route(
    device: &DeviceInfo,
    has_chip_session: bool,
    has_serial_transport: bool,
    has_dtr_pulse: bool,
) -> UsbModeRoute {
    if has_serial_transport && device.has_protocol(protocol_flags::CH32V208) {
        return UsbModeRoute::SerialCommand;
    }
    let chip_available = has_chip_session
        && (device.has_protocol(protocol_flags::MS21XX_REGISTER)
            || VideoChipKind::detect_from_device(device) != VideoChipKind::Unknown);
    if chip_available {
        if device.has_protocol(protocol_flags::CH9329) && has_dtr_pulse {
            return UsbModeRoute::ChipRegisterWithDtrPulse;
        }
        return UsbModeRoute::ChipRegister;
    }
    UsbModeRoute::Unsupported
}

/// Bound USB mode endpoint plus route and DTR-pulse configuration.
///
/// The endpoint stores raw Core pointers; the borrow lifetime `'a` keeps the
/// bound `DeviceInfo` / `ChipSession` / `SerialTransport` alive while the
/// controller exists.
pub struct UsbModeController<'a> {
    endpoint: UsbModeEndpoint,
    route: UsbModeRoute,
    serial_path: Option<String>,
    dtr: Option<Arc<dyn DtrPulse>>,
    dtr_hold_ms: u64,
    _borrow: PhantomData<&'a ()>,
}

impl std::fmt::Debug for UsbModeController<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UsbModeController")
            .field("route", &self.route)
            .field("serial_path", &self.serial_path)
            .field("has_dtr", &self.dtr.is_some())
            .field("dtr_hold_ms", &self.dtr_hold_ms)
            .finish()
    }
}

impl<'a> UsbModeController<'a> {
    /// Bind an endpoint for `device`, choosing the route from the supplied
    /// handles. `chip` should be a session opened from `device` (whole-device
    /// `DeviceInfo`) so its capability flags pass Core's validation.
    pub fn bind(
        device: &'a DeviceInfo,
        chip: Option<&'a ChipSession>,
        transport: Option<&'a SerialTransport>,
        serial_path: Option<&str>,
        dtr: Option<Arc<dyn DtrPulse>>,
    ) -> Result<Self, UsbModeError> {
        let has_dtr = dtr.is_some() && serial_path.is_some();
        let route = select_route(device, chip.is_some(), transport.is_some(), has_dtr);
        let mut endpoint = UsbModeEndpoint::new();
        match route {
            UsbModeRoute::SerialCommand => {
                let transport = transport.ok_or(UsbModeError::MissingTransport)?;
                endpoint.bind_device(device)?;
                endpoint.bind_transport(transport)?;
            }
            UsbModeRoute::ChipRegister | UsbModeRoute::ChipRegisterWithDtrPulse => {
                let chip = chip.ok_or(UsbModeError::MissingChipSession)?;
                // Binding the chip controller also binds its HID session and
                // sets the endpoint device to the session's device info.
                endpoint.bind_chip_controller(chip.controller())?;
            }
            UsbModeRoute::Unsupported => return Err(UsbModeError::Unsupported),
        }
        Ok(Self {
            endpoint,
            route,
            serial_path: serial_path.map(str::to_string),
            dtr,
            dtr_hold_ms: LEGACY_DTR_PULSE_MS,
            _borrow: PhantomData,
        })
    }

    /// Override the DTR pulse hold time (ms).
    pub fn with_dtr_hold_ms(mut self, hold_ms: u64) -> Self {
        self.dtr_hold_ms = hold_ms;
        self
    }

    pub fn route(&self) -> UsbModeRoute {
        self.route
    }

    pub fn dtr_hold_ms(&self) -> u64 {
        self.dtr_hold_ms
    }

    /// Query the current USB role through the bound Core provider.
    pub fn get(&mut self) -> Result<UsbMode, UsbModeError> {
        self.endpoint.get().map_err(UsbModeError::from)
    }

    /// Set the USB role through the bound Core provider; the legacy path
    /// pulses DTR after a successful register write.
    pub fn set(&mut self, mode: UsbMode) -> Result<UsbModeChange, UsbModeError> {
        if !matches!(mode, UsbMode::Host | UsbMode::Target) {
            return Err(UsbModeError::InvalidMode(mode.label().to_string()));
        }
        self.endpoint.set(mode)?;
        let dtr_pulsed = if self.route == UsbModeRoute::ChipRegisterWithDtrPulse {
            let pulsed = match (self.dtr.as_deref(), self.serial_path.as_deref()) {
                (Some(dtr), Some(path)) => dtr.pulse(path, self.dtr_hold_ms),
                _ => false,
            };
            Some(pulsed)
        } else {
            None
        };
        Ok(UsbModeChange {
            mode,
            route: self.route,
            dtr_pulsed,
        })
    }

    /// Last mode observed through `get`/`set` on the endpoint cache.
    pub fn last_mode(&self) -> UsbMode {
        self.endpoint.last_mode()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(protocol: u32, chip_hint: Option<VideoChipKind>) -> DeviceInfo {
        let mut info = DeviceInfo::new();
        info.set_protocol_flags(protocol);
        if let Some(chip) = chip_hint {
            info.set_chip_hint(chip);
        }
        info
    }

    #[test]
    fn serial_command_preferred_for_ch32v208_with_transport() {
        let info = device(
            protocol_flags::CH32V208 | protocol_flags::MS21XX_REGISTER,
            Some(VideoChipKind::Ms2130s),
        );
        assert_eq!(
            select_route(&info, true, true, false),
            UsbModeRoute::SerialCommand
        );
    }

    #[test]
    fn chip_register_used_without_serial_transport() {
        let info = device(
            protocol_flags::CH32V208 | protocol_flags::MS21XX_REGISTER,
            Some(VideoChipKind::Ms2130s),
        );
        assert_eq!(
            select_route(&info, true, false, false),
            UsbModeRoute::ChipRegister
        );
        // CH32V208 only needs the transport for the serial command route.
        assert_eq!(
            select_route(&info, false, true, false),
            UsbModeRoute::SerialCommand
        );
        // Without either handle no provider can be bound.
        assert_eq!(
            select_route(&info, false, false, false),
            UsbModeRoute::Unsupported
        );
    }

    #[test]
    fn legacy_ch9329_adds_dtr_pulse_when_available() {
        let info = device(
            protocol_flags::CH9329 | protocol_flags::MS21XX_REGISTER,
            Some(VideoChipKind::Ms2109),
        );
        assert_eq!(
            select_route(&info, true, false, true),
            UsbModeRoute::ChipRegisterWithDtrPulse
        );
        assert_eq!(
            select_route(&info, true, false, false),
            UsbModeRoute::ChipRegister
        );
        // Without a chip session the register provider cannot be selected.
        assert_eq!(
            select_route(&info, false, false, true),
            UsbModeRoute::Unsupported
        );
    }

    #[test]
    fn chip_only_device_routes_to_chip_register() {
        let info = device(
            protocol_flags::MS21XX_REGISTER,
            Some(VideoChipKind::Ms2109s),
        );
        assert_eq!(
            select_route(&info, true, false, false),
            UsbModeRoute::ChipRegister
        );
        // Detection can fall back to VID/PID or the HID path.
        let mut by_pid = DeviceInfo::new();
        by_pid.set_vendor_product(0x345F, 0x2132);
        assert_eq!(
            select_route(&by_pid, true, false, false),
            UsbModeRoute::ChipRegister
        );
    }

    #[test]
    fn unknown_protocol_is_unsupported() {
        let info = device(protocol_flags::CH9329, None);
        assert_eq!(
            select_route(&info, false, false, false),
            UsbModeRoute::Unsupported
        );
        assert_eq!(
            select_route(&info, false, true, true),
            UsbModeRoute::Unsupported
        );
    }
}
