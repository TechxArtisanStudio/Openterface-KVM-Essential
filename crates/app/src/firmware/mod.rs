//! Firmware flashing support for the `--preview` application.
//!
//! Two independent chip families are supported, mirroring the Openterface_QT
//! implementation:
//!
//! - [`wch`]: WCH control chips (CH32V208 / CH32F103 / CH32 and friends) over
//!   the USB ISP bootloader (VID 0x4348 / PID 0x55E0, bulk endpoints).
//! - [`ms`]: MS21xx video chip firmware stored in EEPROM (MS2109 / MS2109S) or
//!   SPI flash (MS2130S), accessed through HID feature reports.
//! - [`net`]: remote firmware index / binary download and version parsing.
//! - [`ui`]: the egui window with the WCH and MS chip pages.
//!
//! The protocol engines are transport-generic so the complete flashing flows
//! can be unit-tested without hardware.

pub mod ms;
pub mod net;
pub mod ui;
pub mod wch;
