//! Build script for `openterface-kvm-essential-core-sys`.
//!
//! 1. Compiles the vendored `third_party/Openterface_Core` C sources with the
//!    `cc` crate (no CMake dependency), mirroring the source list in its
//!    `CMakeLists.txt`.
//! 2. Generates FFI bindings with `bindgen` (requires libclang).

use std::env;
use std::path::PathBuf;

/// Common (platform independent) Core sources.
const COMMON_SOURCES: &[&str] = &[
    "src/core/version.c",
    "src/capability/capability.c",
    "src/device/device_info.c",
    "src/profile/profile.c",
    "src/transport/transport.c",
];

/// Input layer + CH9329 protocol sources.
const INPUT_PROTOCOL_SOURCES: &[&str] = &[
    "src/input/input_code_map.c",
    "src/input/input_packet.c",
    "src/input/input_parser.c",
    "src/protocol/ch9329/protocol_ch9329.c",
];

/// Native layer sources (chip/HID/video/USB/watchdog).
const NATIVE_SOURCES: &[&str] = &[
    "src/core/native_entry.c",
    "src/chip/chip_detector.c",
    "src/chip/video_chip_controller.c",
    "src/chip/serial_chip.c",
    "src/hid/hid_device_session.c",
    "src/hid/hid_transaction_guard.c",
    "src/video_status/video_status_poller.c",
    "src/usb_mode/usb_mode_controller.c",
    "src/usb_mode/usb_mode_ms21xx.c",
    "src/usb_mode/usb_mode_serial.c",
    "src/watchdog/connection_watchdog.c",
];

fn core_dir() -> PathBuf {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let core = manifest_dir.join("../../third_party/Openterface_Core");
    if !core.join("include/openterface/core.h").exists() {
        panic!(
            "Openterface_Core submodule not found at {}. Run `git submodule update --init --recursive`.",
            core.display()
        );
    }
    core
}

fn main() {
    let core = core_dir();
    let include_dir = core.join("include");

    println!("cargo:rerun-if-changed=wrapper.h");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", include_dir.display());
    println!("cargo:rerun-if-changed={}", core.join("src").display());

    let mut build = cc::Build::new();
    build.include(&include_dir);
    // Private includes required by the native layer (see Core CMakeLists.txt).
    build.include(core.join("src/hid"));
    build.include(core.join("src/chip"));
    if !build.get_compiler().is_like_msvc() {
        build.flag_if_supported("-std=c17");
        build.flag_if_supported("-Wall");
        build.flag_if_supported("-Wextra");
    }
    for src in COMMON_SOURCES
        .iter()
        .chain(INPUT_PROTOCOL_SOURCES)
        .chain(NATIVE_SOURCES)
    {
        let path = core.join(src);
        println!("cargo:rerun-if-changed={}", path.display());
        build.file(&path);
    }
    build.compile("openterface_kvm_essential_core");

    // ── bindgen ─────────────────────────────────────────────────────────
    let bindings = bindgen::Builder::default()
        .header("wrapper.h")
        .clang_arg(format!("-I{}", include_dir.display()))
        .allowlist_function("op_.*")
        .allowlist_type("op_.*")
        .allowlist_var("OP_.*")
        .allowlist_var("KM_.*")
        .prepend_enum_name(false)
        .derive_default(true)
        .derive_debug(true)
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .generate()
        .expect(
            "bindgen failed to generate bindings (is libclang installed? set LIBCLANG_PATH if needed)",
        );

    let out_path = PathBuf::from(env::var("OUT_DIR").unwrap()).join("bindings.rs");

    // MSVC's C ABI gives plain `enum`s a signed `int` underlying type, so
    // bindgen emits the `op_*_t` enum typedefs as `c_int` on Windows while
    // Unix targets get `c_uint` (the Itanium ABI picks unsigned when no
    // enumerator is negative). All of those enums are non-negative codes,
    // flags or kind discriminants and the safe wrapper uses `u32` for them on
    // every platform, so normalize the generated aliases to `c_uint`.
    let code = bindings
        .to_string()
        .lines()
        .map(|line| {
            if line.starts_with("pub type op_") && line.ends_with("= ::std::os::raw::c_int;") {
                line.replacen("= ::std::os::raw::c_int;", "= ::std::os::raw::c_uint;", 1)
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(out_path, code).expect("failed to write bindings.rs");
}
