//! Serial transport backed by Core's native transport vtable.

use openterface_kvm_essential_core_sys as sys;

use crate::device::DeviceInfo;
use crate::status::{check, CoreResult};

/// RAII wrapper for `op_transport_t` initialized through
/// `op_native_transport_init_serial`. Requires a registered serial backend.
pub struct SerialTransport {
    raw: Box<sys::op_transport_t>,
    initialized: bool,
}

// The transport is owned by the calling thread / session. Kept `Send` so a
// future serial I/O thread can take ownership.
unsafe impl Send for SerialTransport {}

impl SerialTransport {
    pub fn init_serial(device: &DeviceInfo) -> CoreResult<Self> {
        let mut raw = Box::new(unsafe { std::mem::zeroed::<sys::op_transport_t>() });
        check(unsafe { sys::op_native_transport_init_serial(raw.as_mut(), device.as_ptr()) })?;
        Ok(Self {
            raw,
            initialized: true,
        })
    }

    pub fn as_mut_ptr(&self) -> *mut sys::op_transport_t {
        self.raw.as_ref() as *const sys::op_transport_t as *mut sys::op_transport_t
    }

    pub fn is_open(&self) -> bool {
        self.raw.is_open != 0
    }

    pub fn kind_label(&self) -> String {
        let ptr = unsafe { sys::op_transport_kind_label(self.raw.kind) };
        unsafe { crate::device::cstr_to_string(ptr) }
    }

    pub fn open(&mut self) -> CoreResult<()> {
        check(unsafe { sys::op_transport_open(self.raw.as_mut()) })
    }

    pub fn close(&mut self) -> CoreResult<()> {
        check(unsafe { sys::op_transport_close(self.raw.as_mut()) })
    }

    pub fn write(&mut self, data: &[u8]) -> CoreResult<()> {
        check(unsafe { sys::op_transport_write(self.raw.as_mut(), data.as_ptr(), data.len()) })
    }

    pub fn read(&mut self, buffer: &mut [u8]) -> CoreResult<usize> {
        let mut out_length = 0usize;
        check(unsafe {
            sys::op_transport_read(
                self.raw.as_mut(),
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut out_length,
            )
        })?;
        Ok(out_length.min(buffer.len()))
    }
}

impl Drop for SerialTransport {
    fn drop(&mut self) {
        if self.initialized {
            unsafe { sys::op_native_transport_release(self.raw.as_mut()) };
            self.initialized = false;
        }
    }
}

impl std::fmt::Debug for SerialTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SerialTransport")
            .field("kind", &self.raw.kind)
            .field("is_open", &self.is_open())
            .finish()
    }
}
