//! Compiles the Objective-C AVFoundation capture shim on macOS.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=native/avf_capture.h");
    println!("cargo:rerun-if-changed=native/avf_capture.m");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }

    cc::Build::new()
        .file("native/avf_capture.m")
        .flag("-fobjc-arc")
        .flag("-fblocks")
        .flag_if_supported("-Wall")
        .compile("openterface_avf_capture");

    for framework in [
        "Foundation",
        "AVFoundation",
        "CoreMedia",
        "CoreVideo",
        "CoreGraphics",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
