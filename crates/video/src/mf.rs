//! Windows Media Foundation capture backend (`VideoSource` implementation).
//!
//! Devices and native media types are enumerated through `MFEnumDeviceSources`
//! and `IMFSourceReader`. Frames are converted to tightly packed RGBA with the
//! shared pure converters/decoder in this crate.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use ::windows::core::{GUID, HRESULT, PWSTR};
use ::windows::Win32::Foundation::{E_ACCESSDENIED, RPC_E_CHANGED_MODE};
use ::windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFMediaSource, IMFMediaType, IMFSample, IMFSourceReader,
    MFCreateAttributes, MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources,
    MFMediaType_Video, MFShutdown, MFStartup, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_E_END_OF_STREAM,
    MF_E_HW_MFT_FAILED_START_STREAMING, MF_E_INVALIDMEDIATYPE, MF_E_NOT_FOUND, MF_E_NO_MORE_TYPES,
    MF_E_SHUTDOWN, MF_E_UNSUPPORTED_BYTESTREAM_TYPE, MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED,
    MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED, MF_LOW_LATENCY, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_SUBTYPE, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_SOURCE_READERF_ERROR, MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_VERSION,
};
use ::windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
};

use crate::convert::convert_frame;
use crate::decode::decode_mjpeg;
use crate::format::{Frame, FrameFormat, PixelFormat, VideoError, VideoFormat};
use crate::mf_format::{
    normalize_formats, parse_mf_video_format, repack_bgra, repack_nv12, repack_yuy2,
};
use crate::source::VideoSource;

const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

fn log_line(message: &str) {
    if let Some(path) = log_path() {
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(file, "[mf] {message}");
        }
    }
    if std::env::var_os("OPENTERFACE_KVM_ESSENTIAL_VIDEO_TRACE").is_some() {
        eprintln!("[openterface-mf] {message}");
    }
}

fn log_slot() -> &'static Mutex<Option<PathBuf>> {
    static LOG: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
    LOG.get_or_init(|| Mutex::new(None))
}

fn log_path() -> Option<PathBuf> {
    log_slot().lock().ok().and_then(|guard| guard.clone())
}

/// Route Media Foundation session diagnostics to an append-only log file.
pub fn set_log_path(path: Option<&Path>) {
    if let Ok(mut guard) = log_slot().lock() {
        *guard = path.map(Path::to_path_buf);
    }
}

/// Map an MF/Win32 HRESULT to a [`VideoError`].
pub fn map_hresult(code: i32) -> VideoError {
    let raw = code as u32;
    if raw == E_ACCESSDENIED.0 as u32 || raw == 0x8007_0005 {
        return VideoError::PermissionDenied;
    }
    if raw == 0x8007_0002
        || raw == 0x8007_0003
        || raw == 0x8007_048F
        || raw == MF_E_NOT_FOUND.0 as u32
    {
        return VideoError::NotFound;
    }
    if raw == 0x8007_0020 {
        return VideoError::Busy;
    }
    if raw == MF_E_INVALIDMEDIATYPE.0 as u32
        || raw == MF_E_UNSUPPORTED_BYTESTREAM_TYPE.0 as u32
        || raw == MF_E_NO_MORE_TYPES.0 as u32
    {
        return VideoError::UnsupportedFormat;
    }
    if raw == MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED.0 as u32
        || raw == MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED.0 as u32
        || raw == MF_E_SHUTDOWN.0 as u32
        || raw == MF_E_END_OF_STREAM.0 as u32
        || raw == 0x8007_001F
    {
        return VideoError::Disconnected;
    }
    if raw == MF_E_HW_MFT_FAILED_START_STREAMING.0 as u32 {
        return VideoError::Busy;
    }
    VideoError::Backend(format!("0x{raw:08x}"))
}

fn map_error(error: &::windows::core::Error) -> VideoError {
    map_hresult(error.code().0)
}

struct MfGuard {
    com: bool,
    mf: bool,
}

