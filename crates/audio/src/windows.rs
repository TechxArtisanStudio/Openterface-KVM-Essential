//! Windows WASAPI shared-mode backend.
//!
//! Enumerates active capture/render endpoints through `IMMDeviceEnumerator`,
//! resolves endpoint metadata (friendly name, USB VID/PID, transport) from the
//! `MMDevices` registry store, and implements [`AudioSource`]/[`AudioSink`]
//! with lazy per-thread COM initialization so the loopback worker thread owns
//! every COM object.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use ::windows::core::{GUID, HRESULT, PWSTR};
use ::windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_NOT_FOUND, E_ACCESSDENIED, RPC_E_CHANGED_MODE,
};
use ::windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice,
    IMMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_E_UNSUPPORTED_FORMAT,
    AUDCLNT_SHAREMODE_SHARED, DEVICE_STATE_ACTIVE, WAVEFORMATEX,
};
use ::windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};
use ::windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ,
    REG_VALUE_TYPE,
};

use crate::format::{AudioFormat, SampleFormat};
use crate::matching::AudioDeviceDescriptor;
use crate::source::{AudioError, AudioSink, AudioSource};

const CLSID_MMDEVICE_ENUMERATOR: GUID = GUID::from_u128(0xbcde0395_e52f_467c_8e3d_c4579291692e);
const BUFFER_DURATION_HNS: i64 = 1_000_000; // 100 ms
const READ_POLL_INTERVAL: Duration = Duration::from_millis(2);
const WRITE_WAIT: Duration = Duration::from_millis(2);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

fn log_slot() -> &'static Mutex<Option<PathBuf>> {
    static LOG: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
    LOG.get_or_init(|| Mutex::new(None))
}

fn log_line(message: &str) {
    let path = log_slot().lock().ok().and_then(|guard| guard.clone());
    if let Some(path) = path {
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "[wasapi] {message}");
        }
    }
    if std::env::var_os("OPENTERFACE_KVM_ESSENTIAL_AUDIO_TRACE").is_some() {
        eprintln!("[openterface-wasapi] {message}");
    }
}

/// Route WASAPI diagnostics to an append-only log file.
pub fn set_log_path(path: Option<&Path>) {
    if let Ok(mut guard) = log_slot().lock() {
        *guard = path.map(Path::to_path_buf);
    }
}

// ── Wave format parsing & sample conversion (pure) ──────────────────────

/// Sample encoding of the WASAPI shared-mode mix format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcmSampleKind {
    F32,
    I16,
    I32,
}

/// Parsed WAVE format header (plain or `WAVE_FORMAT_EXTENSIBLE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WavFormatInfo {
    pub channels: u16,
    pub sample_rate: u32,
    pub block_align: u16,
    pub bits_per_sample: u16,
    pub kind: PcmSampleKind,
}

impl WavFormatInfo {
    pub fn bytes_per_sample(&self) -> usize {
        usize::from(self.bits_per_sample / 8)
    }
}

fn le_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn le_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Parse a `WAVEFORMATEX` (or `WAVEFORMATEXTENSIBLE`) byte buffer.
pub fn parse_wave_format_bytes(bytes: &[u8]) -> Option<WavFormatInfo> {
    if bytes.len() < 18 {
        return None;
    }
    let tag = le_u16(bytes, 0)?;
    let channels = le_u16(bytes, 2)?;
    let sample_rate = le_u32(bytes, 4)?;
    let block_align = le_u16(bytes, 12)?;
    let bits = le_u16(bytes, 14)?;
    let cb_size = le_u16(bytes, 16)?;
    if channels == 0 || sample_rate == 0 || block_align == 0 || bits == 0 {
        return None;
    }
    let effective_tag = if tag == 0xFFFE {
        if cb_size < 22 || bytes.len() < 40 {
            return None;
        }
        // WAVEFORMATEXTENSIBLE.SubFormat Data1 at byte offset 24.
        le_u32(bytes, 24)?
    } else {
        u32::from(tag)
    };
    let kind = match (effective_tag, bits) {
        (3, 32) => PcmSampleKind::F32,
        (1, 16) => PcmSampleKind::I16,
        (1, 32) => PcmSampleKind::I32,
        _ => return None,
    };
    let expected_align = usize::from(channels) * usize::from(bits / 8);
    if usize::from(block_align) != expected_align {
        return None;
    }
    Some(WavFormatInfo {
        channels,
        sample_rate,
        block_align,
        bits_per_sample: bits,
        kind,
    })
}

unsafe fn parse_wave_format_ptr(ptr: *const WAVEFORMATEX) -> Option<WavFormatInfo> {
    if ptr.is_null() {
        return None;
    }
    let base = ptr::read_unaligned(ptr);
    let total = 18usize.saturating_add(base.cbSize as usize);
    let bytes = std::slice::from_raw_parts(ptr as *const u8, total);
    parse_wave_format_bytes(bytes)
}

