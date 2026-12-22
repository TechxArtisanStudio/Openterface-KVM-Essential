//! Platform backend traits and bridging to Core's C vtables.
//!
//! Frontends implement [`HidBackend`] and [`SerialBackend`], then call
//! [`register_backends`] before using any Core native API. Every callback
//! trampoline is wrapped in `catch_unwind` so a Rust panic never crosses the
//! `extern "C"` boundary.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;
use std::slice;
use std::sync::{Arc, Mutex, OnceLock};

use openterface_kvm_essential_core_sys as sys;

use crate::device::DeviceInfo;
use crate::status::{check, CoreError, CoreResult, Status};

/// HID feature-report backend implemented by the frontend.
pub trait HidBackend: Send + Sync + 'static {
    type Context: Send + 'static;

    /// Create the per-device backend context. Returning `None` maps to a
    /// NULL context (Core treats this as an open failure).
    fn create_context(&self, device: &DeviceInfo) -> Option<Self::Context>;

    /// Release the context created by [`HidBackend::create_context`].
    fn destroy_context(&self, context: Self::Context);

    fn open(&self, context: &mut Self::Context) -> Status;

    fn close(&self, context: &mut Self::Context) -> Status;

    fn send_feature_report(&self, context: &mut Self::Context, report: &[u8]) -> Status;

    fn get_feature_report(
        &self,
        context: &mut Self::Context,
        buffer: &mut [u8],
    ) -> Result<usize, Status>;
}

/// Serial port backend implemented by the frontend.
pub trait SerialBackend: Send + Sync + 'static {
    type Context: Send + 'static;

    fn create_context(&self, device: &DeviceInfo) -> Option<Self::Context>;

    fn destroy_context(&self, context: Self::Context);

    fn open(&self, context: &mut Self::Context) -> Status;

    fn close(&self, context: &mut Self::Context) -> Status;

    /// Read up to `buffer.len()` bytes. Returns the number of bytes read.
    fn read(&self, context: &mut Self::Context, buffer: &mut [u8]) -> Result<usize, Status>;

    fn write(&self, context: &mut Self::Context, data: &[u8]) -> Status;
}

fn guard<T>(fallback: T, f: impl FnOnce() -> T) -> T {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(fallback)
}

type InstanceMap = Mutex<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>;

fn hid_instances() -> &'static InstanceMap {
    static REGISTRY: OnceLock<InstanceMap> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn serial_instances() -> &'static InstanceMap {
    static REGISTRY: OnceLock<InstanceMap> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn hid_instance<B: HidBackend>() -> Option<Arc<B>> {
    let guard = hid_instances().lock().ok()?;
    guard.get(&TypeId::of::<B>())?.clone().downcast::<B>().ok()
}

fn serial_instance<B: SerialBackend>() -> Option<Arc<B>> {
    let guard = serial_instances().lock().ok()?;
    guard.get(&TypeId::of::<B>())?.clone().downcast::<B>().ok()
}

// ── HID context & trampolines ────────────────────────────────────────────

struct HidContext<B: HidBackend> {
    backend: Arc<B>,
    inner: Option<B::Context>,
}

unsafe fn hid_context_mut<'a, B: HidBackend>(
    context: *mut c_void,
) -> Option<&'a mut HidContext<B>> {
    if context.is_null() {
        None
    } else {
        Some(&mut *(context as *mut HidContext<B>))
    }
}

unsafe extern "C" fn hid_create_context<B: HidBackend>(
    device: *const sys::op_device_info_t,
) -> *mut c_void {
    guard(ptr::null_mut(), || {
        let Some(backend) = hid_instance::<B>() else {
            return ptr::null_mut();
        };
        let device = if device.is_null() {
            DeviceInfo::new()
        } else {
            DeviceInfo::from_ffi(&*device)
        };
        let Some(inner) = backend.create_context(&device) else {
            return ptr::null_mut();
        };
        let context = Box::new(HidContext {
            backend,
            inner: Some(inner),
        });
        Box::into_raw(context) as *mut c_void
    })
}

unsafe extern "C" fn hid_destroy_context<B: HidBackend>(context: *mut c_void) {
    guard((), || {
        if context.is_null() {
            return;
        }
        let mut context = Box::from_raw(context as *mut HidContext<B>);
        if let Some(inner) = context.inner.take() {
            context.backend.destroy_context(inner);
        }
    })
}

