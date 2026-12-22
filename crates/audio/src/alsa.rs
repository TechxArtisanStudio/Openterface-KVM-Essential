//! Linux ALSA audio backend (capture via hardware PCM devices such as
//! `hw:2,0`, playback via the ALSA `default` PCM).
//!
//! The runtime library `libasound.so.2` ships with every Linux desktop, while
//! development headers and the `libasound.so` linker symlink are often absent
//! (`alsa-lib-devel` not installed). We therefore `dlopen("libasound.so.2")`
//! once and resolve the handful of PCM symbols we need through `dlsym`; no
//! compile-time ALSA dependency is required.
//!
//! Device enumeration is pure: it reads `/proc/asound` and
//! `/sys/class/sound` and never touches hardware until a stream is opened.
//! Format negotiation reuses the host-independent matching rules
//! ([`crate::matching`]): only an Openterface USB audio input is ever
//! auto-selected, and playback targets the system `default` output.

use std::collections::BTreeMap;
use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void, CStr, CString};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::format::{AudioFormat, SampleFormat};
use crate::matching::AudioDeviceDescriptor;
use crate::source::{AudioError, AudioSink, AudioSource};

const SND_PCM_STREAM_PLAYBACK: c_int = 0;
const SND_PCM_STREAM_CAPTURE: c_int = 1;
const SND_PCM_NONBLOCK: c_int = 0x0001;
const SND_PCM_FORMAT_S16_LE: c_int = 2;
const SND_PCM_ACCESS_RW_INTERLEAVED: c_int = 3;
/// Requested hardware buffer latency in microseconds.
const PCM_LATENCY_US: c_uint = 50_000;
/// Capture stall window: no frames for this long means the stream stopped
/// delivering data (e.g. MS2109 firmware stopping its isochronous endpoint)
/// and the loopback should reopen the device.
const CAPTURE_STALL_TIMEOUT: Duration = Duration::from_millis(1_200);
/// Playback write budget before treating the output as stalled; bounds the
/// loopback thread so a wedged sound server cannot hang shutdown.
const PLAYBACK_WRITE_TIMEOUT: Duration = Duration::from_millis(1_500);
/// Repeated identical diagnostics (xrun recoveries, failed reopens) are only
/// logged once per interval to keep long preview sessions from flooding logs.
const LOG_THROTTLE_INTERVAL: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Dynamically loaded libasound
// ---------------------------------------------------------------------------

type PcmOpenFn = unsafe extern "C" fn(*mut *mut c_void, *const c_char, c_int, c_int) -> c_int;
type PcmSetParamsFn =
    unsafe extern "C" fn(*mut c_void, c_int, c_int, c_uint, c_uint, c_int, c_uint) -> c_int;
type PcmReadiFn = unsafe extern "C" fn(*mut c_void, *mut c_void, c_ulong) -> c_long;
type PcmWriteiFn = unsafe extern "C" fn(*mut c_void, *const c_void, c_ulong) -> c_long;
type PcmWaitFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type PcmStartFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type PcmRecoverFn = unsafe extern "C" fn(*mut c_void, c_int, c_int) -> c_int;
type PcmDropFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type PcmCloseFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type StrErrorFn = unsafe extern "C" fn(c_int) -> *const c_char;

struct AlsaApi {
    /// Keep the dlopen handle alive for the process lifetime.
    _handle: usize,
    snd_pcm_open: PcmOpenFn,
    snd_pcm_set_params: PcmSetParamsFn,
    snd_pcm_readi: PcmReadiFn,
    snd_pcm_writei: PcmWriteiFn,
    snd_pcm_wait: PcmWaitFn,
    snd_pcm_start: PcmStartFn,
    snd_pcm_recover: PcmRecoverFn,
    snd_pcm_drop: PcmDropFn,
    snd_pcm_close: PcmCloseFn,
    snd_strerror: StrErrorFn,
}

fn dlerror_text() -> String {
    unsafe {
        let pointer = libc::dlerror();
        if pointer.is_null() {
            "unknown dynamic loader error".to_string()
        } else {
            CStr::from_ptr(pointer).to_string_lossy().into_owned()
        }
    }
}

fn load_api() -> Result<AlsaApi, String> {
    unsafe {
        let handle = libc::dlopen(
            b"libasound.so.2\0".as_ptr().cast::<c_char>(),
            libc::RTLD_NOW | libc::RTLD_LOCAL,
        );
        if handle.is_null() {
            return Err(dlerror_text());
        }
        macro_rules! symbol {
            ($name:literal, $ty:ty) => {{
                let pointer = libc::dlsym(handle, $name.as_ptr().cast::<c_char>());
                if pointer.is_null() {
                    return Err(format!("{}: missing symbol {}", dlerror_text(), $name));
                }
                std::mem::transmute::<*mut c_void, $ty>(pointer)
            }};
        }
        Ok(AlsaApi {
            _handle: handle as usize,
            snd_pcm_open: symbol!("snd_pcm_open\0", PcmOpenFn),
            snd_pcm_set_params: symbol!("snd_pcm_set_params\0", PcmSetParamsFn),
            snd_pcm_readi: symbol!("snd_pcm_readi\0", PcmReadiFn),
            snd_pcm_writei: symbol!("snd_pcm_writei\0", PcmWriteiFn),
            snd_pcm_wait: symbol!("snd_pcm_wait\0", PcmWaitFn),
            snd_pcm_start: symbol!("snd_pcm_start\0", PcmStartFn),
            snd_pcm_recover: symbol!("snd_pcm_recover\0", PcmRecoverFn),
            snd_pcm_drop: symbol!("snd_pcm_drop\0", PcmDropFn),
            snd_pcm_close: symbol!("snd_pcm_close\0", PcmCloseFn),
            snd_strerror: symbol!("snd_strerror\0", StrErrorFn),
        })
    }
}

fn api() -> Result<&'static AlsaApi, AudioError> {
    static API: OnceLock<Result<AlsaApi, String>> = OnceLock::new();
    match API.get_or_init(load_api) {
        Ok(api) => Ok(api),
        Err(message) => Err(AudioError::Backend(format!(
            "failed to load libasound.so.2: {message}"
        ))),
    }
}

fn alsa_error_text(api: &AlsaApi, rc: c_int) -> String {
    unsafe {
        let pointer = (api.snd_strerror)(rc);
        if pointer.is_null() {
            format!("{rc}")
        } else {
            format!("{rc}: {}", CStr::from_ptr(pointer).to_string_lossy())
        }
    }
}

// ---------------------------------------------------------------------------
// Diagnostics log
// ---------------------------------------------------------------------------