#[inline]
fn f32_to_i16(value: f32) -> i16 {
    if !value.is_finite() {
        return 0;
    }
    (value.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

/// Convert interleaved mix-format bytes to I16 samples.
///
/// Returns the number of I16 samples written (limited by `out.len()`).
pub fn mix_bytes_to_i16(bytes: &[u8], info: WavFormatInfo, out: &mut [i16]) -> usize {
    let channels = usize::from(info.channels);
    let block_align = usize::from(info.block_align);
    if channels == 0 || block_align == 0 {
        return 0;
    }
    let total_frames = bytes.len() / block_align;
    let max_frames = out.len() / channels;
    let frames = total_frames.min(max_frames);
    let samples = frames * channels;
    match info.kind {
        PcmSampleKind::F32 => {
            for (index, slot) in out.iter_mut().take(samples).enumerate() {
                let offset = index * 4;
                let slice = &bytes[offset..offset + 4];
                let value = f32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
                *slot = f32_to_i16(value);
            }
        }
        PcmSampleKind::I16 => {
            for (index, slot) in out.iter_mut().take(samples).enumerate() {
                let offset = index * 2;
                *slot = i16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
            }
        }
        PcmSampleKind::I32 => {
            for (index, slot) in out.iter_mut().take(samples).enumerate() {
                let offset = index * 4;
                let slice = &bytes[offset..offset + 4];
                let value = i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
                *slot = (value >> 16) as i16;
            }
        }
    }
    samples
}

/// Convert I16 samples to the WASAPI mix format bytes.
pub fn i16_to_mix_bytes(samples: &[i16], info: WavFormatInfo) -> Vec<u8> {
    let channels = usize::from(info.channels).max(1);
    let frames = samples.len() / channels;
    let sample_count = frames * channels;
    let mut out = Vec::with_capacity(sample_count * info.bytes_per_sample());
    match info.kind {
        PcmSampleKind::F32 => {
            for &sample in &samples[..sample_count] {
                let value = f32::from(sample) / 32767.0;
                out.extend_from_slice(&value.clamp(-1.0, 1.0).to_le_bytes());
            }
        }
        PcmSampleKind::I16 => {
            for &sample in &samples[..sample_count] {
                out.extend_from_slice(&sample.to_le_bytes());
            }
        }
        PcmSampleKind::I32 => {
            for &sample in &samples[..sample_count] {
                let value = (i32::from(sample) << 16).to_le_bytes();
                out.extend_from_slice(&value);
            }
        }
    }
    out
}

// ── Endpoint metadata helpers (pure) ─────────────────────────────────────

pub fn map_audio_hresult(code: i32) -> AudioError {
    let raw = code as u32;
    if raw == E_ACCESSDENIED.0 as u32 || raw == 0x8007_0005 {
        return AudioError::PermissionDenied;
    }
    if raw == 0x8007_0002
        || raw == 0x8007_0003
        || raw == 0x8007_048F
        || raw == 0x8007_0490
        || raw == ERROR_FILE_NOT_FOUND.0
        || raw == ERROR_NOT_FOUND.0
    {
        return AudioError::NotFound;
    }
    if raw == AUDCLNT_E_DEVICE_INVALIDATED.0 as u32 || raw == AUDCLNT_E_SERVICE_NOT_RUNNING.0 as u32
    {
        return AudioError::Disconnected;
    }
    if raw == AUDCLNT_E_UNSUPPORTED_FORMAT.0 as u32 {
        return AudioError::UnsupportedFormat;
    }
    if raw == AUDCLNT_E_DEVICE_IN_USE.0 as u32 {
        return AudioError::Busy;
    }
    AudioError::Backend(format!("0x{raw:08x}"))
}

fn map_com_error(error: &::windows::core::Error) -> AudioError {
    map_audio_hresult(error.code().0)
}

fn map_hresult(hr: HRESULT) -> AudioError {
    map_audio_hresult(hr.0)
}

/// Extract the `{endpoint-guid}` component from a WASAPI endpoint id such as
/// `{0.0.1.00000000}.{146a655c-7333-4d17-b937-26d476dc4975}`.
pub fn endpoint_guid_from_uid(uid: &str) -> Option<String> {
    let trimmed = uid.trim();
    let start = trimmed.rfind('{')?;
    let end = trimmed.rfind('}')?;
    if end <= start {
        return None;
    }
    Some(trimmed[start..=end].to_string())
}

/// Parse `VID_xxxx` / `PID_xxxx` tokens from a PnP instance path.
pub fn parse_usb_vid_pid_from_text(text: &str) -> Option<(u16, u16)> {
    let lower = text.to_ascii_lowercase();
    let marker = |needle: &str| -> Option<u16> {
        let start = lower.find(needle)? + needle.len();
        let hex = lower.get(start..start + 4)?;
        if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        u16::from_str_radix(hex, 16).ok()
    };
    Some((marker("vid_")?, marker("pid_")?))
}

/// Compose a human-readable endpoint name from registry description parts.
pub fn compose_endpoint_name(
    friendly: Option<&str>,
    desc: Option<&str>,
    iface: Option<&str>,
) -> String {
    let clean = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let (friendly, desc, iface) = (clean(friendly), clean(desc), clean(iface));
    if let Some(friendly) = friendly {
        return friendly;
    }
    match (desc, iface) {
        (Some(desc), Some(iface)) if !desc.eq_ignore_ascii_case(&iface) => {
            format!("{desc} ({iface})")
        }
        (Some(desc), _) => desc,
        (None, Some(iface)) => iface,
        (None, None) => String::new(),
    }
}

/// Classify the MMDevices enumerator into a short transport label.
pub fn classify_transport(enumerator: Option<&str>, instance: Option<&str>) -> String {
    let value = enumerator.or(instance).unwrap_or("").to_ascii_lowercase();
    if value.contains("usb") {
        "usb".to_string()
    } else if value.contains("bth") || value.contains("blue") {
        "bluetooth".to_string()
    } else if value.contains("hdaudio") || value.contains("intelaudio") || value.contains("pci") {
        "hdaudio".to_string()
    } else if value.contains("root") {
        "virtual".to_string()
    } else if value.is_empty() {
        "other".to_string()
    } else {
        value
    }
}

fn to_wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_bytes_to_string(bytes: &[u8]) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for chunk in bytes.chunks_exact(2) {
        let unit = u16::from_le_bytes([chunk[0], chunk[1]]);
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    String::from_utf16_lossy(&units)
}

fn pwstr_to_string_and_free(ptr: PWSTR) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    unsafe {
        while *ptr.0.add(len) != 0 {
            len += 1;
        }
    }
    let text = if ptr.0.is_null() {
        String::new()
    } else {
        let units = unsafe { std::slice::from_raw_parts(ptr.0, len) };
        String::from_utf16_lossy(units)
    };
    unsafe { CoTaskMemFree(Some(ptr.0 as *const core::ffi::c_void)) };
    text
}

fn reg_string_value(key: HKEY, value_name: &str) -> Option<String> {
    let wide_name = to_wide(value_name);
    unsafe {
        let mut size = 0u32;
        let status = RegQueryValueExW(
            key,
            ::windows::core::PCWSTR(wide_name.as_ptr()),
            None,
            None,
            None,
            Some(&mut size),
        );
        if status.0 != 0 && size == 0 {
            return None;
        }
        if size == 0 {
            return None;
        }
        let mut buffer = vec![0u8; size as usize + 2];
        let mut actual = size;
        let mut reg_type = REG_VALUE_TYPE::default();
        let status = RegQueryValueExW(
            key,
            ::windows::core::PCWSTR(wide_name.as_ptr()),
            None,
            Some(&mut reg_type),
            Some(buffer.as_mut_ptr()),
            Some(&mut actual),
        );
        if status.0 != 0 || reg_type != REG_SZ {
            return None;
        }
        let text = wide_bytes_to_string(&buffer[..(actual as usize).min(buffer.len())]);
        (!text.is_empty()).then_some(text)
    }
}

fn endpoint_registry_string(flow: &str, endpoint_uid: &str, value_name: &str) -> Option<String> {
    let guid = endpoint_guid_from_uid(endpoint_uid)?;
    let subkey = format!(
        "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\MMDevices\\Audio\\{flow}\\{guid}\\Properties"
    );
    let wide = to_wide(&subkey);
    unsafe {
        let mut key = HKEY::default();
        let status = RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            ::windows::core::PCWSTR(wide.as_ptr()),
            Some(0),
            KEY_READ,
            &mut key,
        );
        if status.0 != 0 {
            return None;
        }
        let value = reg_string_value(key, value_name);
        let _ = RegCloseKey(key);
        value
    }
}

