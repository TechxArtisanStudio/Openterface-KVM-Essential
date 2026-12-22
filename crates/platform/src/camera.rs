//! Camera enumeration and pure parsing of host camera metadata.
//!
//! Phase 2 implements the macOS path: `system_profiler SPCameraDataType
//! -json` reports each AVFoundation camera with a model id
//! (`UVC Camera VendorID_13407 ProductID_8498`, decimal VID/PID) and a
//! unique id (`0x200000345f2132` encoding USB location, VID and PID). The
//! pure parser is unit tested on every host; Linux (`/sys/class/video4linux`)
//! and Windows (MF symbolic links) enumerators are left for host-specific
//! verification.

use serde::Serialize;
use serde_json::Value;

/// One camera device discovered on the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CameraDescriptor {
    pub name: String,
    /// USB vendor id when the host exposes one (from model/unique id).
    pub vendor_id: Option<u16>,
    /// USB product id when the host exposes one.
    pub product_id: Option<u16>,
    /// OS camera device identifier (AVFoundation unique id on macOS), used as
    /// `DeviceInfo::camera_path`.
    pub unique_id: String,
    /// USB location id when it can be derived from the unique id.
    pub usb_location: Option<u32>,
}

/// Values embedded in a macOS camera unique id such as
/// `0x200000345f2132` (`location = 0x200000`, `vid = 0x345f`,
/// `pid = 0x2132`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacCameraUniqueId {
    pub location: u32,
    pub vendor_id: u16,
    pub product_id: u16,
}

/// Parse `0x{location:06x}{vid:04x}{pid:04x}` camera unique ids.
///
/// Returns `None` for non-USB camera ids (built-in/Continuity cameras use
/// UUID-like strings or short hex values).
pub fn parse_macos_camera_unique_id(raw: &str) -> Option<MacCameraUniqueId> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))?;
    if hex.len() != 14 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let location = u32::from_str_radix(&hex[0..6], 16).ok()?;
    let vendor_id = u16::from_str_radix(&hex[6..10], 16).ok()?;
    let product_id = u16::from_str_radix(&hex[10..14], 16).ok()?;
    Some(MacCameraUniqueId {
        location,
        vendor_id,
        product_id,
    })
}

