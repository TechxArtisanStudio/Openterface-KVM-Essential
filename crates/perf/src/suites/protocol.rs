//! Serial protocol and CH9329 stream framing benchmarks (core crate).

use std::hint::black_box;

use openterface_kvm_essential_core::input::{
    build_keyboard, build_mouse_abs, keyboard_flags, modifiers,
};
use openterface_kvm_essential_core::protocol::parse_ch9329_packet;
use openterface_kvm_essential_core::stream::StreamParser;

use crate::harness::Case;

fn sample_keyboard_packet() -> [u8; 14] {
    build_keyboard(modifiers::NONE, &[0x04], keyboard_flags::NONE).expect("build keyboard packet")
}

pub fn register(cases: &mut Vec<Case>) {
    register_stream_cases(cases);
    register_packet_cases(cases);
}

fn register_stream_cases(cases: &mut Vec<Case>) {
    // A serial burst arrives in one `read()`; every framed packet drains from
    // the front of the parser buffer. If draining is O(buffer), a larger burst
    // makes per-packet cost grow with the burst size.
    for (count, name, workload) in [
        (
            1_000usize,
            "stream/parse_burst_1k",
            "1000 queued packets, one push",
        ),
        (
            10_000usize,
            "stream/parse_burst_10k",
            "10000 queued packets, one push",
        ),
    ] {
        let packet = sample_keyboard_packet();
        let mut data = Vec::with_capacity(packet.len() * count);
        for _ in 0..count {
            data.extend_from_slice(&packet);
        }
        let expected = count as u64;
        cases.push(
            Case::new("core", name, move || {
                let mut parser = StreamParser::new();
                parser.push(&data);
                let mut framed = 0u64;
                while let Some(frame) = parser.next_frame() {
                    black_box(frame.packet.valid);
                    framed += 1;
                }
                assert_eq!(framed, expected, "all queued packets must be framed");
            })
            .workload(workload)
            .unit("packet")
            .ops_per_run(expected)
            .budget_us(0.5)
            .note("per-packet cost must not grow with the buffered burst size (quadratic drain would show up here)"),
        );
    }

    // Realistic serial reads: small chunks, parser buffer stays nearly empty.
    let packet = sample_keyboard_packet();
    let count = 5_000usize;
    let mut data = Vec::with_capacity(packet.len() * count);
    for _ in 0..count {
        data.extend_from_slice(&packet);
    }
    let expected = count as u64;
    cases.push(
        Case::new("core", "stream/parse_64b_chunks", move || {
            let mut parser = StreamParser::new();
            let mut framed = 0u64;
            for chunk in data.chunks(64) {
                parser.push(chunk);
                while let Some(frame) = parser.next_frame() {
                    black_box(frame.packet.valid);
                    framed += 1;
                }
            }
            assert_eq!(framed, expected);
        })
        .workload("5000 packets delivered as 64-byte serial reads")
        .unit("packet")
        .ops_per_run(expected)
        .budget_us(1.0)
        .note("realistic serial read cadence (a 1 kHz mouse stream is 11 bytes per report)"),
    );

    // Garbage resync: a full buffer with no header must be skipped once.
    let garbage = vec![0x5A_u8; 64 * 1024];
    cases.push(
        Case::new("core", "stream/garbage_resync_64k", move || {
            let mut parser = StreamParser::new();
            parser.push(&garbage);
            let framed = parser.next_frame();
            black_box(framed.is_some());
            assert_eq!(parser.buffered(), 0);
        })
        .workload("64 KB garbage buffer, no header")
        .unit("kb")
        .ops_per_run(64)
        .note("line-noise recovery cost; informational"),
    );
}

fn register_packet_cases(cases: &mut Vec<Case>) {
    let packet = sample_keyboard_packet();
    cases.push(
        Case::new("core", "protocol/parse_keyboard_packet", move || {
            for _ in 0..10_000 {
                let parsed = parse_ch9329_packet(&packet).expect("valid CH9329 packet");
                black_box(parsed.valid);
            }
        })
        .workload("parse a 14-byte CH9329 keyboard packet")
        .unit("packet")
        .ops_per_run(10_000)
        .budget_us(2.0)
        .note("serial input parses one packet per report (up to 1 kHz mouse reports)"),
    );

    cases.push(
        Case::new("core", "protocol/build_keyboard_packet", || {
            for index in 0..10_000u32 {
                let key = 0x04 + (index % 20) as u8;
                let packet = build_keyboard(modifiers::LSHIFT, &[key], keyboard_flags::NONE)
                    .expect("build keyboard packet");
                black_box(packet[0]);
            }
        })
        .workload("build a 14-byte CH9329 keyboard packet")
        .unit("packet")
        .ops_per_run(10_000)
        .budget_us(2.0)
        .note("one FFI call per outgoing keyboard report"),
    );

    cases.push(
        Case::new("core", "protocol/build_mouse_abs_packet", || {
            for index in 0..10_000u16 {
                let packet = build_mouse_abs(0, index % 4096, (index * 7) % 4096, 0)
                    .expect("build absolute mouse packet");
                black_box(packet[0]);
            }
        })
        .workload("build an 11-byte absolute mouse packet")
        .unit("packet")
        .ops_per_run(10_000)
        .budget_us(2.0)
        .note("outgoing pointer movement path (120+ reports/s drags)"),
    );
}
