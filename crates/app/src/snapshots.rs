//! Screenshot file naming, directory resolution and atomic saving.
//!
//! GUI screenshots and `--screenshot` save PNG by default into
//! `<Pictures>/Openterface KVM Essential/openterface_kvm_essential_<YYYYMMDD-HHMMSS-mmm>.png` (a configured
//! `screenshot_dir` or explicit output path takes precedence). The most recent
//! saved screenshot is recorded in `last_screenshot.json` next to the settings
//! file so MCP `capture_last_image` and `system_status` can find it.

#[cfg(target_os = "linux")]
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use openterface_kvm_essential_video::{SnapshotFormat, SnapshotRegion};
use serde::{Deserialize, Serialize};

/// Subdirectory under the platform Pictures folder.
pub const SCREENSHOT_SUBDIR: &str = "Openterface KVM Essential";
/// File name of the most-recent-screenshot record in the config directory.
pub const LAST_SCREENSHOT_FILE: &str = "last_screenshot.json";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Metadata for one saved screenshot file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedScreenshot {
    pub path: String,
    pub format: String,
    pub width: u32,
    pub height: u32,
    pub bytes: usize,
    pub saved_at_unix_ms: u64,
}

/// Wall-clock date/time components (local time, millisecond precision).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalDateTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub millisecond: u32,
}

/// Milliseconds since the Unix epoch.
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// `openterface_kvm_essential_<YYYYMMDD-HHMMSS-mmm>` base name (without extension).
pub fn snapshot_stem(time: LocalDateTime) -> String {
    format!(
        "openterface_kvm_essential_{:04}{:02}{:02}-{:02}{:02}{:02}-{:03}",
        time.year, time.month, time.day, time.hour, time.minute, time.second, time.millisecond
    )
}

/// Full default file name for `format` at `time`.
#[allow(dead_code)]
pub fn format_snapshot_filename(format: SnapshotFormat, time: LocalDateTime) -> String {
    format!("{}.{}", snapshot_stem(time), format.extension())
}

/// Resolve the output image format: an explicit `--format` wins, otherwise a
/// `.jpg`/`.jpeg` output extension selects JPEG and everything else PNG.
pub fn resolve_snapshot_format(
    explicit: Option<SnapshotFormat>,
    output: Option<&str>,
) -> SnapshotFormat {
    if let Some(format) = explicit {
        return format;
    }
    match output
        .and_then(|path| Path::new(path).extension())
        .and_then(|ext| ext.to_str())
    {
        Some(ext) if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") => {
            SnapshotFormat::Jpeg
        }
        _ => SnapshotFormat::Png,
    }
}

/// Parse a `x,y,width,height` crop region for `--screenshot --region`.
pub fn parse_region(value: &str) -> Result<SnapshotRegion, String> {
    let parts: Vec<&str> = value.split(',').map(str::trim).collect();
    if parts.len() != 4 {
        return Err(format!(
            "expected x,y,width,height (four comma-separated integers), got '{value}'"
        ));
    }
    let parse = |index: usize, name: &str| -> Result<u32, String> {
        parts[index].parse::<u32>().map_err(|_| {
            format!(
                "{name} must be a non-negative integer, got '{}'",
                parts[index]
            )
        })
    };
    let x = parse(0, "x")?;
    let y = parse(1, "y")?;
    let width = parse(2, "width")?;
    let height = parse(3, "height")?;
    if width == 0 || height == 0 {
        return Err("region width and height must be at least 1".to_string());
    }
    if x.checked_add(width).is_none() || y.checked_add(height).is_none() {
        return Err("region x + width / y + height overflows 32-bit pixels".to_string());
    }
    Ok(SnapshotRegion {
        x,
        y,
        width,
        height,
    })
}

