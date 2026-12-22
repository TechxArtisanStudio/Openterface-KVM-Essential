//! Safe device info ownership, profiles and chip/serial enums.

use std::ffi::{c_char, CStr, CString};
use std::ptr;

use openterface_kvm_essential_core_sys as sys;

use crate::chip::VideoChipKind;
use crate::status::{check, CoreError, CoreResult};

/// Interface flag bits (`OP_DEVICE_IF_*`).
pub mod interface {
    use openterface_kvm_essential_core_sys as sys;

    pub const NONE: u32 = 0;
    pub const HID: u32 = sys::OP_DEVICE_IF_HID;
    pub const SERIAL: u32 = sys::OP_DEVICE_IF_SERIAL;
    pub const CAMERA: u32 = sys::OP_DEVICE_IF_CAMERA;
    pub const AUDIO: u32 = sys::OP_DEVICE_IF_AUDIO;
}

/// Protocol flag bits (`OP_PROTOCOL_*`).
pub mod protocol_flags {
    use openterface_kvm_essential_core_sys as sys;

    pub const NONE: u32 = 0;
    pub const CH9329: u32 = sys::OP_PROTOCOL_CH9329;
    pub const CH32V208: u32 = sys::OP_PROTOCOL_CH32V208;
    pub const MS21XX_REGISTER: u32 = sys::OP_PROTOCOL_MS21XX_REGISTER;
}

/// Capability ids (`OP_CAPABILITY_*`), passed to [`DeviceInfo::has_capability`].
pub mod capability {
    use openterface_kvm_essential_core_sys as sys;

    pub const INPUT_KEYBOARD: u32 = sys::OP_CAPABILITY_INPUT_KEYBOARD;
    pub const INPUT_MOUSE_ABSOLUTE: u32 = sys::OP_CAPABILITY_INPUT_MOUSE_ABSOLUTE;
    pub const INPUT_MOUSE_RELATIVE: u32 = sys::OP_CAPABILITY_INPUT_MOUSE_RELATIVE;
    pub const INPUT_MEDIA: u32 = sys::OP_CAPABILITY_INPUT_MEDIA;
    pub const INPUT_MACRO: u32 = sys::OP_CAPABILITY_INPUT_MACRO;
    pub const DEVICE_INFO: u32 = sys::OP_CAPABILITY_DEVICE_INFO;
    pub const DEVICE_LOCK_LEDS: u32 = sys::OP_CAPABILITY_DEVICE_LOCK_LEDS;
    pub const VIDEO_CAPTURE: u32 = sys::OP_CAPABILITY_VIDEO_CAPTURE;
    pub const VIDEO_INPUT_STATUS: u32 = sys::OP_CAPABILITY_VIDEO_INPUT_STATUS;
    pub const USB_ROLE_SWITCH: u32 = sys::OP_CAPABILITY_USB_ROLE_SWITCH;
    pub const SERIAL_BAUD_SWITCH: u32 = sys::OP_CAPABILITY_SERIAL_BAUD_SWITCH;
    pub const CHIP_REGISTER_ACCESS: u32 = sys::OP_CAPABILITY_CHIP_REGISTER_ACCESS;
    pub const FIRMWARE_INFO: u32 = sys::OP_CAPABILITY_FIRMWARE_INFO;
    pub const FIRMWARE_UPDATE: u32 = sys::OP_CAPABILITY_FIRMWARE_UPDATE;
    pub const AUDIO_CAPTURE: u32 = sys::OP_CAPABILITY_AUDIO_CAPTURE;
}

/// Device family (`op_device_family_t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceFamily {
    Unknown,
    MiniKvm,
    KvmGo,
    KeyMod,
}

