//! Media/consumer and Apple function-row packet helpers.
//!
//! CH9329 sends both through command `0x03`:
//! - media/consumer reports use a report ID (`0x01` ACPI, `0x02` consumer
//!   control) plus a 3-byte key bitmap (10-byte packet)
//! - Apple function-row reports use report ID `0x03` plus a 1-byte bitmap
//!   (8-byte packet)

use openterface_kvm_essential_core::input::{
    build_apple_fn, build_media, PKT_APPLE_FN_SIZE, PKT_MEDIA_SIZE,
};
use openterface_kvm_essential_core::CoreResult;

/// CH9329 media report IDs (`CMD = 0x03`).
pub mod media_report {
    pub const ACPI: u8 = 0x01;
    pub const CONSUMER: u8 = 0x02;
    pub const APPLE_FN: u8 = 0x03;
}

/// Apple function-row bitmap bits (report ID `0x03`).
pub mod apple_fn_bits {
    pub const BRIGHTNESS_DOWN: u8 = 0x01;
    pub const BRIGHTNESS_UP: u8 = 0x02;
    pub const MISSION_CONTROL: u8 = 0x04;
    pub const LAUNCHPAD: u8 = 0x08;
}

/// Build a media packet for an explicit report ID and 3-byte bitmap.
pub fn media_packet(report_id: u8, bitmap: [u8; 3]) -> CoreResult<[u8; PKT_MEDIA_SIZE]> {
    build_media(report_id, bitmap)
}

/// Build a consumer-control (`report_id = 0x02`) media packet.
pub fn consumer_media_packet(bitmap: [u8; 3]) -> CoreResult<[u8; PKT_MEDIA_SIZE]> {
    build_media(media_report::CONSUMER, bitmap)
}

/// Build an Apple function-row packet (report ID `0x03`).
pub fn apple_fn_packet(bitmap: u8) -> CoreResult<[u8; PKT_APPLE_FN_SIZE]> {
    build_apple_fn(bitmap)
}

/// Tracks a 3-byte media bitmap and builds CH9329 media packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaState {
    report_id: u8,
    bitmap: [u8; 3],
}

impl MediaState {
    pub fn new(report_id: u8) -> Self {
        Self {
            report_id,
            bitmap: [0u8; 3],
        }
    }

    /// Consumer-control report (`report_id = 0x02`).
    pub fn consumer() -> Self {
        Self::new(media_report::CONSUMER)
    }

    /// ACPI report (`report_id = 0x01`).
    pub fn acpi() -> Self {
        Self::new(media_report::ACPI)
    }

    pub fn report_id(&self) -> u8 {
        self.report_id
    }

    pub fn bitmap(&self) -> [u8; 3] {
        self.bitmap
    }

    pub fn set_bitmap(&mut self, bitmap: [u8; 3]) {
        self.bitmap = bitmap;
    }

    /// Set or clear one bit of the 3-byte bitmap (`byte` 0..=2, `bit` 0..=7).
    pub fn set_bit(&mut self, byte: usize, bit: u8, down: bool) {
        if byte >= self.bitmap.len() || bit >= 8 {
            return;
        }
        let mask = 1u8 << bit;
        if down {
            self.bitmap[byte] |= mask;
        } else {
            self.bitmap[byte] &= !mask;
        }
    }

    pub fn is_empty(&self) -> bool {
        self.bitmap == [0u8; 3]
    }

    /// Release every media key.
    pub fn release_all(&mut self) {
        self.bitmap = [0u8; 3];
    }

    /// Build the complete packet for the current bitmap.
    pub fn packet(&self) -> CoreResult<[u8; PKT_MEDIA_SIZE]> {
        build_media(self.report_id, self.bitmap)
    }
}

/// Tracks the Apple function-row bitmap (F1-F4) and builds its packets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AppleFnState {
    bitmap: u8,
}

impl AppleFnState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn bitmap(&self) -> u8 {
        self.bitmap
    }

    /// Press or release a set of [`apple_fn_bits`] bits.
    pub fn set(&mut self, bits: u8, down: bool) {
        if down {
            self.bitmap |= bits;
        } else {
            self.bitmap &= !bits;
        }
    }

    pub fn release_all(&mut self) {
        self.bitmap = 0;
    }

    /// Build the complete packet for the current bitmap.
    pub fn packet(&self) -> CoreResult<[u8; PKT_APPLE_FN_SIZE]> {
        build_apple_fn(self.bitmap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_and_apple_fn_packets_match_core_builders() {
        let mut media = MediaState::consumer();
        assert!(media.is_empty());
        media.set_bit(0, 0, true);
        let packet = media.packet().unwrap();
        assert_eq!(packet, build_media(0x02, [0x01, 0x00, 0x00]).unwrap());
        assert_eq!(packet[3], 0x03);
        assert_eq!(packet[4], 0x04);
        assert_eq!(packet[5], 0x02);
        assert_eq!(
            packet[9],
            openterface_kvm_essential_core::input::checksum(&packet[..9])
        );
        // Out-of-range bit indices are ignored instead of panicking.
        media.set_bit(3, 0, true);
        media.set_bit(0, 8, true);
        assert_eq!(media.bitmap(), [0x01, 0x00, 0x00]);
        media.release_all();
        assert!(media.is_empty());

        let mut apple = AppleFnState::new();
        apple.set(apple_fn_bits::BRIGHTNESS_DOWN, true);
        apple.set(apple_fn_bits::LAUNCHPAD, true);
        let packet = apple.packet().unwrap();
        assert_eq!(packet.len(), 8);
        assert_eq!(packet[5], 0x03);
        assert_eq!(packet[6], 0x09);
        assert_eq!(apple_fn_packet(0x09).unwrap(), packet);
        apple.release_all();
        assert_eq!(apple.bitmap(), 0);
    }
}