/// Convert a Unix timestamp to UTC date/time components (deterministic
/// fallback when local time is unavailable, also used by tests).
pub fn utc_from_unix_ms(unix_ms: u64) -> LocalDateTime {
    let seconds = (unix_ms / 1000) as i64;
    let millisecond = (unix_ms % 1000) as u32;
    let days = seconds.div_euclid(86_400);
    let seconds_of_day = seconds.rem_euclid(86_400);
    // Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    LocalDateTime {
        year: (year + if month <= 2 { 1 } else { 0 }) as i32,
        month: month as u32,
        day: day as u32,
        hour: (seconds_of_day / 3600) as u32,
        minute: ((seconds_of_day % 3600) / 60) as u32,
        second: (seconds_of_day % 60) as u32,
        millisecond,
    }
}

/// Local time components for a Unix timestamp in milliseconds.
pub fn local_time_from_unix_ms(unix_ms: u64) -> LocalDateTime {
    local_time_from_unix_ms_impl(unix_ms).unwrap_or_else(|| utc_from_unix_ms(unix_ms))
}

#[cfg(unix)]
fn local_time_from_unix_ms_impl(unix_ms: u64) -> Option<LocalDateTime> {
    let seconds = (unix_ms / 1000) as libc::time_t;
    let millisecond = (unix_ms % 1000) as u32;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let result = unsafe { libc::localtime_r(&seconds, &mut tm) };
    if result.is_null() {
        return None;
    }
    Some(LocalDateTime {
        year: tm.tm_year + 1900,
        month: (tm.tm_mon + 1) as u32,
        day: tm.tm_mday as u32,
        hour: tm.tm_hour as u32,
        minute: tm.tm_min as u32,
        second: tm.tm_sec as u32,
        millisecond,
    })
}

#[cfg(target_os = "windows")]
fn local_time_from_unix_ms_impl(unix_ms: u64) -> Option<LocalDateTime> {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::Storage::FileSystem::FileTimeToLocalFileTime;
    use windows::Win32::System::Time::FileTimeToSystemTime;

    // FILETIME counts 100 ns intervals since 1601-01-01 UTC.
    const EPOCH_DIFF_MS: u64 = 11_644_473_600_000;
    let intervals = unix_ms.checked_add(EPOCH_DIFF_MS)?.checked_mul(10_000)?;
    let file_time = FILETIME {
        dwLowDateTime: intervals as u32,
        dwHighDateTime: (intervals >> 32) as u32,
    };
    let mut local = FILETIME::default();
    unsafe { FileTimeToLocalFileTime(&file_time, &mut local) }.ok()?;
    let mut time = SYSTEMTIME::default();
    unsafe { FileTimeToSystemTime(&local, &mut time) }.ok()?;
    if time.wYear == 0 {
        return None;
    }
    Some(LocalDateTime {
        year: i32::from(time.wYear),
        month: u32::from(time.wMonth),
        day: u32::from(time.wDay),
        hour: u32::from(time.wHour),
        minute: u32::from(time.wMinute),
        second: u32::from(time.wSecond),
        millisecond: (unix_ms % 1000) as u32,
    })
}

#[cfg(not(any(unix, target_os = "windows")))]
fn local_time_from_unix_ms_impl(_unix_ms: u64) -> Option<LocalDateTime> {
    None
}

/// Platform Pictures directory before the `Openterface KVM Essential` subfolder is added.
#[cfg(target_os = "macos")]
fn platform_pictures_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|value| !value.is_empty())?;
    Some(PathBuf::from(home).join("Pictures"))
}

#[cfg(target_os = "windows")]
fn platform_pictures_dir() -> Option<PathBuf> {
    let profile = std::env::var_os("USERPROFILE").filter(|value| !value.is_empty())?;
    Some(PathBuf::from(profile).join("Pictures"))
}

#[cfg(target_os = "linux")]
fn platform_pictures_dir() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_PICTURES_DIR");
    let home = std::env::var_os("HOME");
    linux_pictures_dir(xdg.as_deref(), home.as_deref())
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn platform_pictures_dir() -> Option<PathBuf> {
    None
}

/// Linux follows the XDG user dirs spec: an absolute `$XDG_PICTURES_DIR` wins,
/// otherwise `$HOME/Pictures`.
#[cfg(target_os = "linux")]
fn linux_pictures_dir(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(xdg) = xdg.filter(|value| !value.is_empty()) {
        let path = PathBuf::from(xdg);
        if path.is_absolute() {
            return Some(path);
        }
    }
    let home = home.filter(|value| !value.is_empty())?;
    Some(PathBuf::from(home).join("Pictures"))
}

