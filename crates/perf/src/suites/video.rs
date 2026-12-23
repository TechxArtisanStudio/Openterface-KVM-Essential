//! 1080p video hot-path benchmarks: pixel conversion, MJPEG decode, screenshot
//! encoding and the latest-frame slot hand-off.

use std::hint::black_box;
use std::sync::Arc;

use openterface_kvm_essential_video::{
    convert_bgra, convert_nv12, convert_yuy2, decode_mjpeg, encode_snapshot, frame_to_rgba_into,
    Frame, FrameFormat, LatestFrameSlot, SnapshotRequest,
};

use crate::harness::Case;

const WIDTH: u32 = 1920;
const HEIGHT: u32 = 1080;
const PIXELS: usize = WIDTH as usize * HEIGHT as usize;
const RGBA_BYTES: usize = PIXELS * 4;
const FRAME_BUDGET_60HZ_MS: f64 = 1000.0 / 60.0;

/// 1920x1080 test pattern encoded as JPEG (quality 2, ~114 KB).
const FIXTURE_1080P: &[u8] = include_bytes!("../../assets/frame_1080p.jpg");

fn pattern(len: usize, seed: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    for index in 0..len {
        let value = (index as u32)
            .wrapping_mul(31)
            .wrapping_add(seed)
            .wrapping_add((index as u32) >> 7);
        out.push(value as u8);
    }
    out
}

pub fn register(cases: &mut Vec<Case>) {
    register_convert_cases(cases);
    register_decode_cases(cases);
    register_snapshot_cases(cases);
    register_slot_cases(cases);
}

fn register_convert_cases(cases: &mut Vec<Case>) {
    let yuy2 = pattern(PIXELS * 2, 3);
    cases.push(
        Case::new("video", "convert/yuy2_to_rgba", move || {
            let out = convert_yuy2(&yuy2, WIDTH, HEIGHT, FrameFormat::Rgba8).expect("yuy2 -> rgba");
            black_box(out);
        })
        .workload("1920x1080 YUY2 -> RGBA8")
        .unit("frame")
        .budget_ms(FRAME_BUDGET_60HZ_MS)
        .alloc_budget(RGBA_BYTES as u64)
        .note("Linux/UVC YUY2 capture; budget is one 60 Hz frame (16.67 ms), output allocation included"),
    );

    let nv12 = pattern(PIXELS * 3 / 2, 5);
    cases.push(
        Case::new("video", "convert/nv12_to_rgba", move || {
            let out = convert_nv12(&nv12, WIDTH, HEIGHT, FrameFormat::Rgba8).expect("nv12 -> rgba");
            black_box(out);
        })
        .workload("1920x1080 NV12 -> RGBA8")
        .unit("frame")
        .budget_ms(FRAME_BUDGET_60HZ_MS)
        .alloc_budget(RGBA_BYTES as u64)
        .note(
            "NV12 capture path; budget is one 60 Hz frame (16.67 ms), output allocation included",
        ),
    );

    let bgra = pattern(RGBA_BYTES, 7);
    let bgra_for_rgba = bgra.clone();
    cases.push(
        Case::new("video", "convert/bgra_to_rgba", move || {
            let out = convert_bgra(&bgra_for_rgba, WIDTH, HEIGHT, FrameFormat::Rgba8)
                .expect("bgra -> rgba");
            black_box(out);
        })
        .workload("1920x1080 BGRA8 -> RGBA8")
        .unit("frame")
        .budget_ms(FRAME_BUDGET_60HZ_MS)
        .alloc_budget(RGBA_BYTES as u64)
        .note("BGRA capture (macOS AVFoundation) with a fresh 8.29 MB output buffer"),
    );

    let bgra_for_rgb24 = bgra.clone();
    cases.push(
        Case::new("video", "convert/bgra_to_rgb24", move || {
            let out = convert_bgra(&bgra_for_rgb24, WIDTH, HEIGHT, FrameFormat::Rgb24)
                .expect("bgra -> rgb24");
            black_box(out);
        })
        .workload("1920x1080 BGRA8 -> RGB24")
        .unit("frame")
        .budget_ms(FRAME_BUDGET_60HZ_MS)
        .alloc_budget((PIXELS * 3) as u64)
        .note("compact RGB24 path"),
    );

    // Reused scratch buffer path used by the preview renderer and snapshots.
    let mut scratch = vec![0u8; RGBA_BYTES];
    cases.push(
        Case::new("video", "convert/frame_to_rgba_into_bgra", move || {
            frame_to_rgba_into(FrameFormat::Bgra8, &bgra, WIDTH, HEIGHT, &mut scratch)
                .expect("frame_to_rgba_into");
            black_box(scratch[0]);
        })
        .workload("1920x1080 BGRA8 -> RGBA8 into reused Vec")
        .unit("frame")
        .budget_ms(FRAME_BUDGET_60HZ_MS)
        .alloc_budget(0)
        .note("per-render path when the capture format is BGRA; buffer reuse should mean zero allocations"),
    );

    let rgb24 = pattern(PIXELS * 3, 9);
    let mut scratch = vec![0u8; RGBA_BYTES];
    cases.push(
        Case::new("video", "convert/frame_to_rgba_into_rgb24", move || {
            frame_to_rgba_into(FrameFormat::Rgb24, &rgb24, WIDTH, HEIGHT, &mut scratch)
                .expect("frame_to_rgba_into");
            black_box(scratch[0]);
        })
        .workload("1920x1080 RGB24 -> RGBA8 into reused Vec")
        .unit("frame")
        .budget_ms(FRAME_BUDGET_60HZ_MS)
        .alloc_budget(0)
        .note("RGB24 normalization path for the preview renderer"),
    );
}

