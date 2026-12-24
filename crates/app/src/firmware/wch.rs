//! WCH control-chip USB ISP flashing, ported from the Openterface_QT
//! `WCHFlasher` / `WCHUSBTransport` / `WCHHexParser` / `WCHDevice` sources.
//!
//! The protocol engine is generic over [`WchTransport`] so the complete
//! identify → unprotect → erase → program → verify → reset flow can be
//! exercised in unit tests without hardware.

// Protocol constants and helpers mirror the QT sources; some are exercised
// only by the unit-test mocks.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use rusb::{DeviceHandle, GlobalContext};

pub const WCH_VID: u16 = 0x4348;
pub const WCH_PID: u16 = 0x55E0;
pub const WCH_INTERFACE: u8 = 0;
pub const WCH_BULK_OUT: u8 = 0x02;
pub const WCH_BULK_IN: u8 = 0x82;
pub const WCH_TIMEOUT_MS: u64 = 5_000;
pub const WCH_MAX_PACKET: usize = 64;

pub const CMD_IDENTIFY: u8 = 0xA1;
pub const CMD_ISP_END: u8 = 0xA2;
pub const CMD_ISP_KEY: u8 = 0xA3;
pub const CMD_ERASE: u8 = 0xA4;
pub const CMD_PROGRAM: u8 = 0xA5;
pub const CMD_VERIFY: u8 = 0xA6;
pub const CMD_READ_CONFIG: u8 = 0xA7;
pub const CMD_WRITE_CONFIG: u8 = 0xA8;
pub const CMD_DATA_ERASE: u8 = 0xA9;
pub const CMD_DATA_PROGRAM: u8 = 0xAA;
pub const CMD_DATA_READ: u8 = 0xAB;
pub const CMD_WRITE_OTP: u8 = 0xC3;
pub const CMD_READ_OTP: u8 = 0xC4;
pub const CMD_SET_BAUD: u8 = 0xC5;

pub const SECTOR_SIZE: usize = 1024;
pub const PROGRAM_CHUNK_SIZE: usize = 56;
pub const CFG_MASK_RDPR_USER_DATA_WPR: u8 = 0x07;
pub const CFG_MASK_ALL: u8 = 0x1F;

/// Build a raw ISP request packet `[cmd][len_lo][len_hi][payload...]`.
pub fn make_packet(cmd: u8, payload: &[u8]) -> Vec<u8> {
    let mut packet = Vec::with_capacity(3 + payload.len());
    packet.push(cmd);
    packet.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    packet.extend_from_slice(payload);
    packet
}

/// `Identify` request carrying the optional device ID / device type echo.
pub fn identify_packet(device_id: u8, device_type: u8) -> Vec<u8> {
    let mut payload = Vec::with_capacity(18);
    payload.push(device_id);
    payload.push(device_type);
    payload.extend_from_slice(b"MCU ISP & WCH.CN");
    make_packet(CMD_IDENTIFY, &payload)
}

/// `IspEnd` request. `reason` 1 = user firmware reset.
pub fn isp_end_packet(reason: u8) -> Vec<u8> {
    make_packet(CMD_ISP_END, &[reason])
}

/// `IspKey` request (30 zero bytes in the standard flow).
pub fn isp_key_packet(key: &[u8]) -> Vec<u8> {
    make_packet(CMD_ISP_KEY, key)
}

/// `Erase` request erasing `sectors` 1 KiB sectors.
pub fn erase_packet(sectors: u32) -> Vec<u8> {
    make_packet(CMD_ERASE, &sectors.to_le_bytes())
}

/// `DataErase` request.
pub fn data_erase_packet(sectors: u16) -> Vec<u8> {
    make_packet(CMD_DATA_ERASE, &sectors.to_le_bytes())
}

/// `Program` request writing (already XOR-encrypted) `data` at `address`.
pub fn program_packet(address: u32, padding: u8, data: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(5 + data.len());
    payload.extend_from_slice(&address.to_le_bytes());
    payload.push(padding);
    payload.extend_from_slice(data);
    make_packet(CMD_PROGRAM, &payload)
}

/// `Verify` request for (already XOR-encrypted) `data` at `address`.
pub fn verify_packet(address: u32, padding: u8, data: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(5 + data.len());
    payload.extend_from_slice(&address.to_le_bytes());
    payload.push(padding);
    payload.extend_from_slice(data);
    make_packet(CMD_VERIFY, &payload)
}

/// `ReadConfig` request for the given config bit mask.
pub fn read_config_packet(bit_mask: u8) -> Vec<u8> {
    make_packet(CMD_READ_CONFIG, &[bit_mask, 0])
}

/// `WriteConfig` request carrying the 12-byte config block.
pub fn write_config_packet(bit_mask: u8, data: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(2 + data.len());
    payload.push(bit_mask);
    payload.push(0);
    payload.extend_from_slice(data);
    make_packet(CMD_WRITE_CONFIG, &payload)
}

/// `DataRead` request.
pub fn data_read_packet(address: u32, length: u16) -> Vec<u8> {
    let mut payload = Vec::with_capacity(6);
    payload.extend_from_slice(&address.to_le_bytes());
    payload.extend_from_slice(&length.to_le_bytes());
    make_packet(CMD_DATA_READ, &payload)
}

/// Parsed ISP response: `[cmd][status][len_lo][len_hi][payload...]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WchResponse {
    pub status: u8,
    pub payload: Vec<u8>,
}

impl WchResponse {
    pub fn parse(raw: &[u8]) -> Option<Self> {
        if raw.len() < 4 {
            return None;
        }
        let len = u16::from_le_bytes([raw[2], raw[3]]) as usize;
        if raw.len() < 4 + len {
            return None;
        }
        Some(Self {
            status: raw[1],
            payload: raw[4..4 + len].to_vec(),
        })
    }

    pub fn ok(&self) -> bool {
        self.status == 0
    }
}

/// One entry of the WCH chip database (`WCHDevice.cpp` `s_chips`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WchChip {
    pub name: &'static str,
    pub chip_id: u8,
    pub device_type: u8,
    pub flash_size: u32,
    pub eeprom_size: u32,
    pub uid_size: usize,
    pub supports_code_flash_protect: bool,
    pub alt_chip_id: u8,
}

const fn chip(
    name: &'static str,
    chip_id: u8,
    device_type: u8,
    flash_size: u32,
    eeprom_size: u32,
    uid_size: usize,
    supports_code_flash_protect: bool,
) -> WchChip {
    WchChip {
        name,
        chip_id,
        device_type,
        flash_size,
        eeprom_size,
        uid_size,
        supports_code_flash_protect,
        alt_chip_id: 0,
    }
}

const K: u32 = 1024;