const REG_DEVICE_DESC: &str = "{a45c254e-df1c-4efd-8020-67d146a850e0},2";
const REG_DEVICE_FRIENDLY: &str = "{a45c254e-df1c-4efd-8020-67d146a850e0},14";
const REG_DEVICE_ENUMERATOR: &str = "{a45c254e-df1c-4efd-8020-67d146a850e0},24";
const REG_ENDPOINT_FRIENDLY: &str = "{b3f8fa53-0004-438e-9003-51a46e139bfc},6";
const REG_ENDPOINT_INSTANCE: &str = "{b3f8fa53-0004-438e-9003-51a46e139bfc},2";

// ── COM guard and enumeration ────────────────────────────────────────────

struct WasapiComGuard {
    com: bool,
}

impl WasapiComGuard {
    fn new() -> Result<Self, AudioError> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self { com: true })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self { com: false })
        } else {
            Err(map_hresult(hr))
        }
    }
}

impl Drop for WasapiComGuard {
    fn drop(&mut self) {
        if self.com {
            unsafe { CoUninitialize() };
            self.com = false;
        }
    }
}

fn create_enumerator() -> Result<IMMDeviceEnumerator, AudioError> {
    unsafe { CoCreateInstance(&CLSID_MMDEVICE_ENUMERATOR, None, CLSCTX_ALL) }
        .map_err(|error| map_com_error(&error))
}

fn endpoint_uid(device: &IMMDevice) -> Result<String, AudioError> {
    let ptr = unsafe { device.GetId() }.map_err(|error| map_com_error(&error))?;
    Ok(pwstr_to_string_and_free(ptr))
}

fn get_device(enumerator: &IMMDeviceEnumerator, uid: &str) -> Result<IMMDevice, AudioError> {
    let wide = to_wide(uid);
    unsafe { enumerator.GetDevice(::windows::core::PCWSTR(wide.as_ptr())) }
        .map_err(|error| map_com_error(&error))
}

fn default_endpoint_uid(
    enumerator: &IMMDeviceEnumerator,
    flow: ::windows::Win32::Media::Audio::EDataFlow,
) -> Option<String> {
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }.ok()?;
    endpoint_uid(&device).ok()
}

fn endpoint_mix_info(device: &IMMDevice) -> Option<WavFormatInfo> {
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }.ok()?;
    let format_ptr = unsafe { client.GetMixFormat() }.ok()?;
    let info = unsafe { parse_wave_format_ptr(format_ptr) };
    unsafe { CoTaskMemFree(Some(format_ptr as *const core::ffi::c_void)) };
    info
}