fn log_line(message: &str) {
    if let Some(path) = log_path() {
        if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(file, "[alsa] {message}");
        }
    }
    if std::env::var_os("OPENTERFACE_KVM_ESSENTIAL_AUDIO_TRACE").is_some() {
        eprintln!("[openterface-alsa] {message}");
    }
}

fn log_slot() -> &'static Mutex<Option<PathBuf>> {
    static LOG: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
    LOG.get_or_init(|| Mutex::new(None))
}

fn log_path() -> Option<PathBuf> {
    log_slot().lock().ok().and_then(|guard| guard.clone())
}

/// Route ALSA session diagnostics to an append-only log file.
pub fn set_log_path(path: Option<&Path>) {
    if let Ok(mut guard) = log_slot().lock() {
        *guard = path.map(Path::to_path_buf);
    }
}

/// Log a message at most once per `interval` when it repeats verbatim.
///
/// The first occurrence is always emitted; suppressed repeats are counted
/// and reported with the next emitted line.
fn log_line_throttled(message: &str, interval: Duration) {
    static STATE: OnceLock<Mutex<Option<(String, Instant, u32)>>> = OnceLock::new();
    let now = Instant::now();
    let mut guard = match STATE.get_or_init(|| Mutex::new(None)).lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let emit = match guard.as_mut() {
        Some((last, at, suppressed)) if last == message => {
            if now.saturating_duration_since(*at) >= interval {
                let count = *suppressed;
                *at = now;
                *suppressed = 0;
                Some(count)
            } else {
                *suppressed = suppressed.saturating_add(1);
                None
            }
        }
        _ => {
            *guard = Some((message.to_string(), now, 0));
            Some(0)
        }
    };
    drop(guard);
    if let Some(suppressed) = emit {
        if suppressed > 0 {
            log_line(&format!(
                "{message} ({suppressed} similar messages suppressed)"
            ));
        } else {
            log_line(message);
        }
    }
}

// ---------------------------------------------------------------------------
// Pure errno / format helpers
// ---------------------------------------------------------------------------

fn format_label(format: AudioFormat) -> String {
    format!("{}Hz {}ch i16", format.sample_rate, format.channels)
}

fn validate_format(format: AudioFormat) -> Result<(), AudioError> {
    if format.sample_format != SampleFormat::I16 || format.channels == 0 || format.sample_rate == 0
    {
        return Err(AudioError::UnsupportedFormat);
    }
    Ok(())
}

/// Map an errno from `snd_pcm_open` to an [`AudioError`].
pub fn map_open_errno(errno: i32) -> AudioError {
    match errno {
        libc::ENOENT | libc::ENODEV | libc::ENXIO | libc::EINVAL => AudioError::NotFound,
        libc::EACCES | libc::EPERM => AudioError::PermissionDenied,
        libc::EBUSY => AudioError::Busy,
        libc::ETIMEDOUT => AudioError::Timeout,
        other => AudioError::Backend(format!(
            "ALSA open error {other} ({})",
            std::io::Error::from_raw_os_error(other)
        )),
    }
}

/// Map an errno from `snd_pcm_set_params` to an [`AudioError`].
pub fn map_setup_errno(errno: i32) -> AudioError {
    match errno {
        libc::EINVAL | libc::ENOTTY | libc::EOPNOTSUPP | libc::ENOSYS => {
            AudioError::UnsupportedFormat
        }
        libc::ENOENT | libc::ENODEV | libc::ENXIO => AudioError::NotFound,
        libc::EACCES | libc::EPERM => AudioError::PermissionDenied,
        libc::EBUSY => AudioError::Busy,
        libc::ETIMEDOUT => AudioError::Timeout,
        other => AudioError::Backend(format!(
            "ALSA configuration error {other} ({})",
            std::io::Error::from_raw_os_error(other)
        )),
    }
}

/// Map an errno from a capture/playback stream call to an [`AudioError`].
///
/// `EPIPE`/`ESTRPIPE` are xrun/suspend conditions recovered via
/// `snd_pcm_recover`; reaching this function means recovery itself failed.
pub fn map_stream_errno(errno: i32) -> AudioError {
    match errno {
        // EIO is what snd-usb-audio reports when a capture stream stops
        // delivering packets and the PCM wait times out; EBADFD means the
        // substream lost its prepared/running state.
        libc::ENODEV | libc::ENXIO | libc::EIO | libc::ESHUTDOWN | libc::EBADFD => {
            AudioError::Disconnected
        }
        libc::EACCES | libc::EPERM => AudioError::PermissionDenied,
        libc::EBUSY => AudioError::Busy,
        libc::EINVAL | libc::ENOTTY | libc::EOPNOTSUPP | libc::ENOSYS => {
            AudioError::UnsupportedFormat
        }
        libc::ETIMEDOUT => AudioError::Timeout,
        other => AudioError::Backend(format!(
            "ALSA stream error {other} ({})",
            std::io::Error::from_raw_os_error(other)
        )),
    }
}

fn open_pcm(
    api: &AlsaApi,
    device: &str,
    stream: c_int,
    mode: c_int,
) -> Result<*mut c_void, AudioError> {
    let name = CString::new(device).map_err(|_| AudioError::NotFound)?;
    let mut pcm: *mut c_void = std::ptr::null_mut();
    let rc = unsafe { (api.snd_pcm_open)(&mut pcm, name.as_ptr(), stream, mode) };
    if rc < 0 {
        log_line_throttled(
            &format!(
                "snd_pcm_open({device}, stream={stream}) failed: {}",
                alsa_error_text(api, rc)
            ),
            LOG_THROTTLE_INTERVAL,
        );
        return Err(map_open_errno(-rc));
    }
    if pcm.is_null() {
        return Err(AudioError::Backend(
            "snd_pcm_open returned a null handle".to_string(),
        ));
    }
    Ok(pcm)
}

fn configure_pcm(
    api: &AlsaApi,
    pcm: *mut c_void,
    format: AudioFormat,
    latency_us: c_uint,
) -> Result<(), AudioError> {
    let channels = c_uint::from(format.channels);
    let rate = c_uint::from(format.sample_rate);
    let rc = unsafe {
        (api.snd_pcm_set_params)(
            pcm,
            SND_PCM_FORMAT_S16_LE,
            SND_PCM_ACCESS_RW_INTERLEAVED,
            channels,
            rate,
            1,
            latency_us,
        )
    };
    if rc < 0 {
        log_line_throttled(
            &format!(
                "snd_pcm_set_params({}) failed: {}",
                format_label(format),
                alsa_error_text(api, rc)
            ),
            LOG_THROTTLE_INTERVAL,
        );
        return Err(map_setup_errno(-rc));
    }
    Ok(())
}

