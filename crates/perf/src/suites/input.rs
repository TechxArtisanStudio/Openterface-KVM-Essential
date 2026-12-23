//! Keyboard/mouse routing, paste job construction and layout lookup benchmarks.

use std::hint::black_box;
use std::time::Instant;

use openterface_kvm_essential_input::{
    plan_text, InputRouter, LayoutCatalog, LayoutKeyInput, MouseMode, PasteJob, PhysicalKey,
    Viewport,
};

use crate::harness::Case;

const UI_FRAME_MS: f64 = 1000.0 / 60.0;

fn repeated_text(chars: usize) -> String {
    "The quick brown fox jumps over the lazy dog. 0123456789\n"
        .chars()
        .cycle()
        .take(chars)
        .collect()
}

pub fn register(cases: &mut Vec<Case>) {
    register_key_cases(cases);
    register_pointer_cases(cases);
    register_paste_cases(cases);
    register_layout_cases(cases);
}

fn register_key_cases(cases: &mut Vec<Case>) {
    let us = LayoutCatalog::builtin()
        .get("qwerty_us")
        .expect("built-in qwerty_us layout")
        .clone();
    let de = LayoutCatalog::builtin()
        .get("qwertz_de")
        .expect("built-in qwertz_de layout")
        .clone();

    // Baseline: physical key events without layout resolution.
    let mut router = InputRouter::new();
    cases.push(
        Case::new("input", "router/key_physical_us", move || {
            for _ in 0..500 {
                let press = router
                    .handle_key(PhysicalKey::KeyA, true, false)
                    .expect("press");
                let release = router
                    .handle_key(PhysicalKey::KeyA, false, false)
                    .expect("release");
                black_box(press);
                black_box(release);
            }
        })
        .workload("500 press/release pairs, physical US table only")
        .unit("event")
        .ops_per_run(1_000)
        .budget_us(2.0)
        .alloc_budget(0)
        .note("baseline for comparison with layout-aware routing"),
    );

    // Layout-aware typing with character text and logical key (the egui path).
    let mut router = InputRouter::with_layout(us.clone());
    cases.push(
        Case::new("input", "router/key_text_us", move || {
            for _ in 0..500 {
                let press = router
                    .handle_layout_key(
                        LayoutKeyInput::new(PhysicalKey::KeyA, true)
                            .with_logical_key("KeyA")
                            .with_text('a'),
                    )
                    .expect("press");
                let release = router
                    .handle_layout_key(
                        LayoutKeyInput::new(PhysicalKey::KeyA, false)
                            .with_logical_key("KeyA")
                            .with_text('a'),
                    )
                    .expect("release");
                black_box(press);
                black_box(release);
            }
        })
        .workload("500 press/release pairs with text + logical key, qwerty_us")
        .unit("event")
        .ops_per_run(1_000)
        .budget_us(2.0)
        .alloc_budget(0)
        .note("layout-aware key events must not allocate on the input hot path"),
    );

    // Logical-key-only path (no text): hits normalize_key_name / steps_for_char.
    let mut router = InputRouter::with_layout(de);
    cases.push(
        Case::new("input", "router/key_logical_de", move || {
            for _ in 0..500 {
                let press = router
                    .handle_layout_key(
                        LayoutKeyInput::new(PhysicalKey::KeyZ, true).with_logical_key("KeyY"),
                    )
                    .expect("press");
                let release = router
                    .handle_layout_key(
                        LayoutKeyInput::new(PhysicalKey::KeyZ, false).with_logical_key("KeyY"),
                    )
                    .expect("release");
                black_box(press);
                black_box(release);
            }
        })
        .workload("500 press/release pairs, logical key only, qwertz_de (Y/Z swap)")
        .unit("event")
        .ops_per_run(1_000)
        .budget_us(2.0)
        .alloc_budget(0)
        .note("logical-key resolution normalizes name strings on every event"),
    );
}

