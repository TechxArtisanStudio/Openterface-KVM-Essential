//! macOS CoreAudio HAL / AudioUnit backend.
//!
//! The Objective-C shim (`native/audio_capture.m`) enumerates CoreAudio
//! devices, handles microphone TCC authorization and implements the capture
//! source / playback sink with lock-free FIFOs whose real-time callbacks only
//! copy samples. This module wraps the FFI into the safe [`AudioSource`] /
//! [`AudioSink`] traits used by [`crate::loopback`].

use std::ffi::{c_char, c_int, CStr, CString};
use std::path::Path;
use std::ptr;
use std::time::Duration;

use crate::format::{AudioFormat, SampleFormat};
use crate::matching::AudioDeviceDescriptor;
use crate::source::{AudioError, AudioSink, AudioSource};

const OP_AUDIO_OK: c_int = 0;
const OP_AUDIO_ERR_NOT_FOUND: c_int = 1;
const OP_AUDIO_ERR_PERMISSION: c_int = 2;
const OP_AUDIO_ERR_BUSY: c_int = 3;
const OP_AUDIO_ERR_DISCONNECTED: c_int = 4;
const OP_AUDIO_ERR_TIMEOUT: c_int = 5;
const OP_AUDIO_ERR_UNSUPPORTED_FORMAT: c_int = 6;
const OP_AUDIO_ERR_NOT_STARTED: c_int = 7;

#[repr(C)]
struct RawAudioDevice {
    uid: [c_char; 256],
    name: [c_char; 128],
    model_uid: [c_char; 128],
    manufacturer: [c_char; 128],
    transport: u32,
    input_channels: u32,
    output_channels: u32,
    sample_rate: u32,
    is_default_input: u8,
    is_default_output: u8,
    has_input: u8,
    has_output: u8,
}

enum OpAudioSource {}
enum OpAudioSink {}

extern "C" {
    fn op_audio_set_log_path(path: *const c_char);
    fn op_audio_last_error(buffer: *mut c_char, buffer_len: usize) -> usize;

    fn op_audio_device_count() -> c_int;
    fn op_audio_device_get(index: c_int, out: *mut RawAudioDevice) -> c_int;
    fn op_audio_default_output_uid(buffer: *mut c_char, buffer_len: usize) -> c_int;

    fn op_audio_authorization_status() -> c_int;
    fn op_audio_request_permission(timeout_ms: c_int, granted: *mut c_int) -> c_int;

    fn op_audio_source_open(
        uid: *const c_char,
        sample_rate: u32,
        channels: u32,
        error_code: *mut c_int,
    ) -> *mut OpAudioSource;
    fn op_audio_source_close(source: *mut OpAudioSource);
    fn op_audio_source_read(
        source: *mut OpAudioSource,
        out: *mut i16,
        max_samples: usize,
        timeout_ms: c_int,
        out_samples: *mut usize,
    ) -> c_int;
    fn op_audio_source_stats(
        source: *mut OpAudioSource,
        frames_captured: *mut u64,
        overflows: *mut u64,
        errors: *mut u64,
    ) -> c_int;
    fn op_audio_source_is_alive(source: *mut OpAudioSource) -> c_int;

    fn op_audio_sink_open(
        uid: *const c_char,
        sample_rate: u32,
        channels: u32,
        error_code: *mut c_int,
    ) -> *mut OpAudioSink;
    fn op_audio_sink_close(sink: *mut OpAudioSink);
    fn op_audio_sink_write(sink: *mut OpAudioSink, samples: *const i16, count: usize) -> c_int;
    fn op_audio_sink_stats(
        sink: *mut OpAudioSink,
        frames_played: *mut u64,
        underruns: *mut u64,
        dropped_samples: *mut u64,
        errors: *mut u64,
    ) -> c_int;
    fn op_audio_sink_is_alive(sink: *mut OpAudioSink) -> c_int;
}

/// Microphone TCC authorization state (`AVAuthorizationStatus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioAuthorization {
    NotDetermined,
    Restricted,
    Denied,
    Authorized,
    Unknown,
}