/// Start a nonblocking capture stream explicitly.
///
/// Unlike blocking `snd_pcm_readi`, nonblocking reads do not auto-start the
/// stream: without `snd_pcm_start` the device stays in `PREPARED` and `wait`
/// times out forever. `-EBADFD` simply means the stream is already running.
fn start_capture(api: &AlsaApi, pcm: *mut c_void) {
    let rc = unsafe { (api.snd_pcm_start)(pcm) };
    if rc < 0 {
        let errno = -rc;
        if errno != libc::EBADFD {
            log_line(&format!(
                "snd_pcm_start failed: {}",
                alsa_error_text(api, rc)
            ));
        }
    }
}

fn close_pcm(api: &AlsaApi, pcm: *mut c_void, _stream: c_int, device: &str) {
    if pcm.is_null() {
        return;
    }
    // Dropping first stops the stream and releases the USB alt-setting even
    // when the device is in an error state; ignore errors from wedged devices.
    let _ = unsafe { (api.snd_pcm_drop)(pcm) };
    let rc = unsafe { (api.snd_pcm_close)(pcm) };
    if rc < 0 {
        log_line(&format!(
            "snd_pcm_close({device}) failed: {}",
            alsa_error_text(api, rc)
        ));
    } else {
        log_line(&format!("closed {device}"));
    }
}

// ---------------------------------------------------------------------------
// Capture source
// ---------------------------------------------------------------------------

/// ALSA PCM capture source (`snd_pcm_readi` on a nonblocking handle with
/// deadline-bounded waits and automatic xrun/suspend recovery).
pub struct AlsaSource {
    format: AudioFormat,
    device: String,
    pcm: *mut c_void,
    /// When capture last delivered frames; used to detect a stalled stream.
    last_data: Instant,
}

// The raw ALSA handle is owned by exactly one thread (the loopback thread).
unsafe impl Send for AlsaSource {}

impl AlsaSource {
    /// Open `device` (an ALSA PCM name such as `hw:2,0`) for capture.
    pub fn open(device: &str, format: AudioFormat) -> Result<Self, AudioError> {
        validate_format(format)?;
        let api = api()?;
        let pcm = open_pcm(api, device, SND_PCM_STREAM_CAPTURE, SND_PCM_NONBLOCK)?;
        if let Err(error) = configure_pcm(api, pcm, format, PCM_LATENCY_US) {
            close_pcm(api, pcm, SND_PCM_STREAM_CAPTURE, device);
            return Err(error);
        }
        start_capture(api, pcm);
        log_line(&format!("capture open {device} ({})", format_label(format)));
        Ok(Self {
            format,
            device: device.to_string(),
            pcm,
            last_data: Instant::now(),
        })
    }

    fn close_handle(&mut self) {
        let pcm = std::mem::replace(&mut self.pcm, std::ptr::null_mut());
        if pcm.is_null() {
            return;
        }
        match api() {
            Ok(api) => close_pcm(api, pcm, SND_PCM_STREAM_CAPTURE, &self.device),
            Err(error) => log_line(&format!("cannot close capture {}: {error}", self.device)),
        }
    }
}

impl Drop for AlsaSource {
    fn drop(&mut self) {
        self.close_handle();
    }
}

impl AudioSource for AlsaSource {
    fn format(&self) -> AudioFormat {
        self.format
    }

    fn read(&mut self, out: &mut [i16], timeout: Duration) -> Result<usize, AudioError> {
        if self.pcm.is_null() {
            return Err(AudioError::NotStarted);
        }
        let channels = usize::from(self.format.channels);
        if channels == 0 {
            return Err(AudioError::UnsupportedFormat);
        }
        let total_frames = out.len() / channels;
        if total_frames == 0 {
            return Ok(0);
        }
        let api = api()?;
        let pcm = self.pcm;
        let now = Instant::now();
        let deadline = now.checked_add(timeout).unwrap_or(now);
        let mut filled_frames = 0usize;

        loop {
            if filled_frames >= total_frames {
                break;
            }
            // A stream that delivered nothing for CAPTURE_STALL_TIMEOUT is
            // treated as disconnected so the loopback reopens the device
            // instead of waiting forever on a silent endpoint.
            if Instant::now().saturating_duration_since(self.last_data) >= CAPTURE_STALL_TIMEOUT {
                if filled_frames > 0 {
                    break;
                }
                log_line_throttled(
                    &format!(
                        "capture {} stalled: no frames for {:?}, reopening",
                        self.device, CAPTURE_STALL_TIMEOUT
                    ),
                    LOG_THROTTLE_INTERVAL,
                );
                return Err(AudioError::Disconnected);
            }
            let remaining_frames = total_frames - filled_frames;
            let dst = unsafe { out.as_mut_ptr().add(filled_frames * channels) };
            let rc = unsafe {
                (api.snd_pcm_readi)(pcm, dst.cast::<c_void>(), remaining_frames as c_ulong)
            };
            if rc > 0 {
                let got = (rc as usize).min(remaining_frames);
                filled_frames += got;
                self.last_data = Instant::now();
                if filled_frames >= total_frames {
                    break;
                }
                continue;
            }
            if rc < 0 {
                let errno = -(rc as i32);
                match errno {
                    libc::EINTR => continue,
                    libc::EAGAIN => {}
                    libc::EPIPE | libc::ESTRPIPE => {
                        let recovered = unsafe { (api.snd_pcm_recover)(pcm, rc as c_int, 1) };
                        if recovered < 0 {
                            log_line_throttled(
                                &format!(
                                    "capture recover failed: {}",
                                    alsa_error_text(api, recovered)
                                ),
                                LOG_THROTTLE_INTERVAL,
                            );
                            if filled_frames > 0 {
                                break;
                            }
                            return Err(map_stream_errno(-recovered));
                        }
                        log_line_throttled(
                            &format!(
                                "capture recovered from {}",
                                alsa_error_text(api, rc as c_int)
                            ),
                            LOG_THROTTLE_INTERVAL,
                        );
                        start_capture(api, pcm);
                        continue;
                    }
                    other => {
                        log_line_throttled(
                            &format!("capture read failed: {}", alsa_error_text(api, rc as c_int)),
                            LOG_THROTTLE_INTERVAL,
                        );
                        if filled_frames > 0 {
                            break;
                        }
                        return Err(map_stream_errno(other));
                    }
                }
            }
            // Either EAGAIN (rc < 0) or a zero-frame read: wait for data.
            let now = Instant::now();
            if now >= deadline {
                if filled_frames > 0 {
                    break;
                }
                return Err(AudioError::Timeout);
            }
            let remaining = deadline.saturating_duration_since(now);
            let stall_remaining =
                CAPTURE_STALL_TIMEOUT.saturating_sub(now.saturating_duration_since(self.last_data));
            if stall_remaining.is_zero() {
                continue;
            }
            let budget = remaining.min(stall_remaining);
            let wait_ms = budget.as_millis().clamp(1, i32::MAX as u128) as c_int;
            let waited = unsafe { (api.snd_pcm_wait)(pcm, wait_ms) };
            if waited < 0 {
                let errno = -(waited as i32);
                match errno {
                    libc::EINTR => continue,
                    libc::EPIPE | libc::ESTRPIPE => {
                        let recovered = unsafe { (api.snd_pcm_recover)(pcm, waited, 1) };
                        if recovered < 0 {
                            if filled_frames > 0 {
                                break;
                            }
                            return Err(map_stream_errno(-recovered));
                        }
                        start_capture(api, pcm);
                        continue;
                    }
                    other => {
                        log_line_throttled(
                            &format!("capture wait failed: {}", alsa_error_text(api, waited)),
                            LOG_THROTTLE_INTERVAL,
                        );
                        if filled_frames > 0 {
                            break;
                        }
                        return Err(map_stream_errno(other));
                    }
                }
            }
            // `waited == 0` is a slice timeout; the loop re-checks the deadline.
        }
        Ok(filled_frames * channels)
    }