impl DeviceFamily {
    pub fn from_raw(raw: sys::op_device_family_t) -> Self {
        match raw {
            sys::OP_DEVICE_FAMILY_MINI_KVM => DeviceFamily::MiniKvm,
            sys::OP_DEVICE_FAMILY_KVM_GO => DeviceFamily::KvmGo,
            sys::OP_DEVICE_FAMILY_KEYMOD => DeviceFamily::KeyMod,
            _ => DeviceFamily::Unknown,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            DeviceFamily::Unknown => "Unknown",
            DeviceFamily::MiniKvm => "Mini KVM",
            DeviceFamily::KvmGo => "KVM Go",
            DeviceFamily::KeyMod => "KeyMod",
        }
    }
}

/// Serial controller chip kind (`op_serial_chip_type_t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SerialChipKind {
    Unknown,
    Ch9329,
    Ch32v208,
}

impl SerialChipKind {
    pub fn from_raw(raw: sys::op_serial_chip_type_t) -> Self {
        match raw {
            sys::OP_SERIAL_CHIP_CH9329 => SerialChipKind::Ch9329,
            sys::OP_SERIAL_CHIP_CH32V208 => SerialChipKind::Ch32v208,
            _ => SerialChipKind::Unknown,
        }
    }

    pub fn to_raw(self) -> sys::op_serial_chip_type_t {
        match self {
            SerialChipKind::Unknown => sys::OP_SERIAL_CHIP_UNKNOWN,
            SerialChipKind::Ch9329 => sys::OP_SERIAL_CHIP_CH9329,
            SerialChipKind::Ch32v208 => sys::OP_SERIAL_CHIP_CH32V208,
        }
    }

    /// `op_serial_chip_detect()` from USB VID/PID.
    pub fn from_vid_pid(vendor_id: u16, product_id: u16) -> Self {
        Self::from_raw(unsafe { sys::op_serial_chip_detect(vendor_id, product_id) })
    }

    pub fn label(self) -> &'static str {
        match self {
            SerialChipKind::Unknown => "Unknown",
            SerialChipKind::Ch9329 => "CH9329",
            SerialChipKind::Ch32v208 => "CH32V208",
        }
    }

    pub fn supports_baudrate(self, baudrate: u32) -> bool {
        unsafe { sys::op_serial_chip_supports_baudrate(self.to_raw(), baudrate) }
    }

    pub fn default_baudrate(self) -> u32 {
        unsafe { sys::op_serial_chip_default_baudrate(self.to_raw()) }
    }

    pub fn supports_command_config(self) -> bool {
        unsafe { sys::op_serial_chip_supports_command_config(self.to_raw()) }
    }

    pub fn supports_usb_switch(self) -> bool {
        unsafe { sys::op_serial_chip_supports_usb_switch(self.to_raw()) }
    }

    pub fn alternate_baudrate(self, current: u32) -> u32 {
        unsafe { sys::op_serial_chip_alternate_baudrate(self.to_raw(), current) }
    }
}

fn set_cstr<const N: usize>(buf: &mut [c_char; N], value: &str) {
    buf.fill(0);
    let bytes = value.as_bytes();
    let count = bytes.len().min(N.saturating_sub(1));
    for (slot, &byte) in buf.iter_mut().zip(bytes[..count].iter()) {
        *slot = byte as c_char;
    }
}