impl MfGuard {
    fn new() -> Result<Self, VideoError> {
        let hr: HRESULT = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com = if hr.is_ok() {
            true
        } else if hr == RPC_E_CHANGED_MODE {
            false
        } else {
            return Err(map_hresult(hr.0));
        };
        match unsafe { MFStartup(MF_VERSION, 0) } {
            Ok(()) => Ok(Self { com, mf: true }),
            Err(error) => {
                if com {
                    unsafe { CoUninitialize() };
                }
                Err(map_error(&error))
            }
        }
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        if self.mf {
            unsafe {
                let _ = MFShutdown();
            }
            self.mf = false;
        }
        if self.com {
            unsafe { CoUninitialize() };
            self.com = false;
        }
    }
}

fn allocated_string(activate: &IMFActivate, key: &GUID) -> Option<String> {
    let mut ptr = PWSTR::null();
    let mut len = 0u32;
    unsafe {
        activate.GetAllocatedString(key, &mut ptr, &mut len).ok()?;
    }
    if ptr.is_null() {
        return None;
    }
    let text = if ptr.0.is_null() {
        String::new()
    } else {
        let slice = unsafe { std::slice::from_raw_parts(ptr.0, len as usize) };
        let mut units = slice.to_vec();
        if let Some(nul) = units.iter().position(|&unit| unit == 0) {
            units.truncate(nul);
        }
        String::from_utf16_lossy(&units)
    };
    unsafe { CoTaskMemFree(Some(ptr.0 as *const core::ffi::c_void)) };
    Some(text)
}

struct DeviceEntry {
    activate: IMFActivate,
    unique_id: String,
    name: String,
}

/// Enumerate MF video capture activations (requires an initialized COM/MF
/// guard on the calling thread).
fn enumerate_activates() -> Result<Vec<DeviceEntry>, VideoError> {
    let mut attributes: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut attributes, 1) }.map_err(|error| map_error(&error))?;
    let attributes = attributes
        .ok_or_else(|| VideoError::Backend("MFCreateAttributes returned null".to_string()))?;
    unsafe {
        attributes.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )
    }
    .map_err(|error| map_error(&error))?;

    let mut array: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0u32;
    unsafe { MFEnumDeviceSources(&attributes, &mut array, &mut count) }
        .map_err(|error| map_error(&error))?;
    let mut entries = Vec::new();
    if !array.is_null() {
        for index in 0..count as usize {
            let activate: Option<IMFActivate> = unsafe { ptr::read(array.add(index)) };
            if let Some(activate) = activate {
                let unique_id = allocated_string(
                    &activate,
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                )
                .unwrap_or_default();
                let name = allocated_string(&activate, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
                    .unwrap_or_default();
                entries.push(DeviceEntry {
                    activate,
                    unique_id,
                    name,
                });
            }
        }
        unsafe { CoTaskMemFree(Some(array as *const core::ffi::c_void)) };
    }
    entries.sort_by(|a, b| a.unique_id.cmp(&b.unique_id));
    Ok(entries)
}

/// Device descriptor discovered through Media Foundation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MfDeviceInfo {
    pub unique_id: String,
    pub name: String,
}

/// Enumerate MF video capture devices.
pub fn list_mf_devices() -> Vec<MfDeviceInfo> {
    let guard = match MfGuard::new() {
        Ok(guard) => guard,
        Err(error) => {
            log_line(&format!("list_mf_devices init failed: {error}"));
            return Vec::new();
        }
    };
    let entries = match enumerate_activates() {
        Ok(entries) => entries,
        Err(error) => {
            log_line(&format!("list_mf_devices enumerate failed: {error}"));
            drop(guard);
            return Vec::new();
        }
    };
    let devices: Vec<MfDeviceInfo> = entries
        .into_iter()
        .map(|entry| MfDeviceInfo {
            unique_id: entry.unique_id,
            name: entry.name,
        })
        .collect();
    drop(guard);
    devices
}