/// Chip database copied from Openterface_QT `WCHDevice.cpp`.
pub const WCH_CHIPS: &[WchChip] = &[
    // CH55x
    chip("CH551", 0x51, 0x11, 10 * K, 128, 4, false),
    chip("CH552", 0x52, 0x11, 14 * K, 128, 4, false),
    chip("CH554", 0x54, 0x11, 14 * K, 128, 4, false),
    // CH57x
    chip("CH571", 0x71, 0x13, 192 * K, 32 * K, 8, false),
    chip("CH573", 0x73, 0x13, 448 * K, 32 * K, 8, false),
    // CH32F103
    chip("CH32F103C6", 0x32, 0x14, 32 * K, 0, 8, false),
    chip("CH32F103C8", 0x33, 0x14, 64 * K, 0, 8, false),
    // CH32V103
    chip("CH32V103C6", 0x32, 0x15, 32 * K, 0, 8, false),
    chip("CH32V103C8", 0x33, 0x15, 64 * K, 0, 8, false),
    // CH58x
    chip("CH581", 0x81, 0x16, 192 * K, 32 * K, 8, false),
    chip("CH582", 0x82, 0x16, 448 * K, 32 * K, 8, false),
    chip("CH583", 0x83, 0x16, 448 * K, 32 * K, 8, false),
    // CH32V30x
    chip("CH32V305RB", 0x50, 0x17, 128 * K, 2 * K, 8, true),
    chip("CH32V307VC", 0x70, 0x17, 256 * K, 2 * K, 8, true),
    chip("CH32V307WC", 0x73, 0x17, 256 * K, 2 * K, 8, true),
    // CH32F20x
    chip("CH32F205RB", 0x50, 0x18, 128 * K, 0, 8, true),
    chip("CH32F208WB", 0x80, 0x18, 128 * K, 0, 8, true),
    chip("CH32F208RB", 0x81, 0x18, 128 * K, 0, 8, true),
    // CH32V20x
    chip("CH32V203C6", 0x33, 0x19, 32 * K, 10 * K, 8, true),
    chip("CH32V203C8", 0x30, 0x19, 64 * K, 10 * K, 8, true),
    chip("CH32V203K8", 0x32, 0x19, 64 * K, 10 * K, 8, true),
    chip("CH32V203RB", 0x34, 0x19, 128 * K, 10 * K, 8, true),
    chip("CH32V208WB", 0x80, 0x19, 128 * K, 32 * K, 8, true),
    chip("CH32V208RB", 0x81, 0x19, 128 * K, 32 * K, 8, true),
    chip("CH32V208CB", 0x82, 0x19, 128 * K, 32 * K, 8, true),
    chip("CH32V208GB", 0x83, 0x19, 128 * K, 32 * K, 8, true),
    // CH56x
    chip("CH561", 0x61, 0x10, 64 * K, 28 * K, 8, false),
    chip("CH563", 0x63, 0x10, 224 * K, 28 * K, 8, false),
    chip("CH565", 0x65, 0x10, 448 * K, 32 * K, 8, false),
    // CH59x
    chip("CH591", 0x91, 0x22, 192 * K, 32 * K, 8, false),
    chip("CH592", 0x92, 0x22, 448 * K, 32 * K, 8, false),
    // CH32F20x Compact
    chip("CH32F203C8(D6)", 0x30, 0x20, 64 * K, 0, 8, true),
    // CH32V00x
    chip("CH32V002F4", 0x20, 0x21, 16 * K, 0, 8, false),
    chip("CH32V003A4", 0x32, 0x21, 16 * K, 0, 8, false),
    // CH32X03x
    chip("CH32X035C8", 0x51, 0x23, 62 * K, 2 * K, 8, true),
    chip("CH32X035R8", 0x50, 0x23, 62 * K, 2 * K, 8, true),
    // CH643
    chip("CH643", 0x30, 0x24, 62 * K, 0, 8, true),
    // CH32L103
    chip("CH32L103C8", 0x30, 0x25, 64 * K, 2 * K, 8, true),
];

/// Find the chip description for a raw `(chipID, deviceType)` pair using the
/// same four-pass fallback order as `WCHDevice::findChip`.
pub fn find_chip(chip_id: u8, device_type: u8) -> Result<WchChip, String> {
    // 1. Exact chipID + deviceType.
    if let Some(found) = WCH_CHIPS
        .iter()
        .find(|entry| entry.chip_id == chip_id && entry.device_type == device_type)
    {
        return Ok(*found);
    }
    // 2. Alternate chipID + deviceType.
    if let Some(found) = WCH_CHIPS.iter().find(|entry| {
        entry.alt_chip_id != 0 && entry.alt_chip_id == chip_id && entry.device_type == device_type
    }) {
        let mut chip = *found;
        chip.chip_id = chip_id;
        return Ok(chip);
    }
    // 3. chipID only.
    if let Some(found) = WCH_CHIPS.iter().find(|entry| entry.chip_id == chip_id) {
        let mut chip = *found;
        chip.chip_id = chip_id;
        chip.device_type = device_type;
        return Ok(chip);
    }
    // 4. deviceType only: keep family parameters under a synthetic name.
    if let Some(found) = WCH_CHIPS
        .iter()
        .find(|entry| entry.device_type == device_type)
    {
        let mut chip = *found;
        let name: &'static str =
            Box::leak(format!("Unknown-0x{chip_id:02X}/DT-{device_type:02X}").into_boxed_str());
        chip.name = name;
        chip.chip_id = chip_id;
        chip.device_type = device_type;
        return Ok(chip);
    }
    Err(format!(
        "Unknown chip: chipID=0x{chip_id:02X} deviceType=0x{device_type:02X}"
    ))
}

// ---------------------------------------------------------------------------
// Intel HEX / raw binary parsing
// ---------------------------------------------------------------------------

