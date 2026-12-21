//! HID report-descriptor helpers shared by native HID backends.
//!
//! Core sends fixed-size MS2130S requests whose length/report ID do not always
//! match the device descriptor. Native backends align requests to the
//! descriptor so a malformed report cannot hang the HID interface.

use std::collections::BTreeMap;

use openterface_core::Status;

/// Parse a HID report descriptor and return the total Feature report size
/// (including the report ID byte for non-zero IDs) per report ID.
pub fn parse_feature_report_sizes(descriptor: &[u8]) -> BTreeMap<u8, usize> {
    let mut sizes: BTreeMap<u8, usize> = BTreeMap::new();
    let mut report_id: u8 = 0;
    let mut report_size: u32 = 0;
    let mut report_count: u32 = 0;
    let mut stack: Vec<(u8, u32, u32)> = Vec::new();
    let mut index = 0usize;
    while index < descriptor.len() {
        let prefix = descriptor[index];
        index += 1;
        if prefix == 0xFE {
            // Long item: data size byte followed by data.
            if index >= descriptor.len() {
                break;
            }
            let data_size = descriptor[index] as usize;
            index += 1;
            if index + data_size > descriptor.len() {
                break;
            }
            index += data_size;
            continue;
        }
        let size = match prefix & 0x03 {
            0 => 0usize,
            1 => 1,
            2 => 2,
            _ => 4,
        };
        if index + size > descriptor.len() {
            break;
        }
        let mut value = 0u32;
        for offset in 0..size {
            value |= (descriptor[index + offset] as u32) << (8 * offset);
        }
        index += size;
        let item_type = (prefix >> 2) & 0x03;
        let tag = prefix >> 4;
        if item_type == 0 {
            if tag == 0x0B {
                // Feature
                let bits = report_size as u64 * report_count as u64;
                let bytes = bits.div_ceil(8) as usize;
                *sizes.entry(report_id).or_insert(0) += bytes;
            }
        } else if item_type == 1 {
            // Global item
            match tag {
                0x07 => report_size = value,
                0x08 => report_id = (value & 0xFF) as u8,
                0x09 => report_count = value,
                0x0A => stack.push((report_id, report_size, report_count)),
                0x0B => {
                    if let Some((id, size, count)) = stack.pop() {
                        report_id = id;
                        report_size = size;
                        report_count = count;
                    }
                }
                _ => {}
            }
        }
    }
    sizes
        .into_iter()
        .map(|(id, payload)| (id, payload + usize::from(id != 0)))
        .collect()
}

/// Align a Core feature-report request with the device's report descriptor.
///
/// When the descriptor is known, the report must address a known report ID
/// and is truncated (or zero-padded) to the descriptor's total length.
/// Requests for unknown report IDs are rejected without touching the device.
pub fn normalize_feature_report(
    report: &[u8],
    feature_sizes: &BTreeMap<u8, usize>,
) -> Result<Vec<u8>, Status> {
    let Some(&report_id) = report.first() else {
        return Err(Status::InvalidArgument);
    };
    if feature_sizes.is_empty() {
        return Ok(report.to_vec());
    }
    let Some(&expected) = feature_sizes.get(&report_id) else {
        return Err(Status::InvalidArgument);
    };
    let mut normalized = vec![0u8; expected];
    let copy = report.len().min(expected);
    normalized[..copy].copy_from_slice(&report[..copy]);
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kvm_go_descriptor() -> Vec<u8> {
        let hex = "0600ff0901a1018501150026ff00750895080901b1028502150026ff007508953f0901b1028503150026ff00750896ff0f0901b102c0";
        hex.as_bytes()
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    #[test]
    fn parses_kvm_go_ms2130s_feature_report_sizes() {
        let sizes = parse_feature_report_sizes(&kvm_go_descriptor());
        assert_eq!(sizes.get(&1), Some(&9));
        assert_eq!(sizes.get(&2), Some(&64));
        assert_eq!(sizes.get(&3), Some(&4096));
        assert_eq!(sizes.get(&0), None);
    }

    #[test]
    fn normalizes_core_reports_and_rejects_unknown_ids() {
        let sizes = parse_feature_report_sizes(&kvm_go_descriptor());
        let core_read = [0x01, 0xB5, 0xFA, 0x8D, 0, 0, 0, 0, 0, 0, 0];
        let normalized = normalize_feature_report(&core_read, &sizes).expect("known id");
        assert_eq!(normalized.len(), 9);
        assert_eq!(&normalized[..4], &[0x01, 0xB5, 0xFA, 0x8D]);
        assert_eq!(
            normalize_feature_report(&[0x00, 0xB5], &sizes),
            Err(Status::InvalidArgument)
        );
        assert_eq!(
            normalize_feature_report(&[], &sizes),
            Err(Status::InvalidArgument)
        );
    }

    #[test]
    fn unknown_descriptor_passes_through_and_pads_or_truncates() {
        let empty = BTreeMap::new();
        let report = [0x00, 0xB5, 0x01, 0x02];
        assert_eq!(
            normalize_feature_report(&report, &empty).unwrap(),
            report.to_vec()
        );

        let mut sizes = BTreeMap::new();
        sizes.insert(0u8, 4usize);
        sizes.insert(2u8, 6usize);
        let padded = normalize_feature_report(&[0x02, 0xAA], &sizes).unwrap();
        assert_eq!(padded, vec![0x02, 0xAA, 0, 0, 0, 0]);
        let truncated = normalize_feature_report(&[0x00, 1, 2, 3, 4, 5, 6], &sizes).unwrap();
        assert_eq!(truncated, vec![0x00, 1, 2, 3]);
        // Malformed trailing item bytes must not panic.
        assert!(parse_feature_report_sizes(&[0x95, 0x08, 0xFE, 0x10, 0x01]).len() <= 1);
    }
}