fn collect_endpoints(
    enumerator: &IMMDeviceEnumerator,
    flow: ::windows::Win32::Media::Audio::EDataFlow,
    is_capture: bool,
    default_uid: Option<&str>,
    devices: &mut Vec<AudioDeviceDescriptor>,
) {
    let Ok(collection) = (unsafe { enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) })
    else {
        return;
    };
    let count = unsafe { collection.GetCount() }.unwrap_or(0);
    let flow_label = if is_capture { "Capture" } else { "Render" };
    for index in 0..count {
        let Ok(device) = (unsafe { collection.Item(index) }) else {
            continue;
        };
        let Ok(uid) = endpoint_uid(&device) else {
            continue;
        };
        let Some(mix) = endpoint_mix_info(&device) else {
            continue;
        };
        let friendly = endpoint_registry_string(flow_label, &uid, REG_DEVICE_FRIENDLY);
        let desc = endpoint_registry_string(flow_label, &uid, REG_DEVICE_DESC);
        let iface = endpoint_registry_string(flow_label, &uid, REG_ENDPOINT_FRIENDLY);
        let instance = endpoint_registry_string(flow_label, &uid, REG_ENDPOINT_INSTANCE);
        let enumerator_name = endpoint_registry_string(flow_label, &uid, REG_DEVICE_ENUMERATOR);
        let name = compose_endpoint_name(friendly.as_deref(), desc.as_deref(), iface.as_deref());
        let name = if name.is_empty() { uid.clone() } else { name };
        let vid_pid = instance
            .as_deref()
            .and_then(parse_usb_vid_pid_from_text)
            .or_else(|| parse_usb_vid_pid_from_text(&uid));
        let model_uid = vid_pid
            .map(|(vendor, product)| format!("USB Audio:{vendor:04X}:{product:04X}"))
            .unwrap_or_default();
        let transport = classify_transport(enumerator_name.as_deref(), instance.as_deref());
        let manufacturer = iface.unwrap_or_default();
        devices.push(AudioDeviceDescriptor {
            uid: uid.clone(),
            name,
            model_uid,
            manufacturer,
            transport,
            input_channels: if is_capture { mix.channels } else { 0 },
            output_channels: if is_capture { 0 } else { mix.channels },
            sample_rate: mix.sample_rate,
            is_default_input: is_capture && default_uid == Some(uid.as_str()),
            is_default_output: !is_capture && default_uid == Some(uid.as_str()),
            vendor_id: vid_pid.map(|(vendor, _)| vendor),
            product_id: vid_pid.map(|(_, product)| product),
        });
    }
}

/// Enumerate active WASAPI capture/render endpoints as host-independent
/// descriptors.
pub fn list_wasapi_devices() -> Vec<AudioDeviceDescriptor> {
    let guard = match WasapiComGuard::new() {
        Ok(guard) => guard,
        Err(error) => {
            log_line(&format!("COM init failed: {error}"));
            return Vec::new();
        }
    };
    let enumerator = match create_enumerator() {
        Ok(enumerator) => enumerator,
        Err(error) => {
            log_line(&format!("device enumerator failed: {error}"));
            drop(guard);
            return Vec::new();
        }
    };
    let default_capture = default_endpoint_uid(&enumerator, eCapture);
    let default_render = default_endpoint_uid(&enumerator, eRender);
    let mut devices = Vec::new();
    collect_endpoints(
        &enumerator,
        eCapture,
        true,
        default_capture.as_deref(),
        &mut devices,
    );
    collect_endpoints(
        &enumerator,
        eRender,
        false,
        default_render.as_deref(),
        &mut devices,
    );
    drop(enumerator);
    drop(guard);
    devices.sort_by(|a, b| a.uid.cmp(&b.uid));
    devices
}

// ── Capture source ───────────────────────────────────────────────────────

/// WASAPI shared-mode capture source for one USB audio input endpoint.
pub struct WasapiSource {
    uid: String,
    format: AudioFormat,
    mix: WavFormatInfo,
    guard: Option<WasapiComGuard>,
    client: Option<IAudioClient>,
    capture: Option<IAudioCaptureClient>,
    pending: Vec<i16>,
}

// COM objects are created/used/released on the loopback worker thread; the
// struct is moved to that thread before its first read.
unsafe impl Send for WasapiSource {}

impl WasapiSource {
    /// Validate the endpoint and determine the actual shared-mode format.
    pub fn open(uid: &str, requested: AudioFormat) -> Result<Self, AudioError> {
        if requested.sample_format != SampleFormat::I16
            || requested.channels == 0
            || requested.sample_rate == 0
        {
            return Err(AudioError::UnsupportedFormat);
        }
        let guard = WasapiComGuard::new()?;
        let enumerator = create_enumerator()?;
        let device = get_device(&enumerator, uid)?;
        let mix = endpoint_mix_info(&device).ok_or(AudioError::UnsupportedFormat)?;
        let format = AudioFormat::new(mix.sample_rate, mix.channels, SampleFormat::I16);
        drop(device);
        drop(enumerator);
        drop(guard);
        Ok(Self {
            uid: uid.to_string(),
            format,
            mix,
            guard: None,
            client: None,
            capture: None,
            pending: Vec::new(),
        })
    }

    pub fn uid(&self) -> &str {
        &self.uid
    }

    fn ensure_stream(&mut self) -> Result<(), AudioError> {
        if self.capture.is_some() {
            return Ok(());
        }
        let guard = WasapiComGuard::new()?;
        let enumerator = create_enumerator()?;
        let device = get_device(&enumerator, &self.uid)?;
        let client: IAudioClient =
            unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|error| map_com_error(&error))?;
        let format_ptr = unsafe { client.GetMixFormat() }.map_err(|error| map_com_error(&error))?;
        let info = unsafe { parse_wave_format_ptr(format_ptr) };
        let Some(info) = info else {
            unsafe { CoTaskMemFree(Some(format_ptr as *const core::ffi::c_void)) };
            return Err(AudioError::UnsupportedFormat);
        };
        let init = unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                0,
                BUFFER_DURATION_HNS,
                0,
                format_ptr,
                None,
            )
        };
        unsafe { CoTaskMemFree(Some(format_ptr as *const core::ffi::c_void)) };
        init.map_err(|error| map_com_error(&error))?;
        let capture: IAudioCaptureClient =
            unsafe { client.GetService() }.map_err(|error| map_com_error(&error))?;
        unsafe { client.Start() }.map_err(|error| map_com_error(&error))?;
        log_line(&format!(
            "capture started uid={} mix={}Hz {}ch {:?}",
            self.uid, info.sample_rate, info.channels, info.kind
        ));
        self.mix = info;
        self.format = AudioFormat::new(info.sample_rate, info.channels, SampleFormat::I16);
        self.guard = Some(guard);
        self.client = Some(client);
        self.capture = Some(capture);
        self.pending.clear();
        Ok(())
    }

    fn release_stream(&mut self) {
        self.pending.clear();
        if let Some(capture) = self.capture.take() {
            drop(capture);
        }
        if let Some(client) = self.client.take() {
            let _ = unsafe { client.Stop() };
            drop(client);
        }
        if let Some(guard) = self.guard.take() {
            drop(guard);
        }
    }

    fn drain_pending(&mut self, out: &mut [i16]) -> usize {
        let count = out.len().min(self.pending.len());
        out[..count].copy_from_slice(&self.pending[..count]);
        self.pending.drain(..count);
        count
    }
}