unsafe extern "C" fn hid_open<B: HidBackend>(context: *mut c_void) -> sys::op_status_t {
    guard(Status::Io.to_raw(), || {
        let Some(context) = hid_context_mut::<B>(context) else {
            return Status::InvalidArgument.to_raw();
        };
        let Some(inner) = context.inner.as_mut() else {
            return Status::Uninitialized.to_raw();
        };
        context.backend.open(inner).to_raw()
    })
}

unsafe extern "C" fn hid_close<B: HidBackend>(context: *mut c_void) -> sys::op_status_t {
    guard(Status::Io.to_raw(), || {
        let Some(context) = hid_context_mut::<B>(context) else {
            return Status::InvalidArgument.to_raw();
        };
        let Some(inner) = context.inner.as_mut() else {
            return Status::Uninitialized.to_raw();
        };
        context.backend.close(inner).to_raw()
    })
}

unsafe extern "C" fn hid_send_feature_report<B: HidBackend>(
    context: *mut c_void,
    report: *const u8,
    length: usize,
) -> sys::op_status_t {
    guard(Status::Io.to_raw(), || {
        let Some(context) = hid_context_mut::<B>(context) else {
            return Status::InvalidArgument.to_raw();
        };
        if report.is_null() {
            return Status::InvalidArgument.to_raw();
        }
        let Some(inner) = context.inner.as_mut() else {
            return Status::Uninitialized.to_raw();
        };
        let report = slice::from_raw_parts(report, length);
        context.backend.send_feature_report(inner, report).to_raw()
    })
}

unsafe extern "C" fn hid_get_feature_report<B: HidBackend>(
    context: *mut c_void,
    report: *mut u8,
    capacity: usize,
    out_length: *mut usize,
) -> sys::op_status_t {
    guard(Status::Io.to_raw(), || {
        let Some(context) = hid_context_mut::<B>(context) else {
            return Status::InvalidArgument.to_raw();
        };
        if report.is_null() {
            return Status::InvalidArgument.to_raw();
        }
        let Some(inner) = context.inner.as_mut() else {
            return Status::Uninitialized.to_raw();
        };
        let buffer = slice::from_raw_parts_mut(report, capacity);
        match context.backend.get_feature_report(inner, buffer) {
            Ok(read) => {
                if !out_length.is_null() {
                    *out_length = read.min(capacity);
                }
                Status::Ok.to_raw()
            }
            Err(status) => status.to_raw(),
        }
    })
}

fn hid_vtable<B: HidBackend>() -> sys::op_platform_hid_backend_t {
    sys::op_platform_hid_backend_t {
        create_context: Some(hid_create_context::<B>),
        destroy_context: Some(hid_destroy_context::<B>),
        open: Some(hid_open::<B>),
        close: Some(hid_close::<B>),
        send_feature_report: Some(hid_send_feature_report::<B>),
        get_feature_report: Some(hid_get_feature_report::<B>),
    }
}

// ── Serial context & trampolines ─────────────────────────────────────────

struct SerialContext<B: SerialBackend> {
    backend: Arc<B>,
    inner: Option<B::Context>,
}

unsafe fn serial_context_mut<'a, B: SerialBackend>(
    context: *mut c_void,
) -> Option<&'a mut SerialContext<B>> {
    if context.is_null() {
        None
    } else {
        Some(&mut *(context as *mut SerialContext<B>))
    }
}

unsafe extern "C" fn serial_create_context<B: SerialBackend>(
    device: *const sys::op_device_info_t,
) -> *mut c_void {
    guard(ptr::null_mut(), || {
        let Some(backend) = serial_instance::<B>() else {
            return ptr::null_mut();
        };
        let device = if device.is_null() {
            DeviceInfo::new()
        } else {
            DeviceInfo::from_ffi(&*device)
        };
        let Some(inner) = backend.create_context(&device) else {
            return ptr::null_mut();
        };
        let context = Box::new(SerialContext {
            backend,
            inner: Some(inner),
        });
        Box::into_raw(context) as *mut c_void
    })
}

unsafe extern "C" fn serial_destroy_context<B: SerialBackend>(context: *mut c_void) {
    guard((), || {
        if context.is_null() {
            return;
        }
        let mut context = Box::from_raw(context as *mut SerialContext<B>);
        if let Some(inner) = context.inner.take() {
            context.backend.destroy_context(inner);
        }
    })
}