fn media_type_format(media_type: &IMFMediaType) -> Option<(VideoFormat, u32)> {
    let major = unsafe { media_type.GetMajorType() }.ok()?;
    let subtype = unsafe { media_type.GetGUID(&MF_MT_SUBTYPE) }.ok()?;
    let frame_size = unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE) }.ok()?;
    let frame_rate = unsafe { media_type.GetUINT64(&MF_MT_FRAME_RATE) }.ok()?;
    let interlace = unsafe { media_type.GetUINT32(&MF_MT_INTERLACE_MODE) }.unwrap_or(0);
    let major_is_video = major == MFMediaType_Video;
    let format = parse_mf_video_format(
        major_is_video,
        subtype.data1,
        frame_size,
        frame_rate,
        interlace,
    )?;
    Some((format, subtype.data1))
}

fn find_entry<'a>(entries: &'a [DeviceEntry], unique_id: &str) -> Option<&'a DeviceEntry> {
    entries
        .iter()
        .find(|entry| entry.unique_id == unique_id)
        .or_else(|| {
            entries
                .iter()
                .find(|entry| entry.unique_id.eq_ignore_ascii_case(unique_id))
        })
}

fn open_reader(unique_id: &str) -> Result<(IMFSourceReader, MfGuard), VideoError> {
    let guard = MfGuard::new()?;
    let entries = enumerate_activates()?;
    let entry = find_entry(&entries, unique_id).ok_or(VideoError::NotFound)?;
    let source: IMFMediaSource =
        unsafe { entry.activate.ActivateObject() }.map_err(|error| map_error(&error))?;
    let mut reader_attributes: Option<IMFAttributes> = None;
    if unsafe { MFCreateAttributes(&mut reader_attributes, 1) }.is_ok() {
        if let Some(attributes) = reader_attributes.as_ref() {
            let _ = unsafe { attributes.SetUINT32(&MF_LOW_LATENCY, 1) };
        }
    }
    let reader = match reader_attributes.as_ref() {
        Some(attributes) => unsafe { MFCreateSourceReaderFromMediaSource(&source, attributes) },
        None => unsafe { MFCreateSourceReaderFromMediaSource(&source, None) },
    }
    .map_err(|error| map_error(&error))?;
    log_line(&format!("opened reader for {unique_id} (low latency)"));
    Ok((reader, guard))
}

/// Enumerate the native video formats advertised by `unique_id`.
pub fn list_formats(unique_id: &str) -> Result<Vec<VideoFormat>, VideoError> {
    let (reader, guard) = open_reader(unique_id)?;
    let mut formats = Vec::new();
    let mut index = 0u32;
    loop {
        match unsafe { reader.GetNativeMediaType(STREAM, index) } {
            Ok(media_type) => {
                if let Some((format, _subtype)) = media_type_format(&media_type) {
                    formats.push(format);
                }
            }
            Err(_) => break,
        }
        index += 1;
        if index > 512 {
            break;
        }
    }
    let formats = normalize_formats(formats);
    log_line(&format!(
        "list_formats {} -> {} formats",
        unique_id,
        formats.len()
    ));
    drop(reader);
    drop(guard);
    Ok(formats)
}

/// Media Foundation capture source backed by `IMFSourceReader`.
pub struct MfVideoSource {
    unique_id: String,
    formats: Vec<VideoFormat>,
    active_format: Option<VideoFormat>,
    reader: Option<IMFSourceReader>,
    media_type: Option<IMFMediaType>,
    stride: Option<i32>,
    guard: Option<MfGuard>,
    sequence: u64,
}

// COM objects are created, used and released on the capture worker thread;
// the boxed source is only moved between threads while no reader is open.
unsafe impl Send for MfVideoSource {}

impl MfVideoSource {
    /// Open a device by MF symbolic link and enumerate its native formats.
    pub fn open(unique_id: &str) -> Result<Self, VideoError> {
        let formats = list_formats(unique_id)?;
        Ok(Self {
            unique_id: unique_id.to_string(),
            formats,
            active_format: None,
            reader: None,
            media_type: None,
            stride: None,
            guard: None,
            sequence: 0,
        })
    }

    pub fn unique_id(&self) -> &str {
        &self.unique_id
    }

    fn next_sequence(&mut self) -> u64 {
        let sequence = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        sequence
    }