/// Default screenshot directory: `<Pictures>/Openterface KVM Essential` (falling back
/// to `./Openterface KVM Essential` when the platform Pictures directory cannot be resolved).
pub fn default_screenshot_dir() -> PathBuf {
    platform_pictures_dir()
        .map(|pictures| pictures.join(SCREENSHOT_SUBDIR))
        .unwrap_or_else(|| PathBuf::from(".").join(SCREENSHOT_SUBDIR))
}

/// Expand a leading `~/` to `$HOME` for user-supplied settings paths.
pub fn expand_tilde(value: &str) -> PathBuf {
    if let Some(rest) = value.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(value)
}

/// Resolve the screenshot directory from a configured `screenshot_dir`
/// setting, falling back to [`default_screenshot_dir`].
pub fn resolve_screenshot_dir(setting: Option<&str>) -> PathBuf {
    match setting.map(str::trim).filter(|value| !value.is_empty()) {
        Some(dir) => expand_tilde(dir),
        None => default_screenshot_dir(),
    }
}

fn unique_temp_path(dir: &Path, final_name: &str) -> PathBuf {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(
        ".{final_name}.{}.{}.tmp",
        std::process::id(),
        counter
    ))
}

/// Write `bytes` to `path` via a temporary file in the same directory and a
/// rename, creating parent directories when needed.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|error| format!("failed to create directory {}: {error}", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("invalid output path {}", path.display()))?;
    let temp = unique_temp_path(parent, file_name);
    let write_result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp);
        return Err(format!("failed to write {}: {error}", temp.display()));
    }
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(format!("failed to finalize {}: {error}", path.display()));
    }
    Ok(())
}

/// Save a screenshot under `dir` with the default timestamped name.
///
/// Existing names get a `-1`, `-2`, ... suffix before the extension so
/// screenshots taken within the same millisecond never overwrite each other.
/// The bytes are written atomically (temporary file + rename).
pub fn save_screenshot(
    bytes: &[u8],
    format: SnapshotFormat,
    dir: &Path,
    width: u32,
    height: u32,
    now_unix_ms: u64,
) -> Result<SavedScreenshot, String> {
    fs::create_dir_all(dir).map_err(|error| {
        format!(
            "failed to create screenshot directory {}: {error}",
            dir.display()
        )
    })?;
    let time = local_time_from_unix_ms(now_unix_ms);
    let stem = snapshot_stem(time);
    let extension = format.extension();
    let mut suffix = 0u32;
    loop {
        let name = if suffix == 0 {
            format!("{stem}.{extension}")
        } else {
            format!("{stem}-{suffix}.{extension}")
        };
        let candidate = dir.join(&name);
        if candidate.exists() {
            suffix += 1;
            continue;
        }
        let temp = unique_temp_path(dir, &name);
        let write_result = (|| -> std::io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            file.write_all(bytes)?;
            file.sync_all()
        })();
        if let Err(error) = write_result {
            let _ = fs::remove_file(&temp);
            return Err(format!("failed to write screenshot: {error}"));
        }
        match fs::rename(&temp, &candidate) {
            Ok(()) => {
                return Ok(SavedScreenshot {
                    path: candidate.to_string_lossy().into_owned(),
                    format: format.label().to_string(),
                    width,
                    height,
                    bytes: bytes.len(),
                    saved_at_unix_ms: now_unix_ms,
                });
            }
            Err(error) => {
                let _ = fs::remove_file(&temp);
                if candidate.exists() {
                    suffix += 1;
                    continue;
                }
                return Err(format!(
                    "failed to save screenshot {}: {error}",
                    candidate.display()
                ));
            }
        }
    }
}

