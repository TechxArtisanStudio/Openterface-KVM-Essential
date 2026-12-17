//! Compiles the Objective-C CoreAudio shim on macOS.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=native/audio_capture.h");
    println!("cargo:rerun-if-changed=native/audio_capture.m");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }

    cc::Build::new()
        .file("native/audio_capture.m")
        .flag("-fobjc-arc")
        .flag("-fblocks")
        .flag_if_supported("-Wall")
        .flag_if_supported("-Wno-deprecated-declarations")
        .compile("openterface_audio_capture");

    for framework in [
        "Foundation",
        "CoreFoundation",
        "CoreAudio",
        "AudioToolbox",
        "AVFoundation",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