impl AudioSource for WasapiSource {
    fn format(&self) -> AudioFormat {
        self.format
    }

    fn read(&mut self, out: &mut [i16], timeout: Duration) -> Result<usize, AudioError> {
        if out.is_empty() {
            return Ok(0);
        }
        self.ensure_stream()?;
        let mut written = self.drain_pending(out);
        if written >= out.len() {
            return Ok(written);
        }
        let deadline = Instant::now() + timeout;
        loop {
            let capture = self.capture.as_ref().ok_or(AudioError::NotStarted)?.clone();
            let packet_frames =
                unsafe { capture.GetNextPacketSize() }.map_err(|error| map_com_error(&error))?;
            if packet_frames == 0 {
                if written > 0 {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(AudioError::Timeout);
                }
                std::thread::sleep(READ_POLL_INTERVAL);
                continue;
            }
            let mut data_ptr: *mut u8 = ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            unsafe { capture.GetBuffer(&mut data_ptr, &mut frames, &mut flags, None, None) }
                .map_err(|error| map_com_error(&error))?;
            if frames == 0 {
                continue;
            }
            let channels = usize::from(self.mix.channels);
            let sample_count = frames as usize * channels;
            let mut converted = vec![0i16; sample_count];
            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 {
                if data_ptr.is_null() {
                    let _ = unsafe { capture.ReleaseBuffer(frames) };
                    return Err(AudioError::Backend(
                        "WASAPI returned a null capture buffer".to_string(),
                    ));
                }
                let byte_len = frames as usize * usize::from(self.mix.block_align);
                let bytes = unsafe { std::slice::from_raw_parts(data_ptr, byte_len) };
                mix_bytes_to_i16(bytes, self.mix, &mut converted);
            }
            unsafe { capture.ReleaseBuffer(frames) }.map_err(|error| map_com_error(&error))?;
            self.pending.extend_from_slice(&converted);
            written += self.drain_pending(&mut out[written..]);
            if written >= out.len() {
                break;
            }
        }
        Ok(written)
    }

    fn is_open(&self) -> bool {
        self.capture.is_some() && self.guard.is_some()
    }

    fn reconnect(&mut self) -> Result<(), AudioError> {
        self.release_stream();
        self.ensure_stream()
    }
}

impl Drop for WasapiSource {
    fn drop(&mut self) {
        self.release_stream();
    }
}

// ── Playback sink ────────────────────────────────────────────────────────

/// WASAPI shared-mode render sink (system default output unless a uid is
/// given).
pub struct WasapiSink {
    uid: Option<String>,
    format: AudioFormat,
    mix: WavFormatInfo,
    guard: Option<WasapiComGuard>,
    client: Option<IAudioClient>,
    render: Option<IAudioRenderClient>,
    buffer_frames: u32,
}

unsafe impl Send for WasapiSink {}

impl WasapiSink {
    /// Open an output endpoint (`None` = current system default) and determine
    /// the actual shared-mode format.
    pub fn open(uid: Option<&str>, requested: AudioFormat) -> Result<Self, AudioError> {
        if requested.sample_format != SampleFormat::I16
            || requested.channels == 0
            || requested.sample_rate == 0
        {
            return Err(AudioError::UnsupportedFormat);
        }
        let guard = WasapiComGuard::new()?;
        let enumerator = create_enumerator()?;
        let device = match uid {
            Some(uid) => get_device(&enumerator, uid)?,
            None => unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
                .map_err(|error| map_com_error(&error))?,
        };
        let mix = endpoint_mix_info(&device).ok_or(AudioError::UnsupportedFormat)?;
        let format = AudioFormat::new(mix.sample_rate, mix.channels, SampleFormat::I16);
        drop(device);
        drop(enumerator);
        drop(guard);
        Ok(Self {
            uid: uid.map(str::to_string),
            format,
            mix,
            guard: None,
            client: None,
            render: None,
            buffer_frames: 0,
        })
    }