unsafe extern "C" fn serial_open<B: SerialBackend>(context: *mut c_void) -> sys::op_status_t {
    guard(Status::Io.to_raw(), || {
        let Some(context) = serial_context_mut::<B>(context) else {
            return Status::InvalidArgument.to_raw();
        };
        let Some(inner) = context.inner.as_mut() else {
            return Status::Uninitialized.to_raw();
        };
        context.backend.open(inner).to_raw()
    })
}

unsafe extern "C" fn serial_close<B: SerialBackend>(context: *mut c_void) -> sys::op_status_t {
    guard(Status::Io.to_raw(), || {
        let Some(context) = serial_context_mut::<B>(context) else {
            return Status::InvalidArgument.to_raw();
        };
        let Some(inner) = context.inner.as_mut() else {
            return Status::Uninitialized.to_raw();
        };
        context.backend.close(inner).to_raw()
    })
}

unsafe extern "C" fn serial_read<B: SerialBackend>(
    context: *mut c_void,
    buffer: *mut u8,
    capacity: usize,
    out_length: *mut usize,
) -> sys::op_status_t {
    guard(Status::Io.to_raw(), || {
        let Some(context) = serial_context_mut::<B>(context) else {
            return Status::InvalidArgument.to_raw();
        };
        if buffer.is_null() {
            return Status::InvalidArgument.to_raw();
        }
        let Some(inner) = context.inner.as_mut() else {
            return Status::Uninitialized.to_raw();
        };
        let buffer = slice::from_raw_parts_mut(buffer, capacity);
        match context.backend.read(inner, buffer) {
            Ok(read) => {
                if !out_length.is_null() {
                    *out_length = read.min(capacity);
                }
                Status::Ok.to_raw()
            }
            Err(status) => status.to_raw(),
        }
    })
}

unsafe extern "C" fn serial_write<B: SerialBackend>(
    context: *mut c_void,
    buffer: *const u8,
    length: usize,
) -> sys::op_status_t {
    guard(Status::Io.to_raw(), || {
        let Some(context) = serial_context_mut::<B>(context) else {
            return Status::InvalidArgument.to_raw();
        };
        if buffer.is_null() {
            return Status::InvalidArgument.to_raw();
        }
        let Some(inner) = context.inner.as_mut() else {
            return Status::Uninitialized.to_raw();
        };
        let data = slice::from_raw_parts(buffer, length);
        context.backend.write(inner, data).to_raw()
    })
}

fn serial_vtable<B: SerialBackend>() -> sys::op_platform_serial_backend_t {
    sys::op_platform_serial_backend_t {
        create_context: Some(serial_create_context::<B>),
        destroy_context: Some(serial_destroy_context::<B>),
        open: Some(serial_open::<B>),
        close: Some(serial_close::<B>),
        read: Some(serial_read::<B>),
        write: Some(serial_write::<B>),
    }
}

/// Token proving the backends were registered with Core.
///
/// Core keeps the registered pointers for the process lifetime; the vtables
/// and backend struct are intentionally leaked once per registration.
#[must_use]
pub struct BackendRegistration {
    _private: (),
}

/// Register HID and serial backends with Core.
///
/// One instance per backend type is kept in a process-wide registry; calling
/// this again with the same backend types replaces the instances and the
/// Core registration.
pub fn register_backends<H: HidBackend, S: SerialBackend>(
    hid: H,
    serial: S,
) -> CoreResult<BackendRegistration> {
    {
        let mut registry = hid_instances()
            .lock()
            .map_err(|_| CoreError::Ffi("hid backend registry poisoned"))?;
        registry.insert(TypeId::of::<H>(), Arc::new(hid));
    }
    {
        let mut registry = serial_instances()
            .lock()
            .map_err(|_| CoreError::Ffi("serial backend registry poisoned"))?;
        registry.insert(TypeId::of::<S>(), Arc::new(serial));
    }

    let hid_vtable: &'static sys::op_platform_hid_backend_t =
        Box::leak(Box::new(hid_vtable::<H>()));
    let serial_vtable: &'static sys::op_platform_serial_backend_t =
        Box::leak(Box::new(serial_vtable::<S>()));
    let backends: &'static sys::op_platform_backends_t =
        Box::leak(Box::new(sys::op_platform_backends_t {
            hid_backend: hid_vtable as *const _,
            serial_backend: serial_vtable as *const _,
        }));

    check(unsafe { sys::op_core_register_platform_backends(backends) })?;
    Ok(BackendRegistration { _private: () })
}
