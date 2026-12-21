//! USB device enumeration with per-OS spike backends.

use serde::Serialize;

use crate::identify::{identify, DeviceIdentity};

/// One USB device node discovered on the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsbDevice {
    pub vendor_id: u16,
    pub product_id: u16,
    pub name: String,
    pub manufacturer: String,
    pub serial_number: String,
    /// OS-specific location: USB location id / sysfs devpath / PnP instance.
    pub location: String,
    /// Which enumeration backend produced this entry.
    pub backend: String,
}

impl UsbDevice {
    /// Classification of this device, if it is a supported Openterface node.
    pub fn identity(&self) -> Option<DeviceIdentity> {
        identify(self.vendor_id, self.product_id)
    }

    /// `"534d:2109"` style identifier.
    pub fn id_string(&self) -> String {
        format!("{:04x}:{:04x}", self.vendor_id, self.product_id)
    }
}

/// Enumerate USB devices using the current platform's Phase 0 backend.
pub fn enumerate_usb() -> Vec<UsbDevice> {
    imp::enumerate()
}

/// Name of the Phase 0 enumeration backend for the current OS.
pub fn backend_name() -> &'static str {
    imp::BACKEND_NAME
}

#[cfg(target_os = "macos")]
mod imp {
    use std::process::Command;

    use serde_json::Value;

    use super::UsbDevice;
    use crate::usb_parse::{parse_ioreg_usb, parse_system_profiler_usb};

    pub const BACKEND_NAME: &str = "iokit";

    pub fn enumerate() -> Vec<UsbDevice> {
        // IOKit matching keeps hot-plug polling and --probe in the
        // millisecond range; fall back to system_profiler/ioreg only if the
        // IOKit lookup itself is unavailable or yields nothing.
        if let Some(devices) = crate::macos::enumerate_usb_devices() {
            if !devices.is_empty() {
                return devices;
            }
        }
        let profiler = system_profiler();
        if !profiler.is_empty() {
            return profiler;
        }
        // Fallback for environments where system_profiler returns an empty
        // SPUSBDataType list; see docs/platform-notes.md (S3).
        ioreg()
    }

    fn system_profiler() -> Vec<UsbDevice> {
        let output = match Command::new("system_profiler")
            .args(["SPUSBDataType", "-json"])
            .output()
        {
            Ok(output) if output.status.success() => output,
            _ => return Vec::new(),
        };
        let json: Value = match serde_json::from_slice(&output.stdout) {
            Ok(value) => value,
            Err(_) => return Vec::new(),
        };
        parse_system_profiler_usb(&json)
    }

    fn ioreg() -> Vec<UsbDevice> {
        let output = match Command::new("ioreg")
            .args(["-r", "-c", "IOUSBHostDevice", "-l", "-w", "0"])
            .output()
        {
            Ok(output) if output.status.success() => output,
            _ => return Vec::new(),
        };
        let text = String::from_utf8_lossy(&output.stdout);
        parse_ioreg_usb(&text)
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::fs;

    use super::UsbDevice;

    pub const BACKEND_NAME: &str = "sysfs";

    pub fn enumerate() -> Vec<UsbDevice> {
        let mut devices = Vec::new();
        let entries = match fs::read_dir("/sys/bus/usb/devices") {
            Ok(entries) => entries,
            Err(_) => return devices,
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // Skip interface entries like "1-1:1.0"; only whole devices remain.
            if name.contains(':') {
                continue;
            }
            let path = entry.path();
            let read = |file: &str| -> String {
                fs::read_to_string(path.join(file))
                    .map(|text| text.trim().to_string())
                    .unwrap_or_default()
            };
            let vendor = read("idVendor");
            let product = read("idProduct");
            if vendor.is_empty() || product.is_empty() {
                continue;
            }
            let (Ok(vendor_id), Ok(product_id)) = (
                u16::from_str_radix(&vendor, 16),
                u16::from_str_radix(&product, 16),
            ) else {
                continue;
            };
            devices.push(UsbDevice {
                vendor_id,
                product_id,
                name: read("product"),
                manufacturer: read("manufacturer"),
                serial_number: read("serial"),
                location: read("devpath"),
                backend: "sysfs".to_string(),
            });
        }
        devices.sort_by(|a, b| {
            (a.vendor_id, a.product_id, a.location.clone()).cmp(&(
                b.vendor_id,
                b.product_id,
                b.location.clone(),
            ))
        });
        devices
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use std::process::Command;

    use serde_json::Value;

    use super::UsbDevice;
    use crate::usb_parse::parse_windows_pnp_json;

    pub const BACKEND_NAME: &str = "setupapi";

    pub fn enumerate() -> Vec<UsbDevice> {
        // SetupAPI returns whole USB device nodes in the millisecond range and
        // avoids the PowerShell code-page/localisation pitfalls. Fall back to
        // CIM only when SetupAPI yields nothing (unusual/driverless hosts).
        let native = crate::windows::enumerate_usb_devices();
        if !native.is_empty() {
            return native;
        }
        enumerate_cim_fallback()
    }

    fn enumerate_cim_fallback() -> Vec<UsbDevice> {
        let script = "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; Get-CimInstance Win32_PnPEntity | Where-Object { $_.PNPDeviceID -like 'USB\\VID_*' } | Select-Object Name,PNPDeviceID,Manufacturer | ConvertTo-Json -Compress";
        let output = match Command::new("powershell")
            .args(["-NoProfile", "-Command", script])
            .output()
        {
            Ok(output) if output.status.success() => output,
            _ => return Vec::new(),
        };
        let json: Value = match serde_json::from_slice(&output.stdout) {
            Ok(value) => value,
            Err(_) => return Vec::new(),
        };
        parse_windows_pnp_json(&json)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
mod imp {
    use super::UsbDevice;

    pub const BACKEND_NAME: &str = "unsupported";

    pub fn enumerate() -> Vec<UsbDevice> {
        Vec::new()
    }
}
