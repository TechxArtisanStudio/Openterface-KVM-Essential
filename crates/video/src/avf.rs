//! macOS AVFoundation capture backend (`VideoSource` implementation).
//!
//! A small Objective-C shim (`native/avf_capture.m`) wraps
//! `AVCaptureSession`/`AVCaptureVideoDataOutput` and delivers BGRA frames on a
//! GCD queue. This module maps device/format descriptors to [`VideoFormat`],
//! exposes TCC permission helpers and converts frames to tightly packed RGBA.

use std::ffi::{c_char, c_int, c_void, CString};
use std::ptr;
use std::time::Duration;

use crate::avf_format::{formats_from_ranges, select_range_for_format, AvfFormatRange};
use crate::convert::convert_bgra_strided;
use crate::format::{Frame, FrameFormat, VideoError, VideoFormat};
use crate::source::VideoSource;

const ERR_NOT_FOUND: c_int = 1;
const ERR_PERMISSION_DENIED: c_int = 2;
const ERR_BUSY: c_int = 3;
const ERR_UNSUPPORTED_FORMAT: c_int = 4;
const ERR_DISCONNECTED: c_int = 5;

const ERROR_BUFFER_LEN: usize = 512;
const MAX_DEVICES: usize = 64;

#[repr(C)]
#[derive(Clone)]
struct OpAvfDeviceInfo {
    unique_id: [c_char; 128],
    name: [c_char; 256],
    model_id: [c_char; 256],
}

impl Default for OpAvfDeviceInfo {
    fn default() -> Self {
        Self {
            unique_id: [0; 128],
            name: [0; 256],
            model_id: [0; 256],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct OpAvfRawFormat {
    width: u32,
    height: u32,
    fourcc: u32,
    min_fps: f64,
    max_fps: f64,
}

impl Default for OpAvfRawFormat {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            fourcc: 0,
            min_fps: 0.0,
            max_fps: 0.0,
        }
    }
}

#[repr(C)]
struct OpAvfFrame {
    data: *mut u8,
    len: usize,
    width: u32,
    height: u32,
    bytes_per_row: u32,
    sequence: u64,
}

extern "C" {
    fn op_avf_authorization_status() -> c_int;
    fn op_avf_request_access(timeout_ms: c_int) -> c_int;
    fn op_avf_list_devices(out: *mut OpAvfDeviceInfo, max_count: c_int) -> c_int;
    fn op_avf_list_formats(
        unique_id: *const c_char,
        out: *mut OpAvfRawFormat,
        max_count: c_int,
        error_code: *mut c_int,
        err_buf: *mut c_char,
        err_len: usize,
    ) -> c_int;
    fn op_avf_capture_create(
        unique_id: *const c_char,
        error_code: *mut c_int,
        err_buf: *mut c_char,
        err_len: usize,
    ) -> *mut c_void;
    fn op_avf_capture_destroy(handle: *mut c_void);
    fn op_avf_capture_device_info(handle: *mut c_void, out: *mut OpAvfDeviceInfo) -> c_int;
    fn op_avf_capture_start(
        handle: *mut c_void,
        width: u32,
        height: u32,
        fourcc: u32,
        fps: f64,
        error_code: *mut c_int,
        err_buf: *mut c_char,
        err_len: usize,
    ) -> c_int;
    fn op_avf_capture_stop(handle: *mut c_void);
    fn op_avf_capture_next_frame(
        handle: *mut c_void,
        timeout_ms: u32,
        out: *mut OpAvfFrame,
        error_code: *mut c_int,
        err_buf: *mut c_char,
        err_len: usize,
    ) -> c_int;
    fn op_avf_frame_free(frame: *mut OpAvfFrame);
    fn op_avf_set_log_path(path: *const c_char);
}

/// macOS TCC camera authorization state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvfAuthorization {
    NotDetermined,
    Restricted,
    Denied,
    Authorized,
    Unknown,
}

impl AvfAuthorization {
    pub fn from_raw(value: c_int) -> Self {
        match value {
            0 => AvfAuthorization::NotDetermined,
            1 => AvfAuthorization::Restricted,
            2 => AvfAuthorization::Denied,
            3 => AvfAuthorization::Authorized,
            _ => AvfAuthorization::Unknown,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            AvfAuthorization::NotDetermined => "not-determined",
            AvfAuthorization::Restricted => "restricted",
            AvfAuthorization::Denied => "denied",
            AvfAuthorization::Authorized => "authorized",
            AvfAuthorization::Unknown => "unknown",
        }
    }

    pub fn is_authorized(self) -> bool {
        matches!(self, AvfAuthorization::Authorized)
    }
}