    fn convert_buffer(
        &mut self,
        bytes: &[u8],
        format: VideoFormat,
        stride: Option<i32>,
    ) -> Result<Frame, VideoError> {
        let width = format.width;
        let height = format.height;
        let pixel_format = format.pixel_format;
        let (rgba, out_width, out_height) = match pixel_format {
            PixelFormat::Mjpeg => {
                let image = decode_mjpeg(bytes, FrameFormat::Rgba8)?;
                (image.data, image.width, image.height)
            }
            PixelFormat::Yuy2 => {
                let stride = stride.unwrap_or((width * 2) as i32);
                let packed = repack_yuy2(bytes, width, height, stride)?;
                let rgba = convert_frame(
                    PixelFormat::Yuy2,
                    &packed,
                    width,
                    height,
                    FrameFormat::Rgba8,
                )?;
                (rgba, width, height)
            }
            PixelFormat::Nv12 => {
                let stride = stride.unwrap_or(width as i32);
                let packed = repack_nv12(bytes, width, height, stride)?;
                let rgba = convert_frame(
                    PixelFormat::Nv12,
                    &packed,
                    width,
                    height,
                    FrameFormat::Rgba8,
                )?;
                (rgba, width, height)
            }
            PixelFormat::Bgra => {
                let stride = stride.unwrap_or((width * 4) as i32);
                let packed = repack_bgra(bytes, width, height, stride)?;
                let rgba = convert_frame(
                    PixelFormat::Bgra,
                    &packed,
                    width,
                    height,
                    FrameFormat::Rgba8,
                )?;
                (rgba, width, height)
            }
        };
        let sequence = self.next_sequence();
        Ok(Frame::new(
            sequence,
            out_width,
            out_height,
            FrameFormat::Rgba8,
            rgba,
        ))
    }

    fn read_sample(
        &mut self,
        sample: &IMFSample,
        format: VideoFormat,
    ) -> Result<Frame, VideoError> {
        let buffer =
            unsafe { sample.ConvertToContiguousBuffer() }.map_err(|error| map_error(&error))?;
        let mut data_ptr: *mut u8 = ptr::null_mut();
        let mut length = 0u32;
        unsafe { buffer.Lock(&mut data_ptr, None, Some(&mut length)) }
            .map_err(|error| map_error(&error))?;
        if data_ptr.is_null() || length == 0 {
            let _ = unsafe { buffer.Unlock() };
            return Err(VideoError::InvalidFrame(
                "Media Foundation returned an empty sample".to_string(),
            ));
        }
        let bytes = unsafe { std::slice::from_raw_parts(data_ptr, length as usize) }.to_vec();
        let _ = unsafe { buffer.Unlock() };
        self.convert_buffer(&bytes, format, self.stride)
    }
}

impl VideoSource for MfVideoSource {
    fn formats(&self) -> &[VideoFormat] {
        &self.formats
    }

    fn start(&mut self, format: VideoFormat) -> Result<(), VideoError> {
        if !self.formats.contains(&format) {
            return Err(VideoError::UnsupportedFormat);
        }
        self.stop();
        let (reader, guard) = open_reader(&self.unique_id)?;
        let _ = unsafe { reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false) };
        unsafe { reader.SetStreamSelection(STREAM, true) }.map_err(|error| map_error(&error))?;
        let mut chosen: Option<IMFMediaType> = None;
        let mut index = 0u32;
        loop {
            match unsafe { reader.GetNativeMediaType(STREAM, index) } {
                Ok(media_type) => {
                    if let Some((parsed, _)) = media_type_format(&media_type) {
                        if parsed == format {
                            chosen = Some(media_type);
                            break;
                        }
                    }
                }
                Err(_) => break,
            }
            index += 1;
            if index > 512 {
                break;
            }
        }
        let media_type = chosen.ok_or(VideoError::UnsupportedFormat)?;
        unsafe { reader.SetCurrentMediaType(STREAM, None, &media_type) }
            .map_err(|error| map_error(&error))?;
        let current =
            unsafe { reader.GetCurrentMediaType(STREAM) }.unwrap_or_else(|_| media_type.clone());
        let stride = unsafe { current.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
            .ok()
            .map(|value| value as i32);
        log_line(&format!(
            "start {} format={} stride={stride:?}",
            self.unique_id, format
        ));
        self.reader = Some(reader);
        self.media_type = Some(current);
        self.stride = stride;
        self.guard = Some(guard);
        self.active_format = Some(format);
        Ok(())
    }

