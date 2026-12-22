//! Linux V4L2 capture backend (`VideoSource` implementation).
//!
//! Devices and formats are enumerated through the V4L2 ioctl API
//! (`VIDIOC_ENUM_FMT` / `VIDIOC_ENUM_FRAMESIZES` / `VIDIOC_ENUM_FRAMEINTERVALS`).
//! Streaming uses the single-planar `VIDEO_CAPTURE` MMAP interface with four
//! buffers. Frames are converted to tightly packed RGBA with the shared pure
//! converters/decoder in this crate.

use std::ffi::CString;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::convert::convert_frame;
use crate::decode::decode_mjpeg;
use crate::format::{Frame, FrameFormat, PixelFormat, VideoError, VideoFormat};
use crate::mf_format::{repack_bgra, repack_nv12, repack_yuy2};
use crate::source::VideoSource;

// ---------------------------------------------------------------------------
// V4L2 constants
// ---------------------------------------------------------------------------

const fn fourcc(code: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*code)
}

pub const FOURCC_MJPG: u32 = fourcc(b"MJPG");
pub const FOURCC_JPEG: u32 = fourcc(b"JPEG");
pub const FOURCC_YUYV: u32 = fourcc(b"YUYV");
pub const FOURCC_NV12: u32 = fourcc(b"NV12");
/// `V4L2_PIX_FMT_BGR32` (`BGR-8-8-8-8`); bytes are treated as `B,G,R,A`.
pub const FOURCC_BGR4: u32 = fourcc(b"BGR4");

const BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
const MEMORY_MMAP: u32 = 1;
const FIELD_NONE: u32 = 1;
const FRMSIZE_TYPE_DISCRETE: u32 = 1;
const FRMIVAL_TYPE_DISCRETE: u32 = 1;
const V4L2_CAP_VIDEO_CAPTURE: u32 = 0x0000_0001;
const V4L2_CAP_DEVICE_CAPS: u32 = 0x8000_0000;

const CAPTURE_BUFFERS: u32 = 4;

const fn linux_ioc(dir: u64, kind: u8, nr: u8, size: usize) -> u64 {
    (dir << 30) | ((kind as u64) << 8) | (nr as u64) | ((size as u64) << 16)
}

const VIDIOC_QUERYCAP: u64 = linux_ioc(2, b'V', 0, 104);
const VIDIOC_ENUM_FMT: u64 = linux_ioc(3, b'V', 2, 64);
const VIDIOC_G_FMT: u64 = linux_ioc(3, b'V', 4, 208);
const VIDIOC_S_FMT: u64 = linux_ioc(3, b'V', 5, 208);
const VIDIOC_REQBUFS: u64 = linux_ioc(3, b'V', 8, 20);
const VIDIOC_QUERYBUF: u64 = linux_ioc(3, b'V', 9, 88);
const VIDIOC_QBUF: u64 = linux_ioc(3, b'V', 15, 88);
const VIDIOC_DQBUF: u64 = linux_ioc(3, b'V', 17, 88);
const VIDIOC_STREAMON: u64 = linux_ioc(1, b'V', 18, 4);
const VIDIOC_STREAMOFF: u64 = linux_ioc(1, b'V', 19, 4);
const VIDIOC_S_PARM: u64 = linux_ioc(3, b'V', 22, 204);
const VIDIOC_ENUM_FRAMESIZES: u64 = linux_ioc(3, b'V', 74, 44);
const VIDIOC_ENUM_FRAMEINTERVALS: u64 = linux_ioc(3, b'V', 75, 52);

