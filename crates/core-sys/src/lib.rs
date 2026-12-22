//! Raw FFI bindings for `Openterface_Core` plus the compiled static library.
//!
//! This crate contains no business logic. Use `openterface-kvm-essential-core` for safe
//! wrappers and backend bridging.

#![allow(
    non_upper_case_globals,
    non_camel_case_types,
    non_snake_case,
    dead_code
)]

include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
