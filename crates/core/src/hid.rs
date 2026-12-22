//! RAII wrapper around `op_hid_device_session_t`.

use std::ptr;

use openterface_kvm_essential_core_sys as sys;

use crate::device::DeviceInfo;
use crate::status::{check, CoreError, CoreResult};

/// HID feature-report session bound to a device.
pub struct HidSession {
    raw: *mut sys::op_hid_device_session_t,
}

impl HidSession {
    pub fn create(device: &DeviceInfo) -> CoreResult<Self> {
        let mut raw = ptr::null_mut();
        check(unsafe { sys::op_hid_device_session_create(device.as_ptr(), &mut raw) })?;
        if raw.is_null() {
            return Err(CoreError::Ffi("null hid session"));
        }
        Ok(Self { raw })
    }

    pub fn as_ptr(&self) -> *mut sys::op_hid_device_session_t {
        self.raw
    }

    pub fn open(&self) -> CoreResult<()> {
        check(unsafe { sys::op_hid_device_session_open(self.raw) })
    }

    pub fn close(&self) -> CoreResult<()> {
        check(unsafe { sys::op_hid_device_session_close(self.raw) })
    }

    pub fn is_open(&self) -> bool {
        unsafe { sys::op_hid_device_session_is_open(self.raw) != 0 }
    }

    /// Snapshot of the device info stored inside the session.
    pub fn device(&self) -> DeviceInfo {
        let ptr = unsafe { sys::op_hid_device_session_device(self.raw) };
        if ptr.is_null() {
            DeviceInfo::new()
        } else {
            DeviceInfo::from_ffi(unsafe { &*ptr })
        }
    }

    pub fn send_feature_report(&self, report: &[u8]) -> CoreResult<()> {
        check(unsafe {
            sys::op_hid_device_session_send_feature_report(self.raw, report.as_ptr(), report.len())
        })
    }

    pub fn get_feature_report(&self, buffer: &mut [u8]) -> CoreResult<usize> {
        let mut out_length = 0usize;
        check(unsafe {
            sys::op_hid_device_session_get_feature_report(
                self.raw,
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut out_length,
            )
        })?;
        Ok(out_length.min(buffer.len()))
    }
}

impl Drop for HidSession {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { sys::op_hid_device_session_destroy(self.raw) };
            self.raw = ptr::null_mut();
        }
    }
}