// ---------------------------------------------------------------------------
// V4L2 wire structs (x86_64/arm64 layout, matching linux/videodev2.h)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2Capability {
    driver: [u8; 16],
    card: [u8; 32],
    bus_info: [u8; 32],
    version: u32,
    capabilities: u32,
    device_caps: u32,
    reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2FmtDesc {
    index: u32,
    type_: u32,
    flags: u32,
    description: [u8; 32],
    pixelformat: u32,
    mbus_code: u32,
    reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2FrmSizeEnum {
    index: u32,
    pixel_format: u32,
    type_: u32,
    /// Union of `discrete { width, height }` / `stepwise { 6 x u32 }`.
    size: [u32; 6],
    reserved: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2FrmIvalEnum {
    index: u32,
    pixel_format: u32,
    width: u32,
    height: u32,
    type_: u32,
    /// Union of `discrete v4l2_fract` / `stepwise { 3 x v4l2_fract }`.
    interval: [u32; 6],
    reserved: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2PixFormat {
    width: u32,
    height: u32,
    pixelformat: u32,
    field: u32,
    bytesperline: u32,
    sizeimage: u32,
    colorspace: u32,
    priv_: u32,
    flags: u32,
    ycbcr_enc: u32,
    quantization: u32,
    xfer_func: u32,
}

impl V4l2PixFormat {
    fn zeroed() -> Self {
        Self {
            width: 0,
            height: 0,
            pixelformat: 0,
            field: 0,
            bytesperline: 0,
            sizeimage: 0,
            colorspace: 0,
            priv_: 0,
            flags: 0,
            ycbcr_enc: 0,
            quantization: 0,
            xfer_func: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2Format {
    type_: u32,
    _pad: u32,
    pix: V4l2PixFormat,
    _raw: [u8; 152],
}

impl V4l2Format {
    fn zeroed() -> Self {
        Self {
            type_: 0,
            _pad: 0,
            pix: V4l2PixFormat::zeroed(),
            _raw: [0u8; 152],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2RequestBuffers {
    count: u32,
    type_: u32,
    memory: u32,
    capabilities: u32,
    flags: u8,
    reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2Timecode {
    type_: u32,
    flags: u32,
    frames: u8,
    seconds: u8,
    minutes: u8,
    hours: u8,
    userbits: [u8; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2Buffer {
    index: u32,
    type_: u32,
    bytesused: u32,
    flags: u32,
    field: u32,
    timestamp: libc::timeval,
    timecode: V4l2Timecode,
    sequence: u32,
    memory: u32,
    /// `m.offset` (hardware pointer / union member; zero for queueing).
    m_offset: usize,
    length: u32,
    reserved2: u32,
    request_fd: i32,
}

impl V4l2Buffer {
    fn zeroed() -> Self {
        Self {
            index: 0,
            type_: 0,
            bytesused: 0,
            flags: 0,
            field: 0,
            timestamp: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            timecode: V4l2Timecode {
                type_: 0,
                flags: 0,
                frames: 0,
                seconds: 0,
                minutes: 0,
                hours: 0,
                userbits: [0u8; 4],
            },
            sequence: 0,
            memory: 0,
            m_offset: 0,
            length: 0,
            reserved2: 0,
            request_fd: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2StreamParm {
    type_: u32,
    /// Union; `v4l2_captureparm` starts at offset 0 here and its
    /// `timeperframe` fraction (numerator/denominator) sits at bytes 8..16.
    raw: [u8; 200],
}

fn put_u32(raw: &mut [u8], offset: usize, value: u32) {
    raw[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
}

// ---------------------------------------------------------------------------
// Diagnostics log
// ---------------------------------------------------------------------------

fn log_line(message: &str) {
    if let Some(path) = log_path() {
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(file, "[v4l2] {message}");
        }
    }
    if std::env::var_os("OPENTERFACE_KVM_ESSENTIAL_VIDEO_TRACE").is_some() {
        eprintln!("[openterface-v4l2] {message}");
    }
}

fn log_slot() -> &'static Mutex<Option<PathBuf>> {
    static LOG: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
    LOG.get_or_init(|| Mutex::new(None))
}

fn log_path() -> Option<PathBuf> {
    log_slot().lock().ok().and_then(|guard| guard.clone())
}

/// Route V4L2 session diagnostics to an append-only log file.
pub fn set_log_path(path: Option<&Path>) {
    if let Ok(mut guard) = log_slot().lock() {
        *guard = path.map(Path::to_path_buf);
    }
}

// ---------------------------------------------------------------------------
// Pure mapping / parsing helpers
// ---------------------------------------------------------------------------

/// Map a V4L2 pixel format fourcc to a capture [`PixelFormat`].
pub fn pixel_format_for_fourcc(code: u32) -> Option<PixelFormat> {
    match code {
        FOURCC_MJPG | FOURCC_JPEG => Some(PixelFormat::Mjpeg),
        FOURCC_YUYV => Some(PixelFormat::Yuy2),
        FOURCC_NV12 => Some(PixelFormat::Nv12),
        FOURCC_BGR4 => Some(PixelFormat::Bgra),
        _ => None,
    }
}

/// Map a [`PixelFormat`] back to the preferred V4L2 fourcc used when setting
/// a format (devices that only expose `JPEG` use the enumerated fourcc).
pub fn fourcc_for_pixel_format(format: PixelFormat) -> u32 {
    match format {
        PixelFormat::Mjpeg => FOURCC_MJPG,
        PixelFormat::Yuy2 => FOURCC_YUYV,
        PixelFormat::Nv12 => FOURCC_NV12,
        PixelFormat::Bgra => FOURCC_BGR4,
    }
}

/// Convert a V4L2 frame interval (`numerator / denominator` seconds per frame)
/// into thousands of frames per second (rounded to nearest).
pub fn fps_milli_from_interval(numerator: u32, denominator: u32) -> Option<u32> {
    if numerator == 0 || denominator == 0 {
        return None;
    }
    let num = u64::from(numerator);
    let den = u64::from(denominator);
    let scaled = den.checked_mul(1000)?.checked_add(num / 2)?;
    let fps = scaled / num;
    if fps == 0 || fps > u64::from(u32::MAX) {
        None
    } else {
        Some(fps as u32)
    }
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn map_errno(code: i32) -> VideoError {
    match code {
        libc::ENOENT | libc::ENODEV | libc::ENXIO => VideoError::NotFound,
        libc::EACCES | libc::EPERM => VideoError::PermissionDenied,
        libc::EBUSY => VideoError::Busy,
        libc::EINVAL | libc::ENOTTY | libc::EOPNOTSUPP => VideoError::UnsupportedFormat,
        libc::EPIPE | libc::ESHUTDOWN => VideoError::Disconnected,
        libc::ETIMEDOUT => VideoError::Timeout,
        other => VideoError::Backend(format!(
            "errno {other} ({})",
            std::io::Error::from_raw_os_error(other)
        )),
    }
}

fn map_stream_errno(code: i32) -> VideoError {
    match code {
        // A USB unplug surfaces as ENODEV; some UVC drivers report EIO when
        // the stream is torn down mid-transfer.
        libc::ENODEV | libc::ENXIO | libc::EIO | libc::EPIPE | libc::ESHUTDOWN => {
            VideoError::Disconnected
        }
        other => map_errno(other),
    }
}

fn v4l2_ioctl<T>(fd: RawFd, request: u64, arg: &mut T) -> i32 {
    unsafe { libc::ioctl(fd, request as _, arg as *mut T) }
}

struct FdGuard(RawFd);

impl Drop for FdGuard {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.0);
        }
    }
}

fn open_device(path: &str) -> Result<RawFd, VideoError> {
    let c_path = CString::new(path).map_err(|_| VideoError::NotFound)?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(map_errno(errno()))
    } else {
        Ok(fd)
    }
}

fn c_string(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

struct DeviceCapability {
    driver: String,
    card: String,
    capabilities: u32,
}

fn query_capability(fd: RawFd) -> Result<DeviceCapability, VideoError> {
    let mut cap = V4l2Capability {
        driver: [0u8; 16],
        card: [0u8; 32],
        bus_info: [0u8; 32],
        version: 0,
        capabilities: 0,
        device_caps: 0,
        reserved: [0u32; 3],
    };
    if v4l2_ioctl(fd, VIDIOC_QUERYCAP, &mut cap) != 0 {
        let code = errno();
        if code == libc::ENOTTY || code == libc::EINVAL {
            return Err(VideoError::UnsupportedFormat);
        }
        return Err(map_errno(code));
    }
    let capabilities = if cap.capabilities & V4L2_CAP_DEVICE_CAPS != 0 {
        cap.device_caps
    } else {
        cap.capabilities
    };
    if capabilities & V4L2_CAP_VIDEO_CAPTURE == 0 {
        return Err(VideoError::UnsupportedFormat);
    }
    Ok(DeviceCapability {
        driver: c_string(&cap.driver),
        card: c_string(&cap.card),
        capabilities,
    })
}

// ---------------------------------------------------------------------------
// Device / format enumeration
// ---------------------------------------------------------------------------

/// Device descriptor discovered through V4L2 sysfs nodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V4l2DeviceInfo {
    pub unique_id: String,
    pub name: String,
}

/// Enumerate V4L2 capture nodes (`/sys/class/video4linux/video*`).
///
/// Only `index == 0` nodes are video capture devices; `index == 1` nodes are
/// UVC metadata devices. `unique_id` is the `/dev/videoN` device path, matching
/// `openterface_kvm_essential_platform::enumerate_cameras`.
pub fn list_v4l2_devices() -> Vec<V4l2DeviceInfo> {
    let mut devices = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/video4linux") else {
        return devices;
    };
    for entry in entries.flatten() {
        let node = entry.file_name().to_string_lossy().into_owned();
        if !node.starts_with("video") {
            continue;
        }
        let dir = entry.path();
        let index = std::fs::read_to_string(dir.join("index"))
            .map(|text| text.trim().to_string())
            .unwrap_or_else(|_| "0".to_string());
        if index != "0" {
            continue;
        }
        let name = std::fs::read_to_string(dir.join("name"))
            .map(|text| text.trim().to_string())
            .unwrap_or_default();
        devices.push(V4l2DeviceInfo {
            unique_id: format!("/dev/{node}"),
            name,
        });
    }
    devices.sort_by(|a, b| a.unique_id.cmp(&b.unique_id));
    devices
}

fn current_pix_format(fd: RawFd) -> Option<V4l2PixFormat> {
    let mut fmt = V4l2Format::zeroed();
    fmt.type_ = BUF_TYPE_VIDEO_CAPTURE;
    if v4l2_ioctl(fd, VIDIOC_G_FMT, &mut fmt) != 0 {
        return None;
    }
    Some(fmt.pix)
}

/// Enumerate `(VideoFormat, fourcc)` pairs advertised by an open device.
fn enumerate_native_formats(fd: RawFd) -> Result<Vec<(VideoFormat, u32)>, VideoError> {
    let mut result: Vec<(VideoFormat, u32)> = Vec::new();
    for fmt_index in 0..128u32 {
        let mut desc = V4l2FmtDesc {
            index: fmt_index,
            type_: BUF_TYPE_VIDEO_CAPTURE,
            flags: 0,
            description: [0u8; 32],
            pixelformat: 0,
            mbus_code: 0,
            reserved: [0u32; 3],
        };
        if v4l2_ioctl(fd, VIDIOC_ENUM_FMT, &mut desc) != 0 {
            let code = errno();
            if code == libc::EINVAL || code == libc::ENOTTY {
                break;
            }
            return Err(map_errno(code));
        }
        let fourcc = desc.pixelformat;
        let Some(pixel_format) = pixel_format_for_fourcc(fourcc) else {
            log_line(&format!(
                "skipping unsupported fourcc 0x{fourcc:08x} ({})",
                String::from_utf8_lossy(&desc.description)
                    .trim_end_matches('\0')
                    .to_string()
            ));
            continue;
        };

        let mut sizes: Vec<(u32, u32)> = Vec::new();
        for size_index in 0..256u32 {
            let mut size = V4l2FrmSizeEnum {
                index: size_index,
                pixel_format: fourcc,
                type_: 0,
                size: [0u32; 6],
                reserved: [0u32; 2],
            };
            if v4l2_ioctl(fd, VIDIOC_ENUM_FRAMESIZES, &mut size) != 0 {
                break;
            }
            if size.type_ != FRMSIZE_TYPE_DISCRETE {
                break;
            }
            let (width, height) = (size.size[0], size.size[1]);
            if width == 0 || height == 0 {
                break;
            }
            sizes.push((width, height));
        }
        if sizes.is_empty() {
            // Drivers that cannot enumerate discrete sizes still report their
            // current capture geometry through VIDIOC_G_FMT.
            if let Some(pix) = current_pix_format(fd) {
                if pix.width > 0
                    && pix.height > 0
                    && pixel_format_for_fourcc(pix.pixelformat) == Some(pixel_format)
                {
                    sizes.push((pix.width, pix.height));
                }
            }
        }

        for (width, height) in sizes {
            let before = result.len();
            for ival_index in 0..256u32 {
                let mut ival = V4l2FrmIvalEnum {
                    index: ival_index,
                    pixel_format: fourcc,
                    width,
                    height,
                    type_: 0,
                    interval: [0u32; 6],
                    reserved: [0u32; 2],
                };
                if v4l2_ioctl(fd, VIDIOC_ENUM_FRAMEINTERVALS, &mut ival) != 0 {
                    break;
                }
                if ival.type_ != FRMIVAL_TYPE_DISCRETE {
                    break;
                }
                let Some(fps_milli) = fps_milli_from_interval(ival.interval[0], ival.interval[1])
                else {
                    continue;
                };
                let format = VideoFormat::new(width, height, fps_milli, pixel_format);
                if !result.iter().any(|(existing, _)| *existing == format) {
                    result.push((format, fourcc));
                }
            }
            if result.len() == before {
                // No interval enumeration: keep the geometry with a nominal
                // 30 fps entry so selection can still pick it.
                let format = VideoFormat::new(width, height, 30_000, pixel_format);
                if !result.iter().any(|(existing, _)| *existing == format) {
                    result.push((format, fourcc));
                }
            }
        }
    }

    result.sort_by(|(a, _), (b, _)| {
        b.width
            .cmp(&a.width)
            .then_with(|| b.height.cmp(&a.height))
            .then_with(|| a.pixel_format.label().cmp(b.pixel_format.label()))
            .then_with(|| b.fps_milli.cmp(&a.fps_milli))
    });
    result.dedup_by(|a, b| a.0 == b.0);
    Ok(result)
}

/// Enumerate the native video formats advertised by `unique_id`.
pub fn list_formats(unique_id: &str) -> Result<Vec<VideoFormat>, VideoError> {
    let fd = open_device(unique_id)?;
    let guard = FdGuard(fd);
    let capability = query_capability(guard.0)?;
    let native = enumerate_native_formats(guard.0)?;
    log_line(&format!(
        "opened {unique_id}: driver={} card={} caps=0x{:08x}",
        capability.driver, capability.card, capability.capabilities
    ));
    let formats: Vec<VideoFormat> = native.into_iter().map(|(format, _)| format).collect();
    log_line(&format!(
        "list_formats {unique_id} -> {} formats",
        formats.len()
    ));
    Ok(formats)
}

// ---------------------------------------------------------------------------
// Capture source
// ---------------------------------------------------------------------------

struct MappedBuffer {
    ptr: *mut u8,
    len: usize,
}

/// V4L2 capture source backed by MMAP streaming buffers.
pub struct V4l2VideoSource {
    unique_id: String,
    native: Vec<(VideoFormat, u32)>,
    formats: Vec<VideoFormat>,
    active_format: Option<VideoFormat>,
    fd: Option<RawFd>,
    buffers: Vec<MappedBuffer>,
    buffers_requested: bool,
    streaming: bool,
    bytes_per_line: u32,
    sequence: u64,
}

// The mmap pointers are only touched by the capture worker thread; the boxed
// source is moved between threads only while no stream is open.
unsafe impl Send for V4l2VideoSource {}

impl V4l2VideoSource {
    /// Open a device path such as `/dev/video0` and enumerate its formats.
    pub fn open(unique_id: &str) -> Result<Self, VideoError> {
        let fd = open_device(unique_id)?;
        let guard = FdGuard(fd);
        let capability = query_capability(guard.0)?;
        let native = enumerate_native_formats(guard.0)?;
        log_line(&format!(
            "open {unique_id}: driver={} card={} -> {} formats",
            capability.driver,
            capability.card,
            native.len()
        ));
        let formats: Vec<VideoFormat> = native.iter().map(|(format, _)| *format).collect();
        Ok(Self {
            unique_id: unique_id.to_string(),
            native,
            formats,
            active_format: None,
            fd: None,
            buffers: Vec::new(),
            buffers_requested: false,
            streaming: false,
            bytes_per_line: 0,
            sequence: 0,
        })
    }

    pub fn unique_id(&self) -> &str {
        &self.unique_id
    }

    fn open_stream(&mut self, format: VideoFormat, fourcc: u32) -> Result<(), VideoError> {
        let fd = open_device(&self.unique_id)?;
        self.fd = Some(fd);

        let mut sfmt = V4l2Format::zeroed();
        sfmt.type_ = BUF_TYPE_VIDEO_CAPTURE;
        sfmt.pix.width = format.width;
        sfmt.pix.height = format.height;
        sfmt.pix.pixelformat = fourcc;
        sfmt.pix.field = FIELD_NONE;
        if v4l2_ioctl(fd, VIDIOC_S_FMT, &mut sfmt) != 0 {
            return Err(map_errno(errno()));
        }
        let actual_pixel_format = pixel_format_for_fourcc(sfmt.pix.pixelformat);
        if actual_pixel_format != Some(format.pixel_format)
            || sfmt.pix.width != format.width
            || sfmt.pix.height != format.height
        {
            log_line(&format!(
                "driver adjusted format to {}x{} fourcc=0x{:08x} (requested {})",
                sfmt.pix.width, sfmt.pix.height, sfmt.pix.pixelformat, format
            ));
            return Err(VideoError::UnsupportedFormat);
        }
        self.bytes_per_line = sfmt.pix.bytesperline;

        // Frame interval is advisory on V4L2 capture; ignore failures.
        let mut parm = V4l2StreamParm {
            type_: BUF_TYPE_VIDEO_CAPTURE,
            raw: [0u8; 200],
        };
        put_u32(&mut parm.raw, 8, 1000);
        put_u32(&mut parm.raw, 12, format.fps_milli.max(1));
        if v4l2_ioctl(fd, VIDIOC_S_PARM, &mut parm) != 0 {
            log_line(&format!(
                "VIDIOC_S_PARM failed for {}: {}",
                format,
                map_errno(errno())
            ));
        }

        let mut req = V4l2RequestBuffers {
            count: CAPTURE_BUFFERS,
            type_: BUF_TYPE_VIDEO_CAPTURE,
            memory: MEMORY_MMAP,
            capabilities: 0,
            flags: 0,
            reserved: [0; 3],
        };
        if v4l2_ioctl(fd, VIDIOC_REQBUFS, &mut req) != 0 {
            return Err(map_errno(errno()));
        }
        self.buffers_requested = true;
        if req.count == 0 {
            return Err(VideoError::Backend(
                "driver allocated no capture buffers".to_string(),
            ));
        }

        for index in 0..req.count {
            let mut qbuf = V4l2Buffer::zeroed();
            qbuf.type_ = BUF_TYPE_VIDEO_CAPTURE;
            qbuf.memory = MEMORY_MMAP;
            qbuf.index = index;
            if v4l2_ioctl(fd, VIDIOC_QUERYBUF, &mut qbuf) != 0 {
                return Err(map_errno(errno()));
            }
            let length = qbuf.length as usize;
            if length == 0 {
                return Err(VideoError::Backend(format!(
                    "V4L2 buffer {index} has zero length"
                )));
            }
            let mapped = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    length,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    qbuf.m_offset as libc::off_t,
                )
            };
            if mapped as isize == -1 {
                return Err(map_errno(errno()));
            }
            self.buffers.push(MappedBuffer {
                ptr: mapped as *mut u8,
                len: length,
            });
        }

        for index in 0..self.buffers.len() as u32 {
            let mut qbuf = V4l2Buffer::zeroed();
            qbuf.type_ = BUF_TYPE_VIDEO_CAPTURE;
            qbuf.memory = MEMORY_MMAP;
            qbuf.index = index;
            if v4l2_ioctl(fd, VIDIOC_QBUF, &mut qbuf) != 0 {
                return Err(map_errno(errno()));
            }
        }

        let mut stream_type = BUF_TYPE_VIDEO_CAPTURE;
        if v4l2_ioctl(fd, VIDIOC_STREAMON, &mut stream_type) != 0 {
            return Err(map_errno(errno()));
        }
        self.streaming = true;
        log_line(&format!(
            "start {} format={} fourcc=0x{:08x} stride={} buffers={}",
            self.unique_id,
            format,
            fourcc,
            self.bytes_per_line,
            self.buffers.len()
        ));
        Ok(())
    }

    fn convert(
        &self,
        bytes: &[u8],
        format: VideoFormat,
        sequence: u64,
    ) -> Result<Frame, VideoError> {
        convert_v4l2_frame(bytes, format, self.bytes_per_line, sequence)
    }
}

fn convert_v4l2_frame(
    bytes: &[u8],
    format: VideoFormat,
    bytes_per_line: u32,
    sequence: u64,
) -> Result<Frame, VideoError> {
    let width = format.width;
    let height = format.height;
    let (out_width, out_height, rgba) = match format.pixel_format {
        PixelFormat::Mjpeg => {
            let image = decode_mjpeg(bytes, FrameFormat::Rgba8)?;
            (image.width, image.height, image.data)
        }
        PixelFormat::Yuy2 => {
            let stride = if bytes_per_line == 0 {
                (width * 2) as i32
            } else {
                bytes_per_line as i32
            };
            let packed = repack_yuy2(bytes, width, height, stride)?;
            let rgba = convert_frame(
                PixelFormat::Yuy2,
                &packed,
                width,
                height,
                FrameFormat::Rgba8,
            )?;
            (width, height, rgba)
        }
        PixelFormat::Nv12 => {
            let stride = if bytes_per_line == 0 {
                width as i32
            } else {
                bytes_per_line as i32
            };
            let packed = repack_nv12(bytes, width, height, stride)?;
            let rgba = convert_frame(
                PixelFormat::Nv12,
                &packed,
                width,
                height,
                FrameFormat::Rgba8,
            )?;
            (width, height, rgba)
        }
        PixelFormat::Bgra => {
            let stride = if bytes_per_line == 0 {
                (width * 4) as i32
            } else {
                bytes_per_line as i32
            };
            let packed = repack_bgra(bytes, width, height, stride)?;
            let rgba = convert_frame(
                PixelFormat::Bgra,
                &packed,
                width,
                height,
                FrameFormat::Rgba8,
            )?;
            (width, height, rgba)
        }
    };
    Ok(Frame::new(
        sequence,
        out_width,
        out_height,
        FrameFormat::Rgba8,
        rgba,
    ))
}

impl VideoSource for V4l2VideoSource {
    fn formats(&self) -> &[VideoFormat] {
        &self.formats
    }

    fn start(&mut self, format: VideoFormat) -> Result<(), VideoError> {
        let fourcc = self
            .native
            .iter()
            .find(|(native_format, _)| *native_format == format)
            .map(|(_, fourcc)| *fourcc)
            .ok_or(VideoError::UnsupportedFormat)?;
        self.stop();
        match self.open_stream(format, fourcc) {
            Ok(()) => {
                self.active_format = Some(format);
                Ok(())
            }
            Err(error) => {
                self.stop();
                Err(error)
            }
        }
    }

    fn stop(&mut self) {
        if let Some(fd) = self.fd.take() {
            if self.streaming {
                let mut stream_type = BUF_TYPE_VIDEO_CAPTURE;
                let _ = v4l2_ioctl(fd, VIDIOC_STREAMOFF, &mut stream_type);
            }
            for buffer in self.buffers.drain(..) {
                if !buffer.ptr.is_null() {
                    unsafe {
                        libc::munmap(buffer.ptr as *mut libc::c_void, buffer.len);
                    }
                }
            }
            if self.buffers_requested {
                let mut req = V4l2RequestBuffers {
                    count: 0,
                    type_: BUF_TYPE_VIDEO_CAPTURE,
                    memory: MEMORY_MMAP,
                    capabilities: 0,
                    flags: 0,
                    reserved: [0; 3],
                };
                let _ = v4l2_ioctl(fd, VIDIOC_REQBUFS, &mut req);
                self.buffers_requested = false;
            }
            unsafe {
                libc::close(fd);
            }
            log_line(&format!("stopped stream for {}", self.unique_id));
        }
        self.streaming = false;
        self.active_format = None;
        self.bytes_per_line = 0;
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Frame, VideoError> {
        let format = self.active_format.ok_or(VideoError::NotStarted)?;
        let Some(fd) = self.fd else {
            return Err(VideoError::NotStarted);
        };
        if !self.streaming {
            return Err(VideoError::NotStarted);
        }
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = if timeout.is_zero() {
                Duration::ZERO
            } else {
                let now = Instant::now();
                if now >= deadline {
                    return Err(VideoError::Timeout);
                }
                deadline - now
            };
            let poll_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, poll_ms) };
            if rc < 0 {
                let code = errno();
                if code == libc::EINTR {
                    continue;
                }
                return Err(map_stream_errno(code));
            }
            if rc == 0 {
                if timeout.is_zero() || Instant::now() >= deadline {
                    return Err(VideoError::Timeout);
                }
                continue;
            }

            let mut buf = V4l2Buffer::zeroed();
            buf.type_ = BUF_TYPE_VIDEO_CAPTURE;
            buf.memory = MEMORY_MMAP;
            if v4l2_ioctl(fd, VIDIOC_DQBUF, &mut buf) != 0 {
                let code = errno();
                if code == libc::EAGAIN || code == libc::EINTR {
                    if timeout.is_zero() {
                        return Err(VideoError::Timeout);
                    }
                    continue;
                }
                return Err(map_stream_errno(code));
            }

            let index = buf.index as usize;
            if index >= self.buffers.len() {
                return Err(VideoError::Backend(format!(
                    "dequeued invalid V4L2 buffer index {index}"
                )));
            }
            let bytes_used = (buf.bytesused as usize).min(self.buffers[index].len);
            let ptr = self.buffers[index].ptr;
            let sequence = self.sequence;
            let result = if bytes_used == 0 {
                Err(VideoError::InvalidFrame(
                    "V4L2 returned an empty buffer".to_string(),
                ))
            } else {
                let data = unsafe { std::slice::from_raw_parts(ptr, bytes_used) };
                self.convert(data, format, sequence)
            };

            // Always hand the buffer back to the driver before returning.
            let mut requeue = V4l2Buffer::zeroed();
            requeue.type_ = BUF_TYPE_VIDEO_CAPTURE;
            requeue.memory = MEMORY_MMAP;
            requeue.index = buf.index;
            if v4l2_ioctl(fd, VIDIOC_QBUF, &mut requeue) != 0 {
                return Err(map_stream_errno(errno()));
            }

            return match result {
                Ok(frame) => {
                    self.sequence = self.sequence.wrapping_add(1);
                    Ok(frame)
                }
                Err(error) => Err(error),
            };
        }
    }

    fn is_running(&self) -> bool {
        self.fd.is_some() && self.streaming && self.active_format.is_some()
    }
}

impl Drop for V4l2VideoSource {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_numbers_match_linux_videodev2() {
        // Well-known VIDIOC request values on 64-bit Linux.
        assert_eq!(VIDIOC_QUERYCAP, 0x8068_5600);
        assert_eq!(VIDIOC_ENUM_FMT, 0xc040_5602);
        assert_eq!(VIDIOC_G_FMT, 0xc0d0_5604);
        assert_eq!(VIDIOC_S_FMT, 0xc0d0_5605);
        assert_eq!(VIDIOC_REQBUFS, 0xc014_5608);
        assert_eq!(VIDIOC_QUERYBUF, 0xc058_5609);
        assert_eq!(VIDIOC_QBUF, 0xc058_560f);
        assert_eq!(VIDIOC_DQBUF, 0xc058_5611);
        assert_eq!(VIDIOC_STREAMON, 0x4004_5612);
        assert_eq!(VIDIOC_STREAMOFF, 0x4004_5613);
        assert_eq!(VIDIOC_S_PARM, 0xc0cc_5616);
        assert_eq!(VIDIOC_ENUM_FRAMESIZES, 0xc02c_564a);
        assert_eq!(VIDIOC_ENUM_FRAMEINTERVALS, 0xc034_564b);
    }

    #[test]
    fn wire_struct_sizes_match_kernel_headers() {
        assert_eq!(std::mem::size_of::<V4l2Capability>(), 104);
        assert_eq!(std::mem::size_of::<V4l2FmtDesc>(), 64);
        assert_eq!(std::mem::size_of::<V4l2FrmSizeEnum>(), 44);
        assert_eq!(std::mem::size_of::<V4l2FrmIvalEnum>(), 52);
        assert_eq!(std::mem::size_of::<V4l2PixFormat>(), 48);
        assert_eq!(std::mem::size_of::<V4l2Format>(), 208);
        assert_eq!(std::mem::size_of::<V4l2RequestBuffers>(), 20);
        assert_eq!(std::mem::size_of::<V4l2Buffer>(), 88);
        assert_eq!(std::mem::size_of::<V4l2StreamParm>(), 204);
        // V4l2Format pix must sit where linux/videodev2.h places the union.
        assert_eq!(std::mem::offset_of!(V4l2Format, pix), 8);
        assert_eq!(std::mem::offset_of!(V4l2Buffer, m_offset), 64);
        assert_eq!(std::mem::size_of::<V4l2PixFormat>(), 48);
    }

    #[test]
    fn maps_fourccs_both_ways() {
        assert_eq!(FOURCC_MJPG, 0x4750_4A4D);
        assert_eq!(FOURCC_YUYV, 0x5659_5559);
        assert_eq!(FOURCC_NV12, 0x3231_564E);
        assert_eq!(
            pixel_format_for_fourcc(FOURCC_MJPG),
            Some(PixelFormat::Mjpeg)
        );
        assert_eq!(
            pixel_format_for_fourcc(FOURCC_JPEG),
            Some(PixelFormat::Mjpeg)
        );
        assert_eq!(
            pixel_format_for_fourcc(FOURCC_YUYV),
            Some(PixelFormat::Yuy2)
        );
        assert_eq!(
            pixel_format_for_fourcc(FOURCC_NV12),
            Some(PixelFormat::Nv12)
        );
        assert_eq!(
            pixel_format_for_fourcc(FOURCC_BGR4),
            Some(PixelFormat::Bgra)
        );
        assert_eq!(pixel_format_for_fourcc(fourcc(b"RGB3")), None);
        assert_eq!(fourcc_for_pixel_format(PixelFormat::Mjpeg), FOURCC_MJPG);
        assert_eq!(fourcc_for_pixel_format(PixelFormat::Yuy2), FOURCC_YUYV);
        assert_eq!(fourcc_for_pixel_format(PixelFormat::Nv12), FOURCC_NV12);
        assert_eq!(fourcc_for_pixel_format(PixelFormat::Bgra), FOURCC_BGR4);
    }

    #[test]
    fn converts_frame_intervals_to_milli_fps() {
        assert_eq!(fps_milli_from_interval(1, 30), Some(30_000));
        assert_eq!(fps_milli_from_interval(1, 60), Some(60_000));
        assert_eq!(fps_milli_from_interval(1, 50), Some(50_000));
        assert_eq!(fps_milli_from_interval(1001, 30_000), Some(29_970));
        assert_eq!(fps_milli_from_interval(2, 15), Some(7_500));
        assert_eq!(fps_milli_from_interval(0, 30), None);
        assert_eq!(fps_milli_from_interval(1, 0), None);
    }

    #[test]
    fn maps_errno_to_video_errors() {
        assert_eq!(map_errno(libc::ENOENT), VideoError::NotFound);
        assert_eq!(map_errno(libc::ENODEV), VideoError::NotFound);
        assert_eq!(map_errno(libc::EACCES), VideoError::PermissionDenied);
        assert_eq!(map_errno(libc::EBUSY), VideoError::Busy);
        assert_eq!(map_errno(libc::EINVAL), VideoError::UnsupportedFormat);
        assert_eq!(map_stream_errno(libc::ENODEV), VideoError::Disconnected);
        assert_eq!(map_stream_errno(libc::EIO), VideoError::Disconnected);
        assert_eq!(map_stream_errno(libc::EAGAIN), map_errno(libc::EAGAIN));
    }

    #[test]
    fn converts_packed_yuy2_buffer_to_rgba_frame() {
        // 2x2 YUY2 with tightly packed rows (stride = width * 2 = 4).
        let format = VideoFormat::new(2, 2, 30_000, PixelFormat::Yuy2);
        let bytes = [16u8, 128, 16, 128, 235, 128, 235, 128];
        let frame = convert_v4l2_frame(&bytes, format, 4, 7).expect("frame");
        assert_eq!(frame.sequence, 7);
        assert_eq!((frame.width, frame.height), (2, 2));
        assert_eq!(frame.format, FrameFormat::Rgba8);
        assert_eq!(frame.data.len(), 2 * 2 * 4);
        // Top row nearly black, bottom row nearly white.
        assert!(frame.data[0] < 12);
        assert!(frame.data[8] > 240);
    }

    #[test]
    fn converts_mjpeg_buffer_to_rgba_frame() {
        let jpeg = include_bytes!("../tests/fixtures/quadrants_24x16.jpg");
        let format = VideoFormat::new(24, 16, 30_000, PixelFormat::Mjpeg);
        let frame = convert_v4l2_frame(jpeg, format, 0, 3).expect("frame");
        assert_eq!(frame.sequence, 3);
        assert_eq!((frame.width, frame.height), (24, 16));
        assert_eq!(frame.data.len(), 24 * 16 * 4);
    }

    #[test]
    fn rejects_bad_buffer_geometry() {
        let format = VideoFormat::new(2, 2, 30_000, PixelFormat::Yuy2);
        // Truncated YUY2 payload.
        assert!(convert_v4l2_frame(&[0u8; 4], format, 4, 0).is_err());
        // Empty MJPEG payload.
        let mjpeg = VideoFormat::new(2, 2, 30_000, PixelFormat::Mjpeg);
        assert!(convert_v4l2_frame(&[], mjpeg, 0, 0).is_err());
    }
}
