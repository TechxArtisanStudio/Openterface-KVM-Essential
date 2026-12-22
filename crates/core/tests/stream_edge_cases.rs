//! Stream framing edge cases: short headers, arbitrary fragmentation,
//! garbage prefixes, bad checksums and maximum-length payloads.

use openterface_kvm_essential_core::input::{
    build_keyboard, build_mouse_abs, checksum, mouse_buttons,
};
use openterface_kvm_essential_core::stream::StreamParser;
use openterface_kvm_essential_core::Status;

fn frame(cmd: u8, payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0x57, 0xAB, 0x00, cmd, payload.len() as u8];
    bytes.extend_from_slice(payload);
    let sum = checksum(&bytes);
    bytes.push(sum);
    bytes
}

#[test]
fn short_header_and_byte_at_a_time_fragmentation() {
    let packet = build_keyboard(0, &[0x04], 0).unwrap();
    let mut parser = StreamParser::new();

    // 1..4 bytes is not even a full header, but must be retained.
    for (len, expected_buffered) in [(1, 1), (2, 2), (3, 3), (4, 4)] {
        parser.push(&packet[len - 1..len]);
        assert!(parser.next_frame().is_none(), "after {len} bytes");
        assert_eq!(parser.buffered(), expected_buffered);
        assert_eq!(parser.dropped_bytes(), 0);
    }

    // Header is complete (5 bytes), but the declared payload is missing.
    parser.push(&packet[4..5]);
    assert!(parser.next_frame().is_none());
    assert_eq!(parser.buffered(), 5);

    // Feed the remaining bytes one at a time; no frame until the checksum.
    for (index, byte) in packet[5..].iter().enumerate() {
        parser.push(&[*byte]);
        if index + 1 < packet.len() - 5 {
            assert!(parser.next_frame().is_none(), "byte {}", index + 6);
            assert_eq!(parser.buffered(), 6 + index);
        }
    }
    let framed = parser.next_frame().expect("complete frame");
    assert!(framed.is_valid());
    assert_eq!(framed.raw, packet);
    assert_eq!(parser.buffered(), 0);
    assert!(parser.next_frame().is_none());
}

#[test]
fn sticky_packets_with_bad_checksum_frame_in_between() {
    let kb = build_keyboard(0, &[0x05], 0).unwrap();
    let abs = build_mouse_abs(mouse_buttons::LEFT, 0x0123, 0x0456, 0).unwrap();
    let mut bad = kb;
    bad[13] ^= 0x55;

    let mut stream = Vec::new();
    stream.extend_from_slice(&kb);
    stream.extend_from_slice(&bad);
    stream.extend_from_slice(&abs);

    let mut parser = StreamParser::new();
    parser.push(&stream);

    let first = parser.next_frame().expect("first frame");
    assert!(first.is_valid());
    assert_eq!(first.raw, kb);

    let second = parser
        .next_frame()
        .expect("bad-checksum frame still framed");
    assert!(!second.is_valid());
    assert_eq!(second.status, Status::Io);
    assert_eq!(second.raw, bad);
    assert!(!second.packet.valid);
    assert_eq!(second.packet.data, vec![0x00, 0x00, 0x05, 0, 0, 0, 0, 0]);

    let third = parser.next_frame().expect("third frame");
    assert!(third.is_valid());
    assert_eq!(third.raw, abs);
    assert!(parser.next_frame().is_none());
    assert_eq!(parser.dropped_bytes(), 0);
    assert_eq!(parser.buffered(), 0);
}

#[test]
fn garbage_prefix_and_embedded_header_like_bytes_are_skipped() {
    let abs = build_mouse_abs(mouse_buttons::NONE, 0x0001, 0x0002, 0).unwrap();
    let mut parser = StreamParser::new();

    // A lot of garbage without any header pair is drained and counted.
    let garbage = vec![0x00u8; 1024];
    parser.push(&garbage);
    assert!(parser.next_frame().is_none());
    assert_eq!(parser.dropped_bytes(), 1024);
    assert_eq!(parser.buffered(), 0);

    // Stray 0x57 bytes that never form 0x57 0xAB are dropped, except a tail 0x57.
    parser.push(&[0x57, 0x11, 0x57, 0x22, 0x57]);
    assert!(parser.next_frame().is_none());
    assert_eq!(parser.dropped_bytes(), 1024 + 4);
    assert_eq!(parser.buffered(), 1);

    // A trailing 0x57 is kept; when a complete frame follows, the stray 0x57 is
    // dropped and the frame starting at the next byte is emitted.
    let mut clean = StreamParser::new();
    clean.push(&[0x57, 0x11, 0x57, 0x22, 0x57]);
    assert!(clean.next_frame().is_none());
    assert_eq!(clean.buffered(), 1);
    clean.push(&abs);
    let framed = clean.next_frame().expect("trailing 0x57 then frame");
    assert!(framed.is_valid());
    assert_eq!(framed.raw, abs);
    assert_eq!(clean.dropped_bytes(), 5);
    assert_eq!(clean.buffered(), 0);
}

#[test]
fn maximum_length_field_is_buffered_and_framed() {
    let payload: Vec<u8> = (0..=254u16).map(|value| value as u8).collect();
    let big = frame(0x7F, &payload);
    assert_eq!(big.len(), 261);
    assert_eq!(big[4], 255);

    let mut parser = StreamParser::new();
    parser.push(&big[..120]);
    assert!(parser.next_frame().is_none());
    assert_eq!(parser.buffered(), 120);

    parser.push(&big[120..260]);
    assert!(parser.next_frame().is_none());
    assert_eq!(parser.buffered(), 260);

    parser.push(&big[260..]);
    let framed = parser.next_frame().expect("max length frame");
    assert_eq!(framed.raw, big);
    assert_eq!(framed.packet.header, [0x57, 0xAB, 0x00, 0x7F, 0xFF]);
    assert_eq!(framed.packet.data.len(), 255);
    assert_eq!(framed.packet.data, payload);
    assert!(
        framed.is_valid(),
        "checksum over 255 payload bytes is valid"
    );
    assert_eq!(parser.buffered(), 0);

    // A following short frame is still framed normally after the max one.
    let follow = build_mouse_abs(mouse_buttons::NONE, 0x0001, 0x0002, 0).unwrap();
    parser.push(&big);
    parser.push(&follow);
    let first = parser.next_frame().expect("big again");
    assert_eq!(first.raw, big);
    let second = parser.next_frame().expect("follow frame");
    assert!(second.is_valid());
    assert_eq!(second.raw, follow);
}

#[test]
fn declared_length_larger_than_payload_does_not_emit_early() {
    // Header claims 0x20 payload bytes, but only 6 bytes follow.
    let mut parser = StreamParser::new();
    parser.push(&[0x57, 0xAB, 0x00, 0x81, 0x20, 0x01, 0x00, 0x00]);
    assert!(parser.next_frame().is_none());
    assert_eq!(parser.buffered(), 8);
    assert_eq!(parser.dropped_bytes(), 0);

    // Fill the rest with zeros plus a valid checksum so the frame completes.
    let mut full = vec![0u8; 32];
    full[0] = 0x01;
    let mut bytes = vec![0x57, 0xAB, 0x00, 0x81, 0x20];
    bytes.extend_from_slice(&full);
    bytes.push(checksum(&bytes));
    parser.push(&bytes[8..]);
    let framed = parser
        .next_frame()
        .expect("completed declared-length frame");
    assert!(framed.is_valid());
    assert_eq!(framed.packet.data.len(), 32);
    assert_eq!(framed.raw.len(), 38);
}
