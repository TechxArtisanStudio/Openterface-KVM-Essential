//! HID report-descriptor helpers shared by native HID backends.
//!
//! Core sends fixed-size MS2130S requests whose length/report ID do not always
//! match the device descriptor. Native backends align requests to the
//! descriptor so a malformed report cannot hang the HID interface.

use std::collections::BTreeMap;

use openterface_kvm_essential_core::Status;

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
/// Core prefixes every report with its report ID byte (`report[0]`), including
/// unnumbered devices that use report ID 0. The native report layout mirrors
/// the descriptor instead:
///
/// - numbered reports (non-zero ID) carry the report ID as their first byte,
///   so Core's buffer is copied as-is and padded/truncated to the descriptor
///   total length;
/// - unnumbered reports (report ID 0, descriptor size excludes an ID byte)
///   carry only the payload, so Core's leading report-ID byte is dropped and
///   the remaining bytes are padded/truncated to the descriptor payload size.
///
/// When the descriptor is known the report must address a known report ID.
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
    let source = if report_id == 0 { &report[1..] } else { report };
    let copy = source.len().min(expected);
    normalized[..copy].copy_from_slice(&source[..copy]);
    Ok(normalized)
}

/// Native `get_feature_report` request derived from Core's report-ID-prefixed
/// buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GetFeaturePlan {
    /// Report ID passed out-of-band to the native API.
    pub report_id: u8,
    /// Length of the native report buffer to request from the device.
    pub native_len: usize,
    /// True for unnumbered reports (report ID 0 with a known descriptor):
    /// the native buffer holds only the report payload without Core's leading
    /// report-ID byte, and the device response must be re-prefixed for Core.
    pub unnumbered: bool,
}

/// Validate Core's get-feature buffer and compute the native request layout.
///
/// Unknown report IDs and empty buffers are rejected before any HID I/O.
pub fn plan_get_feature_report(
    buffer: &[u8],
    feature_sizes: &BTreeMap<u8, usize>,
) -> Result<GetFeaturePlan, Status> {
    let Some(&report_id) = buffer.first() else {
        return Err(Status::InvalidArgument);
    };
    if feature_sizes.is_empty() {
        return Ok(GetFeaturePlan {
            report_id,
            native_len: buffer.len(),
            unnumbered: false,
        });
    }
    let Some(&expected) = feature_sizes.get(&report_id) else {
        return Err(Status::InvalidArgument);
    };
    if report_id == 0 {
        Ok(GetFeaturePlan {
            report_id,
            native_len: expected,
            unnumbered: true,
        })
    } else {
        Ok(GetFeaturePlan {
            report_id,
            native_len: expected.min(buffer.len()),
            unnumbered: false,
        })
    }
}

/// Copy an unnumbered (report ID 0) native response payload into Core's
/// report-ID-prefixed buffer and return the Core-visible response length.
///
/// Core expects `response[0] = report_id` followed by the payload bytes, so
/// the native payload is shifted by one byte. Returns `0` when the Core buffer
/// cannot even hold the report ID.
pub fn write_unnumbered_core_response(buffer: &mut [u8], payload: &[u8]) -> usize {
    if buffer.is_empty() {
        return 0;
    }
    buffer[0] = 0;
    let copy = payload.len().min(buffer.len() - 1);
    buffer[1..1 + copy].copy_from_slice(&payload[..copy]);
    copy + 1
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

    fn mini_kvm_descriptor() -> Vec<u8> {
        // 534D:2109 (MS2109) descriptor: one unnumbered 8-byte feature report
        // (Report Count 8 × Report Size 8, no Report ID item).
        let hex = "0600ff0901a101150026ff001901290275089508b102c0";
        hex.as_bytes()
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    #[test]
    fn parses_mini_kvm_ms2109_feature_report_size() {
        let sizes = parse_feature_report_sizes(&mini_kvm_descriptor());
        assert_eq!(sizes.get(&0), Some(&8));
        assert_eq!(sizes.len(), 1);
    }

    #[test]
    fn normalizes_mini_kvm_ms2109_payload_without_report_id_byte() {
        let sizes = parse_feature_report_sizes(&mini_kvm_descriptor());
        // Core prefixes report ID 0; the device expects only the 8-byte
        // payload starting with the XDATA command byte.
        let core_read = [0x00, 0xB5, 0xFA, 0x8C, 0, 0, 0, 0, 0];
        let normalized = normalize_feature_report(&core_read, &sizes).expect("known id");
        assert_eq!(normalized, vec![0xB5, 0xFA, 0x8C, 0, 0, 0, 0, 0]);

        // Register writes keep the value at payload offset 3 (Core offset 4).
        let core_write = [0x00, 0xB6, 0xDF, 0x01, 0x10, 0, 0, 0, 0];
        let normalized = normalize_feature_report(&core_write, &sizes).expect("known id");
        assert_eq!(normalized, vec![0xB6, 0xDF, 0x01, 0x10, 0, 0, 0, 0]);

        // Report ID 1 is not in the descriptor and must not reach the device.
        assert_eq!(
            normalize_feature_report(&[0x01, 0xB5, 0xFA, 0x8C], &sizes),
            Err(Status::InvalidArgument)
        );
    }

    #[test]
    fn plans_mini_kvm_get_report_and_reprefixes_response() {
        let sizes = parse_feature_report_sizes(&mini_kvm_descriptor());
        let core_request = [0x00, 0xB5, 0xFA, 0x8C, 0, 0, 0, 0, 0];
        let plan = plan_get_feature_report(&core_request, &sizes).expect("known id");
        assert_eq!(
            plan,
            GetFeaturePlan {
                report_id: 0,
                native_len: 8,
                unnumbered: true,
            }
        );

        // Native payload has the register value at offset 3; Core reads it at
        // response[4] after the report-ID byte is restored.
        let payload = [0xB5, 0xFA, 0x8C, 0x09, 0, 0, 0, 0];
        let mut response = [0u8; 9];
        let length = write_unnumbered_core_response(&mut response, &payload);
        assert_eq!(length, 9);
        assert_eq!(response[0], 0x00);
        assert_eq!(response[4], 0x09);
        assert_eq!(
            plan_get_feature_report(&[0x01, 0xB5], &sizes),
            Err(Status::InvalidArgument)
        );
        assert_eq!(
            plan_get_feature_report(&[], &sizes),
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
        // Report ID 0 is unnumbered: Core's leading ID byte is dropped.
        let padded = normalize_feature_report(&[0x02, 0xAA], &sizes).unwrap();
        assert_eq!(padded, vec![0x02, 0xAA, 0, 0, 0, 0]);
        let truncated = normalize_feature_report(&[0x00, 1, 2, 3, 4, 5, 6], &sizes).unwrap();
        assert_eq!(truncated, vec![1, 2, 3, 4]);
        // Malformed trailing item bytes must not panic.
        assert!(parse_feature_report_sizes(&[0x95, 0x08, 0xFE, 0x10, 0x01]).len() <= 1);
    }
}
