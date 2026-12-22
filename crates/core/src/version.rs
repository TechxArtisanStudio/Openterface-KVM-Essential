//! Core version queries.

use std::ffi::CStr;

use openterface_kvm_essential_core_sys as sys;

/// Semantic version reported by Core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl Version {
    pub fn from_raw(raw: sys::op_version_t) -> Self {
        Self {
            major: raw.major,
            minor: raw.minor,
            patch: raw.patch,
        }
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// `op_core_version()`.
pub fn core_version() -> Version {
    Version::from_raw(unsafe { sys::op_core_version() })
}

/// `op_core_version_string()`.
pub fn core_version_string() -> String {
    unsafe {
        let ptr = sys::op_core_version_string();
        if ptr.is_null() {
            return String::new();
        }
        CStr::from_ptr(ptr).to_string_lossy().into_owned()
    }
}

/// `op_core_native_version()`.
pub fn core_native_version() -> Version {
    Version::from_raw(unsafe { sys::op_core_native_version() })
}