    fn stop(&mut self) {
        self.active_format = None;
        if let Some(reader) = self.reader.take() {
            let _ = unsafe { reader.Flush(STREAM) };
            drop(reader);
            log_line(&format!("stopped reader for {}", self.unique_id));
        }
        self.media_type = None;
        self.stride = None;
        if let Some(guard) = self.guard.take() {
            drop(guard);
        }
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Frame, VideoError> {
        let format = self.active_format.ok_or(VideoError::NotStarted)?;
        let Some(reader) = self.reader.clone() else {
            return Err(VideoError::NotStarted);
        };
        if timeout.is_zero() {
            let mut actual = 0u32;
            let mut flags = 0u32;
            let mut timestamp = 0i64;
            let mut sample: Option<IMFSample> = None;
            unsafe {
                reader.ReadSample(
                    STREAM,
                    0,
                    Some(&mut actual),
                    Some(&mut flags),
                    Some(&mut timestamp),
                    Some(&mut sample),
                )
            }
            .map_err(|error| map_error(&error))?;
            if let Some(sample) = sample {
                return self.read_sample(&sample, format);
            }
            if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                return Err(VideoError::Disconnected);
            }
            return Err(VideoError::Timeout);
        }
        let deadline = Instant::now() + timeout;
        loop {
            let mut actual = 0u32;
            let mut flags = 0u32;
            let mut timestamp = 0i64;
            let mut sample: Option<IMFSample> = None;
            unsafe {
                reader.ReadSample(
                    STREAM,
                    0,
                    Some(&mut actual),
                    Some(&mut flags),
                    Some(&mut timestamp),
                    Some(&mut sample),
                )
            }
            .map_err(|error| map_error(&error))?;
            if let Some(sample) = sample {
                return self.read_sample(&sample, format);
            }
            if flags & (MF_SOURCE_READERF_ERROR.0 as u32) != 0 {
                return Err(VideoError::Backend(
                    "Media Foundation source reader reported an error flag".to_string(),
                ));
            }
            if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                return Err(VideoError::Disconnected);
            }
            if Instant::now() >= deadline {
                return Err(VideoError::Timeout);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn is_running(&self) -> bool {
        self.reader.is_some() && self.active_format.is_some()
    }
}

impl Drop for MfVideoSource {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_mf_hresults_to_video_errors() {
        assert_eq!(
            map_hresult(0x8007_0005u32 as i32),
            VideoError::PermissionDenied
        );
        assert_eq!(map_hresult(0x8007_0002u32 as i32), VideoError::NotFound);
        assert_eq!(map_hresult(MF_E_NOT_FOUND.0), VideoError::NotFound);
        assert_eq!(map_hresult(0x8007_0020u32 as i32), VideoError::Busy);
        assert_eq!(
            map_hresult(MF_E_INVALIDMEDIATYPE.0),
            VideoError::UnsupportedFormat
        );
        assert_eq!(
            map_hresult(MF_E_UNSUPPORTED_BYTESTREAM_TYPE.0),
            VideoError::UnsupportedFormat
        );
        assert_eq!(
            map_hresult(MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED.0),
            VideoError::Disconnected
        );
        assert_eq!(
            map_hresult(MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED.0),
            VideoError::Disconnected
        );
        assert_eq!(map_hresult(MF_E_SHUTDOWN.0), VideoError::Disconnected);
        assert_eq!(map_hresult(MF_E_END_OF_STREAM.0), VideoError::Disconnected);
        assert_eq!(
            map_hresult(MF_E_HW_MFT_FAILED_START_STREAMING.0),
            VideoError::Busy
        );
        match map_hresult(0x8888_1234u32 as i32) {
            VideoError::Backend(message) => assert!(message.contains("88881234")),
            other => panic!("unexpected mapping: {other:?}"),
        }
    }
}