fn read_cstr<const N: usize>(buf: &[c_char; N]) -> String {
    let mut bytes = Vec::with_capacity(N);
    for &c in buf {
        if c == 0 {
            break;
        }
        bytes.push(c as u8);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Owned copy of `op_device_info_t` with safe accessors.
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    raw: sys::op_device_info_t,
}

impl Default for DeviceInfo {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceInfo {
    /// Zero-initialize through `op_device_info_init`.
    pub fn new() -> Self {
        let mut raw = std::mem::MaybeUninit::<sys::op_device_info_t>::zeroed();
        let raw = unsafe {
            sys::op_device_info_init(raw.as_mut_ptr());
            raw.assume_init()
        };
        Self { raw }
    }

    /// Copy from a raw Core device struct (used by backend callbacks).
    pub fn from_ffi(raw: &sys::op_device_info_t) -> Self {
        // `op_device_info_t` is plain C data (no destructor); bitwise copy is fine.
        Self {
            raw: unsafe { ptr::read(raw) },
        }
    }

    pub fn as_ptr(&self) -> *const sys::op_device_info_t {
        &self.raw
    }

    pub fn as_mut_ptr(&mut self) -> *mut sys::op_device_info_t {
        &mut self.raw
    }

    pub fn raw(&self) -> &sys::op_device_info_t {
        &self.raw
    }

    pub fn raw_mut(&mut self) -> &mut sys::op_device_info_t {
        &mut self.raw
    }

    pub fn vendor_id(&self) -> u16 {
        self.raw.vendor_id
    }

    pub fn product_id(&self) -> u16 {
        self.raw.product_id
    }

    pub fn interface_flags(&self) -> u32 {
        self.raw.interface_flags
    }

    pub fn protocol_flags(&self) -> u32 {
        self.raw.protocol_flags
    }

    pub fn chip_hint(&self) -> VideoChipKind {
        VideoChipKind::from_raw(self.raw.chip_hint)
    }

    pub fn default_baudrate(&self) -> u32 {
        self.raw.default_baudrate
    }

    pub fn capabilities(&self) -> u64 {
        self.raw.capabilities
    }

    pub fn device_id(&self) -> String {
        read_cstr(&self.raw.device_id)
    }

    pub fn profile_id(&self) -> String {
        read_cstr(&self.raw.profile_id)
    }

    pub fn port_chain(&self) -> String {
        read_cstr(&self.raw.port_chain)
    }

    pub fn hid_path(&self) -> String {
        read_cstr(&self.raw.hid_path)
    }

    pub fn serial_path(&self) -> String {
        read_cstr(&self.raw.serial_path)
    }

    pub fn camera_path(&self) -> String {
        read_cstr(&self.raw.camera_path)
    }

    pub fn audio_path(&self) -> String {
        read_cstr(&self.raw.audio_path)
    }

    pub fn set_vendor_product(&mut self, vendor_id: u16, product_id: u16) -> &mut Self {
        self.raw.vendor_id = vendor_id;
        self.raw.product_id = product_id;
        self
    }

    pub fn set_interface_flags(&mut self, flags: u32) -> &mut Self {
        self.raw.interface_flags = flags;
        self
    }

    pub fn set_protocol_flags(&mut self, flags: u32) -> &mut Self {
        self.raw.protocol_flags = flags;
        self
    }

    pub fn set_chip_hint(&mut self, kind: VideoChipKind) -> &mut Self {
        self.raw.chip_hint = kind.to_raw();
        self
    }

    pub fn set_default_baudrate(&mut self, baudrate: u32) -> &mut Self {
        self.raw.default_baudrate = baudrate;
        self
    }

    pub fn set_capabilities(&mut self, capabilities: u64) -> &mut Self {
        self.raw.capabilities = capabilities;
        self
    }

    pub fn set_device_id(&mut self, value: &str) -> &mut Self {
        set_cstr(&mut self.raw.device_id, value);
        self
    }

    pub fn set_profile_id(&mut self, value: &str) -> &mut Self {
        set_cstr(&mut self.raw.profile_id, value);
        self
    }

    pub fn set_port_chain(&mut self, value: &str) -> &mut Self {
        set_cstr(&mut self.raw.port_chain, value);
        self
    }

    pub fn set_hid_path(&mut self, value: &str) -> &mut Self {
        set_cstr(&mut self.raw.hid_path, value);
        self
    }

    pub fn set_serial_path(&mut self, value: &str) -> &mut Self {
        set_cstr(&mut self.raw.serial_path, value);
        self
    }

    pub fn set_camera_path(&mut self, value: &str) -> &mut Self {
        set_cstr(&mut self.raw.camera_path, value);
        self
    }

    pub fn set_audio_path(&mut self, value: &str) -> &mut Self {
        set_cstr(&mut self.raw.audio_path, value);
        self
    }

    pub fn has_interface(&self, flag: u32) -> bool {
        unsafe { sys::op_device_info_has_interface(&self.raw, flag) != 0 }
    }

    pub fn has_capability(&self, capability: u32) -> bool {
        unsafe { sys::op_device_info_has_capability(&self.raw, capability) != 0 }
    }

    pub fn has_protocol(&self, flag: u32) -> bool {
        self.raw.protocol_flags & flag != 0
    }
}

/// Owned snapshot of `op_device_profile_t` from the Core profile registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileInfo {
    pub id: String,
    pub display_name: String,
    pub family: DeviceFamily,
    pub vendor_id: u16,
    pub product_id: u16,
    pub interface_flags: u32,
    pub protocol_flags: u32,
    pub default_baudrate: u32,
    pub chip_hint: VideoChipKind,
    pub capabilities: u64,
}

impl ProfileInfo {
    fn from_raw(raw: &sys::op_device_profile_t) -> Self {
        Self {
            id: read_cstr(&raw.profile_id),
            display_name: read_cstr(&raw.display_name),
            family: DeviceFamily::from_raw(raw.family),
            vendor_id: raw.vendor_id,
            product_id: raw.product_id,
            interface_flags: raw.interface_flags,
            protocol_flags: raw.protocol_flags,
            default_baudrate: raw.default_baudrate,
            chip_hint: VideoChipKind::from_raw(raw.chip_hint),
            capabilities: raw.capabilities,
        }
    }
}

/// Look up a profile by id (e.g. `"mini-kvm"`, `"kvm-go-gen3"`, `"kvm-go-v3"`).
pub fn find_profile_by_id(profile_id: &str) -> Option<ProfileInfo> {
    let id = CString::new(profile_id).ok()?;
    let ptr = unsafe { sys::op_profile_find_by_id(id.as_ptr()) };
    if ptr.is_null() {
        None
    } else {
        Some(ProfileInfo::from_raw(unsafe { &*ptr }))
    }
}

/// Match a profile from USB VID/PID and interface flags.
pub fn match_profile(vendor_id: u16, product_id: u16, interface_flags: u32) -> Option<ProfileInfo> {
    let ptr = unsafe { sys::op_profile_match(vendor_id, product_id, interface_flags) };
    if ptr.is_null() {
        None
    } else {
        Some(ProfileInfo::from_raw(unsafe { &*ptr }))
    }
}

/// Match a profile using the additional chip hint.
pub fn match_profile_with_hint(
    vendor_id: u16,
    product_id: u16,
    interface_flags: u32,
    chip_hint: VideoChipKind,
) -> Option<ProfileInfo> {
    let ptr = unsafe {
        sys::op_profile_match_with_hint(vendor_id, product_id, interface_flags, chip_hint.to_raw())
    };
    if ptr.is_null() {
        None
    } else {
        Some(ProfileInfo::from_raw(unsafe { &*ptr }))
    }
}

/// Apply a profile to a device struct using `op_profile_apply_to_device`.
pub fn apply_profile(profile: &ProfileInfo, device: &mut DeviceInfo) -> CoreResult<()> {
    let profile_raw = unsafe {
        let ptr = sys::op_profile_find_by_id(
            CString::new(profile.id.as_str())
                .map_err(|_| CoreError::InvalidArgument("profile id contains NUL".into()))?
                .as_ptr(),
        );
        if ptr.is_null() {
            return Err(CoreError::InvalidArgument(format!(
                "profile not found: {}",
                profile.id
            )));
        }
        &*ptr
    };
    check(unsafe { sys::op_profile_apply_to_device(profile_raw, device.as_mut_ptr()) })
}

/// Convert a C string pointer into an owned `String`.
pub(crate) unsafe fn cstr_to_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        String::new()
    } else {
        CStr::from_ptr(ptr).to_string_lossy().into_owned()
    }
}