/// Save a screenshot to an explicit output path (overwriting it atomically).
pub fn save_screenshot_to_path(
    path: &Path,
    bytes: &[u8],
    format: SnapshotFormat,
    width: u32,
    height: u32,
    now_unix_ms: u64,
) -> Result<SavedScreenshot, String> {
    write_atomic(path, bytes)?;
    Ok(SavedScreenshot {
        path: path.to_string_lossy().into_owned(),
        format: format.label().to_string(),
        width,
        height,
        bytes: bytes.len(),
        saved_at_unix_ms: now_unix_ms,
    })
}

fn last_screenshot_file(config_dir: &Path) -> PathBuf {
    config_dir.join(LAST_SCREENSHOT_FILE)
}

/// Record the most recent saved screenshot in `<config_dir>/last_screenshot.json`.
pub fn record_last_screenshot(config_dir: &Path, saved: &SavedScreenshot) -> Result<(), String> {
    let json = serde_json::to_string_pretty(saved)
        .map_err(|error| format!("failed to encode last screenshot record: {error}"))?;
    write_atomic(&last_screenshot_file(config_dir), json.as_bytes())
}

/// Load the most recent saved screenshot record if the file still exists.
#[allow(dead_code)]
pub fn load_last_screenshot(config_dir: &Path) -> Option<SavedScreenshot> {
    let text = fs::read_to_string(last_screenshot_file(config_dir)).ok()?;
    let saved: SavedScreenshot = serde_json::from_str(&text).ok()?;
    if Path::new(&saved.path).is_file() {
        Some(saved)
    } else {
        None
    }
}