    fn is_open(&self) -> bool {
        !self.pcm.is_null()
    }

    fn reconnect(&mut self) -> Result<(), AudioError> {
        self.close_handle();
        let api = api()?;
        let pcm = open_pcm(api, &self.device, SND_PCM_STREAM_CAPTURE, SND_PCM_NONBLOCK)?;
        if let Err(error) = configure_pcm(api, pcm, self.format, PCM_LATENCY_US) {
            close_pcm(api, pcm, SND_PCM_STREAM_CAPTURE, &self.device);
            return Err(error);
        }
        start_capture(api, pcm);
        self.pcm = pcm;
        self.last_data = Instant::now();
        log_line(&format!(
            "reopened capture {} ({})",
            self.device,
            format_label(self.format)
        ));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Playback sink
// ---------------------------------------------------------------------------

/// ALSA PCM playback sink (nonblocking `snd_pcm_writei` loop with bounded
/// waits and automatic xrun recovery).
///
/// The handle is opened nonblocking so a wedged sound server (for example a
/// suspended PipeWire/PulseAudio session) can never block the loopback thread
/// inside `snd_pcm_writei`; every write is bounded by
/// [`PLAYBACK_WRITE_TIMEOUT`] and reported as a disconnect for reconnect.
pub struct AlsaSink {
    format: AudioFormat,
    device: String,
    pcm: *mut c_void,
}

unsafe impl Send for AlsaSink {}

impl AlsaSink {
    /// Open `device_uid` (defaults to the ALSA `default` PCM) for playback.
    ///
    /// When the logical `default` PCM cannot be configured (for example on a
    /// headless host without a running PipeWire/PulseAudio session), fall back
    /// to the first hardware playback PCM that accepts the format.
    pub fn open(device_uid: Option<&str>, format: AudioFormat) -> Result<Self, AudioError> {
        validate_format(format)?;
        let requested = device_uid
            .filter(|name| !name.is_empty())
            .unwrap_or("default");
        match Self::open_named(requested, format) {
            Ok(sink) => Ok(sink),
            Err(error) if requested == "default" => {
                log_line_throttled(
                    &format!("playback default unavailable ({error}); trying hardware PCMs"),
                    LOG_THROTTLE_INTERVAL,
                );
                let mut last_error = error;
                for device in list_alsa_devices() {
                    if !device.has_output() || device.uid == "default" {
                        continue;
                    }
                    match Self::open_named(&device.uid, format) {
                        Ok(sink) => {
                            log_line(&format!("playback falling back to {}", device.uid));
                            return Ok(sink);
                        }
                        Err(error) => last_error = error,
                    }
                }
                Err(last_error)
            }
            Err(error) => Err(error),
        }
    }

    fn open_named(device: &str, format: AudioFormat) -> Result<Self, AudioError> {
        let api = api()?;
        let pcm = open_pcm(api, device, SND_PCM_STREAM_PLAYBACK, SND_PCM_NONBLOCK)?;
        if let Err(error) = configure_pcm(api, pcm, format, PCM_LATENCY_US) {
            close_pcm(api, pcm, SND_PCM_STREAM_PLAYBACK, device);
            return Err(error);
        }
        log_line(&format!(
            "playback open {device} ({})",
            format_label(format)
        ));
        Ok(Self {
            format,
            device: device.to_string(),
            pcm,
        })
    }

    fn close_handle(&mut self) {
        let pcm = std::mem::replace(&mut self.pcm, std::ptr::null_mut());
        if pcm.is_null() {
            return;
        }
        match api() {
            Ok(api) => close_pcm(api, pcm, SND_PCM_STREAM_PLAYBACK, &self.device),
            Err(error) => log_line(&format!("cannot close playback {}: {error}", self.device)),
        }
    }
}

impl Drop for AlsaSink {
    fn drop(&mut self) {
        self.close_handle();
    }
}

impl AudioSink for AlsaSink {
    fn format(&self) -> AudioFormat {
        self.format
    }

    fn write(&mut self, samples: &[i16]) -> Result<(), AudioError> {
        if self.pcm.is_null() {
            return Err(AudioError::NotStarted);
        }
        let channels = usize::from(self.format.channels);
        if channels == 0 {
            return Err(AudioError::UnsupportedFormat);
        }
        let total_frames = samples.len() / channels;
        if total_frames == 0 {
            return Ok(());
        }
        let api = api()?;
        let pcm = self.pcm;
        let mut written_frames = 0usize;
        let mut zero_retries = 0u32;
        let started = Instant::now();

        while written_frames < total_frames {
            if started.elapsed() >= PLAYBACK_WRITE_TIMEOUT {
                log_line_throttled(
                    &format!(
                        "playback {} stalled: write made no progress for {:?}",
                        self.device, PLAYBACK_WRITE_TIMEOUT
                    ),
                    LOG_THROTTLE_INTERVAL,
                );
                return Err(AudioError::Disconnected);
            }
            let remaining_frames = total_frames - written_frames;
            let src = unsafe { samples.as_ptr().add(written_frames * channels) };
            let rc = unsafe {
                (api.snd_pcm_writei)(pcm, src.cast::<c_void>(), remaining_frames as c_ulong)
            };
            if rc > 0 {
                written_frames += (rc as usize).min(remaining_frames);
                zero_retries = 0;
                continue;
            }
            if rc == 0 {
                zero_retries += 1;
                if zero_retries > 1_000 {
                    return Err(AudioError::Backend(
                        "ALSA playback write made no progress".to_string(),
                    ));
                }
                continue;
            }
            let errno = -(rc as i32);
            match errno {
                libc::EINTR => continue,
                libc::EPIPE | libc::ESTRPIPE => {
                    let recovered = unsafe { (api.snd_pcm_recover)(pcm, rc as c_int, 1) };
                    if recovered < 0 {
                        log_line_throttled(
                            &format!(
                                "playback recover failed: {}",
                                alsa_error_text(api, recovered)
                            ),
                            LOG_THROTTLE_INTERVAL,
                        );
                        return Err(map_stream_errno(-recovered));
                    }
                    log_line_throttled(
                        &format!(
                            "playback recovered from {}",
                            alsa_error_text(api, rc as c_int)
                        ),
                        LOG_THROTTLE_INTERVAL,
                    );
                    continue;
                }
                libc::EAGAIN => {
                    // Nonblocking playback buffer is full: wait for writable,
                    // bounded by the remaining write budget.
                    let elapsed = started.elapsed();
                    if elapsed >= PLAYBACK_WRITE_TIMEOUT {
                        continue;
                    }
                    let remaining =
                        (PLAYBACK_WRITE_TIMEOUT - elapsed).as_millis().clamp(1, 100) as c_int;
                    let waited = unsafe { (api.snd_pcm_wait)(pcm, remaining) };
                    if waited < 0 {
                        let wait_errno = -(waited as i32);
                        if wait_errno != libc::EINTR {
                            log_line_throttled(
                                &format!("playback wait failed: {}", alsa_error_text(api, waited)),
                                LOG_THROTTLE_INTERVAL,
                            );
                            return Err(map_stream_errno(wait_errno));
                        }
                    }
                    continue;
                }
                other => {
                    log_line_throttled(
                        &format!(
                            "playback write failed: {}",
                            alsa_error_text(api, rc as c_int)
                        ),
                        LOG_THROTTLE_INTERVAL,
                    );
                    return Err(map_stream_errno(other));
                }
            }
        }
        Ok(())
    }

    fn is_open(&self) -> bool {
        !self.pcm.is_null()
    }

    fn reconnect(&mut self) -> Result<(), AudioError> {
        self.close_handle();
        // Reuse `open` so a logical `default` sink can fall back to a hardware
        // PCM again if the sound server state changed while disconnected.
        let mut replacement = Self::open(Some(&self.device), self.format)?;
        self.device = replacement.device.clone();
        self.pcm = std::mem::replace(&mut replacement.pcm, std::ptr::null_mut());
        log_line(&format!(
            "reopened playback {} ({})",
            self.device,
            format_label(self.format)
        ));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Pure enumeration (procfs/sysfs parsing)
// ---------------------------------------------------------------------------

/// One entry from `/proc/asound/cards`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcCard {
    pub index: u32,
    pub id: String,
    pub driver: String,
    pub name: String,
}

/// Parse `/proc/asound/cards`.
///
/// Example entry:
/// ```text
///  2 [MS2109         ]: USB-Audio - MS2109
///                       MacroSilicon MS2109 at usb-0000:00:14.0-2.1, high speed
/// ```
pub fn parse_proc_asound_cards(text: &str) -> Vec<ProcCard> {
    let mut cards = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let bytes = trimmed.as_bytes();
        if !bytes.first().is_some_and(u8::is_ascii_digit) {
            continue;
        }
        let index_end = bytes
            .iter()
            .position(|byte| !byte.is_ascii_digit())
            .unwrap_or(bytes.len());
        let Ok(index) = trimmed[..index_end].parse::<u32>() else {
            continue;
        };
        let after_index = trimmed[index_end..].trim_start();
        let Some(rest) = after_index.strip_prefix('[') else {
            continue;
        };
        let Some((id, after_id)) = rest.split_once(']') else {
            continue;
        };
        let Some(after_colon) = after_id.trim_start().strip_prefix(':') else {
            continue;
        };
        let rest = after_colon.trim();
        let (driver, name) = match rest.split_once(" - ") {
            Some((driver, name)) => (driver.trim().to_string(), name.trim().to_string()),
            None => (String::new(), rest.to_string()),
        };
        cards.push(ProcCard {
            index,
            id: id.trim().to_string(),
            driver,
            name,
        });
    }
    cards
}

/// One PCM line from `/proc/asound/pcm`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcPcm {
    pub card: u32,
    pub device: u32,
    pub id: String,
    pub name: String,
    pub has_playback: bool,
    pub has_capture: bool,
}

/// Parse `/proc/asound/pcm`.
///
/// Example line:
/// ```text
/// 00-00: USB Audio : USB Audio : playback 1 : capture 1
/// ```
pub fn parse_proc_asound_pcm(text: &str) -> Vec<ProcPcm> {
    let mut pcms = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((address, rest)) = trimmed.split_once(": ") else {
            continue;
        };
        let Some((card_text, device_text)) = address.split_once('-') else {
            continue;
        };
        let (Ok(card), Ok(device)) = (
            card_text.trim().parse::<u32>(),
            device_text.trim().parse::<u32>(),
        ) else {
            continue;
        };
        let mut parts = rest.split(" : ");
        let id = parts.next().unwrap_or("").trim().to_string();
        let name = parts.next().unwrap_or("").trim().to_string();
        let mut has_playback = false;
        let mut has_capture = false;
        for part in parts {
            let lower = part.trim().to_ascii_lowercase();
            if lower.starts_with("playback") {
                has_playback = true;
            } else if lower.starts_with("capture") {
                has_capture = true;
            }
        }
        if !has_playback && !has_capture {
            continue;
        }
        pcms.push(ProcPcm {
            card,
            device,
            id,
            name,
            has_playback,
            has_capture,
        });
    }
    pcms
}