/// Parse the decimal VID/PID inside a macOS UVC model id such as
/// `"UVC Camera VendorID_13407 ProductID_8498"`.
pub fn parse_macos_camera_model_id(raw: &str) -> Option<(u16, u16)> {
    fn decimal_after(text: &str, marker: &str) -> Option<u16> {
        let start = text.find(marker)? + marker.len();
        let digits: String = text[start..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if digits.is_empty() {
            return None;
        }
        digits.parse::<u16>().ok()
    }
    Some((
        decimal_after(raw, "VendorID_")?,
        decimal_after(raw, "ProductID_")?,
    ))
}

fn camera_from_macos_entry(entry: &Value) -> Option<CameraDescriptor> {
    let object = entry.as_object()?;
    let name = object
        .get("_name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let model_id = object
        .get("spcamera_model-id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let unique_id = object
        .get("spcamera_unique-id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if unique_id.is_empty() && name.is_empty() {
        return None;
    }
    let parsed_unique = parse_macos_camera_unique_id(unique_id);
    let (vendor_id, product_id) = match parse_macos_camera_model_id(model_id) {
        Some((vid, pid)) => (Some(vid), Some(pid)),
        None => parsed_unique
            .map(|ids| (Some(ids.vendor_id), Some(ids.product_id)))
            .unwrap_or((None, None)),
    };
    Some(CameraDescriptor {
        name,
        vendor_id,
        product_id,
        unique_id: unique_id.to_string(),
        usb_location: parsed_unique.map(|ids| ids.location),
    })
}

/// Parse `system_profiler SPCameraDataType -json` output.
pub fn parse_macos_cameras(json: &Value) -> Vec<CameraDescriptor> {
    let mut cameras = Vec::new();
    let Some(entries) = json.get("SPCameraDataType") else {
        return cameras;
    };
    let Some(items) = entries.as_array() else {
        return cameras;
    };
    for item in items {
        if let Some(camera) = camera_from_macos_entry(item) {
            cameras.push(camera);
        }
    }
    cameras
}

/// Enumerate host cameras.
///
/// macOS shells out to `system_profiler SPCameraDataType -json`; other
/// hosts return an empty list until their enumerators are implemented.
pub fn enumerate_cameras() -> Vec<CameraDescriptor> {
    imp::enumerate()
}

#[cfg(target_os = "macos")]
mod imp {
    use std::process::Command;

    use super::CameraDescriptor;

    pub fn enumerate() -> Vec<CameraDescriptor> {
        let output = match Command::new("system_profiler")
            .args(["SPCameraDataType", "-json"])
            .output()
        {
            Ok(output) if output.status.success() => output,
            _ => return Vec::new(),
        };
        let json: serde_json::Value = match serde_json::from_slice(&output.stdout) {
            Ok(value) => value,
            Err(_) => return Vec::new(),
        };
        super::parse_macos_cameras(&json)
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use super::CameraDescriptor;
    use crate::windows::parse_usb_path;
    use ::windows::core::{HRESULT, PWSTR};
    use ::windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use ::windows::Win32::Media::MediaFoundation::{
        IMFActivate, IMFAttributes, MFCreateAttributes, MFEnumDeviceSources, MFShutdown, MFStartup,
        MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
        MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_VERSION,
    };
    use ::windows::Win32::System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
    };

    fn allocated_string(activate: &IMFActivate, key: &::windows::core::GUID) -> Option<String> {
        let mut ptr = PWSTR::null();
        let mut len = 0u32;
        unsafe { activate.GetAllocatedString(key, &mut ptr, &mut len).ok()? };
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

    fn enumerate_inner() -> Vec<CameraDescriptor> {
        let mut attributes: Option<IMFAttributes> = None;
        if unsafe { MFCreateAttributes(&mut attributes, 1) }.is_err() {
            return Vec::new();
        }
        let Some(attributes) = attributes else {
            return Vec::new();
        };
        if unsafe {
            attributes.SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
        }
        .is_err()
        {
            return Vec::new();
        }
        let mut array: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        if unsafe { MFEnumDeviceSources(&attributes, &mut array, &mut count) }.is_err() {
            return Vec::new();
        }
        let mut cameras = Vec::new();
        if !array.is_null() {
            for index in 0..count as usize {
                let activate: Option<IMFActivate> = unsafe { std::ptr::read(array.add(index)) };
                let Some(activate) = activate else {
                    continue;
                };
                let unique_id = allocated_string(
                    &activate,
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                )
                .unwrap_or_default();
                if unique_id.is_empty() {
                    continue;
                }
                let name = allocated_string(&activate, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
                    .unwrap_or_default();
                let parsed = parse_usb_path(&unique_id);
                cameras.push(CameraDescriptor {
                    name,
                    vendor_id: parsed.as_ref().map(|parsed| parsed.vendor_id),
                    product_id: parsed.as_ref().map(|parsed| parsed.product_id),
                    unique_id,
                    usb_location: None,
                });
            }
            unsafe { CoTaskMemFree(Some(array as *const core::ffi::c_void)) };
        }
        cameras.sort_by(|a, b| a.unique_id.cmp(&b.unique_id));
        cameras
    }

    pub fn enumerate() -> Vec<CameraDescriptor> {
        let hr: HRESULT = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com = hr.is_ok();
        if !com && hr != RPC_E_CHANGED_MODE {
            return Vec::new();
        }
        if unsafe { MFStartup(MF_VERSION, 0) }.is_err() {
            if com {
                unsafe { CoUninitialize() };
            }
            return Vec::new();
        }
        let cameras = enumerate_inner();
        unsafe {
            let _ = MFShutdown();
        }
        if com {
            unsafe { CoUninitialize() };
        }
        cameras
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::fs;

    use super::CameraDescriptor;
    use crate::linux::usb_device_ancestor;

    /// Enumerate V4L2 capture nodes (`/sys/class/video4linux/video*`).
    ///
    /// Only `index == 0` nodes are cameras; `index == 1` nodes are UVC
    /// metadata devices. Each node is paired with the USB VID/PID of its
    /// ancestor in sysfs; `unique_id` is the `/dev/videoN` device path.
    pub fn enumerate() -> Vec<CameraDescriptor> {
        let mut cameras = Vec::new();
        let Ok(entries) = fs::read_dir("/sys/class/video4linux") else {
            return cameras;
        };
        for entry in entries.flatten() {
            let node = entry.file_name().to_string_lossy().into_owned();
            if !node.starts_with("video") {
                continue;
            }
            let dir = entry.path();
            let index = fs::read_to_string(dir.join("index"))
                .map(|text| text.trim().to_string())
                .unwrap_or_else(|_| "0".to_string());
            if index != "0" {
                continue;
            }
            let name = fs::read_to_string(dir.join("name"))
                .map(|text| text.trim().to_string())
                .unwrap_or_default();
            let usb = usb_device_ancestor(&dir.join("device"));
            cameras.push(CameraDescriptor {
                name,
                vendor_id: usb.as_ref().map(|(vid, _, _)| *vid),
                product_id: usb.as_ref().map(|(_, pid, _)| *pid),
                unique_id: format!("/dev/{node}"),
                // sysfs devpaths are not numeric location ids.
                usb_location: None,
            });
        }
        cameras.sort_by(|a, b| a.unique_id.cmp(&b.unique_id));
        cameras
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
mod imp {
    use super::CameraDescriptor;

    pub fn enumerate() -> Vec<CameraDescriptor> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_macos_unique_id_into_location_vid_pid() {
        assert_eq!(
            parse_macos_camera_unique_id("0x200000345f2132"),
            Some(MacCameraUniqueId {
                location: 0x200000,
                vendor_id: 0x345F,
                product_id: 0x2132,
            })
        );
        assert_eq!(
            parse_macos_camera_unique_id("0x110000534d2109"),
            Some(MacCameraUniqueId {
                location: 0x110000,
                vendor_id: 0x534D,
                product_id: 0x2109,
            })
        );
        // Non-USB / Continuity camera ids are not parsed as UVC ids.
        assert_eq!(
            parse_macos_camera_unique_id("9ACBED3F-37D0-4E9A-AB60-4C8E00000001"),
            None
        );
        assert_eq!(parse_macos_camera_unique_id("0x200000345f21"), None);
        assert_eq!(parse_macos_camera_unique_id("200000345f2132"), None);
    }

    #[test]
    fn parses_macos_model_id_decimal_vid_pid() {
        assert_eq!(
            parse_macos_camera_model_id("UVC Camera VendorID_13407 ProductID_8498"),
            Some((13407, 8498))
        );
        assert_eq!(parse_macos_camera_model_id("iPhone18,3"), None);
        assert_eq!(
            parse_macos_camera_model_id("UVC Camera VendorID_13407"),
            None
        );
    }

    #[test]
    fn parses_system_profiler_camera_json() {
        let json: Value = serde_json::from_str(
            r#"{
              "SPCameraDataType": [
                {
                  "_name": "USB3 Video",
                  "spcamera_model-id": "UVC Camera VendorID_13407 ProductID_8498",
                  "spcamera_unique-id": "0x200000345f2132"
                },
                {
                  "_name": "USB3 Video",
                  "spcamera_model-id": "UVC Camera VendorID_13407 ProductID_8497",
                  "spcamera_unique-id": "0x200000345f2131"
                },
                {
                  "_name": "Ian Camera",
                  "spcamera_model-id": "iPhone18,3",
                  "spcamera_unique-id": "9ACBED3F-37D0-4E9A-AB60-4C8E00000001"
                }
              ]
            }"#,
        )
        .expect("json");
        let cameras = parse_macos_cameras(&json);
        assert_eq!(cameras.len(), 3);
        assert_eq!(
            cameras[0],
            CameraDescriptor {
                name: "USB3 Video".to_string(),
                vendor_id: Some(0x345F),
                product_id: Some(0x2132),
                unique_id: "0x200000345f2132".to_string(),
                usb_location: Some(0x200000),
            }
        );
        assert_eq!(cameras[2].vendor_id, None);
        assert_eq!(cameras[2].product_id, None);
        assert_eq!(cameras[2].usb_location, None);
    }

    #[test]
    fn falls_back_to_unique_id_when_model_id_lacks_ids() {
        let json: Value = serde_json::from_str(
            r#"{
              "SPCameraDataType": [
                {
                  "_name": "V3 Video",
                  "spcamera_model-id": "UVC Camera",
                  "spcamera_unique-id": "0x210000345f2109"
                }
              ]
            }"#,
        )
        .expect("json");
        let cameras = parse_macos_cameras(&json);
        assert_eq!(cameras.len(), 1);
        assert_eq!(cameras[0].vendor_id, Some(0x345F));
        assert_eq!(cameras[0].product_id, Some(0x2109));
        assert_eq!(cameras[0].usb_location, Some(0x210000));
    }

    #[test]
    fn handles_missing_or_malformed_camera_nodes() {
        assert!(parse_macos_cameras(&serde_json::json!({})).is_empty());
        assert!(parse_macos_cameras(&serde_json::json!({ "SPCameraDataType": [] })).is_empty());
        assert!(parse_macos_cameras(&serde_json::json!({ "SPCameraDataType": {} })).is_empty());
        let cameras = parse_macos_cameras(&serde_json::json!({
            "SPCameraDataType": [ { "_name": "No ids" } ]
        }));
        assert_eq!(cameras.len(), 1);
        assert_eq!(cameras[0].unique_id, "");
    }
}
