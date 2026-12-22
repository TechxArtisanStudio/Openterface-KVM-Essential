//! Pure VID/PID classification for supported Openterface generations.

use openterface_kvm_essential_core::{SerialChipKind, VideoChipKind};

/// Which part of the KVM the USB interface belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeviceRole {
    /// Composite device carrying HID + Camera + Audio (video bridge chip).
    VideoComposite,
    /// Serial controller (CH9329 / CH32V208).
    Serial,
}

impl DeviceRole {
    pub fn label(self) -> &'static str {
        match self {
            DeviceRole::VideoComposite => "video_composite",
            DeviceRole::Serial => "serial",
        }
    }
}

/// Device generation as described in the plan's device matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Generation {
    MiniKvm,
    KvmGoGen3,
    V3,
    /// Serial-only node whose generation cannot be inferred from VID/PID alone.
    Unknown,
}

impl Generation {
    pub fn label(self) -> &'static str {
        match self {
            Generation::MiniKvm => "mini-kvm",
            Generation::KvmGoGen3 => "kvm-go-gen3",
            Generation::V3 => "v3",
            Generation::Unknown => "unknown",
        }
    }
}

/// Classification result for a USB node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceIdentity {
    pub role: DeviceRole,
    pub generation: Generation,
    pub video_chip: VideoChipKind,
    pub serial_chip: Option<SerialChipKind>,
}

// USB identifiers from the device matrix (plan §2).
const VID_WCH: u16 = 0x1A86;
const VID_MACROSILICON_534D: u16 = 0x534D;
const VID_MACROSILICON_345F: u16 = 0x345F;

const PID_CH9329_SERIAL: u16 = 0x7523;
const PID_CH32V208_SERIAL: u16 = 0xFE0C;
const PID_MINI_KVM_COMPOSITE: u16 = 0x2109;
const PID_KVM_GO_COMPOSITE: u16 = 0x2132;

/// Classify a USB VID/PID pair, or `None` for unrelated devices.
pub fn identify(vendor_id: u16, product_id: u16) -> Option<DeviceIdentity> {
    match (vendor_id, product_id) {
        // Mini-KVM (Gen1): composite 534D:2109 (MS2109) + serial 1A86:7523 (CH9329)
        (VID_MACROSILICON_534D, PID_MINI_KVM_COMPOSITE) => Some(DeviceIdentity {
            role: DeviceRole::VideoComposite,
            generation: Generation::MiniKvm,
            video_chip: VideoChipKind::Ms2109,
            serial_chip: None,
        }),
        // KVM-GO (Gen3): composite 345F:2132 (MS2130S) + serial 1A86:FE0C (CH32V208)
        (VID_MACROSILICON_345F, PID_KVM_GO_COMPOSITE) => Some(DeviceIdentity {
            role: DeviceRole::VideoComposite,
            generation: Generation::KvmGoGen3,
            video_chip: VideoChipKind::Ms2130s,
            serial_chip: None,
        }),
        // V3: composite 345F:2109 (MS2109S) + serial 1A86:FE0C (CH32V208)
        (VID_MACROSILICON_345F, PID_MINI_KVM_COMPOSITE) => Some(DeviceIdentity {
            role: DeviceRole::VideoComposite,
            generation: Generation::V3,
            video_chip: VideoChipKind::Ms2109s,
            serial_chip: None,
        }),
        // Serial node: CH9329 (Mini-KVM companion)
        (VID_WCH, PID_CH9329_SERIAL) => Some(DeviceIdentity {
            role: DeviceRole::Serial,
            generation: Generation::MiniKvm,
            video_chip: VideoChipKind::Unknown,
            serial_chip: Some(SerialChipKind::Ch9329),
        }),
        // Serial node: CH32V208 (KVM-GO / V3 companion, generation ambiguous)
        (VID_WCH, PID_CH32V208_SERIAL) => Some(DeviceIdentity {
            role: DeviceRole::Serial,
            generation: Generation::Unknown,
            video_chip: VideoChipKind::Unknown,
            serial_chip: Some(SerialChipKind::Ch32v208),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_supported_devices() {
        let mini = identify(0x534D, 0x2109).expect("Mini-KVM composite");
        assert_eq!(mini.role, DeviceRole::VideoComposite);
        assert_eq!(mini.generation, Generation::MiniKvm);
        assert_eq!(mini.video_chip, VideoChipKind::Ms2109);

        let gen3 = identify(0x345F, 0x2132).expect("KVM-GO Gen3 composite");
        assert_eq!(gen3.generation, Generation::KvmGoGen3);
        assert_eq!(gen3.video_chip, VideoChipKind::Ms2130s);

        let v3 = identify(0x345F, 0x2109).expect("V3 composite");
        assert_eq!(v3.generation, Generation::V3);
        assert_eq!(v3.video_chip, VideoChipKind::Ms2109s);

        let ch9329 = identify(0x1A86, 0x7523).expect("CH9329 serial");
        assert_eq!(ch9329.role, DeviceRole::Serial);
        assert_eq!(ch9329.serial_chip, Some(SerialChipKind::Ch9329));
        assert_eq!(ch9329.generation, Generation::MiniKvm);

        let ch32 = identify(0x1A86, 0xFE0C).expect("CH32V208 serial");
        assert_eq!(ch32.role, DeviceRole::Serial);
        assert_eq!(ch32.serial_chip, Some(SerialChipKind::Ch32v208));
        assert_eq!(ch32.generation, Generation::Unknown);
    }

    #[test]
    fn ignores_unrelated_usb_devices() {
        assert!(identify(0x046D, 0xC52B).is_none()); // Logitech receiver
        assert!(identify(0x0781, 0x5583).is_none()); // SanDisk flash drive
        assert!(identify(0x05E3, 0x0610).is_none()); // Genesys hub
        assert!(identify(0x534D, 0x0000).is_none());
    }

    #[test]
    fn serial_chip_classification_agrees_with_core() {
        for (vid, pid) in [(0x1A86u16, 0x7523u16), (0x1A86, 0xFE0C), (0x1234, 0x5678)] {
            let core_chip = SerialChipKind::from_vid_pid(vid, pid);
            let ours = identify(vid, pid).and_then(|identity| identity.serial_chip);
            match ours {
                Some(chip) => assert_eq!(chip, core_chip),
                None => assert_eq!(core_chip, SerialChipKind::Unknown),
            }
        }
    }
}