/// Capabilities parsed from `/proc/asound/cardN/streamM`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamCaps {
    pub capture_channels: Option<u16>,
    pub capture_rates: Vec<u32>,
    pub playback_channels: Option<u16>,
    pub playback_rates: Vec<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Playback,
    Capture,
}

#[derive(Default)]
struct AltsetState {
    format: Option<String>,
    channels: Option<u16>,
    rates: Vec<u32>,
}

fn parse_numbers(text: &str) -> Vec<u32> {
    let mut numbers = Vec::new();
    let mut current: Option<u32> = None;
    for byte in text.bytes() {
        if byte.is_ascii_digit() {
            let digit = u32::from(byte - b'0');
            current = Some(
                current
                    .unwrap_or(0)
                    .saturating_mul(10)
                    .saturating_add(digit),
            );
        } else if let Some(value) = current.take() {
            numbers.push(value);
        }
    }
    if let Some(value) = current {
        numbers.push(value);
    }
    numbers
}

fn flush_altset(direction: Option<Direction>, state: &mut AltsetState, caps: &mut StreamCaps) {
    if let Some(direction) = direction {
        if let Some(channels) = state.channels.filter(|&channels| channels > 0) {
            let is_s16 = state.format.as_deref().map_or(true, |format| {
                format.to_ascii_uppercase().contains("S16_LE")
            });
            if is_s16 {
                match direction {
                    Direction::Capture => {
                        caps.capture_channels = Some(
                            caps.capture_channels
                                .map_or(channels, |existing| existing.max(channels)),
                        );
                        caps.capture_rates.append(&mut state.rates);
                    }
                    Direction::Playback => {
                        caps.playback_channels = Some(
                            caps.playback_channels
                                .map_or(channels, |existing| existing.max(channels)),
                        );
                        caps.playback_rates.append(&mut state.rates);
                    }
                }
            }
        }
    }
    *state = AltsetState::default();
}