fn register_pointer_cases(cases: &mut Vec<Case>) {
    let mut router = InputRouter::new();
    cases.push(
        Case::new("input", "router/pointer_move_absolute", move || {
            for index in 0..10_000u32 {
                let viewport = Viewport::new(
                    (index % 800) as f32,
                    ((index / 800) % 600) as f32,
                    800.0,
                    600.0,
                    1920.0,
                    1080.0,
                );
                let packet = router.pointer_move(Some(&viewport)).expect("pointer move");
                black_box(packet);
            }
        })
        .workload("10000 letterboxed viewport moves -> 0..4096")
        .unit("event")
        .ops_per_run(10_000)
        .budget_us(2.0)
        .alloc_budget(0)
        .note("pointer motion arrives at display rate while dragging"),
    );

    let mut router = InputRouter::new();
    router.set_mode(MouseMode::Relative);
    cases.push(
        Case::new("input", "router/relative_accumulate_flush", move || {
            for _ in 0..2_000 {
                router.motion_relative(1.5, 0.5);
                let packets = router.flush_relative().expect("flush");
                black_box(packets);
            }
        })
        .workload("2000 accumulate + flush cycles, relative mode")
        .unit("flush")
        .ops_per_run(2_000)
        .budget_us(2.0)
        .note("relative mode emits coalesced i8 reports; each flush returns a fresh Vec"),
    );
}

fn register_paste_cases(cases: &mut Vec<Case>) {
    let us = LayoutCatalog::builtin()
        .get("qwerty_us")
        .expect("built-in qwerty_us layout")
        .clone();
    let now = Instant::now();

    for chars in [1_000usize, 10_000usize] {
        let text = repeated_text(chars);
        let layout = us.clone();
        let name = if chars == 1_000 {
            "paste/build_job_1k_chars"
        } else {
            "paste/build_job_10k_chars"
        };
        let workload = if chars == 1_000 {
            "1000-char clipboard text, qwerty_us"
        } else {
            "10000-char clipboard text, qwerty_us"
        };
        cases.push(
            Case::new("input", name, move || {
                let job = PasteJob::with_layout(&text, &layout, 0, now);
                black_box(job.progress().total_chars);
            })
            .workload(workload)
            .unit("job")
            .budget_ms(UI_FRAME_MS)
            .note(
                "paste start runs synchronously on the UI thread; must stay inside one 60 Hz frame",
            ),
        );

        let text = repeated_text(chars);
        let layout = us.clone();
        let name = if chars == 1_000 {
            "command/plan_text_1k_chars"
        } else {
            "command/plan_text_10k_chars"
        };
        let workload = if chars == 1_000 {
            "1000-char MCP type_text plan"
        } else {
            "10000-char MCP type_text plan"
        };
        cases.push(
            Case::new("input", name, move || {
                let plan = plan_text(&text, &layout, 0, now);
                black_box(plan.total_chars);
            })
            .workload(workload)
            .unit("job")
            .budget_ms(UI_FRAME_MS)
            .note("plan_text builds the PasteJob and then walks every character again to collect unsupported chars"),
        );
    }
}

fn register_layout_cases(cases: &mut Vec<Case>) {
    cases.push(
        Case::new("input", "layout/catalog_builtin_load", || {
            let catalog = LayoutCatalog::builtin();
            black_box(catalog.len());
        })
        .workload("parse every built-in keyboard layout JSON")
        .unit("load")
        .budget_ms(100.0)
        .note("one-time startup / settings-panel cost; not cached across calls"),
    );

    let us = LayoutCatalog::builtin()
        .get("qwerty_us")
        .expect("built-in qwerty_us layout")
        .clone();
    let chars: Vec<char> = us.char_mapping.keys().copied().collect();
    let count = chars.len() as u64;
    cases.push(
        Case::new("input", "layout/steps_for_char_us", move || {
            for &ch in &chars {
                black_box(us.steps_for_char(ch));
            }
        })
        .workload("resolve every mapped character of qwerty_us")
        .unit("char")
        .ops_per_run(count)
        .budget_us(5.0)
        .alloc_budget(0)
        .note("steps_for_char is called several times per key/paste character and should not allocate"),
    );
}
