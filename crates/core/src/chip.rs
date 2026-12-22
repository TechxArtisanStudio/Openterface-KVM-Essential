//! Video chip detection, register map and chip controller wrappers.

use std::ptr;

use openterface_kvm_essential_core_sys as sys;

use crate::hid::HidSession;
use crate::status::{check, CoreError, CoreResult};
use crate::transport::SerialTransport;
use crate::usb_mode::UsbMode;

/// Video bridge chip kind (`op_video_chip_kind_t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum VideoChipKind {
    #[default]
    Unknown,
    Ms2109,
    Ms2109s,
    Ms2130s,
}

impl VideoChipKind {
    pub fn from_raw(raw: sys::op_video_chip_kind_t) -> Self {
        match raw {
            sys::OP_VIDEO_CHIP_MS2109 => VideoChipKind::Ms2109,
            sys::OP_VIDEO_CHIP_MS2109S => VideoChipKind::Ms2109s,
            sys::OP_VIDEO_CHIP_MS2130S => VideoChipKind::Ms2130s,
            _ => VideoChipKind::Unknown,
        }
    }

    pub fn to_raw(self) -> sys::op_video_chip_kind_t {
        match self {
            VideoChipKind::Unknown => sys::OP_VIDEO_CHIP_UNKNOWN,
            VideoChipKind::Ms2109 => sys::OP_VIDEO_CHIP_MS2109,
            VideoChipKind::Ms2109s => sys::OP_VIDEO_CHIP_MS2109S,
            VideoChipKind::Ms2130s => sys::OP_VIDEO_CHIP_MS2130S,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            VideoChipKind::Unknown => "Unknown",
            VideoChipKind::Ms2109 => "MS2109",
            VideoChipKind::Ms2109s => "MS2109S",
            VideoChipKind::Ms2130s => "MS2130S",
        }
    }

    /// Detect the chip from device metadata via `op_video_chip_detect_from_device`.
    pub fn detect_from_device(device: &crate::device::DeviceInfo) -> Self {
        Self::from_raw(unsafe { sys::op_video_chip_detect_from_device(device.as_ptr()) })
    }

    /// Register map for this chip kind.
    pub fn register_map(self) -> CoreResult<ChipRegisters> {
        ChipRegisters::for_chip(self)
    }
}

/// Owned copy of `op_video_chip_register_set_t`.
#[derive(Debug, Clone, Copy)]
pub struct ChipRegisters {
    raw: sys::op_video_chip_register_set_t,
}

impl Default for ChipRegisters {
    fn default() -> Self {
        Self::raw_zeroed()
    }
}

impl ChipRegisters {
    fn raw_zeroed() -> Self {
        Self {
            raw: unsafe { std::mem::zeroed() },
        }
    }

    fn from_raw(raw: sys::op_video_chip_register_set_t) -> Self {
        Self { raw }
    }

    /// Look up the register map for `kind` through `op_video_chip_get_register_set`.
    pub fn for_chip(kind: VideoChipKind) -> CoreResult<Self> {
        let mut registers = Self::raw_zeroed();
        let ok = unsafe { sys::op_video_chip_get_register_set(kind.to_raw(), &mut registers.raw) };
        if ok == 0 {
            return Err(CoreError::Status(crate::Status::NotFound));
        }
        Ok(registers)
    }

    pub fn raw(&self) -> &sys::op_video_chip_register_set_t {
        &self.raw
    }

    pub fn hdmi_status(&self) -> u16 {
        self.raw.hdmi_status
    }

    pub fn gpio0(&self) -> u16 {
        self.raw.gpio0
    }

    pub fn spdifout(&self) -> u16 {
        self.raw.spdifout
    }

    pub fn firmware_version(&self) -> [u16; 4] {
        self.raw.firmware_version
    }

    pub fn width(&self) -> u32 {
        u32::from(self.raw.width_h) << 8 | u32::from(self.raw.width_l)
    }

    pub fn height(&self) -> u32 {
        u32::from(self.raw.height_h) << 8 | u32::from(self.raw.height_l)
    }

    pub fn fps(&self) -> u32 {
        u32::from(self.raw.fps_h) << 8 | u32::from(self.raw.fps_l)
    }

    pub fn pixel_clock(&self) -> u32 {
        u32::from(self.raw.pixel_clock_h) << 8 | u32::from(self.raw.pixel_clock_l)
    }
}

/// RAII wrapper for `op_video_chip_controller_t`.
///
/// The controller stores a pointer to the HID session it was created from;
/// keep [`HidSession`] alive longer than the controller.
pub struct VideoChipController {
    raw: *mut sys::op_video_chip_controller_t,
}

impl VideoChipController {
    pub fn create(session: &HidSession) -> CoreResult<Self> {
        let mut raw = ptr::null_mut();
        check(unsafe { sys::op_video_chip_controller_create(session.as_ptr(), &mut raw) })?;
        if raw.is_null() {
            return Err(CoreError::Ffi("null video chip controller"));
        }
        Ok(Self { raw })
    }

    pub fn as_ptr(&self) -> *mut sys::op_video_chip_controller_t {
        self.raw
    }

    /// Bind a serial transport used by some USB-mode providers.
    pub fn set_transport(&self, transport: &SerialTransport) -> CoreResult<()> {
        check(unsafe {
            sys::op_video_chip_controller_set_transport(self.raw, transport.as_mut_ptr())
        })
    }

    pub fn detect(&self) -> CoreResult<VideoChipKind> {
        let mut kind = VideoChipKind::Unknown.to_raw();
        check(unsafe { sys::op_video_chip_controller_detect(self.raw, &mut kind) })?;
        Ok(VideoChipKind::from_raw(kind))
    }

    pub fn register_set(&self) -> CoreResult<ChipRegisters> {
        let mut registers = ChipRegisters::raw_zeroed();
        check(unsafe {
            sys::op_video_chip_controller_get_register_set(self.raw, &mut registers.raw)
        })?;
        Ok(registers)
    }

    pub fn read_register(&self, address: u16) -> CoreResult<u8> {
        let mut value = 0u8;
        check(unsafe {
            sys::op_video_chip_controller_read_register(self.raw, address, &mut value)
        })?;
        Ok(value)
    }

    pub fn write_register(&self, address: u16, value: u8) -> CoreResult<()> {
        check(unsafe { sys::op_video_chip_controller_write_register(self.raw, address, value) })
    }

    pub fn get_usb_mode(&self) -> CoreResult<UsbMode> {
        let mut raw: sys::op_usb_mode_t = sys::OP_USB_MODE_UNKNOWN;
        check(unsafe { sys::op_video_chip_controller_get_usb_mode(self.raw, &mut raw) })?;
        Ok(UsbMode::from_raw_value(raw))
    }

    pub fn set_usb_mode(&self, mode: UsbMode) -> CoreResult<()> {
        check(unsafe { sys::op_video_chip_controller_set_usb_mode(self.raw, mode.to_raw()) })
    }
}

impl Drop for VideoChipController {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { sys::op_video_chip_controller_destroy(self.raw) };
            self.raw = ptr::null_mut();
        }
    }
}

/// Raw bytes of a `ChipRegisters` for tests/debugging.
impl ChipRegisters {
    pub fn from_ffi(raw: &sys::op_video_chip_register_set_t) -> Self {
        Self::from_raw(unsafe { ptr::read(raw) })
    }
}