/// True when the data starts with the Intel HEX record marker `':'`.
pub fn is_intel_hex(data: &[u8]) -> bool {
    data.first() == Some(&b':')
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn hex_byte_at(line: &[u8], offset: usize) -> Result<u8, String> {
    if offset + 2 > line.len() {
        return Err("Intel HEX record truncated".to_string());
    }
    let hi =
        hex_nibble(line[offset]).ok_or_else(|| "Invalid hex character in record".to_string())?;
    let lo = hex_nibble(line[offset + 1])
        .ok_or_else(|| "Invalid hex character in record".to_string())?;
    Ok((hi << 4) | lo)
}

/// Parse a firmware image: `.bin` data is returned as-is, Intel HEX is
/// decoded into a contiguous byte vector starting at the lowest data address
/// (holes filled with `0x00`), matching `WCHHexParser::parseData`.
pub fn parse_firmware_data(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.is_empty() {
        return Err("Firmware data is empty".to_string());
    }
    if !is_intel_hex(data) {
        return Ok(data.to_vec());
    }

    let mut segments: BTreeMap<u32, u8> = BTreeMap::new();
    let mut base_address: u32 = 0;

    for raw_line in data.split(|&b| b == b'\n') {
        let mut end = raw_line.len();
        while end > 0 && (raw_line[end - 1] == b'\r' || raw_line[end - 1] == b'\n') {
            end -= 1;
        }
        let line = &raw_line[..end];
        if line.is_empty() {
            continue;
        }
        if line[0] != b':' {
            return Err("Invalid Intel HEX record (no ':')".to_string());
        }
        if line.len() < 11 {
            return Err("Intel HEX record too short".to_string());
        }
        let byte_count = hex_byte_at(line, 1)? as usize;
        if line.len() < 11 + byte_count * 2 {
            return Err("Intel HEX record truncated".to_string());
        }
        let address_hi = hex_byte_at(line, 3)? as u32;
        let address_lo = hex_byte_at(line, 5)? as u32;
        let address = (address_hi << 8) | address_lo;
        let record_type = hex_byte_at(line, 7)?;

        // Checksum over byteCount + address + recordType + data.
        let mut sum: u8 = 0;
        for index in 0..(4 + byte_count) {
            sum = sum.wrapping_add(hex_byte_at(line, 1 + index * 2)?);
        }
        let expected = hex_byte_at(line, 9 + byte_count * 2)?;
        if sum.wrapping_neg() != expected {
            return Err("Intel HEX checksum mismatch".to_string());
        }

        match record_type {
            0x00 => {
                for index in 0..byte_count {
                    let value = hex_byte_at(line, 9 + index * 2)?;
                    segments.insert(
                        base_address
                            .wrapping_add(address)
                            .wrapping_add(index as u32),
                        value,
                    );
                }
            }
            0x01 => break,
            0x02 => {
                if byte_count != 2 {
                    return Err("Invalid Intel HEX extended segment address record".to_string());
                }
                let seg = ((hex_byte_at(line, 9)? as u32) << 8) | hex_byte_at(line, 11)? as u32;
                base_address = seg << 4;
            }
            0x04 => {
                if byte_count != 2 {
                    return Err("Invalid Intel HEX extended linear address record".to_string());
                }
                let upper = ((hex_byte_at(line, 9)? as u32) << 8) | hex_byte_at(line, 11)? as u32;
                base_address = upper << 16;
            }
            _ => {}
        }
    }

    let (&min_addr, _) = segments
        .iter()
        .next()
        .ok_or_else(|| "No data records found in Intel HEX file".to_string())?;
    let (&max_addr, _) = segments.iter().next_back().unwrap();
    let length = (max_addr - min_addr) as usize + 1;
    let mut output = vec![0u8; length];
    for (address, value) in segments {
        output[(address - min_addr) as usize] = value;
    }
    Ok(output)
}

/// Read a firmware file from disk and decode it (`.bin` or Intel HEX).
pub fn load_firmware_file(path: &std::path::Path) -> Result<Vec<u8>, String> {
    let data = std::fs::read(path)
        .map_err(|error| format!("Cannot open file: {} ({error})", path.display()))?;
    parse_firmware_data(&data)
}

/// Pad `firmware` with `0x00` up to the next 1 KiB sector boundary.
pub fn extend_firmware_to_sector_boundary(firmware: &[u8]) -> Vec<u8> {
    let remainder = firmware.len() % SECTOR_SIZE;
    if remainder == 0 {
        return firmware.to_vec();
    }
    let mut extended = firmware.to_vec();
    extended.extend(std::iter::repeat_n(0u8, SECTOR_SIZE - remainder));
    extended
}

// ---------------------------------------------------------------------------
// USB transport
// ---------------------------------------------------------------------------

/// Transport abstraction for the WCH ISP bulk protocol.
pub trait WchTransport {
    /// Send one request packet and read a single 64-byte response packet.
    fn transfer(&mut self, packet: &[u8]) -> Result<Vec<u8>, String>;
    /// Close the underlying device handle (kept for reopening).
    fn close(&mut self);
    /// Re-open a device matching the previously opened bus/address (or the
    /// first available WCH ISP device when that address is gone).
    fn reopen(&mut self) -> Result<(), String>;
    fn is_open(&self) -> bool;
}

/// Format a `rusb` error in the `LIBUSB_ERROR_*` style used by Openterface_QT
/// so the UI's Linux udev permission hint triggers on `LIBUSB_ERROR_ACCESS`.
pub fn libusb_error_name(error: rusb::Error) -> String {
    use rusb::Error::*;
    match error {
        Io => "LIBUSB_ERROR_IO".to_string(),
        InvalidParam => "LIBUSB_ERROR_INVALID_PARAM".to_string(),
        Access => {
            "LIBUSB_ERROR_ACCESS (access denied; check USB permissions / udev rules)".to_string()
        }
        NoDevice => "LIBUSB_ERROR_NO_DEVICE".to_string(),
        NotFound => "LIBUSB_ERROR_NOT_FOUND".to_string(),
        Busy => "LIBUSB_ERROR_BUSY".to_string(),
        Timeout => "LIBUSB_ERROR_TIMEOUT".to_string(),
        Overflow => "LIBUSB_ERROR_OVERFLOW".to_string(),
        Pipe => "LIBUSB_ERROR_PIPE".to_string(),
        Interrupted => "LIBUSB_ERROR_INTERRUPTED".to_string(),
        NoMem => "LIBUSB_ERROR_NO_MEM".to_string(),
        NotSupported => "LIBUSB_ERROR_NOT_SUPPORTED".to_string(),
        BadDescriptor => "LIBUSB_ERROR_BAD_DESCRIPTOR".to_string(),
        Other => "LIBUSB_ERROR_OTHER".to_string(),
    }
}

struct OpenOptions {
    bus: Option<u8>,
    address: Option<u8>,
}

fn open_wch_handle(options: OpenOptions) -> Result<(u8, u8, DeviceHandle<GlobalContext>), String> {
    let devices = rusb::devices()
        .map_err(|error| format!("libusb_init failed: {}", libusb_error_name(error)))?;
    let mut matches: Vec<(u8, u8, rusb::Device<GlobalContext>)> = Vec::new();
    for device in devices.iter() {
        let descriptor = match device.device_descriptor() {
            Ok(descriptor) => descriptor,
            Err(_) => continue,
        };
        if descriptor.vendor_id() != WCH_VID || descriptor.product_id() != WCH_PID {
            continue;
        }
        let bus = device.bus_number();
        let address = device.address();
        if let Some(expected_bus) = options.bus {
            if bus != expected_bus {
                continue;
            }
        }
        if let Some(expected_address) = options.address {
            if address != expected_address {
                continue;
            }
        }
        matches.push((bus, address, device));
    }
    if options.bus.is_some() && options.address.is_some() && matches.is_empty() {
        return Err("Device not found. It may have been disconnected.".to_string());
    }
    let (bus, address, device) = matches
        .into_iter()
        .next()
        .ok_or_else(|| "No WCH ISP device found".to_string())?;
    let handle = device
        .open()
        .map_err(|error| format!("libusb_open failed: {}", libusb_error_name(error)))?;
    // Qt calls libusb_set_configuration(handle, 1) and ignores LIBUSB_ERROR_BUSY.
    // rusb exposes the same call as set_active_configuration.
    if let Err(error) = handle.set_active_configuration(1) {
        if error != rusb::Error::Busy {
            let message = format!(
                "libusb_set_configuration failed: {}",
                libusb_error_name(error)
            );
            return Err(message);
        }
    }
    handle.claim_interface(WCH_INTERFACE).map_err(|error| {
        format!(
            "libusb_claim_interface failed: {}",
            libusb_error_name(error)
        )
    })?;
    Ok((bus, address, handle))
}

/// Scanned WCH ISP device entry with the Qt-style display label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WchScanEntry {
    pub bus: u8,
    pub address: u8,
    pub display: String,
}

/// Enumerate USB devices with the WCH ISP bootloader VID/PID.
pub fn scan_devices() -> Result<Vec<WchScanEntry>, String> {
    let devices = rusb::devices()
        .map_err(|error| format!("libusb_init failed: {}", libusb_error_name(error)))?;
    let mut entries = Vec::new();
    let mut index = 0usize;
    for device in devices.iter() {
        let descriptor = match device.device_descriptor() {
            Ok(descriptor) => descriptor,
            Err(_) => continue,
        };
        if descriptor.vendor_id() != WCH_VID || descriptor.product_id() != WCH_PID {
            continue;
        }
        let bus = device.bus_number();
        let address = device.address();
        let display = format!(
            "WCH ISP Device {index} (VID=0x{WCH_VID:04x} PID=0x{WCH_PID:04x} Bus={bus} Addr={address})"
        );
        entries.push(WchScanEntry {
            bus,
            address,
            display,
        });
        index += 1;
    }
    Ok(entries)
}