/// Parse the `Playback:`/`Capture:` sections of a `/proc/asound/cardN/streamM`
/// file, keeping only S16_LE altsets (the flip side of `I16` negotiation).
pub fn parse_stream_caps(text: &str) -> StreamCaps {
    let mut caps = StreamCaps::default();
    let mut direction: Option<Direction> = None;
    let mut state = AltsetState::default();

    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let top_level = !raw.starts_with(' ') && !raw.starts_with('\t');
        if top_level && raw.starts_with("Playback:") {
            flush_altset(direction, &mut state, &mut caps);
            direction = Some(Direction::Playback);
            continue;
        }
        if top_level && raw.starts_with("Capture:") {
            flush_altset(direction, &mut state, &mut caps);
            direction = Some(Direction::Capture);
            continue;
        }
        if trimmed.starts_with("Altset") {
            flush_altset(direction, &mut state, &mut caps);
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("Format:") {
            state.format = Some(rest.trim().to_string());
        } else if let Some(rest) = trimmed.strip_prefix("Channels:") {
            state.channels = parse_numbers(rest).first().map(|&value| {
                if value > u32::from(u16::MAX) {
                    u16::MAX
                } else {
                    value as u16
                }
            });
        } else if let Some(rest) = trimmed.strip_prefix("Rates:") {
            state.rates.extend(parse_numbers(rest));
        }
    }
    flush_altset(direction, &mut state, &mut caps);
    caps
}

fn merge_stream_caps(target: &mut StreamCaps, other: StreamCaps) {
    if let Some(channels) = other.capture_channels {
        target.capture_channels = Some(
            target
                .capture_channels
                .map_or(channels, |existing| existing.max(channels)),
        );
    }
    if let Some(channels) = other.playback_channels {
        target.playback_channels = Some(
            target
                .playback_channels
                .map_or(channels, |existing| existing.max(channels)),
        );
    }
    target.capture_rates.extend(other.capture_rates);
    target.playback_rates.extend(other.playback_rates);
}

/// Choose the nominal rate for a descriptor: prefer 48 kHz, then 44.1 kHz,
/// otherwise the highest advertised rate (48 kHz when unknown).
pub fn pick_sample_rate(rates: &[u32]) -> u32 {
    if rates.contains(&48_000) {
        48_000
    } else if rates.contains(&44_100) {
        44_100
    } else {
        rates
            .iter()
            .copied()
            .filter(|&rate| rate > 0)
            .max()
            .unwrap_or(48_000)
    }
}

/// USB identity of a sound card's ancestor device (sysfs `idVendor`/`idProduct`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbIdentity {
    pub vendor_id: u16,
    pub product_id: u16,
    pub manufacturer: String,
    pub product: String,
}

/// Per-card metadata collected from sysfs/procfs stream files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CardExtra {
    pub caps: StreamCaps,
    pub usb: Option<UsbIdentity>,
}

