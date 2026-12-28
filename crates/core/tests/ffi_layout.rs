//! FFI layout, version, profile and device-helper sanity tests.

use std::mem::size_of;

use openterface_kvm_essential_core::chip::ChipRegisters;
use openterface_kvm_essential_core::device::{
    capability, find_profile_by_id, interface, match_profile, protocol_flags, DeviceFamily,
};
use openterface_kvm_essential_core::sys;
use openterface_kvm_essential_core::{
    core_native_version, core_version, core_version_string, DeviceInfo, SerialChipKind,
    VideoChipKind,
};

#[test]
fn core_version_is_consistent() {
    let version = core_version();
    assert_eq!((version.major, version.minor, version.patch), (0, 1, 0));
    let text = core_version_string();
    assert!(!text.is_empty());
    assert!(text.starts_with("0.1"));
    let native = core_native_version();
    assert_eq!((native.major, native.minor, native.patch), (0, 1, 0));
}

#[test]
fn raw_struct_sizes_match_c_layout() {
    // op_device_info_t: 7 * 512-ish byte char arrays + scalars, see device.h.
    assert_eq!(size_of::<sys::op_device_info_t>(), 2336);
    assert_eq!(size_of::<sys::op_version_t>(), 12);
    assert_eq!(size_of::<sys::op_video_input_status_t>(), 16);
    assert_eq!(size_of::<sys::op_ch9329_parsed_packet_t>(), 5 + 255 + 4);
    assert_eq!(size_of::<sys::op_ch9329_get_info_t>(), 5);
}

#[test]
fn device_info_builder_roundtrip() {
    let mut device = DeviceInfo::new();
    assert_eq!(device.vendor_id(), 0);
    assert_eq!(device.product_id(), 0);
    assert!(!device.has_interface(interface::HID));

    device
        .set_vendor_product(0x534D, 0x2109)
        .set_hid_path("hid#vid_534d&pid_2109")
        .set_camera_path("/dev/video0")
        .set_serial_path("/dev/ttyACM0")
        .set_interface_flags(interface::HID | interface::CAMERA | interface::AUDIO)
        .set_chip_hint(VideoChipKind::Ms2109);

    assert_eq!(device.vendor_id(), 0x534D);
    assert_eq!(device.product_id(), 0x2109);
    assert_eq!(device.chip_hint(), VideoChipKind::Ms2109);
    assert_eq!(device.hid_path(), "hid#vid_534d&pid_2109");
    assert_eq!(device.camera_path(), "/dev/video0");
    assert!(device.has_interface(interface::HID));
    assert!(device.has_interface(interface::CAMERA));
    assert!(!device.has_interface(interface::SERIAL));
    assert_eq!(
        VideoChipKind::detect_from_device(&device),
        VideoChipKind::Ms2109
    );
}

#[test]
fn capability_helpers_work() {
    let mut device = DeviceInfo::new();
    device.set_capabilities(
        (1u64 << 0) | (1u64 << 1) | (1u64 << 14), // keyboard | mouse abs | audio capture
    );
    assert!(device.has_capability(capability::INPUT_KEYBOARD));
    assert!(device.has_capability(capability::INPUT_MOUSE_ABSOLUTE));
    assert!(device.has_capability(capability::AUDIO_CAPTURE));
    assert!(!device.has_capability(capability::USB_ROLE_SWITCH));
}

#[test]
fn serial_chip_rules_match_core() {
    assert_eq!(
        SerialChipKind::from_vid_pid(0x1A86, 0x7523),
        SerialChipKind::Ch9329
    );
    assert_eq!(
        SerialChipKind::from_vid_pid(0x1A86, 0xFE0C),
        SerialChipKind::Ch32v208
    );
    assert_eq!(
        SerialChipKind::from_vid_pid(0x0000, 0x0000),
        SerialChipKind::Unknown
    );

    assert_eq!(SerialChipKind::Ch9329.default_baudrate(), 9600);
    assert_eq!(SerialChipKind::Ch32v208.default_baudrate(), 115200);
    assert!(SerialChipKind::Ch9329.supports_baudrate(115200));
    assert!(!SerialChipKind::Ch32v208.supports_baudrate(9600));
    assert!(SerialChipKind::Ch9329.supports_command_config());
    assert!(!SerialChipKind::Ch32v208.supports_command_config());
    assert!(!SerialChipKind::Ch9329.supports_usb_switch());
    assert!(SerialChipKind::Ch32v208.supports_usb_switch());
    assert_eq!(SerialChipKind::Ch9329.alternate_baudrate(9600), 115200);
    assert_eq!(SerialChipKind::Ch9329.alternate_baudrate(115200), 9600);
}

#[test]
fn profiles_resolve_from_core_registry() {
    let mini = find_profile_by_id("mini-kvm").expect("mini-kvm profile");
    assert_eq!(mini.family, DeviceFamily::MiniKvm);
    assert_eq!(mini.default_baudrate, 115200);
    assert_eq!(mini.chip_hint, VideoChipKind::Ms2109);
    assert_eq!(
        mini.protocol_flags,
        protocol_flags::CH9329 | protocol_flags::MS21XX_REGISTER
    );
    assert!(find_profile_by_id("does-not-exist").is_none());

    let composite = match_profile(
        0x345F,
        0x2132,
        interface::HID | interface::CAMERA | interface::AUDIO,
    )
    .expect("ms2130s profile");
    assert_eq!(composite.id, "ms2130s-video");
    assert_eq!(composite.family, DeviceFamily::KvmGo);
    assert_eq!(composite.chip_hint, VideoChipKind::Ms2130s);

    let v3 = match_profile(
        0x345F,
        0x2109,
        interface::HID | interface::CAMERA | interface::AUDIO,
    )
    .expect("ms2109s profile");
    assert_eq!(v3.id, "ms2109s-video");
    assert_eq!(v3.chip_hint, VideoChipKind::Ms2109s);
}

#[test]
fn chip_register_maps_are_available() {
    let ms2109 = ChipRegisters::for_chip(VideoChipKind::Ms2109).expect("MS2109 map");
    assert_eq!(ms2109.hdmi_status(), 0xFA8C);
    assert_eq!(ms2109.gpio0(), 0xDF00);
    assert_eq!(ms2109.spdifout(), 0xDF01);

    let ms2109s = ChipRegisters::for_chip(VideoChipKind::Ms2109s).expect("MS2109S map");
    assert_eq!(ms2109s.hdmi_status(), 0xFD9C);

    let ms2130s = ChipRegisters::for_chip(VideoChipKind::Ms2130s).expect("MS2130S map");
    assert_eq!(ms2130s.hdmi_status(), 0xFA8D);

    assert!(ChipRegisters::for_chip(VideoChipKind::Unknown).is_err());
}