/// libusb-backed bulk transport for WCH ISP bootloaders.
pub struct WchUsbTransport {
    handle: Option<DeviceHandle<GlobalContext>>,
    bus: Option<u8>,
    address: Option<u8>,
}

impl WchUsbTransport {
    /// Open the device at `(bus, address)`, or the first WCH ISP device when
    /// either is `None`.
    pub fn open(bus: Option<u8>, address: Option<u8>) -> Result<Self, String> {
        let (bus, address, handle) = open_wch_handle(OpenOptions { bus, address })?;
        Ok(Self {
            handle: Some(handle),
            bus: Some(bus),
            address: Some(address),
        })
    }
}

impl WchTransport for WchUsbTransport {
    fn transfer(&mut self, packet: &[u8]) -> Result<Vec<u8>, String> {
        let handle = self
            .handle
            .as_ref()
            .ok_or_else(|| "Transport is not open".to_string())?;
        let timeout = Duration::from_millis(WCH_TIMEOUT_MS);
        let written = handle
            .write_bulk(WCH_BULK_OUT, packet, timeout)
            .map_err(|error| format!("Bulk write failed: {}", libusb_error_name(error)))?;
        if written != packet.len() {
            return Err("Bulk write: incomplete transfer".to_string());
        }
        std::thread::sleep(Duration::from_micros(1));
        let mut buffer = [0u8; WCH_MAX_PACKET];
        let received = handle
            .read_bulk(WCH_BULK_IN, &mut buffer, timeout)
            .map_err(|error| format!("Bulk read failed: {}", libusb_error_name(error)))?;
        let len = received.min(WCH_MAX_PACKET);
        Ok(buffer[..len].to_vec())
    }

    fn close(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.release_interface(WCH_INTERFACE);
        }
    }

    fn reopen(&mut self) -> Result<(), String> {
        self.close();
        let result = open_wch_handle(OpenOptions {
            bus: self.bus,
            address: self.address,
        })
        .or_else(|_| {
            open_wch_handle(OpenOptions {
                bus: None,
                address: None,
            })
        });
        match result {
            Ok((bus, address, handle)) => {
                self.bus = Some(bus);
                self.address = Some(address);
                self.handle = Some(handle);
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn is_open(&self) -> bool {
        self.handle.is_some()
    }
}

impl Drop for WchUsbTransport {
    fn drop(&mut self) {
        self.close();
    }
}

// ---------------------------------------------------------------------------
// Flasher
// ---------------------------------------------------------------------------

/// Milestone stages reported while flashing (mirrors the Qt worker messages).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WchStage {
    CheckingProtection,
    Unprotecting,
    Erasing,
    EraseComplete,
    SendingKey,
    Programming { offset: usize, total: usize },
    ProgrammingComplete,
    SendingKeyForVerify,
    Verifying { offset: usize, total: usize },
    VerifyComplete,
    Resetting,
    FlashComplete,
}

impl fmt::Display for WchStage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CheckingProtection => write!(formatter, "Checking flash protection..."),
            Self::Unprotecting => write!(formatter, "Unprotecting flash..."),
            Self::Erasing => write!(formatter, "Erasing flash..."),
            Self::EraseComplete => write!(formatter, "Erase complete"),
            Self::SendingKey => write!(formatter, "Sending ISP key..."),
            Self::Programming { offset, total } => {
                write!(formatter, "Programming: {offset}/{total} bytes")
            }
            Self::ProgrammingComplete => write!(formatter, "Programming complete"),
            Self::SendingKeyForVerify => write!(formatter, "Sending ISP key for verify..."),
            Self::Verifying { offset, total } => {
                write!(formatter, "Verifying: {offset}/{total} bytes")
            }
            Self::VerifyComplete => write!(formatter, "Verify complete"),
            Self::Resetting => write!(formatter, "Resetting device..."),
            Self::FlashComplete => {
                write!(formatter, "Flash complete! Reconnect the device.")
            }
        }
    }
}

/// Delays used between flashing steps; tests use zeroed timings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WchTiming {
    pub erase_delay: Duration,
    pub program_delay: Duration,
    pub reset_delay: Duration,
    pub reconnect_delay: Duration,
}

impl Default for WchTiming {
    fn default() -> Self {
        Self {
            erase_delay: Duration::from_secs(1),
            program_delay: Duration::from_millis(500),
            reset_delay: Duration::from_secs(2),
            reconnect_delay: Duration::from_secs(2),
        }
    }
}

impl WchTiming {
    pub fn instant() -> Self {
        Self {
            erase_delay: Duration::ZERO,
            program_delay: Duration::ZERO,
            reset_delay: Duration::ZERO,
            reconnect_delay: Duration::ZERO,
        }
    }
}

/// Snapshot of the connected chip's identity and configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WchChipReport {
    pub name: String,
    pub flash_size: u32,
    pub eeprom_size: u32,
    pub raw_chip_id: u8,
    pub raw_device_type: u8,
    pub uid: Vec<u8>,
    pub btver: [u8; 4],
    pub code_flash_protected: bool,
    pub supports_code_flash_protect: bool,
}

impl WchChipReport {
    /// Uppercase two-digit hex UID pairs joined with `-`.
    pub fn uid_text(&self) -> String {
        self.uid
            .iter()
            .map(|byte| format!("{byte:02X}"))
            .collect::<Vec<_>>()
            .join("-")
    }

    /// Bootloader version formatted as `{b0:x}{b1:x}.{b2:x}{b3:x}`.
    pub fn bootloader_version(&self) -> String {
        format!(
            "{:x}{:x}.{:x}{:x}",
            self.btver[0], self.btver[1], self.btver[2], self.btver[3]
        )
    }

    /// Multi-line chip information block shown in the UI (Qt `getChipInfo`).
    pub fn info_text(&self) -> String {
        let mut text = format!(
            "Chip: {} (Code Flash: {} KiB",
            self.name,
            self.flash_size / 1024
        );
        if self.eeprom_size > 0 {
            if self.eeprom_size % 1024 == 0 {
                text.push_str(&format!(", EEPROM: {} KiB", self.eeprom_size / 1024));
            } else {
                text.push_str(&format!(", EEPROM: {} B", self.eeprom_size));
            }
        }
        text.push_str(")\n");
        text.push_str(&format!(
            "Device ID: chipID=0x{:02X} deviceType=0x{:02X}\n",
            self.raw_chip_id, self.raw_device_type
        ));
        text.push_str(&format!("UID: {}\n", self.uid_text()));
        text.push_str(&format!("BTVER: {}\n", self.bootloader_version()));
        if self.supports_code_flash_protect {
            text.push_str(&format!(
                "Flash Protected: {}",
                if self.code_flash_protected {
                    "Yes"
                } else {
                    "No"
                }
            ));
        } else {
            // Trim the trailing newline for consistency with Qt's last line.
            text.pop();
        }
        text
    }
}

/// WCH ISP flasher state machine over a [`WchTransport`].
pub struct WchFlasher {
    transport: Box<dyn WchTransport>,
    chip: WchChip,
    raw_chip_id: u8,
    raw_device_type: u8,
    code_flash_protected: bool,
    btver: [u8; 4],
    uid: Vec<u8>,
    xor_key: [u8; 8],
    timing: WchTiming,
}