/// A video device discovered through AVFoundation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvfDeviceInfo {
    /// AVFoundation `uniqueID`; matches the platform `camera_path` for UVC
    /// devices such as `0x200000345f2132`.
    pub unique_id: String,
    pub name: String,
    pub model_id: String,
}

/// Current TCC authorization state without prompting.
pub fn authorization_status() -> AvfAuthorization {
    AvfAuthorization::from_raw(unsafe { op_avf_authorization_status() })
}

/// Route AVFoundation shim diagnostics (exceptions, error codes, session
/// lifecycle and pushed-frame counters) to an append-only log file.
///
/// Pass `None` to disable file logging. Call before starting any capture so
/// early session errors are captured too.
pub fn set_log_path(path: Option<&std::path::Path>) {
    let c_path = path.and_then(|path| CString::new(path.to_string_lossy().as_bytes()).ok());
    unsafe {
        op_avf_set_log_path(c_path.as_ref().map_or(ptr::null(), |path| path.as_ptr()));
    }
}

/// Request camera access, blocking up to `timeout` for the TCC decision.
///
/// Returns `Ok(true)` when granted, `Ok(false)` when denied/restricted and
/// `Err(VideoError::Timeout)` when no decision arrived in time.
pub fn request_permission(timeout: Duration) -> Result<bool, VideoError> {
    let timeout_ms = timeout.as_millis().min(c_int::MAX as u128) as c_int;
    match unsafe { op_avf_request_access(timeout_ms) } {
        1 => Ok(true),
        0 => Ok(false),
        _ => Err(VideoError::Timeout),
    }
}

/// Enumerate video capture devices known to AVFoundation.
pub fn list_avf_devices() -> Vec<AvfDeviceInfo> {
    let mut buffer = vec![OpAvfDeviceInfo::default(); MAX_DEVICES];
    let count = unsafe { op_avf_list_devices(buffer.as_mut_ptr(), MAX_DEVICES as c_int) };
    if count <= 0 {
        return Vec::new();
    }
    buffer
        .into_iter()
        .take(count as usize)
        .map(device_info_from_raw)
        .collect()
}

