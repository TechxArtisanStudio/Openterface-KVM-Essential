//! Golden packet tests and CH9329 stream framing tests.

use openterface_kvm_essential_core::input::{
    build_keyboard, build_mouse_abs, build_mouse_rel, checksum, hid_code_from_char,
    hid_code_from_name, keyboard_flags, modifiers, mouse_buttons, PKT_KEYBOARD_SIZE,
};
use openterface_kvm_essential_core::protocol::{
    build_usb_switch_packet, parse_ch9329_packet, parse_usb_switch_response, usb_switch_request,
};
use openterface_kvm_essential_core::stream::StreamParser;
use openterface_kvm_essential_core::Status;

#[test]
fn keyboard_packet_golden_bytes() {
    // US layout 'a' = HID usage 0x04, no modifiers.
    let (code, needs_shift) = hid_code_from_char('a').expect("char lookup");
    assert_eq!(code, 0x04);
    assert!(!needs_shift);

    let packet = build_keyboard(modifiers::NONE, &[code], keyboard_flags::NONE).unwrap();
    let expected: [u8; PKT_KEYBOARD_SIZE] = [
        0x57, 0xAB, 0x00, 0x02, 0x08, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10,
    ];
    assert_eq!(packet, expected);
    assert_eq!(packet[13], checksum(&packet[..13]));
}

#[test]
fn keyboard_packet_shifted_letter_and_workaround_flag() {
    let (code, needs_shift) = hid_code_from_char('A').expect("char lookup");
    assert_eq!(code, 0x04);
    assert!(needs_shift);

    let standard = build_keyboard(modifiers::LSHIFT, &[code], keyboard_flags::NONE).unwrap();
    assert_eq!(standard[5], modifiers::LSHIFT);
    assert_eq!(standard[7], 0x04);
    assert_eq!(standard[13], checksum(&standard[..13]));

    // CH9329 workaround keeps Ctrl/Shift bits in the modifier byte and expands
    // the modifier to its HID code (LShift -> 0xE1) in the key array.
    let workaround = build_keyboard(
        modifiers::LSHIFT,
        &[code],
        keyboard_flags::CH9329_WORKAROUND,
    )
    .unwrap();
    assert_eq!(workaround[5], modifiers::LSHIFT);
    assert_eq!(workaround[7], 0xE1);
    assert_eq!(workaround[8], 0x04);
    assert_eq!(workaround[13], checksum(&workaround[..13]));
}

#[test]
fn keyboard_packet_clamps_to_six_keys() {
    let packet = build_keyboard(
        modifiers::NONE,
        &[0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A],
        keyboard_flags::NONE,
    )
    .unwrap();
    assert_eq!(&packet[7..13], &[0x04, 0x05, 0x06, 0x07, 0x08, 0x09]);
}

#[test]
fn hid_name_lookup_matches_core() {
    assert_eq!(hid_code_from_name("Enter"), Some(0x28));
    assert_eq!(hid_code_from_name("A"), Some(0x04));
    assert_eq!(hid_code_from_name("not-a-key"), None);
    assert_eq!(hid_code_from_char('\n'), None);
}

#[test]
fn mouse_packets_golden_bytes() {
    // Relative packet: 57 AB 00 05 05 | mode=01 buttons=01 dx=05 dy=00 wheel=00 | sum=13.
    let rel = build_mouse_rel(mouse_buttons::LEFT, 5, 0, 0).unwrap();
    assert_eq!(
        rel,
        [0x57, 0xAB, 0x00, 0x05, 0x05, 0x01, 0x01, 0x05, 0x00, 0x00, 0x13]
    );
    assert_eq!(rel[10], checksum(&rel[..10]));

    // Negative scroll wraps in the u8 field and uses the last byte as checksum.
    let rel_scroll = build_mouse_rel(mouse_buttons::NONE, 0, 0, -5).unwrap();
    assert_eq!(rel_scroll[9], (-5i8) as u8);
    assert_eq!(rel_scroll[10], checksum(&rel_scroll[..10]));

    // Absolute packet layout: 57 AB 00 04 07 02 buttons xL xH yL yH wheel sum.
    let abs = build_mouse_abs(mouse_buttons::NONE, 0x0123, 0x0456, -1).unwrap();
    assert_eq!(
        &abs[..12],
        &[0x57, 0xAB, 0x00, 0x04, 0x07, 0x02, 0x00, 0x23, 0x01, 0x56, 0x04, 0xFF]
    );
    assert_eq!(abs[12], checksum(&abs[..12]));
}