    fn ensure_stream(&mut self) -> Result<(), AudioError> {
        if self.render.is_some() {
            return Ok(());
        }
        let guard = WasapiComGuard::new()?;
        let enumerator = create_enumerator()?;
        let device = match self.uid.as_deref() {
            Some(uid) => get_device(&enumerator, uid)?,
            None => unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
                .map_err(|error| map_com_error(&error))?,
        };
        let client: IAudioClient =
            unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|error| map_com_error(&error))?;
        let format_ptr = unsafe { client.GetMixFormat() }.map_err(|error| map_com_error(&error))?;
        let info = unsafe { parse_wave_format_ptr(format_ptr) };
        let Some(info) = info else {
            unsafe { CoTaskMemFree(Some(format_ptr as *const core::ffi::c_void)) };
            return Err(AudioError::UnsupportedFormat);
        };
        let init = unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                0,
                BUFFER_DURATION_HNS,
                0,
                format_ptr,
                None,
            )
        };
        unsafe { CoTaskMemFree(Some(format_ptr as *const core::ffi::c_void)) };
        init.map_err(|error| map_com_error(&error))?;
        let render: IAudioRenderClient =
            unsafe { client.GetService() }.map_err(|error| map_com_error(&error))?;
        let buffer_frames =
            unsafe { client.GetBufferSize() }.map_err(|error| map_com_error(&error))?;
        unsafe { client.Start() }.map_err(|error| map_com_error(&error))?;
        log_line(&format!(
            "sink started uid={:?} mix={}Hz {}ch {:?} buffer_frames={buffer_frames}",
            self.uid, info.sample_rate, info.channels, info.kind
        ));
        self.mix = info;
        self.format = AudioFormat::new(info.sample_rate, info.channels, SampleFormat::I16);
        self.buffer_frames = buffer_frames;
        self.guard = Some(guard);
        self.client = Some(client);
        self.render = Some(render);
        Ok(())
    }

    fn release_stream(&mut self) {
        if let Some(render) = self.render.take() {
            drop(render);
        }
        if let Some(client) = self.client.take() {
            let _ = unsafe { client.Stop() };
            drop(client);
        }
        if let Some(guard) = self.guard.take() {
            drop(guard);
        }
        self.buffer_frames = 0;
    }
}

impl AudioSink for WasapiSink {
    fn format(&self) -> AudioFormat {
        self.format
    }

    fn write(&mut self, samples: &[i16]) -> Result<(), AudioError> {
        if samples.is_empty() {
            return Ok(());
        }
        self.ensure_stream()?;
        let channels = usize::from(self.mix.channels).max(1);
        let total_frames = samples.len() / channels;
        if total_frames == 0 {
            return Ok(());
        }
        let converted = i16_to_mix_bytes(&samples[..total_frames * channels], self.mix);
        let block = usize::from(self.mix.block_align);
        let buffer_frames = self.buffer_frames;
        if buffer_frames == 0 {
            return Err(AudioError::Backend(
                "WASAPI render buffer has zero frames".to_string(),
            ));
        }
        let mut written = 0usize;
        let started = Instant::now();
        while written < total_frames {
            let client = self.client.as_ref().ok_or(AudioError::NotStarted)?.clone();
            let render = self.render.as_ref().ok_or(AudioError::NotStarted)?.clone();
            let padding =
                unsafe { client.GetCurrentPadding() }.map_err(|error| map_com_error(&error))?;
            let available = buffer_frames.saturating_sub(padding) as usize;
            if available == 0 {
                if started.elapsed() >= WRITE_TIMEOUT {
                    return Err(AudioError::Timeout);
                }
                std::thread::sleep(WRITE_WAIT);
                continue;
            }
            let frames_to_write = available.min(total_frames - written);
            let data = unsafe { render.GetBuffer(frames_to_write as u32) }
                .map_err(|error| map_com_error(&error))?;
            if data.is_null() {
                return Err(AudioError::Backend(
                    "WASAPI returned a null render buffer".to_string(),
                ));
            }
            let start = written * block;
            let length = frames_to_write * block;
            unsafe {
                ptr::copy_nonoverlapping(converted[start..start + length].as_ptr(), data, length)
            };
            unsafe { render.ReleaseBuffer(frames_to_write as u32, 0) }
                .map_err(|error| map_com_error(&error))?;
            written += frames_to_write;
        }
        Ok(())
    }

    fn is_open(&self) -> bool {
        self.render.is_some() && self.guard.is_some()
    }

    fn reconnect(&mut self) -> Result<(), AudioError> {
        self.release_stream();
        self.ensure_stream()
    }
}