impl WchFlasher {
    /// Connect using the default timings: identify the chip and read its
    /// configuration.
    pub fn new(transport: Box<dyn WchTransport>) -> Result<Self, String> {
        Self::with_timing(transport, WchTiming::default())
    }

    pub fn with_timing(
        transport: Box<dyn WchTransport>,
        timing: WchTiming,
    ) -> Result<Self, String> {
        if !transport.is_open() {
            return Err("Transport is not open".to_string());
        }
        let placeholder = WCH_CHIPS[0];
        let mut flasher = Self {
            transport,
            chip: placeholder,
            raw_chip_id: 0,
            raw_device_type: 0,
            code_flash_protected: false,
            btver: [0; 4],
            uid: Vec::new(),
            xor_key: [0; 8],
            timing,
        };
        flasher.identify()?;
        flasher.read_config()?;
        flasher.derive_xor_key();
        Ok(flasher)
    }

    pub fn chip(&self) -> WchChip {
        self.chip
    }

    pub fn is_code_flash_protected(&self) -> bool {
        self.code_flash_protected
    }

    pub fn report(&self) -> WchChipReport {
        WchChipReport {
            name: self.chip.name.to_string(),
            flash_size: self.chip.flash_size,
            eeprom_size: self.chip.eeprom_size,
            raw_chip_id: self.raw_chip_id,
            raw_device_type: self.raw_device_type,
            uid: self.uid.clone(),
            btver: self.btver,
            code_flash_protected: self.code_flash_protected,
            supports_code_flash_protect: self.chip.supports_code_flash_protect,
        }
    }

    fn request(&mut self, packet: &[u8]) -> Result<WchResponse, String> {
        let raw = self.transport.transfer(packet)?;
        WchResponse::parse(&raw).ok_or_else(|| "bad response".to_string())
    }

    fn identify(&mut self) -> Result<(), String> {
        let packet = identify_packet(0, 0);
        let response = self
            .request(&packet)
            .map_err(|_| "Identify failed: bad response".to_string())?;
        if !response.ok() {
            return Err("Identify failed: bad response".to_string());
        }
        if response.payload.len() < 2 {
            return Err("Identify failed: response too short".to_string());
        }
        self.raw_chip_id = response.payload[0];
        self.raw_device_type = response.payload[1];
        self.chip = find_chip(self.raw_chip_id, self.raw_device_type)?;
        Ok(())
    }

    fn read_config(&mut self) -> Result<(), String> {
        let packet = read_config_packet(CFG_MASK_ALL);
        let response = self
            .request(&packet)
            .map_err(|_| "ReadConfig failed: bad response".to_string())?;
        if !response.ok() {
            return Err("ReadConfig failed: bad response".to_string());
        }
        if response.payload.len() < 18 {
            return Err("ReadConfig: response too short".to_string());
        }
        let payload = &response.payload;
        self.code_flash_protected = self.chip.supports_code_flash_protect && payload[2] != 0xA5;
        self.btver = [payload[14], payload[15], payload[16], payload[17]];
        let uid_end = (18 + self.chip.uid_size).min(payload.len());
        self.uid = payload[18..uid_end].to_vec();

        // CH32V20x (deviceType 0x19) Flash size depends on SRAM_CODE_MODE.
        if self.chip.device_type == 0x19 {
            let mode = (payload[4] >> 6) & 0x03;
            let is_v4b = (0x80..=0x83).contains(&self.chip.chip_id);
            let new_flash_size: u32 = if is_v4b {
                match mode {
                    0 => 192,
                    1 => 224,
                    2 => 256,
                    _ => 228,
                }
            } else {
                match mode {
                    0 => 128,
                    1 => 144,
                    2 => 160,
                    _ => 160,
                }
            } * 1024;
            if new_flash_size > 0 && new_flash_size != self.chip.flash_size {
                self.chip.flash_size = new_flash_size;
            }
        }
        Ok(())
    }

    fn derive_xor_key(&mut self) {
        let mut sum: u8 = 0;
        for byte in self.uid.iter().take(self.chip.uid_size) {
            sum = sum.wrapping_add(*byte);
        }
        self.xor_key = [sum; 8];
        self.xor_key[7] = self.xor_key[7].wrapping_add(self.chip.chip_id);
    }

    fn xor_chunk(&self, data: &[u8], start_offset: usize) -> Vec<u8> {
        data.iter()
            .enumerate()
            .map(|(index, byte)| byte ^ self.xor_key[(start_offset + index) % 8])
            .collect()
    }

    fn reidentify(&mut self) -> Result<(), String> {
        let packet = identify_packet(self.chip.chip_id, self.chip.device_type);
        let response = self
            .request(&packet)
            .map_err(|_| "Re-identify failed: bad response".to_string())?;
        if !response.ok() {
            return Err("Re-identify failed: bad response".to_string());
        }
        if response.payload.len() < 2 {
            return Err("Re-identify: response too short".to_string());
        }
        if response.payload[0] != self.chip.chip_id {
            return Err("Re-identify: chip ID mismatch".to_string());
        }
        if response.payload[1] != self.chip.device_type {
            return Err("Re-identify: device type mismatch".to_string());
        }
        self.read_config()?;
        self.derive_xor_key();
        Ok(())
    }

    fn unprotect(&mut self) -> Result<(), String> {
        if !self.code_flash_protected {
            return Ok(());
        }
        let packet = read_config_packet(CFG_MASK_RDPR_USER_DATA_WPR);
        let response = self
            .request(&packet)
            .map_err(|_| "Unprotect readConfig failed".to_string())?;
        if !response.ok() {
            return Err("Unprotect readConfig failed".to_string());
        }
        if response.payload.len() < 14 {
            return Err("Unprotect readConfig: response too short".to_string());
        }
        let mut config = response.payload[2..14].to_vec();
        config[0] = 0xA5;
        config[1] = 0x5A;
        for byte in &mut config[8..12] {
            *byte = 0xFF;
        }
        let write = write_config_packet(CFG_MASK_RDPR_USER_DATA_WPR, &config);
        let response = self
            .request(&write)
            .map_err(|_| "Unprotect writeConfig failed".to_string())?;
        if !response.ok() {
            return Err("Unprotect writeConfig failed".to_string());
        }
        self.code_flash_protected = false;

        // Reset, wait for the device to come back and reconnect.
        let _ = self.reset_transport_only();
        self.transport.close();
        let mut reconnected = false;
        for _ in 0..10 {
            std::thread::sleep(self.timing.reconnect_delay);
            if self.transport.reopen().is_err() {
                continue;
            }
            let probe = identify_packet(self.raw_chip_id, self.raw_device_type);
            let matched = match self.transport.transfer(&probe) {
                Ok(raw) => match WchResponse::parse(&raw) {
                    Some(response) => {
                        response.ok()
                            && response.payload.len() >= 2
                            && response.payload[0] == self.raw_chip_id
                            && response.payload[1] == self.raw_device_type
                    }
                    None => false,
                },
                Err(_) => false,
            };
            if matched {
                reconnected = true;
                break;
            }
            self.transport.close();
        }
        if !reconnected {
            return Err("Device did not come back after unprotect reset.".to_string());
        }
        self.read_config()?;
        self.derive_xor_key();
        Ok(())
    }