impl AudioAuthorization {
    pub fn as_str(self) -> &'static str {
        match self {
            AudioAuthorization::NotDetermined => "not-determined",
            AudioAuthorization::Restricted => "restricted",
            AudioAuthorization::Denied => "denied",
            AudioAuthorization::Authorized => "authorized",
            AudioAuthorization::Unknown => "unknown",
        }
    }

    pub fn is_authorized(self) -> bool {
        self == AudioAuthorization::Authorized
    }

    fn from_code(code: c_int) -> Self {
        match code {
            0 => AudioAuthorization::NotDetermined,
            1 => AudioAuthorization::Restricted,
            2 => AudioAuthorization::Denied,
            3 => AudioAuthorization::Authorized,
            _ => AudioAuthorization::Unknown,
        }
    }
}

fn last_error_message() -> String {
    let mut buffer = [0 as c_char; 512];
    let written = unsafe { op_audio_last_error(buffer.as_mut_ptr(), buffer.len()) };
    if written == 0 {
        return String::new();
    }
    unsafe { CStr::from_ptr(buffer.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

fn error_from_code(code: c_int) -> AudioError {
    match code {
        OP_AUDIO_ERR_NOT_FOUND => AudioError::NotFound,
        OP_AUDIO_ERR_PERMISSION => AudioError::PermissionDenied,
        OP_AUDIO_ERR_BUSY => AudioError::Busy,
        OP_AUDIO_ERR_DISCONNECTED => AudioError::Disconnected,
        OP_AUDIO_ERR_TIMEOUT => AudioError::Timeout,
        OP_AUDIO_ERR_UNSUPPORTED_FORMAT => AudioError::UnsupportedFormat,
        OP_AUDIO_ERR_NOT_STARTED => AudioError::NotStarted,
        _ => {
            let detail = last_error_message();
            if detail.is_empty() {
                AudioError::Backend(format!("CoreAudio error code {code}"))
            } else {
                AudioError::Backend(detail)
            }
        }
    }
}

fn open_error(code: c_int) -> AudioError {
    if code == OP_AUDIO_OK {
        let detail = last_error_message();
        return AudioError::Backend(if detail.is_empty() {
            "CoreAudio open failed".to_string()
        } else {
            detail
        });
    }
    error_from_code(code)
}

fn raw_to_string(buffer: &[c_char]) -> String {
    let bytes: Vec<u8> = buffer
        .iter()
        .take_while(|&&value| value != 0)
        .map(|&value| value as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn fourcc_label(value: u32) -> String {
    let bytes = [
        ((value >> 24) & 0xFF) as u8,
        ((value >> 16) & 0xFF) as u8,
        ((value >> 8) & 0xFF) as u8,
        (value & 0xFF) as u8,
    ];
    if bytes.iter().all(|byte| (0x20..=0x7E).contains(byte)) {
        String::from_utf8_lossy(&bytes).trim_end().to_string()
    } else {
        format!("0x{value:08x}")
    }
}

/// Route diagnostic shim events/errors to an append-only log file.
pub fn set_log_path(path: Option<&Path>) {
    let c_path = path.and_then(|path| CString::new(path.to_string_lossy().as_bytes()).ok());
    unsafe {
        op_audio_set_log_path(c_path.as_ref().map_or(ptr::null(), |path| path.as_ptr()));
    }
}

/// Enumerate CoreAudio devices (including input/output channel counts and
/// default flags) as host-independent descriptors.
pub fn list_coreaudio_devices() -> Vec<AudioDeviceDescriptor> {
    let count = unsafe { op_audio_device_count() };
    let mut devices = Vec::new();
    for index in 0..count.max(0) {
        let mut raw: RawAudioDevice = unsafe { std::mem::zeroed() };
        if unsafe { op_audio_device_get(index, &mut raw) } != OP_AUDIO_OK {
            continue;
        }
        let model_uid = raw_to_string(&raw.model_uid);
        let (vendor_id, product_id) = crate::matching::parse_model_uid_vid_pid(&model_uid)
            .map(|(vendor, product)| (Some(vendor), Some(product)))
            .unwrap_or((None, None));
        devices.push(AudioDeviceDescriptor {
            uid: raw_to_string(&raw.uid),
            name: raw_to_string(&raw.name),
            model_uid,
            manufacturer: raw_to_string(&raw.manufacturer),
            transport: fourcc_label(raw.transport),
            input_channels: raw.input_channels.min(u32::from(u16::MAX)) as u16,
            output_channels: raw.output_channels.min(u32::from(u16::MAX)) as u16,
            sample_rate: raw.sample_rate,
            is_default_input: raw.is_default_input != 0,
            is_default_output: raw.is_default_output != 0,
            vendor_id,
            product_id,
        });
    }
    devices
}

/// UID of the system default output device, when available.
pub fn default_output_uid() -> Option<String> {
    let mut buffer = [0 as c_char; 256];
    let code = unsafe { op_audio_default_output_uid(buffer.as_mut_ptr(), buffer.len()) };
    if code != OP_AUDIO_OK {
        return None;
    }
    let uid = raw_to_string(&buffer);
    (!uid.is_empty()).then_some(uid)
}

/// Current microphone TCC authorization state.
pub fn authorization_status() -> AudioAuthorization {
    let status = unsafe { op_audio_authorization_status() };
    AudioAuthorization::from_code(status)
}

/// Request microphone access from TCC; blocks up to `timeout`.
///
/// Returns `Ok(true)` when granted, `Ok(false)` when denied, or
/// `Err(AudioError::Timeout)` if the user did not answer in time.
pub fn request_permission(timeout: Duration) -> Result<bool, AudioError> {
    let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as c_int;
    let mut granted: c_int = 0;
    let code = unsafe { op_audio_request_permission(timeout_ms, &mut granted) };
    match code {
        OP_AUDIO_OK => Ok(granted != 0),
        OP_AUDIO_ERR_TIMEOUT => Err(AudioError::Timeout),
        other => Err(error_from_code(other)),
    }
}

/// CoreAudio capture source (AUHAL input on a specific device).
pub struct CoreAudioSource {
    handle: *mut OpAudioSource,
    format: AudioFormat,
    uid: String,
    open: bool,
}

unsafe impl Send for CoreAudioSource {}

impl CoreAudioSource {
    pub fn open(uid: &str, format: AudioFormat) -> Result<Self, AudioError> {
        if format.sample_format != SampleFormat::I16 {
            return Err(AudioError::UnsupportedFormat);
        }
        let handle = open_source_raw(uid, format)?;
        Ok(Self {
            handle,
            format,
            uid: uid.to_string(),
            open: true,
        })
    }

    pub fn uid(&self) -> &str {
        &self.uid
    }

    pub fn is_alive(&self) -> bool {
        self.open && !self.handle.is_null() && unsafe { op_audio_source_is_alive(self.handle) } != 0
    }

    /// Capture-side counters from the shim (frames captured, dropped sample
    /// overflows, render callback errors).
    pub fn native_stats(&self) -> (u64, u64, u64) {
        if self.handle.is_null() {
            return (0, 0, 0);
        }
        let (mut frames, mut overflows, mut errors) = (0u64, 0u64, 0u64);
        unsafe {
            op_audio_source_stats(self.handle, &mut frames, &mut overflows, &mut errors);
        }
        (frames, overflows, errors)
    }

    fn release(&mut self) {
        if !self.handle.is_null() {
            unsafe { op_audio_source_close(self.handle) };
            self.handle = ptr::null_mut();
        }
        self.open = false;
    }
}

fn open_source_raw(uid: &str, format: AudioFormat) -> Result<*mut OpAudioSource, AudioError> {
    let c_uid = CString::new(uid).map_err(|_| AudioError::UnsupportedFormat)?;
    let mut code: c_int = OP_AUDIO_OK;
    let handle = unsafe {
        op_audio_source_open(
            c_uid.as_ptr(),
            format.sample_rate,
            u32::from(format.channels),
            &mut code,
        )
    };
    if handle.is_null() {
        Err(open_error(code))
    } else {
        Ok(handle)
    }
}

impl AudioSource for CoreAudioSource {
    fn format(&self) -> AudioFormat {
        self.format
    }

    fn read(&mut self, out: &mut [i16], timeout: Duration) -> Result<usize, AudioError> {
        if !self.open || self.handle.is_null() {
            return Err(AudioError::NotStarted);
        }
        let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as c_int;
        let mut got: usize = 0;
        let code = unsafe {
            op_audio_source_read(
                self.handle,
                out.as_mut_ptr(),
                out.len(),
                timeout_ms,
                &mut got,
            )
        };
        match code {
            OP_AUDIO_OK => Ok(got),
            OP_AUDIO_ERR_TIMEOUT => Err(AudioError::Timeout),
            other => Err(error_from_code(other)),
        }
    }

    fn is_open(&self) -> bool {
        self.open && self.is_alive()
    }

    fn reconnect(&mut self) -> Result<(), AudioError> {
        self.release();
        let handle = open_source_raw(&self.uid, self.format)?;
        self.handle = handle;
        self.open = true;
        Ok(())
    }
}

impl Drop for CoreAudioSource {
    fn drop(&mut self) {
        self.release();
    }
}

/// CoreAudio playback sink (AUHAL output on the default output device).
pub struct CoreAudioSink {
    handle: *mut OpAudioSink,
    format: AudioFormat,
    uid: String,
    open: bool,
}

unsafe impl Send for CoreAudioSink {}

impl CoreAudioSink {
    /// Open the system default output device (or an explicit UID).
    pub fn open(uid: Option<&str>, format: AudioFormat) -> Result<Self, AudioError> {
        if format.sample_format != SampleFormat::I16 {
            return Err(AudioError::UnsupportedFormat);
        }
        let uid = match uid {
            Some(uid) => uid.to_string(),
            None => default_output_uid().ok_or(AudioError::NotFound)?,
        };
        let handle = open_sink_raw(&uid, format)?;
        Ok(Self {
            handle,
            format,
            uid,
            open: true,
        })
    }

    pub fn uid(&self) -> &str {
        &self.uid
    }

    pub fn is_alive(&self) -> bool {
        self.open && !self.handle.is_null() && unsafe { op_audio_sink_is_alive(self.handle) } != 0
    }

    /// Playback-side counters from the shim (frames played, underruns, dropped
    /// samples, callback errors).
    pub fn native_stats(&self) -> (u64, u64, u64, u64) {
        if self.handle.is_null() {
            return (0, 0, 0, 0);
        }
        let (mut frames, mut underruns, mut dropped, mut errors) = (0u64, 0u64, 0u64, 0u64);
        unsafe {
            op_audio_sink_stats(
                self.handle,
                &mut frames,
                &mut underruns,
                &mut dropped,
                &mut errors,
            );
        }
        (frames, underruns, dropped, errors)
    }

    fn release(&mut self) {
        if !self.handle.is_null() {
            unsafe { op_audio_sink_close(self.handle) };
            self.handle = ptr::null_mut();
        }
        self.open = false;
    }
}

fn open_sink_raw(uid: &str, format: AudioFormat) -> Result<*mut OpAudioSink, AudioError> {
    let c_uid = CString::new(uid).map_err(|_| AudioError::UnsupportedFormat)?;
    let mut code: c_int = OP_AUDIO_OK;
    let handle = unsafe {
        op_audio_sink_open(
            c_uid.as_ptr(),
            format.sample_rate,
            u32::from(format.channels),
            &mut code,
        )
    };
    if handle.is_null() {
        Err(open_error(code))
    } else {
        Ok(handle)
    }
}

impl AudioSink for CoreAudioSink {
    fn format(&self) -> AudioFormat {
        self.format
    }

    fn write(&mut self, samples: &[i16]) -> Result<(), AudioError> {
        if !self.open || self.handle.is_null() {
            return Err(AudioError::NotStarted);
        }
        let code = unsafe { op_audio_sink_write(self.handle, samples.as_ptr(), samples.len()) };
        if code == OP_AUDIO_OK {
            Ok(())
        } else {
            Err(error_from_code(code))
        }
    }

    fn is_open(&self) -> bool {
        self.open && self.is_alive()
    }

    fn reconnect(&mut self) -> Result<(), AudioError> {
        self.release();
        let handle = open_sink_raw(&self.uid, self.format)?;
        self.handle = handle;
        self.open = true;
        Ok(())
    }
}

impl Drop for CoreAudioSink {
    fn drop(&mut self) {
        self.release();
    }
}