impl Drop for WasapiSink {
    fn drop(&mut self) {
        self.release_stream();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wave_bytes(
        tag: u16,
        channels: u16,
        rate: u32,
        bits: u16,
        cb_size: u16,
        extra: &[u8],
    ) -> Vec<u8> {
        let block_align = channels * (bits / 8);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&tag.to_le_bytes());
        bytes.extend_from_slice(&channels.to_le_bytes());
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&(rate * u32::from(block_align)).to_le_bytes());
        bytes.extend_from_slice(&block_align.to_le_bytes());
        bytes.extend_from_slice(&bits.to_le_bytes());
        bytes.extend_from_slice(&cb_size.to_le_bytes());
        bytes.extend_from_slice(extra);
        bytes
    }

    #[test]
    fn parses_float_and_pcm_wave_formats() {
        let float_plain = wave_bytes(3, 2, 48_000, 32, 0, &[]);
        let info = parse_wave_format_bytes(&float_plain).expect("float");
        assert_eq!(info.channels, 2);
        assert_eq!(info.sample_rate, 48_000);
        assert_eq!(info.kind, PcmSampleKind::F32);
        assert_eq!(info.block_align, 8);

        let pcm16 = wave_bytes(1, 1, 44_100, 16, 0, &[]);
        let info = parse_wave_format_bytes(&pcm16).expect("pcm16");
        assert_eq!(info.kind, PcmSampleKind::I16);
        assert_eq!(info.sample_rate, 44_100);

        let pcm32 = wave_bytes(1, 2, 96_000, 32, 0, &[]);
        assert_eq!(
            parse_wave_format_bytes(&pcm32).unwrap().kind,
            PcmSampleKind::I32
        );

        // WAVE_FORMAT_EXTENSIBLE: subformat IEEE_FLOAT at offset 24.
        let mut extra = Vec::new();
        extra.extend_from_slice(&0u16.to_le_bytes()); // valid bits
        extra.extend_from_slice(&3u32.to_le_bytes()); // channel mask
        extra.extend_from_slice(&3u32.to_le_bytes()); // subformat data1 = IEEE_FLOAT
        extra.extend_from_slice(&[0u8; 12]);
        let extensible = wave_bytes(0xFFFE, 2, 48_000, 32, 22, &extra);
        let info = parse_wave_format_bytes(&extensible).expect("extensible");
        assert_eq!(info.kind, PcmSampleKind::F32);
        assert_eq!(info.channels, 2);

        assert!(parse_wave_format_bytes(&[]).is_none());
        assert!(parse_wave_format_bytes(&wave_bytes(1, 1, 48_000, 24, 0, &[])).is_none());
        assert!(parse_wave_format_bytes(&wave_bytes(1, 0, 48_000, 16, 0, &[])).is_none());
    }

    #[test]
    fn converts_mix_bytes_to_i16_and_back() {
        let f32_info = WavFormatInfo {
            channels: 2,
            sample_rate: 48_000,
            block_align: 8,
            bits_per_sample: 32,
            kind: PcmSampleKind::F32,
        };
        let mut raw = Vec::new();
        for value in [0.0f32, 0.5, -0.5, 1.5, f32::NAN] {
            raw.extend_from_slice(&value.to_le_bytes());
        }
        let mut out = [0i16; 8];
        let count = mix_bytes_to_i16(&raw[..raw.len() - 4], f32_info, &mut out);
        assert_eq!(count, 4);
        assert_eq!(out[0], 0);
        assert_eq!(out[1], 16384); // round(0.5 * 32767) = 16384
        assert_eq!(out[2], -16384);
        assert_eq!(out[3], 32767); // clamped
        let mut nan_raw = Vec::new();
        nan_raw.extend_from_slice(&f32::NAN.to_le_bytes());
        nan_raw.extend_from_slice(&f32::NAN.to_le_bytes());
        let mut nan_buf = [1i16; 2];
        let count = mix_bytes_to_i16(&nan_raw, f32_info, &mut nan_buf);
        assert_eq!(count, 2);
        assert_eq!(nan_buf, [0, 0]);

        let pcm16 = WavFormatInfo {
            channels: 1,
            sample_rate: 48_000,
            block_align: 2,
            bits_per_sample: 16,
            kind: PcmSampleKind::I16,
        };
        let bytes = i16_to_mix_bytes(&[100, -200], pcm16);
        assert_eq!(bytes, vec![0x64, 0x00, 0x38, 0xFF]);
        let mut back = [0i16; 2];
        mix_bytes_to_i16(&bytes, pcm16, &mut back);
        assert_eq!(back, [100, -200]);

        let pcm32 = WavFormatInfo {
            channels: 1,
            sample_rate: 48_000,
            block_align: 4,
            bits_per_sample: 32,
            kind: PcmSampleKind::I32,
        };
        let bytes = i16_to_mix_bytes(&[1234], pcm32);
        let value = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        assert_eq!(value, 1234 << 16);
        let mut back = [0i16; 1];
        mix_bytes_to_i16(&bytes, pcm32, &mut back);
        assert_eq!(back[0], 1234);
    }

    #[test]
    fn parses_endpoint_metadata_helpers() {
        let uid = "{0.0.1.00000000}.{146a655c-7333-4d17-b937-26d476dc4975}";
        assert_eq!(
            endpoint_guid_from_uid(uid).as_deref(),
            Some("{146a655c-7333-4d17-b937-26d476dc4975}")
        );
        assert_eq!(endpoint_guid_from_uid("no-guid"), None);
        assert_eq!(
            parse_usb_vid_pid_from_text(r"{1}.USB\VID_345F&PID_2132&MI_02\8&2386F4FB&0&0002"),
            Some((0x345F, 0x2132))
        );
        assert_eq!(parse_usb_vid_pid_from_text("BTHENUM"), None);
        assert_eq!(
            compose_endpoint_name(None, Some("数字音频接口"), Some("OpenterfaceA")),
            "数字音频接口 (OpenterfaceA)"
        );
        assert_eq!(
            compose_endpoint_name(Some("Friendly"), Some("Desc"), Some("Iface")),
            "Friendly"
        );
        assert_eq!(
            compose_endpoint_name(None, Some("Same"), Some("same")),
            "Same"
        );
        assert_eq!(classify_transport(Some("USB"), None), "usb");
        assert_eq!(classify_transport(Some("INTELAUDIO"), None), "hdaudio");
        assert_eq!(classify_transport(Some("BTHENUM"), None), "bluetooth");
        assert_eq!(classify_transport(Some("ROOT"), None), "virtual");
        assert_eq!(classify_transport(None, None), "other");
    }

    #[test]
    fn parses_extensible_pcm_and_rejects_bad_headers() {
        // WAVE_FORMAT_EXTENSIBLE with PCM subformat (1) at 48 kHz / 16-bit stereo.
        let mut extra = Vec::new();
        extra.extend_from_slice(&0u16.to_le_bytes());
        extra.extend_from_slice(&3u32.to_le_bytes());
        extra.extend_from_slice(&1u32.to_le_bytes()); // subformat data1 = PCM
        extra.extend_from_slice(&[0u8; 12]);
        let extensible = wave_bytes(0xFFFE, 2, 48_000, 16, 22, &extra);
        let info = parse_wave_format_bytes(&extensible).expect("extensible pcm16");
        assert_eq!(info.kind, PcmSampleKind::I16);
        assert_eq!(info.block_align, 4);

        // Extensible float32.
        extra[6..10].copy_from_slice(&3u32.to_le_bytes());
        let extensible = wave_bytes(0xFFFE, 2, 48_000, 32, 22, &extra);
        assert_eq!(
            parse_wave_format_bytes(&extensible).unwrap().kind,
            PcmSampleKind::F32
        );

        // Unsupported subformat (e.g. mu-law 7) or bad cbSize is rejected.
        extra[6..10].copy_from_slice(&7u32.to_le_bytes());
        let bad_subformat = wave_bytes(0xFFFE, 2, 48_000, 32, 22, &extra);
        assert!(parse_wave_format_bytes(&bad_subformat).is_none());
        let short_ext = wave_bytes(0xFFFE, 2, 48_000, 32, 10, &extra[..10]);
        assert!(parse_wave_format_bytes(&short_ext).is_none());
        // Mismatched block align is rejected.
        let mut bad_align = wave_bytes(1, 2, 48_000, 16, 0, &[]);
        bad_align[12..14].copy_from_slice(&2u16.to_le_bytes());
        assert!(parse_wave_format_bytes(&bad_align).is_none());
        // 24-bit PCM is currently unsupported.
        assert!(parse_wave_format_bytes(&wave_bytes(1, 2, 48_000, 24, 0, &[])).is_none());
    }

    #[test]
    fn mix_conversion_truncates_and_rounds_safely() {
        let f32_info = WavFormatInfo {
            channels: 2,
            sample_rate: 48_000,
            block_align: 8,
            bits_per_sample: 32,
            kind: PcmSampleKind::F32,
        };
        let mut raw = Vec::new();
        for value in [0.25f32, -0.25, -2.0, 2.0] {
            raw.extend_from_slice(&value.to_le_bytes());
        }
        // Output space for only one 2-channel frame: only the first frame is
        // converted and returned.
        let mut out = [0i16; 2];
        let count = mix_bytes_to_i16(&raw, f32_info, &mut out);
        assert_eq!(count, 2);
        assert_eq!(out, [8192, -8192]);
        // Full buffer clamps out-of-range values symmetrically.
        let mut full = [0i16; 4];
        let count = mix_bytes_to_i16(&raw, f32_info, &mut full);
        assert_eq!(count, 4);
        assert_eq!(full, [8192, -8192, -32767, 32767]);

        // i16 -> f32 -> i16 round trip is lossless for exact halves.
        let f32_bytes = i16_to_mix_bytes(&[16384, -16384], f32_info);
        assert_eq!(f32_bytes.len(), 8);
        let mut back = [0i16; 2];
        mix_bytes_to_i16(&f32_bytes, f32_info, &mut back);
        assert_eq!(back, [16384, -16384]);
        // Odd sample count with stereo channels only emits whole frames.
        assert_eq!(i16_to_mix_bytes(&[1, 2, 3], f32_info).len(), 8);
        // Zero output space converts nothing.
        assert_eq!(mix_bytes_to_i16(&raw, f32_info, &mut []), 0);
    }

    #[test]
    fn wasapi_open_validates_requested_format_before_touching_com() {
        let f32_format = AudioFormat::new(48_000, 2, SampleFormat::F32);
        assert!(matches!(
            WasapiSource::open("any-uid", f32_format),
            Err(AudioError::UnsupportedFormat)
        ));
        let bad_channels = AudioFormat::new(48_000, 0, SampleFormat::I16);
        assert!(matches!(
            WasapiSource::open("any-uid", bad_channels),
            Err(AudioError::UnsupportedFormat)
        ));
        let bad_rate = AudioFormat::new(0, 2, SampleFormat::I16);
        assert!(matches!(
            WasapiSink::open(None, bad_rate),
            Err(AudioError::UnsupportedFormat)
        ));
        assert!(matches!(
            WasapiSink::open(None, f32_format),
            Err(AudioError::UnsupportedFormat)
        ));
    }

    #[test]
    fn parses_usb_ids_in_mixed_case_and_rejects_malformed() {
        assert_eq!(
            parse_usb_vid_pid_from_text(r"usb\vid_345f&pid_2132\x"),
            Some((0x345F, 0x2132))
        );
        assert_eq!(parse_usb_vid_pid_from_text("VID_345&PID_2132"), None);
        assert_eq!(parse_usb_vid_pid_from_text("VID_ZZZZ&PID_2132"), None);
        assert_eq!(parse_usb_vid_pid_from_text("PID_2132 only"), None);
        assert_eq!(
            endpoint_guid_from_uid("prefix{0.0.1.00000000}.{a-b}"),
            Some("{a-b}".to_string())
        );
        assert_eq!(endpoint_guid_from_uid(""), None);
    }

    #[test]
    fn maps_wasapi_errors() {
        assert_eq!(
            map_audio_hresult(E_ACCESSDENIED.0),
            AudioError::PermissionDenied
        );
        assert_eq!(
            map_audio_hresult(AUDCLNT_E_DEVICE_INVALIDATED.0),
            AudioError::Disconnected
        );
        assert_eq!(
            map_audio_hresult(AUDCLNT_E_UNSUPPORTED_FORMAT.0),
            AudioError::UnsupportedFormat
        );
        assert_eq!(
            map_audio_hresult(AUDCLNT_E_DEVICE_IN_USE.0),
            AudioError::Busy
        );
        assert_eq!(
            map_audio_hresult(0x8007_0002u32 as i32),
            AudioError::NotFound
        );
        assert!(matches!(
            map_audio_hresult(0x8889_0001u32 as i32),
            AudioError::Backend(_)
        ));
    }
}