    /// Erase enough sectors for `firmware_size` bytes plus one spare sector.
    fn erase(&mut self, firmware_size: usize) -> Result<(), String> {
        let sectors = (firmware_size / SECTOR_SIZE + 1) as u32;
        let min_sectors = if self.chip.device_type == 0x10 { 4 } else { 8 };
        let sectors = sectors.max(min_sectors);
        let packet = erase_packet(sectors);
        let response = self
            .request(&packet)
            .map_err(|_| "Erase failed".to_string())?;
        if !response.ok() {
            return Err("Erase failed".to_string());
        }
        Ok(())
    }

    #[allow(dead_code)]
    fn erase_data(&mut self, sectors: u16) -> Result<(), String> {
        if sectors == 0 {
            return Ok(());
        }
        let packet = data_erase_packet(sectors);
        let response = self
            .request(&packet)
            .map_err(|_| "Data flash erase failed".to_string())?;
        if !response.ok() {
            return Err("Data flash erase failed".to_string());
        }
        Ok(())
    }

    fn send_isp_key(&mut self, for_verify: bool) -> Result<Option<WchResponse>, String> {
        let packet = isp_key_packet(&[0u8; 30]);
        let error = if for_verify {
            "ISP key exchange failed (verify phase)"
        } else {
            "ISP key exchange failed"
        };
        let response = self.request(&packet).map_err(|_| error.to_string())?;
        if !response.ok() {
            return Err(error.to_string());
        }
        Ok(Some(response))
    }

    fn program(
        &mut self,
        firmware: &[u8],
        cancel: &dyn Fn() -> bool,
        progress: &mut dyn FnMut(u8, WchStage),
    ) -> Result<(), String> {
        progress(0, WchStage::SendingKey);
        let key_response = self.send_isp_key(false)?;
        if let Some(response) = key_response {
            if !response.payload.is_empty() {
                let expected = self
                    .xor_key
                    .iter()
                    .fold(0u8, |sum, byte| sum.wrapping_add(*byte));
                if response.payload[0] != expected {
                    return Err("ISP key checksum mismatch".to_string());
                }
            }
        }
        let total = firmware.len();
        let total_chunks = total.div_ceil(PROGRAM_CHUNK_SIZE).max(1);
        let mut offset = 0usize;
        let mut chunk_index = 0usize;
        while offset < total {
            if cancel() {
                return Err("Cancelled".to_string());
            }
            let end = (offset + PROGRAM_CHUNK_SIZE).min(total);
            let chunk = &firmware[offset..end];
            let encrypted = self.xor_chunk(chunk, offset);
            let padding = rand_byte();
            let packet = program_packet(offset as u32, padding, &encrypted);
            let response = self
                .request(&packet)
                .map_err(|_| format!("Program failed at offset 0x{offset:x}"))?;
            if !response.ok() {
                return Err(format!("Program failed at offset 0x{offset:x}"));
            }
            offset = end;
            chunk_index += 1;
            let percent = (chunk_index * 50 / total_chunks) as u8;
            progress(percent, WchStage::Programming { offset, total });
        }
        // Final empty program packet at the end offset.
        let padding = rand_byte();
        let packet = program_packet(offset as u32, padding, &[]);
        let response = self
            .request(&packet)
            .map_err(|_| "Final program chunk failed".to_string())?;
        if !response.ok() {
            return Err("Final program chunk failed".to_string());
        }
        progress(50, WchStage::ProgrammingComplete);
        std::thread::sleep(self.timing.program_delay);
        Ok(())
    }

    fn verify(
        &mut self,
        firmware: &[u8],
        cancel: &dyn Fn() -> bool,
        progress: &mut dyn FnMut(u8, WchStage),
    ) -> Result<(), String> {
        progress(50, WchStage::SendingKeyForVerify);
        let _ = self.send_isp_key(true)?;
        let total = firmware.len();
        let total_chunks = total.div_ceil(PROGRAM_CHUNK_SIZE).max(1);
        let mut offset = 0usize;
        let mut chunk_index = 0usize;
        while offset < total {
            if cancel() {
                return Err("Cancelled".to_string());
            }
            let end = (offset + PROGRAM_CHUNK_SIZE).min(total);
            let chunk = &firmware[offset..end];
            let encrypted = self.xor_chunk(chunk, offset);
            let padding = rand_byte();
            let packet = verify_packet(offset as u32, padding, &encrypted);
            let response = self
                .request(&packet)
                .map_err(|_| format!("Verify failed at offset 0x{offset:x}"))?;
            if !response.ok() {
                return Err(format!("Verify failed at offset 0x{offset:x}"));
            }
            let first = response.payload.first().copied();
            if first != Some(0x00) {
                let shown = first
                    .map(|value| format!("0x{value:02x}"))
                    .unwrap_or_else(|| "??".to_string());
                return Err(format!(
                    "Verify MISMATCH at offset 0x{offset:x} (payload[0]={shown})"
                ));
            }
            offset = end;
            chunk_index += 1;
            let percent = (50 + chunk_index * 45 / total_chunks) as u8;
            progress(percent, WchStage::Verifying { offset, total });
        }
        progress(95, WchStage::VerifyComplete);
        Ok(())
    }

    fn reset_transport_only(&mut self) -> Result<(), String> {
        let packet = isp_end_packet(1);
        let _ = self.transport.transfer(&packet);
        std::thread::sleep(self.timing.reset_delay);
        Ok(())
    }

    /// Reset the device and wait the Qt-configured settle delay.
    pub fn reset(&mut self) -> Result<(), String> {
        self.reset_transport_only()
    }

    /// Flash `firmware`: pad to a sector boundary, unprotect if needed, erase,
    /// program, verify and reset. `cancel` is polled between chunks; `progress`
    /// receives percentages (0–100) and milestone stages.
    pub fn flash(
        &mut self,
        firmware: &[u8],
        cancel: &dyn Fn() -> bool,
        progress: &mut dyn FnMut(u8, WchStage),
    ) -> Result<(), String> {
        if firmware.is_empty() {
            return Err("Firmware data is empty".to_string());
        }
        let firmware = extend_firmware_to_sector_boundary(firmware);
        if cancel() {
            return Err("Cancelled".to_string());
        }
        progress(0, WchStage::CheckingProtection);
        if self.code_flash_protected {
            progress(2, WchStage::Unprotecting);
            self.unprotect()?;
        }
        if cancel() {
            return Err("Cancelled".to_string());
        }
        progress(5, WchStage::Erasing);
        self.erase(firmware.len())?;
        progress(10, WchStage::EraseComplete);
        std::thread::sleep(self.timing.erase_delay);
        if cancel() {
            return Err("Cancelled".to_string());
        }
        self.program(&firmware, cancel, progress)?;
        self.verify(&firmware, cancel, progress)?;
        progress(96, WchStage::Resetting);
        self.reset()?;
        progress(100, WchStage::FlashComplete);
        Ok(())
    }
}