/// Raw AVFoundation format ranges for the device with `unique_id`
/// (empty selects the first device).
pub fn raw_formats(unique_id: &str) -> Result<Vec<AvfFormatRange>, VideoError> {
    let uid = CString::new(unique_id)
        .map_err(|_| VideoError::Backend("device unique id contains a NUL byte".to_string()))?;
    let mut capacity = 64usize;
    loop {
        let mut buffer = vec![OpAvfRawFormat::default(); capacity];
        let mut error_code: c_int = 0;
        let mut err_buf = [0 as c_char; ERROR_BUFFER_LEN];
        let count = unsafe {
            op_avf_list_formats(
                uid.as_ptr(),
                buffer.as_mut_ptr(),
                capacity as c_int,
                &mut error_code,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if count < 0 {
            return Err(ffi_error(error_code, &err_buf));
        }
        let count = count as usize;
        if count < capacity || capacity >= 16_384 {
            return Ok(buffer
                .into_iter()
                .take(count)
                .map(|raw| {
                    AvfFormatRange::new(raw.width, raw.height, raw.fourcc, raw.min_fps, raw.max_fps)
                })
                .collect());
        }
        capacity *= 2;
    }
}

/// Negotiable [`VideoFormat`] list for a device (empty id = first device).
pub fn list_formats(unique_id: &str) -> Result<Vec<VideoFormat>, VideoError> {
    Ok(formats_from_ranges(&raw_formats(unique_id)?))
}

fn device_info_from_raw(raw: OpAvfDeviceInfo) -> AvfDeviceInfo {
    AvfDeviceInfo {
        unique_id: c_buffer_to_string(&raw.unique_id),
        name: c_buffer_to_string(&raw.name),
        model_id: c_buffer_to_string(&raw.model_id),
    }
}

fn c_buffer_to_string(buffer: &[c_char]) -> String {
    let bytes: Vec<u8> = buffer
        .iter()
        .take_while(|&&byte| byte != 0)
        .map(|&byte| byte as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn ffi_error(code: c_int, err_buf: &[c_char; ERROR_BUFFER_LEN]) -> VideoError {
    let message = c_buffer_to_string(err_buf);
    match code {
        ERR_NOT_FOUND => VideoError::NotFound,
        ERR_PERMISSION_DENIED => VideoError::PermissionDenied,
        ERR_BUSY => VideoError::Busy,
        ERR_UNSUPPORTED_FORMAT => VideoError::UnsupportedFormat,
        ERR_DISCONNECTED => VideoError::Disconnected,
        _ => VideoError::Backend(if message.is_empty() {
            format!("AVFoundation error {code}")
        } else {
            message
        }),
    }
}

/// AVFoundation `VideoSource` for one camera device.
///
/// Created with [`AvfVideoSource::open`] after camera permission has been
/// granted. Frames are delivered as tightly packed [`FrameFormat::Rgba8`].
pub struct AvfVideoSource {
    handle: *mut c_void,
    device: AvfDeviceInfo,
    formats: Vec<VideoFormat>,
    raw_formats: Vec<AvfFormatRange>,
    active: Option<VideoFormat>,
    running: bool,
}

// SAFETY: `handle` points to an Objective-C object that is only touched
// through its FFI methods, which synchronize frame access with an
// `NSCondition` and use a private serial GCD queue for callbacks. Moving the
// Rust wrapper to a capture worker thread is therefore sound.
unsafe impl Send for AvfVideoSource {}

impl AvfVideoSource {
    /// Open the camera with AVFoundation `uniqueID == unique_id`
    /// (an empty string selects the first discovered camera).
    ///
    /// Requires camera authorization; see [`authorization_status`] and
    /// [`request_permission`]. Returns [`VideoError::PermissionDenied`] when
    /// access has not been granted.
    pub fn open(unique_id: &str) -> Result<Self, VideoError> {
        let uid = CString::new(unique_id)
            .map_err(|_| VideoError::Backend("device unique id contains a NUL byte".to_string()))?;
        let mut error_code: c_int = 0;
        let mut err_buf = [0 as c_char; ERROR_BUFFER_LEN];
        let handle = unsafe {
            op_avf_capture_create(
                uid.as_ptr(),
                &mut error_code,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if handle.is_null() {
            return Err(ffi_error(error_code, &err_buf));
        }

        let mut raw_info = OpAvfDeviceInfo::default();
        let info_ok = unsafe { op_avf_capture_device_info(handle, &mut raw_info) } == 0;
        let device = if info_ok {
            device_info_from_raw(raw_info)
        } else {
            AvfDeviceInfo {
                unique_id: unique_id.to_string(),
                name: String::new(),
                model_id: String::new(),
            }
        };

        let raw_formats = match raw_formats(&device.unique_id) {
            Ok(ranges) => ranges,
            Err(error) => {
                unsafe { op_avf_capture_destroy(handle) };
                return Err(error);
            }
        };
        let formats = formats_from_ranges(&raw_formats);
        Ok(Self {
            handle,
            device,
            formats,
            raw_formats,
            active: None,
            running: false,
        })
    }

    /// Open the first camera reported by AVFoundation.
    pub fn open_default() -> Result<Self, VideoError> {
        Self::open("")
    }

    /// Device descriptor for the opened camera.
    pub fn device_info(&self) -> &AvfDeviceInfo {
        &self.device
    }

    /// Raw AVFoundation ranges backing [`formats`](Self::formats).
    pub fn raw_format_ranges(&self) -> &[AvfFormatRange] {
        &self.raw_formats
    }
}

impl VideoSource for AvfVideoSource {
    fn formats(&self) -> &[VideoFormat] {
        &self.formats
    }

    fn start(&mut self, format: VideoFormat) -> Result<(), VideoError> {
        if !self.formats.contains(&format) {
            return Err(VideoError::UnsupportedFormat);
        }
        let range = select_range_for_format(&self.raw_formats, format)
            .ok_or(VideoError::UnsupportedFormat)?;
        let mut error_code: c_int = 0;
        let mut err_buf = [0 as c_char; ERROR_BUFFER_LEN];
        let status = unsafe {
            op_avf_capture_start(
                self.handle,
                format.width,
                format.height,
                range.fourcc,
                format.fps_milli as f64 / 1000.0,
                &mut error_code,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if status != 0 {
            self.running = false;
            self.active = None;
            return Err(ffi_error(error_code, &err_buf));
        }
        self.running = true;
        self.active = Some(format);
        Ok(())
    }

    fn stop(&mut self) {
        if !self.handle.is_null() {
            unsafe { op_avf_capture_stop(self.handle) };
        }
        self.running = false;
        self.active = None;
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Frame, VideoError> {
        if !self.running {
            return Err(VideoError::NotStarted);
        }
        let timeout_ms = if timeout.is_zero() {
            0
        } else {
            timeout.as_millis().clamp(1, u32::MAX as u128) as u32
        };
        let mut raw = OpAvfFrame {
            data: ptr::null_mut(),
            len: 0,
            width: 0,
            height: 0,
            bytes_per_row: 0,
            sequence: 0,
        };
        let mut error_code: c_int = 0;
        let mut err_buf = [0 as c_char; ERROR_BUFFER_LEN];
        let status = unsafe {
            op_avf_capture_next_frame(
                self.handle,
                timeout_ms,
                &mut raw,
                &mut error_code,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        match status {
            0 => {
                let result = if raw.data.is_null() || raw.len == 0 {
                    Err(VideoError::InvalidFrame(
                        "AVFoundation returned an empty frame".to_string(),
                    ))
                } else {
                    // SAFETY: the shim guarantees `data` is valid for `len`
                    // bytes until op_avf_frame_free.
                    let bytes = unsafe { std::slice::from_raw_parts(raw.data, raw.len) };
                    convert_bgra_strided(
                        bytes,
                        raw.width,
                        raw.height,
                        raw.bytes_per_row as usize,
                        FrameFormat::Rgba8,
                    )
                    .map(|data| {
                        Frame::new(
                            raw.sequence,
                            raw.width,
                            raw.height,
                            FrameFormat::Rgba8,
                            data,
                        )
                    })
                };
                unsafe { op_avf_frame_free(&mut raw) };
                result
            }
            1 => Err(VideoError::Timeout),
            _ => Err(ffi_error(error_code, &err_buf)),
        }
    }

    fn is_running(&self) -> bool {
        self.running && self.active.is_some()
    }
}

impl Drop for AvfVideoSource {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                op_avf_capture_stop(self.handle);
                op_avf_capture_destroy(self.handle);
            }
            self.handle = ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorization_raw_values_map_to_expected_states() {
        assert_eq!(
            AvfAuthorization::from_raw(0),
            AvfAuthorization::NotDetermined
        );
        assert_eq!(AvfAuthorization::from_raw(1), AvfAuthorization::Restricted);
        assert_eq!(AvfAuthorization::from_raw(2), AvfAuthorization::Denied);
        assert_eq!(AvfAuthorization::from_raw(3), AvfAuthorization::Authorized);
        assert_eq!(AvfAuthorization::from_raw(-7), AvfAuthorization::Unknown);
        assert!(AvfAuthorization::Authorized.is_authorized());
        assert!(!AvfAuthorization::Denied.is_authorized());
        assert_eq!(AvfAuthorization::NotDetermined.as_str(), "not-determined");
    }

    #[test]
    fn ffi_error_codes_map_to_video_errors() {
        let empty = [0 as c_char; ERROR_BUFFER_LEN];
        assert_eq!(ffi_error(ERR_NOT_FOUND, &empty), VideoError::NotFound);
        assert_eq!(
            ffi_error(ERR_PERMISSION_DENIED, &empty),
            VideoError::PermissionDenied
        );
        assert_eq!(ffi_error(ERR_BUSY, &empty), VideoError::Busy);
        assert_eq!(
            ffi_error(ERR_UNSUPPORTED_FORMAT, &empty),
            VideoError::UnsupportedFormat
        );
        assert_eq!(
            ffi_error(ERR_DISCONNECTED, &empty),
            VideoError::Disconnected
        );
        assert_eq!(
            ffi_error(6, &empty),
            VideoError::Backend("AVFoundation error 6".to_string())
        );
        let mut message = [0 as c_char; ERROR_BUFFER_LEN];
        for (slot, byte) in message.iter_mut().zip(b"device gone") {
            *slot = *byte as c_char;
        }
        assert_eq!(
            ffi_error(6, &message),
            VideoError::Backend("device gone".to_string())
        );
    }

    #[test]
    fn open_without_permission_reports_permission_or_not_found() {
        // On machines without granted camera access `open` must not panic and
        // must return a well-defined error instead of an invalid handle.
        let result = AvfVideoSource::open("does-not-exist-uid");
        match result {
            Err(VideoError::PermissionDenied | VideoError::NotFound) => {}
            Err(other) => panic!("unexpected open error: {other:?}"),
            Ok(source) => {
                // If a previous run granted access, the bogus id must still
                // be reported as NotFound.
                panic!("unexpectedly opened device {:?}", source.device_info());
            }
        }
    }

    #[test]
    fn device_listing_returns_owned_strings() {
        // Enumerating devices must never panic; each entry has a non-empty id.
        for device in list_avf_devices() {
            assert!(!device.unique_id.is_empty());
        }
    }

    #[test]
    fn listing_formats_for_missing_device_reports_not_found() {
        let result = list_formats("missing-device-uid");
        match result {
            Err(VideoError::PermissionDenied | VideoError::NotFound) => {}
            other => panic!("unexpected format listing result: {other:?}"),
        }
    }
}