#[test]
fn usb_switch_packet_and_response() {
    let query = build_usb_switch_packet(usb_switch_request::QUERY).unwrap();
    assert_eq!(query[0], 0x57);
    assert_eq!(query[1], 0xAB);
    assert_eq!(query[3], 0x17);
    assert_eq!(query[9], 0x03);
    assert_eq!(query[10], checksum(&query[..10]));

    // Response: 57 AB 00 97 01 01 1B (target).
    let response = [0x57u8, 0xAB, 0x00, 0x97, 0x01, 0x01, 0x00];
    let mut response = response;
    let sum: u8 = response[..6]
        .iter()
        .fold(0u8, |acc, &b| acc.wrapping_add(b));
    response[6] = sum;
    assert_eq!(parse_usb_switch_response(&response).unwrap(), 0x01);
}

#[test]
fn strict_parse_accepts_valid_and_rejects_bad_checksum() {
    let packet = build_keyboard(0, &[0x04], 0).unwrap();
    let parsed = parse_ch9329_packet(&packet).expect("valid packet");
    assert!(parsed.valid);
    assert_eq!(parsed.header, [0x57, 0xAB, 0x00, 0x02, 0x08]);
    assert_eq!(parsed.data, vec![0x00, 0x00, 0x04, 0, 0, 0, 0, 0]);
    assert_eq!(parsed.checksum, 0x10);

    let mut bad = packet;
    bad[13] ^= 0xFF;
    let err = parse_ch9329_packet(&bad).expect_err("bad checksum must fail");
    assert_eq!(
        err,
        openterface_kvm_essential_core::CoreError::Status(Status::Io)
    );
}

#[test]
fn stream_parser_handles_garbage_fragmentation_and_sticky_packets() {
    let kb = build_keyboard(0, &[0x04], 0).unwrap();
    let abs = build_mouse_abs(mouse_buttons::NONE, 0x0123, 0x0456, 0).unwrap();

    let mut parser = StreamParser::new();

    // Garbage (including a stray 0x57 prefix) is skipped.
    parser.push(&[0x00, 0x57, 0x00, 0xFF]);
    assert!(parser.next_frame().is_none());
    assert!(parser.dropped_bytes() >= 3);
    assert_eq!(parser.buffered(), 0);

    // A trailing 0x57 may be the first byte of the next header and is kept.
    let mut tail = StreamParser::new();
    tail.push(&[0x11, 0x22, 0x57]);
    assert!(tail.next_frame().is_none());
    assert_eq!(tail.dropped_bytes(), 2);
    assert_eq!(tail.buffered(), 1);

    // Fragmented packet: header only first, then the rest.
    parser.push(&kb[..5]);
    assert!(parser.next_frame().is_none());
    assert_eq!(parser.buffered(), 5);
    parser.push(&kb[5..]);
    let frame = parser.next_frame().expect("framed keyboard packet");
    assert!(frame.is_valid());
    assert_eq!(frame.raw, kb);
    assert_eq!(frame.packet.data[2], 0x04);

    // Sticky packets: abs + bad-checksum copy of kb in one write.
    let mut bad = kb;
    bad[13] ^= 0xFF;
    let mut combined = Vec::new();
    combined.extend_from_slice(&abs);
    combined.extend_from_slice(&bad);
    parser.push(&combined);

    let first = parser.next_frame().expect("abs packet");
    assert!(first.is_valid());
    assert_eq!(first.raw, abs);

    let second = parser
        .next_frame()
        .expect("bad checksum frame is still framed");
    assert!(!second.is_valid());
    assert_eq!(second.status, Status::Io);
    assert_eq!(second.raw, bad);
    assert!(!second.packet.valid);
    assert!(parser.next_frame().is_none());
}