/// Small process-global pseudo random byte used as the program/verify padding.
/// Qt uses `QRandomGenerator::global()->bounded(256)`; the padding is not
/// verified, so any varying value is equivalent.
fn rand_byte() -> u8 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static STATE: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);
    let mut current = STATE.load(Ordering::Relaxed);
    loop {
        let mut next = current;
        next ^= next << 13;
        next ^= next >> 7;
        next ^= next << 17;
        match STATE.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return (next & 0xFF) as u8,
            Err(actual) => current = actual,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn response_packet(status: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8, status];
        out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    /// Scripted mock transport recording request packets.
    struct MockTransport {
        open: bool,
        responses: Rc<RefCell<Vec<Vec<u8>>>>,
        sent: Rc<RefCell<Vec<Vec<u8>>>>,
        reopen_attempts: usize,
    }

    impl MockTransport {
        fn new(responses: Vec<Vec<u8>>) -> (Self, Rc<RefCell<Vec<Vec<u8>>>>) {
            let sent = Rc::new(RefCell::new(Vec::new()));
            (
                Self {
                    open: true,
                    responses: Rc::new(RefCell::new(responses)),
                    sent: sent.clone(),
                    reopen_attempts: 0,
                },
                sent,
            )
        }
    }

    impl WchTransport for MockTransport {
        fn transfer(&mut self, packet: &[u8]) -> Result<Vec<u8>, String> {
            self.sent.borrow_mut().push(packet.to_vec());
            if self.responses.borrow().is_empty() {
                // Default command-aware responses: verify chunks report a
                // matching byte, everything else succeeds with empty payload.
                if packet.first() == Some(&CMD_VERIFY) {
                    return Ok(response_packet(0, &[0x00]));
                }
                return Ok(response_packet(0, &[]));
            }
            Ok(self.responses.borrow_mut().remove(0))
        }

        fn close(&mut self) {
            self.open = false;
        }

        fn reopen(&mut self) -> Result<(), String> {
            self.reopen_attempts += 1;
            self.open = true;
            Ok(())
        }

        fn is_open(&self) -> bool {
            self.open
        }
    }

    fn default_responses() -> Vec<Vec<u8>> {
        // Identify (chipID 0x81, deviceType 0x19 -> CH32V208RB)
        let identify = response_packet(0, &[0x81, 0x19]);
        // ReadConfig payload: 18+ bytes; [2]=0xA5 (not protected), btver at 14..18, UID at 18..26
        let mut config = vec![0u8; 26];
        config[2] = 0xA5;
        config[4] = 0x00;
        config[14..18].copy_from_slice(&[0x01, 0x02, 0x03, 0x04]);
        for (index, byte) in config[18..26].iter_mut().enumerate() {
            *byte = 0x10 + index as u8;
        }
        let read_config = response_packet(0, &config);
        vec![identify, read_config]
    }

    #[test]
    fn packet_builders_match_protocol_layout() {
        let identify = identify_packet(0, 0);
        assert_eq!(&identify[..3], &[CMD_IDENTIFY, 18, 0]);
        assert_eq!(&identify[3..5], &[0, 0]);
        assert_eq!(&identify[5..], b"MCU ISP & WCH.CN");

        assert_eq!(isp_end_packet(1), vec![CMD_ISP_END, 1, 0, 1]);
        assert_eq!(erase_packet(8), vec![CMD_ERASE, 4, 0, 8, 0, 0, 0]);
        assert_eq!(data_erase_packet(2), vec![CMD_DATA_ERASE, 2, 0, 2, 0]);
        let program = program_packet(0x12345678, 0xAB, &[1, 2]);
        assert_eq!(
            &program[..9],
            &[CMD_PROGRAM, 7, 0, 0x78, 0x56, 0x34, 0x12, 0xAB, 0x01]
        );
        assert_eq!(program[9], 0x02);
        let verify = verify_packet(0, 0x10, &[]);
        assert_eq!(verify, vec![CMD_VERIFY, 5, 0, 0, 0, 0, 0, 0x10]);
        assert_eq!(
            read_config_packet(0x1F),
            vec![CMD_READ_CONFIG, 2, 0, 0x1F, 0]
        );
        assert_eq!(
            write_config_packet(0x07, &[0xAA]),
            vec![CMD_WRITE_CONFIG, 3, 0, 0x07, 0, 0xAA]
        );
        assert_eq!(
            data_read_packet(0x01020304, 8),
            vec![CMD_DATA_READ, 6, 0, 4, 3, 2, 1, 8, 0]
        );
    }

    #[test]
    fn response_parse_checks_bounds_and_length() {
        assert!(WchResponse::parse(&[0]).is_none());
        assert!(WchResponse::parse(&[0, 0, 0, 1]).is_none());
        let response = WchResponse::parse(&[0x00, 0x00, 0x02, 0x00, 0xAA, 0xBB]).unwrap();
        assert!(response.ok());
        assert_eq!(response.payload, vec![0xAA, 0xBB]);
        let failed = WchResponse::parse(&[0x00, 0x01, 0x00, 0x00]).unwrap();
        assert!(!failed.ok());
        assert!(failed.payload.is_empty());
    }

    #[test]
    fn chip_lookup_matches_exact_and_falls_back() {
        let exact = find_chip(0x81, 0x19).unwrap();
        assert_eq!(exact.name, "CH32V208RB");
        assert!(exact.supports_code_flash_protect);
        assert_eq!(exact.flash_size, 128 * 1024);

        // Same chip ID under a different device type resolves to the first
        // table entry with that chip ID (CH581 precedes CH32V208RB in Qt's
        // table order) with the reported device type patched in.
        let by_id = find_chip(0x81, 0x77).unwrap();
        assert_eq!(by_id.name, "CH581");
        assert_eq!(by_id.device_type, 0x77);

        // Unknown chip ID with known device type keeps family parameters.
        let by_type = find_chip(0xEE, 0x19).unwrap();
        assert_eq!(by_type.name, "Unknown-0xEE/DT-19");
        assert_eq!(by_type.flash_size, 32 * 1024);

        assert!(find_chip(0xEE, 0xEE).is_err());
        assert_eq!(
            find_chip(0xEE, 0xEE).unwrap_err(),
            "Unknown chip: chipID=0xEE deviceType=0xEE"
        );
    }

    #[test]
    fn hex_parser_decodes_data_and_rejects_bad_records() {
        let hex = b":020000040001F9\n:0400000001020304F2\n:00000001FF\n";
        let parsed = parse_firmware_data(hex).unwrap();
        // The parser strips the base address: output starts at the lowest
        // data address and is a contiguous image.
        assert_eq!(parsed.len(), 4);
        assert_eq!(&parsed[..4], &[1, 2, 3, 4]);

        // Raw binary passthrough.
        assert_eq!(parse_firmware_data(&[1, 2, 3]).unwrap(), vec![1, 2, 3]);
        assert_eq!(
            parse_firmware_data(&[]).unwrap_err(),
            "Firmware data is empty"
        );
        // A record line missing ':' inside HEX data is rejected.
        assert_eq!(
            parse_firmware_data(b":0400000001020304F2\nBAD\n").unwrap_err(),
            "Invalid Intel HEX record (no ':')"
        );
        assert_eq!(
            parse_firmware_data(b":00000001FF\n").unwrap_err(),
            "No data records found in Intel HEX file"
        );
        assert_eq!(
            parse_firmware_data(b":020000040001F8\n:00000001FF\n").unwrap_err(),
            "Intel HEX checksum mismatch"
        );
        assert_eq!(
            parse_firmware_data(b":020000040001F9\n").unwrap_err(),
            "No data records found in Intel HEX file"
        );
        assert_eq!(
            parse_firmware_data(b":010000000G00\n").unwrap_err(),
            "Invalid hex character in record"
        );
    }

    #[test]
    fn hex_parser_fills_holes_with_zero_and_uses_minimum_address() {
        // Two data records at 0x0002 and 0x0006, gap stays 0x00.
        let hex = b":02000200AABB97\n:020006001122C5\n:00000001FF\n";
        let parsed = parse_firmware_data(hex).unwrap();
        assert_eq!(parsed, vec![0xAA, 0xBB, 0x00, 0x00, 0x11, 0x22]);
    }

    #[test]
    fn firmware_is_padded_to_sector_boundary() {
        assert_eq!(extend_firmware_to_sector_boundary(&[1, 2, 3]).len(), 1024);
        assert_eq!(extend_firmware_to_sector_boundary(&[1, 2, 3])[3], 0);
        assert_eq!(
            extend_firmware_to_sector_boundary(&vec![7u8; 1024]).len(),
            1024
        );
        assert_eq!(
            extend_firmware_to_sector_boundary(&vec![7u8; 1025]).len(),
            2048
        );
    }

    #[test]
    fn flasher_identifies_chip_and_reports_info() {
        let (transport, _) = MockTransport::new(default_responses());
        let flasher = WchFlasher::with_timing(Box::new(transport), WchTiming::instant()).unwrap();
        assert_eq!(flasher.chip().name, "CH32V208RB");
        assert!(!flasher.is_code_flash_protected());
        let report = flasher.report();
        assert_eq!(report.uid_text(), "10-11-12-13-14-15-16-17");
        assert_eq!(report.bootloader_version(), "12.34");
        let info = report.info_text();
        // deviceType 0x19 with SRAM_CODE_MODE = 00 on a V4B (chipID 0x81)
        // reports a 192 KiB code flash.
        assert!(info.contains("Chip: CH32V208RB (Code Flash: 192 KiB, EEPROM: 32 KiB)"));
        assert!(info.contains("Device ID: chipID=0x81 deviceType=0x19"));
        assert!(info.contains("UID: 10-11-12-13-14-15-16-17"));
        assert!(info.contains("BTVER: 12.34"));
        assert!(info.contains("Flash Protected: No"));
    }

    #[test]
    fn flasher_programs_verifies_and_resets_in_sequence() {
        let responses = default_responses();
        let total = 64usize;
        let mut firmware = vec![0u8; total];
        for (index, byte) in firmware.iter_mut().enumerate() {
            *byte = index as u8;
        }
        let mut expected_xor = vec![0u8; total];
        let uid = [0x10u8, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17];
        let mut key = [uid.iter().fold(0u8, |s, b| s.wrapping_add(*b)); 8];
        key[7] = key[7].wrapping_add(0x81);
        for (index, byte) in firmware.iter().enumerate() {
            expected_xor[index] = byte ^ key[index % 8];
        }

        let (transport, sent) = MockTransport::new(responses);
        let mut flasher =
            WchFlasher::with_timing(Box::new(transport), WchTiming::instant()).unwrap();
        let mut stages = Vec::new();
        flasher
            .flash(&firmware, &|| false, &mut |percent, stage| {
                stages.push((percent, stage));
            })
            .unwrap();

        assert_eq!(stages.last(), Some(&(100, WchStage::FlashComplete)));
        assert!(stages.iter().any(|(_, s)| *s == WchStage::Erasing));

        // 64 bytes are padded to one 1024-byte sector: 19 chunks of 56 bytes.
        let chunks = 1024usize.div_ceil(PROGRAM_CHUNK_SIZE);
        let sent = sent.borrow();
        // After identify + readConfig (2 packets), the first flash packet is erase.
        assert_eq!(sent[2][0], CMD_ERASE);
        assert_eq!(&sent[2][3..7], &8u32.to_le_bytes());
        let program_chunks: Vec<&Vec<u8>> = sent
            .iter()
            .filter(|packet| packet[0] == CMD_PROGRAM)
            .collect();
        assert_eq!(program_chunks.len(), chunks + 1); // data chunks + final empty
        let first = program_chunks[0];
        assert_eq!(&first[3..7], &0u32.to_le_bytes());
        assert_eq!(
            &first[8..8 + PROGRAM_CHUNK_SIZE],
            &expected_xor[..PROGRAM_CHUNK_SIZE]
        );
        // Final program chunk at the padded end offset with empty data.
        let last = program_chunks[chunks];
        assert_eq!(&last[3..7], &1024u32.to_le_bytes());
        assert_eq!(last.len(), 3 + 5);
        let verify_chunks = sent.iter().filter(|packet| packet[0] == CMD_VERIFY).count();
        assert_eq!(verify_chunks, chunks);
        assert_eq!(sent.last().unwrap()[0], CMD_ISP_END);
    }

    #[test]
    fn verify_mismatch_reports_offset_and_value() {
        let mut responses = default_responses();
        responses.push(response_packet(0, &[])); // erase
        responses.push(response_packet(0, &[])); // isp key
        for _ in 0..1024usize.div_ceil(PROGRAM_CHUNK_SIZE) {
            responses.push(response_packet(0, &[])); // program chunks
        }
        responses.push(response_packet(0, &[])); // final empty
        responses.push(response_packet(0, &[])); // verify key
        responses.push(response_packet(0, &[0x55])); // mismatch
        let (transport, _) = MockTransport::new(responses);
        let mut flasher =
            WchFlasher::with_timing(Box::new(transport), WchTiming::instant()).unwrap();
        let error = flasher
            .flash(&[1u8; 16], &|| false, &mut |_, _| {})
            .unwrap_err();
        assert_eq!(error, "Verify MISMATCH at offset 0x0 (payload[0]=0x55)");
    }

    #[test]
    fn flash_refuses_empty_firmware_and_honours_cancel() {
        let (transport, _) = MockTransport::new(default_responses());
        let mut flasher =
            WchFlasher::with_timing(Box::new(transport), WchTiming::instant()).unwrap();
        assert_eq!(
            flasher.flash(&[], &|| false, &mut |_, _| {}).unwrap_err(),
            "Firmware data is empty"
        );
        assert_eq!(
            flasher
                .flash(&[1u8; 8], &|| true, &mut |_, _| {})
                .unwrap_err(),
            "Cancelled"
        );
    }

    #[test]
    fn sram_code_mode_adjusts_ch32v20x_flash_size() {
        // CH32V208 (chipID 0x81, deviceType 0x19), V4B, mode bits = 10 -> 256K
        let mut config = vec![0u8; 26];
        config[2] = 0xA5;
        config[4] = 0b10 << 6;
        let responses = vec![
            response_packet(0, &[0x81, 0x19]),
            response_packet(0, &config),
        ];
        let (transport, _) = MockTransport::new(responses);
        let flasher = WchFlasher::with_timing(Box::new(transport), WchTiming::instant()).unwrap();
        assert_eq!(flasher.chip().flash_size, 256 * 1024);

        // V4C CH32V203 (chipID 0x30, deviceType 0x19), mode bits = 01 -> 144K
        let mut config_v4c = config.clone();
        config_v4c[4] = 0b01 << 6;
        let responses = vec![
            response_packet(0, &[0x30, 0x19]),
            response_packet(0, &config_v4c),
        ];
        let (transport, _) = MockTransport::new(responses);
        let flasher = WchFlasher::with_timing(Box::new(transport), WchTiming::instant()).unwrap();
        assert_eq!(flasher.chip().flash_size, 144 * 1024);
    }
}