/// Remove the most recent screenshot record (used after deleting a file).
#[allow(dead_code)]
pub fn clear_last_screenshot(config_dir: &Path) {
    let _ = fs::remove_file(last_screenshot_file(config_dir));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "openterface-snapshots-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn formats_timestamped_file_names() {
        let time = LocalDateTime {
            year: 2026,
            month: 12,
            day: 22,
            hour: 9,
            minute: 5,
            second: 7,
            millisecond: 42,
        };
        assert_eq!(
            snapshot_stem(time),
            "openterface_kvm_essential_20261222-090507-042"
        );
        assert_eq!(
            format_snapshot_filename(SnapshotFormat::Png, time),
            "openterface_kvm_essential_20261222-090507-042.png"
        );
        assert_eq!(
            format_snapshot_filename(SnapshotFormat::Jpeg, time),
            "openterface_kvm_essential_20261222-090507-042.jpg"
        );
    }

    #[test]
    fn utc_conversion_matches_known_timestamps() {
        let epoch = utc_from_unix_ms(0);
        assert_eq!(
            (
                epoch.year,
                epoch.month,
                epoch.day,
                epoch.hour,
                epoch.minute,
                epoch.second,
                epoch.millisecond
            ),
            (1970, 1, 1, 0, 0, 0, 0)
        );
        let sample = utc_from_unix_ms(1_700_000_000_123);
        assert_eq!(
            (
                sample.year,
                sample.month,
                sample.day,
                sample.hour,
                sample.minute,
                sample.second,
                sample.millisecond
            ),
            (2023, 11, 14, 22, 13, 20, 123)
        );
        // Leap day: 2024-02-29 00:00:00 UTC.
        let leap = utc_from_unix_ms(1_709_164_800_000);
        assert_eq!((leap.year, leap.month, leap.day), (2024, 2, 29));
        // The day after: 2024-03-01 00:00:00 UTC.
        let next = utc_from_unix_ms(1_709_251_200_000);
        assert_eq!((next.year, next.month, next.day), (2024, 3, 1));
    }

    #[test]
    fn local_time_is_populated_and_reasonable() {
        let now = local_time_from_unix_ms(now_unix_ms());
        assert!(now.year >= 2024, "year {}", now.year);
        assert!((1..=12).contains(&now.month));
        assert!((1..=31).contains(&now.day));
        assert!(now.hour < 24 && now.minute < 60 && now.second < 60);
    }

    #[test]
    fn saves_png_and_resolves_name_conflicts() {
        let dir = temp_dir("conflicts");
        let bytes = b"fake-png-bytes";
        let now = 1_700_000_000_123;
        let first = save_screenshot(bytes, SnapshotFormat::Png, &dir, 2, 1, now).unwrap();
        assert_eq!(first.format, "png");
        assert_eq!((first.width, first.height), (2, 1));
        assert_eq!(first.bytes, bytes.len());
        let first_path = PathBuf::from(&first.path);
        assert_eq!(first_path.parent(), Some(dir.as_path()));
        let name = first_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(name.starts_with("openterface_kvm_essential_"));
        assert!(name.ends_with(".png"));
        assert_eq!(fs::read(&first_path).unwrap(), bytes);

        let second = save_screenshot(bytes, SnapshotFormat::Png, &dir, 2, 1, now).unwrap();
        let second_path = PathBuf::from(&second.path);
        assert_eq!(
            second_path.file_name().unwrap().to_string_lossy(),
            format!("{}-1.png", name.trim_end_matches(".png"))
        );
        let third = save_screenshot(bytes, SnapshotFormat::Png, &dir, 2, 1, now).unwrap();
        assert!(third.path.ends_with("-2.png"));
        // JPEG uses .jpg even at the same timestamp.
        let jpeg = save_screenshot(bytes, SnapshotFormat::Jpeg, &dir, 2, 1, now).unwrap();
        assert!(jpeg.path.ends_with(".jpg"));
        assert_eq!(fs::read(&jpeg.path).unwrap(), bytes);

        // No temporary files are left behind.
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let file_name = entry.file_name().to_string_lossy().to_string();
            assert!(
                !file_name.ends_with(".tmp"),
                "leftover temp file {file_name}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_output_path_overwrites_atomically() {
        let dir = temp_dir("explicit");
        let path = dir.join("nested").join("shot.png");
        let saved =
            save_screenshot_to_path(&path, b"first", SnapshotFormat::Png, 1, 1, 10).unwrap();
        assert_eq!(saved.path, path.to_string_lossy());
        assert_eq!(fs::read(&path).unwrap(), b"first");
        save_screenshot_to_path(&path, b"second", SnapshotFormat::Png, 1, 1, 11).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn records_and_loads_last_screenshot() {
        let dir = temp_dir("last");
        let shots = dir.join("shots");
        let saved =
            save_screenshot(b"png", SnapshotFormat::Png, &shots, 4, 3, 1_700_000_000_000).unwrap();
        let config = dir.join("config");
        record_last_screenshot(&config, &saved).unwrap();
        assert_eq!(load_last_screenshot(&config), Some(saved.clone()));
        assert!(config.join(LAST_SCREENSHOT_FILE).is_file());

        // A deleted screenshot is no longer reported as the last screenshot.
        fs::remove_file(&saved.path).unwrap();
        assert_eq!(load_last_screenshot(&config), None);
        clear_last_screenshot(&config);
        assert!(!config.join(LAST_SCREENSHOT_FILE).is_file());
        assert_eq!(load_last_screenshot(&config), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_screenshot_dir_precedence() {
        let resolved = resolve_screenshot_dir(Some("  /tmp/openterface-shots  "));
        assert_eq!(resolved, PathBuf::from("/tmp/openterface-shots"));
        let blank = resolve_screenshot_dir(Some("   "));
        assert_eq!(blank, default_screenshot_dir());
        assert_eq!(resolve_screenshot_dir(None), default_screenshot_dir());
        assert!(default_screenshot_dir().ends_with(SCREENSHOT_SUBDIR));
        assert_eq!(expand_tilde("/abs/path"), PathBuf::from("/abs/path"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_pictures_dir_prefers_absolute_xdg_then_home() {
        assert_eq!(
            linux_pictures_dir(Some(OsStr::new("/xdg/pics")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/xdg/pics"))
        );
        assert_eq!(
            linux_pictures_dir(Some(OsStr::new("relative")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/Pictures"))
        );
        assert_eq!(
            linux_pictures_dir(None, Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/Pictures"))
        );
        assert_eq!(linux_pictures_dir(None, None), None);
        assert_eq!(
            linux_pictures_dir(Some(OsStr::new("")), Some(OsStr::new(""))),
            None
        );
    }
}
