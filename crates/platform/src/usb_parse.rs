//! Parsers for platform enumeration output (pure, unit-testable).

use std::collections::HashMap;

use serde_json::Value;

use crate::enumerate::UsbDevice;

fn parse_hex_u16(value: &Value) -> Option<u16> {
    if let Some(number) = value.as_u64() {
        return u16::try_from(number).ok();
    }
    let text = value.as_str()?;
    let start = text.find("0x").or_else(|| text.find("0X"))?;
    let hex: String = text[start + 2..]
        .chars()
        .take_while(|c| c.is_ascii_hexdigit())
        .collect();
    if hex.is_empty() {
        None
    } else {
        u16::from_str_radix(&hex, 16).ok()
    }
}

fn name_field(map: &serde_json::Map<String, Value>) -> String {
    map.get("_name")
        .or_else(|| map.get("product_name"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn string_field(map: &serde_json::Map<String, Value>, key: &str) -> String {
    map.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn walk_system_profiler(value: &Value, devices: &mut Vec<UsbDevice>) {
    match value {
        Value::Array(items) => {
            for item in items {
                walk_system_profiler(item, devices);
            }
        }
        Value::Object(map) => {
            if let (Some(vendor), Some(product)) = (map.get("vendor_id"), map.get("product_id")) {
                if let (Some(vendor_id), Some(product_id)) =
                    (parse_hex_u16(vendor), parse_hex_u16(product))
                {
                    devices.push(UsbDevice {
                        vendor_id,
                        product_id,
                        name: name_field(map),
                        manufacturer: string_field(map, "manufacturer"),
                        serial_number: string_field(map, "serial_num"),
                        location: string_field(map, "location_id"),
                        backend: "system_profiler".to_string(),
                    });
                }
            }
            if let Some(items) = map.get("_items") {
                walk_system_profiler(items, devices);
            }
        }
        _ => {}
    }
}

/// Parse `system_profiler SPUSBDataType -json` output into devices.
///
/// Handles the nested `_items` tree of USB hubs and both string (`"0x345f
/// (WCH)"`) and numeric VID/PID representations.
pub fn parse_system_profiler_usb(json: &Value) -> Vec<UsbDevice> {
    let mut devices = Vec::new();
    if let Some(root) = json.get("SPUSBDataType") {
        walk_system_profiler(root, &mut devices);
    }
    devices
}

fn parse_pnp_id(pnp_id: &str) -> Option<(u16, u16, String)> {
    let upper = pnp_id.to_ascii_uppercase();
    let vid_start = upper.find("VID_")? + 4;
    let pid_start = upper.find("PID_")? + 4;
    let vid_hex = upper.get(vid_start..vid_start + 4)?;
    let pid_hex = upper.get(pid_start..pid_start + 4)?;
    let vendor_id = u16::from_str_radix(vid_hex, 16).ok()?;
    let product_id = u16::from_str_radix(pid_hex, 16).ok()?;
    let location = pnp_id.rsplit('\\').next().unwrap_or_default().to_string();
    Some((vendor_id, product_id, location))
}

fn pnp_row_to_device(row: &Value) -> Option<UsbDevice> {
    let object = row.as_object()?;
    let pnp_id = object.get("PNPDeviceID")?.as_str()?;
    let (vendor_id, product_id, location) = parse_pnp_id(pnp_id)?;
    Some(UsbDevice {
        vendor_id,
        product_id,
        name: string_field(object, "Name"),
        manufacturer: string_field(object, "Manufacturer"),
        serial_number: String::new(),
        location,
        backend: "powershell".to_string(),
    })
}

/// Parse PowerShell `Select-Object Name,PNPDeviceID,Manufacturer | ConvertTo-Json`
/// output (either a single object or an array).
pub fn parse_windows_pnp_json(json: &Value) -> Vec<UsbDevice> {
    match json {
        Value::Array(items) => items.iter().filter_map(pnp_row_to_device).collect(),
        Value::Object(_) => pnp_row_to_device(json).into_iter().collect(),
        _ => Vec::new(),
    }
}

fn unquote_ioreg(text: &str) -> String {
    let trimmed = text.trim();
    trimmed
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .unwrap_or(trimmed)
        .to_string()
}

fn parse_u16_text(text: &str) -> Option<u16> {
    let trimmed = text.trim().trim_matches('"');
    let parsed = if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u16::from_str_radix(hex.trim(), 16).ok()?
    } else {
        trimmed.parse::<u16>().ok()?
    };
    Some(parsed)
}

fn parse_u32_text(text: &str) -> Option<u32> {
    let trimmed = text.trim().trim_matches('"');
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u32::from_str_radix(hex.trim(), 16).ok()
    } else {
        trimmed.parse::<u32>().ok()
    }
}

fn parse_ioreg_property(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim_start_matches([' ', '|', '\t']);
    let rest = trimmed.strip_prefix('"')?;
    let (key, value) = rest.split_once("\" = ")?;
    Some((key.to_string(), value.trim().to_string()))
}

fn ioreg_device(
    header_name: &str,
    location_hint: &str,
    props: &HashMap<String, String>,
) -> Option<UsbDevice> {
    let vendor_id = parse_u16_text(props.get("idVendor")?)?;
    let product_id = parse_u16_text(props.get("idProduct")?)?;
    let prop_string = |keys: &[&str]| -> String {
        keys.iter()
            .find_map(|key| props.get(*key))
            .map(|value| unquote_ioreg(value))
            .unwrap_or_default()
    };
    let mut name = prop_string(&["USB Product Name", "kUSBProductString"]);
    if name.is_empty() {
        name = header_name.to_string();
    }
    let manufacturer = prop_string(&["USB Vendor Name", "kUSBVendorString"]);
    let serial_number = prop_string(&["USB Serial Number", "kUSBSerialNumberString"]);
    let location = if location_hint.is_empty() {
        props
            .get("locationID")
            .and_then(|value| parse_u32_text(value))
            .map(|id| format!("{id:08x}"))
            .unwrap_or_default()
    } else {
        location_hint.to_string()
    };
    Some(UsbDevice {
        vendor_id,
        product_id,
        name,
        manufacturer,
        serial_number,
        location,
        backend: "ioreg".to_string(),
    })
}

/// Parse `ioreg -r -c IOUSBHostDevice -l -w 0` text output (macOS fallback
/// used when `system_profiler SPUSBDataType -json` is unavailable/empty).
pub fn parse_ioreg_usb(text: &str) -> Vec<UsbDevice> {
    let mut devices = Vec::new();
    let mut pending: Option<(String, String)> = None;
    let mut props: HashMap<String, String> = HashMap::new();
    let mut close_marker: Option<String> = None;

    for line in text.lines() {
        if let Some(pos) = line.find("+-o ") {
            if line.contains("<class IOUSBHostDevice") {
                let rest = &line[pos + "+-o ".len()..];
                let raw_name = rest.split("  <class").next().unwrap_or(rest).trim();
                let (header_name, location_hint) = match raw_name.split_once('@') {
                    Some((name, location)) => (name.to_string(), location.to_string()),
                    None => (raw_name.to_string(), String::new()),
                };
                pending = Some((header_name, location_hint));
                props.clear();
                close_marker = None;
                continue;
            }
        }

        if let Some(marker) = close_marker.as_deref() {
            if line.trim_end() == marker {
                if let Some((header_name, location_hint)) = pending.take() {
                    if let Some(device) = ioreg_device(&header_name, &location_hint, &props) {
                        devices.push(device);
                    }
                }
                props.clear();
                close_marker = None;
                continue;
            }
            if let Some((key, value)) = parse_ioreg_property(line) {
                props.insert(key, value);
            }
            continue;
        }

        if pending.is_some() {
            if let Some(brace) = line.find('{') {
                let prefix = line[..brace].trim_end();
                close_marker = Some(format!("{prefix} }}"));
            }
        }
    }

    devices
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_nested_system_profiler_json() {
        let sample = json!({
            "SPUSBDataType": [
                {
                    "_name": "MacBook Pro USB35",
                    "host_controller": "AppleT8112USBXHCI",
                    "_items": [
                        {
                            "_name": "USB 2.0 Hub",
                            "vendor_id": "0x05e3  (Genesys Logic, Inc.)",
                            "product_id": "0x0610",
                            "_items": [
                                {
                                    "_name": "Openterface Mini-KVM",
                                    "vendor_id": "0x534d  (MacroSilicon)",
                                    "product_id": "0x2109",
                                    "manufacturer": "TechxArtisan",
                                    "serial_num": "OP123456",
                                    "location_id": "0x00121000"
                                },
                                {
                                    "_name": "KVM-GO",
                                    "vendor_id": "0x345f",
                                    "product_id": "0x2132",
                                    "location_id": "0x00122000"
                                }
                            ]
                        },
                        {
                            "_name": "USB Serial",
                            "vendor_id": "0x1a86  (WCH)",
                            "product_id": "0xfe0c",
                            "location_id": "0x00140000"
                        }
                    ]
                }
            ]
        });

        let devices = parse_system_profiler_usb(&sample);
        assert_eq!(devices.len(), 4);
        assert_eq!(devices[0].vendor_id, 0x05E3);
        assert_eq!(devices[1].vendor_id, 0x534D);
        assert_eq!(devices[1].product_id, 0x2109);
        assert_eq!(devices[1].name, "Openterface Mini-KVM");
        assert_eq!(devices[1].serial_number, "OP123456");
        assert_eq!(devices[2].vendor_id, 0x345F);
        assert_eq!(devices[2].product_id, 0x2132);
        assert_eq!(devices[3].vendor_id, 0x1A86);
        assert_eq!(devices[3].product_id, 0xFE0C);
        assert!(devices.iter().all(|d| d.backend == "system_profiler"));
    }

    #[test]
    fn parses_windows_pnp_json_single_and_array() {
        let single = json!({
            "Name": "USB Serial Device (COM3)",
            "PNPDeviceID": "USB\\VID_1A86&PID_FE0C\\5&2A1B3C4D&0&2",
            "Manufacturer": "WCH"
        });
        let devices = parse_windows_pnp_json(&single);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].vendor_id, 0x1A86);
        assert_eq!(devices[0].product_id, 0xFE0C);
        assert_eq!(devices[0].location, "5&2A1B3C4D&0&2");

        let array = json!([
            { "Name": "Openterface Mini-KVM", "PNPDeviceID": "USB\\VID_534D&PID_2109\\6&ABC", "Manufacturer": "TechxArtisan" },
            { "Name": "Unrelated", "PNPDeviceID": "HID\\VID_046D&PID_C52B\\7&XYZ", "Manufacturer": "Logitech" }
        ]);
        let devices = parse_windows_pnp_json(&array);
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].vendor_id, 0x534D);
        assert_eq!(devices[1].vendor_id, 0x046D);
    }

    #[test]
    fn parses_ioreg_text_output() {
        let sample = r#"+-o USB2 Hub@02100000  <class IOUSBHostDevice, id 0x100000a46, registered, matched, active, busy 0 (790 ms), retain 28>
  | {
  |   "kUSBSerialNumberString" = "7423J07"
  |   "USB Serial Number" = "7423J07"
  |   "USB Vendor Name" = "Apple"
  |   "USB Product Name" = "USB2 Hub"
  |   "idVendor" = 1452
  |   "idProduct" = 32779
  |   "locationID" = 34603008
  | }
  |
  +-o AppleUSB20Hub@02100000  <class AppleUSB20Hub, id 0x100000a49, registered, matched, active, busy 0 (778 ms), retain 15>
  | | {
  | |   "IOClass" = "AppleUSB20Hub"
  | | }
  | |
  | +-o Openterface Mini-KVM@02110000  <class IOUSBHostDevice, id 0x100000b01, registered, matched, active, busy 0 (12 ms), retain 12>
  | | | {
  | | |   "USB Vendor Name" = "TechxArtisan"
  | | |   "USB Product Name" = "Openterface Mini-KVM"
  | | |   "USB Serial Number" = "OP123456"
  | | |   "idVendor" = 21325
  | | |   "idProduct" = 8457
  | | | }
  | | |
+-o KVM-GO@02200000  <class IOUSBHostDevice, id 0x100000b02, registered, matched, active, busy 0 (5 ms), retain 12>
  | {
  |   "kUSBProductString" = "KVM-GO"
  |   "kUSBVendorString" = "TechxArtisan"
  |   "idVendor" = 0x345f
  |   "idProduct" = 0x2132
  |   "locationID" = 0x02200000
  | }
"#;
        let devices = parse_ioreg_usb(sample);
        assert_eq!(devices.len(), 3);

        let hub = &devices[0];
        assert_eq!(hub.vendor_id, 0x05AC);
        assert_eq!(hub.product_id, 0x800B);
        assert_eq!(hub.name, "USB2 Hub");
        assert_eq!(hub.manufacturer, "Apple");
        assert_eq!(hub.serial_number, "7423J07");
        assert_eq!(hub.location, "02100000");
        assert_eq!(hub.backend, "ioreg");

        // Nested IOUSBHostDevice child inside a hub is found too.
        let mini = &devices[1];
        assert_eq!(mini.vendor_id, 0x534D);
        assert_eq!(mini.product_id, 0x2109);
        assert_eq!(mini.name, "Openterface Mini-KVM");
        assert_eq!(mini.manufacturer, "TechxArtisan");
        assert_eq!(mini.serial_number, "OP123456");
        assert_eq!(mini.location, "02110000");

        let gen3 = &devices[2];
        assert_eq!(gen3.vendor_id, 0x345F);
        assert_eq!(gen3.product_id, 0x2132);
        assert_eq!(gen3.name, "KVM-GO");
        assert_eq!(gen3.manufacturer, "TechxArtisan");
        assert_eq!(gen3.location, "02200000");

        assert!(parse_ioreg_usb("").is_empty());
        assert!(parse_ioreg_usb("+-o Foo  <class SomethingElse>\n  | {\n  | }\n").is_empty());
    }
}