fn register_decode_cases(cases: &mut Vec<Case>) {
    cases.push(
        Case::new("video", "decode/mjpeg_1080p_to_rgba", || {
            let image = decode_mjpeg(FIXTURE_1080P, FrameFormat::Rgba8).expect("decode MJPEG");
            black_box(image);
        })
        .workload("1920x1080 MJPEG (114 KB) -> RGBA8")
        .unit("frame")
        .budget_ms(FRAME_BUDGET_60HZ_MS)
        .note("default format preferences pick 1080p60 MJPEG, so decode alone gets one 16.67 ms frame (allocations include zune-jpeg scratch buffers)"),
    );

    cases.push(
        Case::new("video", "decode/mjpeg_1080p_to_bgra", || {
            let image = decode_mjpeg(FIXTURE_1080P, FrameFormat::Bgra8).expect("decode MJPEG");
            black_box(image);
        })
        .workload("1920x1080 MJPEG (114 KB) -> BGRA8")
        .unit("frame")
        .budget_ms(FRAME_BUDGET_60HZ_MS)
        .note("BGRA decode variant (allocations include zune-jpeg scratch buffers)"),
    );
}

fn register_snapshot_cases(cases: &mut Vec<Case>) {
    let frame = Frame::new(
        7,
        WIDTH,
        HEIGHT,
        FrameFormat::Rgba8,
        pattern(RGBA_BYTES, 11),
    );
    let jpeg_frame = frame.clone();
    cases.push(
        Case::new("video", "snapshot/jpeg_1080p_q85", move || {
            let snapshot =
                encode_snapshot(&jpeg_frame, &SnapshotRequest::jpeg(85)).expect("encode JPEG");
            black_box(snapshot.bytes.len());
        })
        .workload("RGBA8 1080p -> JPEG quality 85")
        .unit("job")
        .budget_ms(500.0)
        .samples(3)
        .note("MCP capture_screen path; informational latency, not a per-frame budget"),
    );

    let png_frame = frame;
    cases.push(
        Case::new("video", "snapshot/png_1080p", move || {
            let snapshot =
                encode_snapshot(&png_frame, &SnapshotRequest::png()).expect("encode PNG");
            black_box(snapshot.bytes.len());
        })
        .workload("RGBA8 1080p -> PNG")
        .unit("job")
        .budget_ms(2_000.0)
        .samples(3)
        .note("PNG screenshot path; informational latency, not a per-frame budget"),
    );
}

fn register_slot_cases(cases: &mut Vec<Case>) {
    // Shared, retain-on-publish hand-off used by the preview renderer.
    let mut slot = LatestFrameSlot::new();
    slot.publish(Frame::new(
        1,
        WIDTH,
        HEIGHT,
        FrameFormat::Rgba8,
        pattern(RGBA_BYTES, 13),
    ));
    cases.push(
        Case::new("video", "slot/latest_arc_1080p", move || {
            let shared: Option<Arc<Frame>> = slot.latest_arc();
            black_box(shared.is_some());
        })
        .workload("share the retained 1080p frame as Arc")
        .unit("frame")
        .budget_us(5.0)
        .alloc_budget(0)
        .note("preview renderer / screenshot sharing path"),
    );

    // `take()` on a slot that retains the published frame for other readers:
    // both take and re-publishing an existing Arc share pixels (0 allocations).
    let mut slot = LatestFrameSlot::new();
    let mut pending = Some(Arc::new(Frame::new(
        1,
        WIDTH,
        HEIGHT,
        FrameFormat::Rgba8,
        pattern(RGBA_BYTES, 17),
    )));
    cases.push(
        Case::new("video", "slot/publish_then_take_1080p", move || {
            if let Some(frame) = pending.take() {
                slot.publish(frame);
            }
            pending = slot.take();
            black_box(pending.is_some());
        })
        .workload("publish then take() the latest 1080p frame")
        .unit("frame")
        .budget_ms(FRAME_BUDGET_60HZ_MS)
        .alloc_budget(0)
        .note(
            "take() hands off a shared Arc without copying pixels; retained frame stays available",
        ),
    );
}