/// Build [`AudioDeviceDescriptor`]s from parsed procfs tables, sorted by
/// `(card, device)`.
pub fn build_device_descriptors(
    cards: &[ProcCard],
    pcms: &[ProcPcm],
    extras: &BTreeMap<u32, CardExtra>,
) -> Vec<AudioDeviceDescriptor> {
    let mut sorted: Vec<&ProcPcm> = pcms.iter().collect();
    sorted.sort_by_key(|pcm| (pcm.card, pcm.device));
    let mut devices = Vec::new();
    for pcm in sorted {
        let card = cards.iter().find(|card| card.index == pcm.card);
        let extra = extras.get(&pcm.card);
        let caps = extra.map(|extra| &extra.caps);
        let usb = extra.and_then(|extra| extra.usb.as_ref());
        let input_channels = if pcm.has_capture {
            caps.and_then(|caps| caps.capture_channels)
                .unwrap_or(2)
                .max(1)
        } else {
            0
        };
        let output_channels = if pcm.has_playback {
            caps.and_then(|caps| caps.playback_channels)
                .unwrap_or(2)
                .max(1)
        } else {
            0
        };
        if input_channels == 0 && output_channels == 0 {
            continue;
        }
        let input_rate = caps
            .map(|caps| pick_sample_rate(&caps.capture_rates))
            .unwrap_or(48_000);
        let output_rate = caps
            .map(|caps| pick_sample_rate(&caps.playback_rates))
            .unwrap_or(48_000);
        let sample_rate = if input_channels > 0 {
            input_rate
        } else {
            output_rate
        };
        let card_name = card
            .map(|card| card.name.as_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("ALSA device");
        let pcm_name = if pcm.name.is_empty() {
            pcm.id.as_str()
        } else {
            pcm.name.as_str()
        };
        let name = if pcm_name.is_empty() || card_name == pcm_name {
            card_name.to_string()
        } else {
            format!("{card_name} ({pcm_name})")
        };
        let (vendor_id, product_id, manufacturer, transport, model_uid) = match usb {
            Some(usb) => {
                let model_base = if pcm_name.is_empty() {
                    card_name
                } else {
                    pcm_name
                };
                let manufacturer = if usb.manufacturer.is_empty() {
                    usb.product.clone()
                } else {
                    usb.manufacturer.clone()
                };
                (
                    Some(usb.vendor_id),
                    Some(usb.product_id),
                    manufacturer,
                    "usb".to_string(),
                    format!("{model_base}:{:04X}:{:04X}", usb.vendor_id, usb.product_id),
                )
            }
            None => {
                let lower = name.to_ascii_lowercase();
                let transport = if lower.contains("hdmi") {
                    "hdmi"
                } else {
                    "pci"
                };
                (
                    None,
                    None,
                    String::new(),
                    transport.to_string(),
                    pcm_name.to_string(),
                )
            }
        };
        devices.push(AudioDeviceDescriptor {
            uid: format!("hw:{},{}", pcm.card, pcm.device),
            name,
            model_uid,
            manufacturer,
            transport,
            input_channels,
            output_channels,
            sample_rate,
            is_default_input: false,
            is_default_output: false,
            vendor_id,
            product_id,
        });
    }
    devices
}

/// Logical system default playback endpoint (ALSA `default` PCM routed
/// through PipeWire/PulseAudio, or the first hardware device without a sound
/// server). It is the only descriptor flagged `is_default_output`.
pub fn default_output_descriptor() -> AudioDeviceDescriptor {
    AudioDeviceDescriptor {
        uid: "default".to_string(),
        name: "Default ALSA output".to_string(),
        model_uid: "default".to_string(),
        manufacturer: "ALSA".to_string(),
        transport: "virt".to_string(),
        input_channels: 0,
        output_channels: 2,
        sample_rate: 48_000,
        is_default_input: false,
        is_default_output: true,
        vendor_id: None,
        product_id: None,
    }
}

fn parse_hex_u16(text: &str) -> Option<u16> {
    let trimmed = text.trim();
    let digits = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    u16::from_str_radix(digits, 16).ok()
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

fn read_card_stream_caps(card: u32) -> StreamCaps {
    let dir = PathBuf::from(format!("/proc/asound/card{card}"));
    let Ok(entries) = fs::read_dir(&dir) else {
        return StreamCaps::default();
    };
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("stream"))
        .collect();
    names.sort();
    let mut caps = StreamCaps::default();
    for name in names {
        if let Ok(text) = fs::read_to_string(dir.join(name)) {
            merge_stream_caps(&mut caps, parse_stream_caps(&text));
        }
    }
    caps
}

fn read_card_usb_identity(card: u32) -> Option<UsbIdentity> {
    let link = PathBuf::from(format!("/sys/class/sound/card{card}/device"));
    let mut current = fs::canonicalize(&link).ok()?;
    for _ in 0..16 {
        let vendor = read_trimmed(&current.join("idVendor")).and_then(|text| parse_hex_u16(&text));
        let product =
            read_trimmed(&current.join("idProduct")).and_then(|text| parse_hex_u16(&text));
        if let (Some(vendor_id), Some(product_id)) = (vendor, product) {
            return Some(UsbIdentity {
                vendor_id,
                product_id,
                manufacturer: read_trimmed(&current.join("manufacturer")).unwrap_or_default(),
                product: read_trimmed(&current.join("product")).unwrap_or_default(),
            });
        }
        if !current.pop() {
            break;
        }
    }
    None
}

/// Enumerate ALSA PCM devices: one descriptor per `/proc/asound/pcm` line
/// (`hw:<card>,<device>`) plus the logical `default` output endpoint when the
/// system has any playback PCM.
pub fn list_alsa_devices() -> Vec<AudioDeviceDescriptor> {
    let cards_text = fs::read_to_string("/proc/asound/cards").unwrap_or_default();
    let pcm_text = fs::read_to_string("/proc/asound/pcm").unwrap_or_default();
    let cards = parse_proc_asound_cards(&cards_text);
    let pcms = parse_proc_asound_pcm(&pcm_text);
    let mut extras = BTreeMap::new();
    for card in &cards {
        extras.insert(
            card.index,
            CardExtra {
                caps: read_card_stream_caps(card.index),
                usb: read_card_usb_identity(card.index),
            },
        );
    }
    let mut devices = build_device_descriptors(&cards, &pcms, &extras);
    if pcms.iter().any(|pcm| pcm.has_playback) {
        devices.push(default_output_descriptor());
    }
    devices
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matching::{match_audio_input, negotiate_device_format, select_audio_output};

    const CARDS: &str = "\
 0 [HID            ]: USB-Audio - USB Audio and HID
                      CSCTEK USB Audio and HID at usb-0000:00:14.0-6, full speed
 1 [PCH            ]: HDA-Intel - HDA Intel PCH
                      HDA Intel PCH at 0x6001120000 irq 137
 2 [MS2109         ]: USB-Audio - MS2109
                      MacroSilicon MS2109 at usb-0000:00:14.0-2.1, high speed
";

    const PCMS: &str = "\
00-00: USB Audio : USB Audio : playback 1 : capture 1
01-03: HDMI 0 : HDMI 0 : playback 1
01-07: HDMI 1 : HDMI 1 : playback 1
01-08: HDMI 2 : HDMI 2 : playback 1
01-09: HDMI 3 : HDMI 3 : playback 1
02-00: USB Audio : USB Audio : capture 1
";

    const STREAM_CARD2: &str = "\
MacroSilicon MS2109 at usb-0000:00:14.0-2.1, high speed : USB Audio

Capture:
  Status: Stop
  Interface 3
    Altset 1
    Format: S16_LE
    Channels: 2
    Endpoint: 0x82 (2 IN) (ASYNC)
    Rates: 48000 - 48000 (continuous)
    Data packet interval: 1000 us
    Bits: 0
";

    const STREAM_CARD0: &str = "\
CSCTEK USB Audio and HID at usb-0000:00:14.0-6, full speed : USB Audio

Playback:
  Status: Stop
  Interface 2
    Altset 1
    Format: S16_LE
    Channels: 2
    Endpoint: 0x01 (1 OUT) (ADAPTIVE)
    Rates: 8000, 16000, 48000
    Bits: 16
    Channel map: FL FR

Capture:
  Status: Stop
  Interface 1
    Altset 1
    Format: S16_LE
    Channels: 1
    Endpoint: 0x82 (2 IN) (ASYNC)
    Rates: 8000, 16000, 48000
    Bits: 16
    Channel map: MONO
";

    fn sample_extras() -> BTreeMap<u32, CardExtra> {
        let mut extras = BTreeMap::new();
        extras.insert(
            0,
            CardExtra {
                caps: parse_stream_caps(STREAM_CARD0),
                usb: Some(UsbIdentity {
                    vendor_id: 0x0573,
                    product_id: 0x1573,
                    manufacturer: "CSCTEK".to_string(),
                    product: "USB Audio and HID".to_string(),
                }),
            },
        );
        extras.insert(1, CardExtra::default());
        extras.insert(
            2,
            CardExtra {
                caps: parse_stream_caps(STREAM_CARD2),
                usb: Some(UsbIdentity {
                    vendor_id: 0x534D,
                    product_id: 0x2109,
                    manufacturer: "MACROSILICON".to_string(),
                    product: "Openterface".to_string(),
                }),
            },
        );
        extras
    }

    #[test]
    fn parses_proc_asound_cards_and_pcms() {
        let cards = parse_proc_asound_cards(CARDS);
        assert_eq!(cards.len(), 3);
        assert_eq!(cards[0].index, 0);
        assert_eq!(cards[0].id, "HID");
        assert_eq!(cards[0].driver, "USB-Audio");
        assert_eq!(cards[0].name, "USB Audio and HID");
        assert_eq!(cards[2].index, 2);
        assert_eq!(cards[2].id, "MS2109");
        assert_eq!(cards[2].name, "MS2109");

        let pcms = parse_proc_asound_pcm(PCMS);
        assert_eq!(pcms.len(), 6);
        assert_eq!((pcms[0].card, pcms[0].device), (0, 0));
        assert!(pcms[0].has_playback && pcms[0].has_capture);
        assert_eq!(pcms[1].name, "HDMI 0");
        assert!(pcms[1].has_playback && !pcms[1].has_capture);
        let last = pcms.last().unwrap();
        assert_eq!((last.card, last.device), (2, 0));
        assert!(last.has_capture && !last.has_playback);
        assert_eq!(last.name, "USB Audio");
    }

    #[test]
    fn parses_stream_caps_and_skips_non_s16_altsets() {
        let card2 = parse_stream_caps(STREAM_CARD2);
        assert_eq!(card2.capture_channels, Some(2));
        assert_eq!(pick_sample_rate(&card2.capture_rates), 48_000);
        assert_eq!(card2.playback_channels, None);

        let card0 = parse_stream_caps(STREAM_CARD0);
        assert_eq!(card0.capture_channels, Some(1));
        assert_eq!(card0.playback_channels, Some(2));
        assert_eq!(pick_sample_rate(&card0.capture_rates), 48_000);
        assert_eq!(pick_sample_rate(&card0.playback_rates), 48_000);

        let mixed = "\
Capture:
  Interface 1
    Altset 1
    Format: S24_LE
    Channels: 4
    Rates: 96000
    Altset 2
    Format: S16_LE
    Channels: 1
    Rates: 44100, 48000
";
        let caps = parse_stream_caps(mixed);
        assert_eq!(caps.capture_channels, Some(1));
        assert_eq!(pick_sample_rate(&caps.capture_rates), 48_000);
        assert_eq!(pick_sample_rate(&[96_000, 32_000]), 96_000);
        assert_eq!(pick_sample_rate(&[44_100, 22_050]), 44_100);
        assert_eq!(pick_sample_rate(&[]), 48_000);
    }

    #[test]
    fn builds_descriptors_and_matches_openterface_input() {
        let cards = parse_proc_asound_cards(CARDS);
        let pcms = parse_proc_asound_pcm(PCMS);
        let extras = sample_extras();
        let mut devices = build_device_descriptors(&cards, &pcms, &extras);
        assert_eq!(devices.len(), 6);

        let card2 = devices
            .iter()
            .find(|device| device.uid == "hw:2,0")
            .expect("card2 descriptor");
        assert_eq!(card2.input_channels, 2);
        assert_eq!(card2.output_channels, 0);
        assert_eq!(card2.sample_rate, 48_000);
        assert_eq!(card2.vendor_id, Some(0x534D));
        assert_eq!(card2.product_id, Some(0x2109));
        assert_eq!(card2.model_uid, "USB Audio:534D:2109");
        assert_eq!(card2.transport, "usb");
        assert_eq!(card2.manufacturer, "MACROSILICON");
        assert!(card2.has_input() && !card2.has_output());

        let card0 = devices
            .iter()
            .find(|device| device.uid == "hw:0,0")
            .expect("card0 descriptor");
        assert_eq!((card0.input_channels, card0.output_channels), (1, 2));
        let hdmi = devices
            .iter()
            .find(|device| device.uid == "hw:1,3")
            .expect("hdmi descriptor");
        assert_eq!((hdmi.input_channels, hdmi.output_channels), (0, 2));
        assert_eq!(hdmi.transport, "hdmi");
        assert_eq!(hdmi.sample_rate, 48_000);

        let selection = match_audio_input(&devices, None).unwrap();
        assert_eq!(selection.uid, "hw:2,0");
        assert_eq!(selection.reason, "matched:534d:2109");
        assert_eq!(selection.matched_vid_pid, Some((0x534D, 0x2109)));

        let requested = match_audio_input(&devices, Some("hw:0,0")).unwrap();
        assert_eq!(requested.reason, "requested");
        assert!(match_audio_input(&devices, Some("hw:9,9")).is_err());

        let format = negotiate_device_format(card2.sample_rate, card2.input_channels).unwrap();
        assert_eq!(format, AudioFormat::new(48_000, 2, SampleFormat::I16));

        devices.push(default_output_descriptor());
        let output_index = select_audio_output(&devices).unwrap();
        assert_eq!(devices[output_index].uid, "default");
        assert!(devices[output_index].is_default_output);
        assert!(devices[output_index].has_output());
        assert!(!devices[output_index].has_input());
        assert!(!devices[0].is_default_output);
    }

    #[test]
    fn parses_hex_ids() {
        assert_eq!(parse_hex_u16("534d\n"), Some(0x534D));
        assert_eq!(parse_hex_u16(" 0X2109 "), Some(0x2109));
        assert_eq!(parse_hex_u16("zzzz"), None);
        assert_eq!(parse_hex_u16("12345"), None);
    }

    #[test]
    fn maps_errno_to_audio_errors() {
        assert_eq!(map_open_errno(libc::ENOENT), AudioError::NotFound);
        assert_eq!(map_open_errno(libc::EBUSY), AudioError::Busy);
        assert_eq!(map_open_errno(libc::EACCES), AudioError::PermissionDenied);
        assert!(matches!(
            map_open_errno(libc::ENOMEM),
            AudioError::Backend(_)
        ));

        assert_eq!(map_setup_errno(libc::EINVAL), AudioError::UnsupportedFormat);
        assert_eq!(map_setup_errno(libc::ENODEV), AudioError::NotFound);

        assert_eq!(map_stream_errno(libc::ENODEV), AudioError::Disconnected);
        assert_eq!(map_stream_errno(libc::EIO), AudioError::Disconnected);
        assert_eq!(map_stream_errno(libc::EBADFD), AudioError::Disconnected);
        assert_eq!(map_stream_errno(libc::ETIMEDOUT), AudioError::Timeout);
        assert!(matches!(
            map_stream_errno(libc::EPIPE),
            AudioError::Backend(_)
        ));
    }

    #[test]
    fn validates_i16_format() {
        assert_eq!(
            validate_format(AudioFormat::new(48_000, 2, SampleFormat::I16)),
            Ok(())
        );
        assert_eq!(
            validate_format(AudioFormat::new(48_000, 0, SampleFormat::I16)),
            Err(AudioError::UnsupportedFormat)
        );
        assert_eq!(
            validate_format(AudioFormat::new(0, 2, SampleFormat::I16)),
            Err(AudioError::UnsupportedFormat)
        );
    }
}
