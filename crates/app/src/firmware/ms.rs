//! MS21xx video-chip firmware management, ported from the Openterface_QT
//! `Ms2109Chip` / `Ms2109sChip` / `Ms2130sChip` and `VideoHid` EEPROM code.
//!
//! - MS2109 / MS2109S store firmware in an EEPROM accessed with the `0xE5`
//!   (read) / `0xE6` (write) vendor commands, one byte per feature report.
//! - MS2130S stores firmware in an SPI flash accessed through a connect-mode
//!   dependent register/GPIO/burst protocol (`0xF4` handshake, `0xFB` sector
//!   erase, `0xE7` burst write/read, two-stage soft reset). Backups dump the
//!   whole flash with `0xE7` burst reads and restore the GPIO registers.
//!
//! The protocol engine is generic over [`MsHidTransport`] so all flows are
//! unit-tested with a scripted mock.

// Protocol constants and helpers mirror the QT sources; some are exercised
// only by the unit-test mocks.
#![allow(dead_code)]

use std::time::Duration;

use openterface_kvm_essential_core::{DeviceInfo, HidSession, VideoChipKind};

pub const MS_ADDR_EEPROM: u16 = 0x0000;
pub const MS_ADDR_FIRMWARE_VERSION_0: u16 = 0xCBDC;
pub const MS_ADDR_FIRMWARE_VERSION_1: u16 = 0xCBDD;
pub const MS_ADDR_FIRMWARE_VERSION_2: u16 = 0xCBDE;
pub const MS_ADDR_FIRMWARE_VERSION_3: u16 = 0xCBDF;
pub const MS2130S_ADDR_FIRMWARE_VERSION_0: u16 = 0x1FDC;
pub const MS2130S_ADDR_FIRMWARE_VERSION_1: u16 = 0x1FDD;
pub const MS2130S_ADDR_FIRMWARE_VERSION_2: u16 = 0x1FDE;
pub const MS2130S_ADDR_FIRMWARE_VERSION_3: u16 = 0x1FDF;

pub const MS_CMD_XDATA_WRITE: u8 = 0xB6;
pub const MS_CMD_XDATA_READ: u8 = 0xB5;
pub const MS_CMD_EEPROM_WRITE: u8 = 0xE6;
pub const MS_CMD_EEPROM_READ: u8 = 0xE5;

const MS2130S_SECTOR_SIZE: usize = 4096;
const MS2130S_BURST_PAYLOAD: usize = 4095;
const MS2130S_MAX_BURST: usize = 60 * 1024;

/// HID feature-report transport used by the MS21xx protocol engine.
pub trait MsHidTransport {
    fn send_feature(&mut self, report: &[u8]) -> Result<(), String>;
    fn get_feature(&mut self, buffer: &mut [u8]) -> Result<usize, String>;
    /// Begin a transaction / open the handle. Default no-op for always-open
    /// transports.
    fn open(&mut self) -> Result<(), String> {
        Ok(())
    }
    /// Close the handle (the SPI flash reset flow reopens it afterwards).
    fn close(&mut self) {}
}

/// [`MsHidTransport`] backed by the Core HID session for a [DeviceInfo].
pub struct HidSessionTransport {
    device: DeviceInfo,
    session: HidSession,
}

impl HidSessionTransport {
    /// Create and open an independent HID session on `device`.
    pub fn open(device: &DeviceInfo) -> Result<Self, String> {
        let session = HidSession::create(device).map_err(|error| error.to_string())?;
        session.open().map_err(|error| error.to_string())?;
        Ok(Self {
            device: device.clone(),
            session,
        })
    }
}

impl MsHidTransport for HidSessionTransport {
    fn send_feature(&mut self, report: &[u8]) -> Result<(), String> {
        self.session
            .send_feature_report(report)
            .map_err(|error| error.to_string())
    }

    fn get_feature(&mut self, buffer: &mut [u8]) -> Result<usize, String> {
        self.session
            .get_feature_report(buffer)
            .map_err(|error| error.to_string())
    }

    fn open(&mut self) -> Result<(), String> {
        if self.session.is_open() {
            return Ok(());
        }
        // After an MS2130S soft reset the USB device re-enumerates, so the
        // old IOKit/OS handle cannot be reused: create a fresh session from
        // the stored DeviceInfo and open that instead.
        let session = HidSession::create(&self.device).map_err(|error| error.to_string())?;
        session.open().map_err(|error| error.to_string())?;
        self.session = session;
        Ok(())
    }

    fn close(&mut self) {
        let _ = self.session.close();
    }
}

/// Sleep durations used by the MS protocols (real values mirror Qt; tests use
/// zeroed timings).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MsTiming {
    pub read_retry: Duration,
    pub read_chunk: Duration,
    pub write_chunk: Duration,
    pub mode_probe: Duration,
    pub flash_verify: Duration,
    pub reset_reconnect: Duration,
}

impl Default for MsTiming {
    fn default() -> Self {
        Self {
            read_retry: Duration::from_millis(15),
            read_chunk: Duration::from_millis(5),
            write_chunk: Duration::from_millis(20),
            mode_probe: Duration::from_millis(100),
            flash_verify: Duration::from_millis(100),
            reset_reconnect: Duration::from_millis(100),
        }
    }
}

impl MsTiming {
    pub fn instant() -> Self {
        Self {
            read_retry: Duration::ZERO,
            read_chunk: Duration::ZERO,
            write_chunk: Duration::ZERO,
            mode_probe: Duration::ZERO,
            flash_verify: Duration::ZERO,
            reset_reconnect: Duration::ZERO,
        }
    }
}

/// Milestone stages reported during MS firmware reads and writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsStage {
    DetectingMode,
    InitializingGpio,
    ProbingFlashSize,
    Reading { read: usize, total: usize },
    Erase { index: u32, total: u32 },
    Write { written: usize, total: usize },
    Verifying,
    Resetting,
    Done,
}

impl std::fmt::Display for MsStage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DetectingMode => write!(formatter, "Detecting MS2130S connect mode..."),
            Self::InitializingGpio => write!(formatter, "Initializing flash GPIO..."),
            Self::ProbingFlashSize => write!(formatter, "Probing SPI flash..."),
            Self::Reading { read, total } => {
                write!(formatter, "Reading: {read}/{total} bytes")
            }
            Self::Erase { index, total } => {
                write!(formatter, "Erasing sector {}/{total}...", index + 1)
            }
            Self::Write { written, total } => {
                write!(formatter, "Writing: {written}/{total} bytes")
            }
            Self::Verifying => write!(formatter, "Verifying flash contents..."),
            Self::Resetting => write!(formatter, "Resetting device..."),
            Self::Done => write!(formatter, "Done."),
        }
    }
}

/// Result of a completed MS2130S SPI-flash write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlashOutcome {
    /// All erase/write commands completed without error.
    pub write_complete: bool,
    /// The first 4095 bytes read back matched the firmware image.
    pub verify_passed: bool,
    /// The two-stage soft reset found the device again after stage 1.
    pub soft_reset: bool,
}

/// True for chips whose firmware lives in the byte-wise EEPROM.
pub fn is_eeprom_chip(chip: VideoChipKind) -> bool {
    matches!(chip, VideoChipKind::Ms2109 | VideoChipKind::Ms2109s)
}

// ---------------------------------------------------------------------------
// Feature report helpers
// ---------------------------------------------------------------------------

/// Send `packet` and read `response_len` bytes back. The response buffer is
/// prefixed with the packet's report ID, matching the Core layout.
fn send_receive(
    transport: &mut dyn MsHidTransport,
    packet: &[u8],
    response_len: usize,
) -> Option<Vec<u8>> {
    transport.send_feature(packet).ok()?;
    receive(
        transport,
        packet.first().copied().unwrap_or(0),
        response_len,
    )
}

fn receive(
    transport: &mut dyn MsHidTransport,
    report_id: u8,
    response_len: usize,
) -> Option<Vec<u8>> {
    let mut response = vec![0u8; response_len];
    if !response.is_empty() {
        response[0] = report_id;
    }
    transport.get_feature(&mut response).ok()?;
    Some(response)
}

/// Send a packet; succeed only if the send itself succeeded.
fn send_only(transport: &mut dyn MsHidTransport, packet: &[u8]) -> bool {
    transport.send_feature(packet).is_ok()
}

// ---------------------------------------------------------------------------
// Register access (chip specific strategies)
// ---------------------------------------------------------------------------

/// Read one XDATA register byte from `chip` at `address`.
pub fn read_register(
    transport: &mut dyn MsHidTransport,
    chip: VideoChipKind,
    address: u16,
) -> Option<u8> {
    match chip {
        VideoChipKind::Ms2109 => {
            let mut packet = [0u8; 9];
            packet[1] = MS_CMD_XDATA_READ;
            packet[2] = (address >> 8) as u8;
            packet[3] = address as u8;
            if transport.send_feature(&packet).is_ok() {
                if let Some(response) = receive(transport, 0x00, 9) {
                    return Some(response[4]);
                }
                return None;
            }
            // Retry with report ID 1: value moves to byte 3.
            packet[0] = 0x01;
            if transport.send_feature(&packet).is_ok() {
                if let Some(response) = receive(transport, 0x01, 9) {
                    if !response.is_empty() {
                        return Some(response[3]);
                    }
                }
            }
            None
        }
        VideoChipKind::Ms2109s => {
            // Strategy 1: 11-byte, report ID 0.
            if let Some(response) =
                send_receive(transport, &xdata_read_packet(0x00, 11, address), 11)
            {
                return Some(response[4]);
            }
            // Strategy 2: 11-byte, report ID 1.
            if let Some(response) =
                send_receive(transport, &xdata_read_packet(0x01, 11, address), 11)
            {
                return Some(response[4]);
            }
            // Strategy 3: 65-byte fallback, report ID 0.
            if let Some(response) =
                send_receive(transport, &xdata_read_packet(0x00, 65, address), 65)
            {
                return Some(response[4]);
            }
            None
        }
        VideoChipKind::Ms2130s => {
            // Strategy 1: 11-byte, report ID 1.
            if let Some(response) =
                send_receive(transport, &xdata_read_packet(0x01, 11, address), 11)
            {
                return Some(response[4]);
            }
            // Strategy 2: 11-byte, report ID 0, then retry with report ID 1.
            if let Some(response) =
                send_receive(transport, &xdata_read_packet(0x00, 11, address), 11)
            {
                return Some(response[4]);
            }
            if let Some(response) =
                send_receive(transport, &xdata_read_packet(0x01, 11, address), 11)
            {
                return Some(response[4]);
            }
            // Strategy 3: 65-byte fallback, report ID 0.
            if let Some(response) =
                send_receive(transport, &xdata_read_packet(0x00, 65, address), 65)
            {
                return Some(response[4]);
            }
            None
        }
        VideoChipKind::Unknown => None,
    }
}

fn xdata_read_packet(report_id: u8, len: usize, address: u16) -> Vec<u8> {
    let mut packet = vec![0u8; len];
    packet[0] = report_id;
    packet[1] = MS_CMD_XDATA_READ;
    packet[2] = (address >> 8) as u8;
    packet[3] = address as u8;
    packet
}

/// Write `data` (up to 4 bytes) to XDATA register `address`.
pub fn write_register(
    transport: &mut dyn MsHidTransport,
    chip: VideoChipKind,
    address: u16,
    data: &[u8],
) -> Result<(), String> {
    let copy = data.len().min(4);
    match chip {
        VideoChipKind::Ms2109 | VideoChipKind::Ms2109s => {
            let mut packet = [0u8; 9];
            packet[0] = 0x00;
            packet[1] = MS_CMD_XDATA_WRITE;
            packet[2] = (address >> 8) as u8;
            packet[3] = address as u8;
            packet[4..4 + copy].copy_from_slice(&data[..copy]);
            transport.send_feature(&packet)
        }
        VideoChipKind::Ms2130s => {
            let mut packet = [0u8; 11];
            packet[0] = 0x01;
            packet[1] = MS_CMD_XDATA_WRITE;
            packet[2] = (address >> 8) as u8;
            packet[3] = address as u8;
            packet[4..4 + copy].copy_from_slice(&data[..copy]);
            if transport.send_feature(&packet).is_ok() {
                return Ok(());
            }
            // Fallback: 65-byte packet with report ID 0.
            let mut alt = [0u8; 65];
            alt[0] = 0x00;
            alt[1] = MS_CMD_XDATA_WRITE;
            alt[2] = (address >> 8) as u8;
            alt[3] = address as u8;
            alt[4..4 + copy].copy_from_slice(&data[..copy]);
            transport.send_feature(&alt)
        }
        VideoChipKind::Unknown => Err("Unsupported video chip".to_string()),
    }
}

/// Read the four firmware version bytes and format them as `DDDDDDDD`
/// (each byte as two decimal digits, e.g. `25052210`).
pub fn read_firmware_version(transport: &mut dyn MsHidTransport, chip: VideoChipKind) -> String {
    let base = if chip == VideoChipKind::Ms2130s {
        MS2130S_ADDR_FIRMWARE_VERSION_0
    } else {
        MS_ADDR_FIRMWARE_VERSION_0
    };
    let mut parts = [0u8; 4];
    for (index, part) in parts.iter_mut().enumerate() {
        *part = read_register(transport, chip, base + index as u16).unwrap_or(0);
    }
    format!(
        "{:02}{:02}{:02}{:02}",
        parts[0], parts[1], parts[2], parts[3]
    )
}

// ---------------------------------------------------------------------------
// EEPROM read / write (MS2109, MS2109S)
// ---------------------------------------------------------------------------

fn read_eeprom_chunk(
    transport: &mut dyn MsHidTransport,
    address: u16,
    chunk_size: usize,
) -> Option<Vec<u8>> {
    let mut packet = [0u8; 9];
    packet[1] = MS_CMD_EEPROM_READ;
    packet[2] = (address >> 8) as u8;
    packet[3] = address as u8;
    let response = send_receive(transport, &packet, 9)?;
    let end = (4 + chunk_size).min(response.len());
    if end <= 4 {
        return None;
    }
    Some(response[4..end].to_vec())
}

/// Read `size` bytes of EEPROM starting at `address`, one byte per report with
/// three retries per byte (mirrors `VideoHid::readEeprom`).
pub fn read_eeprom(
    transport: &mut dyn MsHidTransport,
    address: u16,
    size: u32,
    timing: MsTiming,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(u8, MsStage),
) -> Result<Vec<u8>, String> {
    if size == 0 {
        return Ok(Vec::new());
    }
    let mut data = Vec::with_capacity(size as usize);
    let mut read_size: u32 = 0;
    let mut current = address;
    let mut remaining = size;
    while remaining > 0 {
        if cancel() {
            return Err("Cancelled".to_string());
        }
        let chunk_size = 1usize.min(remaining as usize);
        let mut chunk: Option<Vec<u8>> = None;
        let mut retries = 3;
        while retries > 0 && chunk.is_none() {
            chunk = read_eeprom_chunk(transport, current, chunk_size);
            if chunk.is_none() {
                retries -= 1;
                std::thread::sleep(timing.read_retry);
            }
        }
        match chunk {
            Some(bytes) => {
                data.extend_from_slice(&bytes);
                read_size += chunk_size as u32;
                current = current.wrapping_add(chunk_size as u16);
                remaining -= chunk_size as u32;
                let percent = (read_size * 100 / size) as u8;
                progress(
                    percent,
                    MsStage::Reading {
                        read: read_size as usize,
                        total: size as usize,
                    },
                );
                std::thread::sleep(timing.read_chunk);
            }
            None => {
                return Err(format!(
                    "Failed to read chunk from EEPROM at address 0x{current:04x}"
                ));
            }
        }
    }
    Ok(data)
}

/// Read the EEPROM firmware header and return the total firmware size
/// (`u16` big-endian at header bytes 2..4 + 52 bytes of header).
pub fn read_firmware_size(
    transport: &mut dyn MsHidTransport,
    timing: MsTiming,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(u8, MsStage),
) -> Result<u32, String> {
    let header = read_eeprom_quiet(transport, MS_ADDR_EEPROM, 4, timing, cancel, progress)?;
    if header.len() != 4 {
        return Err("Invalid firmware read parameters".to_string());
    }
    let size_bytes = ((header[2] as u32) << 8) | header[3] as u32;
    Ok(size_bytes + 52)
}

/// Read the header used by [`read_firmware_size`] without retry progress
/// callbacks clobbering the caller's progress bar expectation.
fn read_eeprom_quiet(
    transport: &mut dyn MsHidTransport,
    address: u16,
    size: u32,
    timing: MsTiming,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(u8, MsStage),
) -> Result<Vec<u8>, String> {
    read_eeprom(transport, address, size, timing, cancel, progress)
}

/// Back up the full firmware image from EEPROM (header size probe + full read).
pub fn backup_firmware(
    transport: &mut dyn MsHidTransport,
    timing: MsTiming,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(u8, MsStage),
) -> Result<Vec<u8>, String> {
    let size = read_firmware_size(transport, timing, cancel, progress)?;
    if size == 0 {
        return Err("Invalid firmware read parameters".to_string());
    }
    read_eeprom(transport, MS_ADDR_EEPROM, size, timing, cancel, progress)
}

/// Write a firmware image to the EEPROM of an MS2109 / MS2109S chip.
pub fn write_eeprom_firmware(
    transport: &mut dyn MsHidTransport,
    data: &[u8],
    timing: MsTiming,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(u8, MsStage),
) -> Result<(), String> {
    if data.is_empty() {
        return Err("Firmware data is empty".to_string());
    }
    let total = data.len();
    let mut address = MS_ADDR_EEPROM;
    let mut written = 0usize;
    let mut remaining = data;
    let mut last_percent = 0u8;
    while !remaining.is_empty() {
        if cancel() {
            return Err("Cancelled".to_string());
        }
        let take = remaining.len().min(16);
        let chunk = &remaining[..take];
        for (offset, byte) in chunk.iter().enumerate() {
            let chunk_address = address.wrapping_add(offset as u16);
            let mut report = [0u8; 9];
            report[1] = MS_CMD_EEPROM_WRITE;
            report[2] = (chunk_address >> 8) as u8;
            report[3] = chunk_address as u8;
            report[4] = *byte;
            transport.send_feature(&report).map_err(|error| {
                format!("Failed to write chunk to address 0x{chunk_address:04x}: {error}")
            })?;
            written += 1;
            let percent = ((written * 100) / total).clamp(1, 100) as u8;
            if percent != last_percent {
                last_percent = percent;
                progress(percent, MsStage::Write { written, total });
            }
        }
        address = address.wrapping_add(take as u16);
        remaining = &remaining[take..];
        std::thread::sleep(timing.write_chunk);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// MS2130S SPI flash protocol
// ---------------------------------------------------------------------------

/// SPI flash programmer implementing the MS2130S V2/V3 protocol.
struct Ms2130sFlash<'a> {
    transport: &'a mut dyn MsHidTransport,
    timing: MsTiming,
    connect_mode: u8,
    gpio_saved_b0: u8,
    gpio_saved_a0: u8,
    gpio_saved_c7: u8,
    gpio_saved_c8: u8,
    gpio_saved_ca: u8,
    gpio_saved_f01f: u8,
    gpio_saved: bool,
}

impl<'a> Ms2130sFlash<'a> {
    fn new(transport: &'a mut dyn MsHidTransport, timing: MsTiming) -> Self {
        Self {
            transport,
            timing,
            connect_mode: 0,
            gpio_saved_b0: 0,
            gpio_saved_a0: 0,
            gpio_saved_c7: 0,
            gpio_saved_c8: 0,
            gpio_saved_ca: 0,
            gpio_saved_f01f: 0,
            gpio_saved: false,
        }
    }

    fn report_id(&self) -> u8 {
        if self.connect_mode == 1 {
            0x00
        } else {
            0x01
        }
    }

    fn read8_offset(&self) -> usize {
        if self.connect_mode == 2 {
            2
        } else {
            3
        }
    }

    fn read16_offset(&self) -> usize {
        if self.connect_mode == 2 {
            3
        } else {
            4
        }
    }

    fn send(&mut self, packet: &[u8]) -> bool {
        self.transport.send_feature(packet).is_ok()
    }

    fn get9(&mut self, report_id: u8) -> Option<[u8; 9]> {
        let mut buffer = [0u8; 9];
        buffer[0] = report_id;
        self.transport.get_feature(&mut buffer).ok()?;
        Some(buffer)
    }

    fn detect_connect_mode(&mut self) -> u8 {
        // V1 probe: 0xB5/0xFF/0x01, 0xFC/0x01, sleep, 0xB5/0xFF/0x01, read [4].
        let mut set = [0u8; 9];
        set[1] = 0xB5;
        set[2] = 0xFF;
        set[3] = 0x01;
        if self.send(&set) {
            set[1] = 0xFC;
            set[2] = 0x01;
            if self.send(&set) {
                std::thread::sleep(self.timing.mode_probe);
                set[0] = 0x00;
                set[1] = 0xB5;
                set[2] = 0xFF;
                set[3] = 0x01;
                if self.send(&set) {
                    if let Some(get) = self.get9(0x00) {
                        if get[4] == 0x13 {
                            return 1;
                        }
                    }
                }
            }
        }

        // V2/V3 probe.
        let mut set = [0u8; 9];
        set[0] = 0x01;
        set[1] = 0xB5;
        set[2] = 0xFF;
        set[3] = 0x01;
        if !self.send(&set) {
            return 0;
        }
        let Some(get) = self.get9(0x01) else {
            return 0;
        };
        for index in 0..4 {
            if set[index] != get[index] {
                return 2;
            }
        }
        3
    }

    fn initialize_gpio(&mut self) -> Result<(), String> {
        if self.connect_mode == 0 {
            self.connect_mode = self.detect_connect_mode();
            if self.connect_mode == 0 {
                return Err("MS2130S connect mode detection failed".to_string());
            }
        }
        let report_id = self.report_id();

        let read8 = |transport: &mut dyn MsHidTransport, offset: usize, addr: u8| -> Option<u8> {
            let mut packet = [0u8; 9];
            packet[0] = report_id;
            packet[1] = 0xC5;
            packet[2] = addr;
            transport.send_feature(&packet).ok()?;
            let mut response = [0u8; 9];
            response[0] = report_id;
            transport.get_feature(&mut response).ok()?;
            Some(response[offset])
        };
        let write8 = |transport: &mut dyn MsHidTransport, addr: u8, value: u8| -> bool {
            let mut packet = [0u8; 9];
            packet[0] = report_id;
            packet[1] = 0xC6;
            packet[2] = addr;
            packet[3] = value;
            transport.send_feature(&packet).is_ok()
        };

        let read8_offset = self.read8_offset();
        self.gpio_saved_b0 = read8(&mut *self.transport, read8_offset, 0xB0)
            .ok_or_else(|| "MS2130S GPIO init: failed read 0xB0".to_string())?;
        if !write8(&mut *self.transport, 0xB0, self.gpio_saved_b0 & !0x04) {
            return Err("MS2130S GPIO init: failed write 0xB0".to_string());
        }
        self.gpio_saved_a0 = read8(&mut *self.transport, read8_offset, 0xA0)
            .ok_or_else(|| "MS2130S GPIO init: failed read 0xA0".to_string())?;
        if !write8(&mut *self.transport, 0xA0, self.gpio_saved_a0 | 0x04) {
            return Err("MS2130S GPIO init: failed write 0xA0".to_string());
        }
        // Remaining saves are best effort.
        if let Some(value) = read8(&mut *self.transport, read8_offset, 0xC7) {
            self.gpio_saved_c7 = value;
        }
        if !write8(&mut *self.transport, 0xC7, 0xD1) {
            return Err("MS2130S GPIO init: failed write 0xC7".to_string());
        }
        if let Some(value) = read8(&mut *self.transport, read8_offset, 0xC8) {
            self.gpio_saved_c8 = value;
        }
        if !write8(&mut *self.transport, 0xC8, 0xC0) {
            return Err("MS2130S GPIO init: failed write 0xC8".to_string());
        }
        if let Some(value) = read8(&mut *self.transport, read8_offset, 0xCA) {
            self.gpio_saved_ca = value;
        }
        if !write8(&mut *self.transport, 0xCA, 0x00) {
            return Err("MS2130S GPIO init: failed write 0xCA".to_string());
        }

        let read16_offset = self.read16_offset();
        let read16 = |transport: &mut dyn MsHidTransport, addr: u16| -> Option<u8> {
            let mut packet = [0u8; 9];
            packet[0] = report_id;
            packet[1] = 0xB5;
            packet[2] = (addr >> 8) as u8;
            packet[3] = addr as u8;
            transport.send_feature(&packet).ok()?;
            let mut response = [0u8; 9];
            response[0] = report_id;
            transport.get_feature(&mut response).ok()?;
            Some(response[read16_offset])
        };
        let write16 = |transport: &mut dyn MsHidTransport, addr: u16, value: u8| -> bool {
            let mut packet = [0u8; 9];
            packet[0] = report_id;
            packet[1] = 0xB6;
            packet[2] = (addr >> 8) as u8;
            packet[3] = addr as u8;
            packet[4] = value;
            transport.send_feature(&packet).is_ok()
        };

        self.gpio_saved_f01f = read16(&mut *self.transport, 0xF01F)
            .ok_or_else(|| "MS2130S GPIO init: failed read 0xF01F".to_string())?;
        let modified = (self.gpio_saved_f01f | 0x10) & !0x80;
        if !write16(&mut *self.transport, 0xF01F, modified) {
            return Err("MS2130S GPIO init: failed write 0xF01F".to_string());
        }
        self.gpio_saved = true;
        Ok(())
    }

    #[allow(dead_code)]
    fn restore_gpio(&mut self) {
        if !self.gpio_saved {
            return;
        }
        let report_id = self.report_id();
        let write8 = |transport: &mut dyn MsHidTransport, addr: u8, value: u8| {
            let mut packet = [0u8; 9];
            packet[0] = report_id;
            packet[1] = 0xC6;
            packet[2] = addr;
            packet[3] = value;
            let _ = transport.send_feature(&packet);
        };
        let mut packet = [0u8; 9];
        packet[0] = report_id;
        packet[1] = 0xB6;
        packet[2] = (0xF01Fu16 >> 8) as u8;
        packet[3] = 0xF01Fu16 as u8;
        packet[4] = self.gpio_saved_f01f;
        let _ = self.transport.send_feature(&packet);
        write8(&mut *self.transport, 0xCA, self.gpio_saved_ca);
        write8(&mut *self.transport, 0xC8, self.gpio_saved_c8);
        write8(&mut *self.transport, 0xC7, self.gpio_saved_c7);
        write8(&mut *self.transport, 0xA0, self.gpio_saved_a0);
        write8(&mut *self.transport, 0xB0, self.gpio_saved_b0);
        self.gpio_saved = false;
    }

    /// `0xF4` handshake: switches the chip into flash-programming mode and
    /// reports the flash size in bytes (`getData[4..8]` big-endian).
    fn flash_get_size(&mut self) -> Result<u32, String> {
        let packet = [0x01, 0xF4, 0, 0, 0, 0, 0, 0, 0];
        if !self.send(&packet) {
            return Err("MS2130S flashGetSize: SetFeature 0xF4 failed".to_string());
        }
        let Some(response) = self.get9(0x01) else {
            // Soft failure: the state machine switch likely happened.
            return Err("MS2130S flashGetSize: GetFeature 0xF4 failed".to_string());
        };
        // QT parses the capacity from bytes 4..8. Some firmware revisions
        // (observed on 25.05.22.10) return it at bytes 2..6 instead, with the
        // QT offset reading zero.
        let primary = u32::from_be_bytes([response[4], response[5], response[6], response[7]]);
        if primary > 0 {
            return Ok(primary);
        }
        Ok(u32::from_be_bytes([
            response[2],
            response[3],
            response[4],
            response[5],
        ]))
    }

    fn erase_sector(&mut self, start_address: u32) -> bool {
        let mut packet = [0u8; 9];
        packet[0] = if self.connect_mode == 1 { 0x00 } else { 0x01 };
        packet[1] = 0xFB;
        packet[2] = ((start_address >> 16) & 0xFF) as u8;
        packet[3] = ((start_address >> 8) & 0xFF) as u8;
        packet[4] = (start_address & 0xFF) as u8;
        self.send(&packet)
    }

    fn flash_burst_write(
        &mut self,
        address: u32,
        data: &[u8],
        cancel: &dyn Fn() -> bool,
        progress: &mut dyn FnMut(u8, MsStage),
        total_written_base: usize,
        total_size: usize,
    ) -> bool {
        if data.is_empty() {
            return false;
        }
        if self.connect_mode == 1 {
            // V1: 0xF8 init + 6-byte data packets.
            let length = data.len() as u16;
            let mut init = [0u8; 9];
            init[0] = 0x00;
            init[1] = 0xF8;
            init[2] = 1;
            init[3] = ((address >> 16) & 0xFF) as u8;
            init[4] = ((address >> 8) & 0xFF) as u8;
            init[5] = (address & 0xFF) as u8;
            init[6] = (length >> 8) as u8;
            init[7] = (length & 0xFF) as u8;
            if !self.send(&init) {
                return false;
            }
            let mut offset = 0usize;
            while offset < length as usize {
                if cancel() {
                    return false;
                }
                let chunk_len = 6usize.min(length as usize - offset);
                let mut packet = [0u8; 9];
                packet[0] = 0x00;
                packet[1] = 0xF8;
                packet[2] = 0;
                packet[3..3 + chunk_len].copy_from_slice(&data[offset..offset + chunk_len]);
                if !self.send(&packet) {
                    return false;
                }
                offset += chunk_len;
                let written = total_written_base + offset;
                progress(
                    flash_write_percent(written, total_size),
                    MsStage::Write {
                        written,
                        total: total_size,
                    },
                );
            }
            return true;
        }

        // V2/V3: 0xE7 init + 4096-byte 0x03 data packets (4095 payload bytes).
        let length = data.len() as u16;
        let mut init = [0u8; 9];
        init[0] = 0x01;
        init[1] = 0xE7;
        init[2] = ((address >> 24) & 0xFF) as u8;
        init[3] = ((address >> 16) & 0xFF) as u8;
        init[4] = ((address >> 8) & 0xFF) as u8;
        init[5] = (address & 0xFF) as u8;
        init[6] = (length >> 8) as u8;
        init[7] = (length & 0xFF) as u8;
        if !self.send(&init) {
            return false;
        }
        let mut buffer = [0u8; 4096];
        buffer[0] = 0x03;
        let full_packets = (length as usize) / MS2130S_BURST_PAYLOAD;
        let left = (length as usize) % MS2130S_BURST_PAYLOAD;
        let mut offset = 0usize;
        for _ in 0..full_packets {
            if cancel() {
                return false;
            }
            buffer[1..1 + MS2130S_BURST_PAYLOAD]
                .copy_from_slice(&data[offset..offset + MS2130S_BURST_PAYLOAD]);
            if !self.send(&buffer) {
                return false;
            }
            offset += MS2130S_BURST_PAYLOAD;
            let written = total_written_base + offset;
            progress(
                flash_write_percent(written, total_size),
                MsStage::Write {
                    written,
                    total: total_size,
                },
            );
        }
        if left != 0 {
            if cancel() {
                return false;
            }
            for byte in &mut buffer[1..] {
                *byte = 0;
            }
            buffer[1..1 + left].copy_from_slice(&data[offset..offset + left]);
            if !self.send(&buffer) {
                return false;
            }
            offset += left;
            let written = total_written_base + offset;
            progress(
                flash_write_percent(written, total_size),
                MsStage::Write {
                    written,
                    total: total_size,
                },
            );
        }
        true
    }

    /// Burst-read `length` bytes from `address`. Data is always `buffer[1..]`
    /// of each `0x03` packet; `buffer[0]` is never checked (matching Qt).
    fn flash_burst_read(
        &mut self,
        address: u32,
        length: u32,
        out: &mut Vec<u8>,
        cancel: &dyn Fn() -> bool,
    ) -> bool {
        out.clear();
        if length == 0 {
            return true;
        }
        let mut init = [0u8; 9];
        init[0] = 0x01;
        init[1] = 0xE7;
        init[2] = ((address >> 24) & 0xFF) as u8;
        init[3] = ((address >> 16) & 0xFF) as u8;
        init[4] = ((address >> 8) & 0xFF) as u8;
        init[5] = (address & 0xFF) as u8;
        let u16_length = length.min(0xFFFF) as u16;
        init[6] = (u16_length >> 8) as u8;
        init[7] = (u16_length & 0xFF) as u8;
        if !self.send(&init) {
            return false;
        }
        let full_packets = u16_length as usize / MS2130S_BURST_PAYLOAD;
        let left = u16_length as usize % MS2130S_BURST_PAYLOAD;
        let mut buffer = [0u8; 4096];
        for _ in 0..full_packets {
            if cancel() {
                return false;
            }
            buffer.fill(0);
            buffer[0] = 0x03;
            if self.transport.get_feature(&mut buffer).is_err() {
                return false;
            }
            out.extend_from_slice(&buffer[1..1 + MS2130S_BURST_PAYLOAD]);
        }
        if left != 0 {
            if cancel() {
                return false;
            }
            buffer.fill(0);
            buffer[0] = 0x03;
            if self.transport.get_feature(&mut buffer).is_err() {
                return false;
            }
            out.extend_from_slice(&buffer[1..1 + left]);
        }
        true
    }

    fn clear_reset_flag(&mut self) {
        let report_id = self.report_id();
        let mut packet = [0u8; 9];
        packet[0] = report_id;
        packet[1] = 0xB5;
        packet[2] = 0xFF;
        packet[3] = 0xFE;
        let _ = self.transport.send_feature(&packet);
        let mut response = [0u8; 9];
        response[0] = report_id;
        let _ = self.transport.get_feature(&mut response);
    }

    fn write16_reg(&mut self, address: u16, value: u8) -> bool {
        let mut packet = [0u8; 9];
        packet[0] = self.report_id();
        packet[1] = 0xB6;
        packet[2] = (address >> 8) as u8;
        packet[3] = address as u8;
        packet[4] = value;
        self.send(&packet)
    }
}

/// Map SPI burst-write progress onto the 20–85% range used by the overall
/// flash flow (erase occupies 10–20%, verify 85–90%, reset 90–100%).
fn flash_write_percent(written: usize, total: usize) -> u8 {
    if total == 0 {
        return 20;
    }
    let scaled = (written as u64 * 65 / total as u64).min(65);
    (20 + scaled) as u8
}

/// Write firmware to the MS2130S SPI flash and perform the optional soft
/// reset. Mirrors `Ms2130sChip::writeFirmware`.
pub fn write_spi_flash_firmware(
    transport: &mut dyn MsHidTransport,
    address: u16,
    data: &[u8],
    timing: MsTiming,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(u8, MsStage),
) -> Result<FlashOutcome, String> {
    if data.is_empty() {
        return Err("Firmware data is empty".to_string());
    }
    transport
        .open()
        .map_err(|error| format!("Could not begin firmware write: {error}"))?;
    if cancel() {
        transport.close();
        return Err("Cancelled".to_string());
    }
    let mut flash = Ms2130sFlash::new(transport, timing);
    flash.connect_mode = 0;

    progress(0, MsStage::DetectingMode);
    let mode = flash.detect_connect_mode();
    flash.connect_mode = mode;
    if mode == 0 {
        flash.transport.close();
        return Err("MS2130S connect mode detection failed".to_string());
    }
    if mode == 1 {
        flash.transport.close();
        return Err("MS2130S V1 mode is not supported by current updater flow".to_string());
    }

    progress(5, MsStage::InitializingGpio);
    if let Err(error) = flash.initialize_gpio() {
        flash.transport.close();
        return Err(error);
    }

    if cancel() {
        flash.transport.close();
        return Err("Cancelled".to_string());
    }

    progress(8, MsStage::ProbingFlashSize);
    // 0xF4 handshake is required to enter flash-programming mode. A failed
    // size read is a soft failure (some firmware revisions do not echo it).
    let _ = flash.flash_get_size();

    let total_size = data.len();
    let num_sectors = ((total_size + MS2130S_SECTOR_SIZE - 1) / MS2130S_SECTOR_SIZE) as u32;
    let mut ok = true;
    for index in 0..num_sectors {
        if cancel() {
            flash.transport.close();
            return Err("Cancelled".to_string());
        }
        progress(
            (10 + (index as u64 * 10 / num_sectors.max(1) as u64)) as u8,
            MsStage::Erase {
                index,
                total: num_sectors,
            },
        );
        let sector_address = address as u32 + index * MS2130S_SECTOR_SIZE as u32;
        if !flash.erase_sector(sector_address) {
            ok = false;
            break;
        }
    }
    if ok && num_sectors <= 15 {
        let sector15 = address as u32 + 15 * MS2130S_SECTOR_SIZE as u32;
        let _ = flash.erase_sector(sector15);
    }
    if !ok {
        flash.transport.close();
        return Err("MS2130S sector erase failed".to_string());
    }

    let max_burst = if flash.connect_mode == 1 {
        0x1000usize
    } else {
        MS2130S_MAX_BURST
    };
    let mut written = 0usize;
    while written < total_size && ok {
        if cancel() {
            flash.transport.close();
            return Err("Cancelled".to_string());
        }
        let chunk_address = address as u32 + written as u32;
        let to_write = max_burst.min(total_size - written);
        if !flash.flash_burst_write(
            chunk_address,
            &data[written..written + to_write],
            cancel,
            progress,
            written,
            total_size,
        ) {
            ok = false;
            break;
        }
        written += to_write;
    }
    if !ok {
        flash.transport.close();
        return Err(format!(
            "MS2130S burst write failed at 0x{:x}",
            address as u32 + written as u32
        ));
    }
    if cancel() {
        flash.transport.close();
        return Err("Cancelled".to_string());
    }

    // Readback verification of the first 4095 bytes (one full HID packet).
    progress(85, MsStage::Verifying);
    std::thread::sleep(timing.flash_verify);
    let mut verify_passed = false;
    if cancel() {
        flash.transport.close();
        return Err("Cancelled".to_string());
    }
    let mut readback = Vec::new();
    let rb_ok = flash.flash_burst_read(
        address as u32,
        MS2130S_BURST_PAYLOAD as u32,
        &mut readback,
        cancel,
    );
    if rb_ok && readback.len() >= 16 {
        let expected_len = readback.len().min(total_size);
        if expected_len == readback.len() && readback.as_slice() == &data[..expected_len] {
            verify_passed = true;
        }
    }

    let mut soft_reset = false;
    if verify_passed {
        if cancel() {
            flash.transport.close();
            return Err("Cancelled".to_string());
        }
        progress(90, MsStage::Resetting);
        // Stage 1: run from ROM, soft reset, then reopen the device.
        flash.clear_reset_flag();
        let _ = flash.write16_reg(0xFF12, 0x00);
        let _ = flash.write16_reg(0xFF11, 0x00);
        let _ = flash.write16_reg(0xFF13, 0x00);
        let _ = flash.write16_reg(0xFFFF, 0x01);
        flash.transport.close();
        let mut reconnected = false;
        for _ in 0..100 {
            std::thread::sleep(timing.reset_reconnect);
            if cancel() {
                flash.transport.close();
                return Err("Cancelled".to_string());
            }
            if flash.transport.open().is_ok() {
                reconnected = true;
                break;
            }
        }
        if reconnected {
            // Stage 2: run from RAM with the newly flashed firmware.
            flash.clear_reset_flag();
            let _ = flash.write16_reg(0xFF12, 0x00);
            let _ = flash.write16_reg(0xFF11, 0x01);
            let _ = flash.write16_reg(0xFF13, 0x00);
            let _ = flash.write16_reg(0xFFFF, 0x01);
            soft_reset = true;
        }
    }
    flash.transport.close();
    progress(100, MsStage::Done);
    Ok(FlashOutcome {
        write_complete: true,
        verify_passed,
        soft_reset,
    })
}

/// Back up the full SPI flash image of an MS2130S.
///
/// The chip is switched into flash-programming mode with the `0xF4`
/// handshake, its flash capacity is read, and the whole flash is dumped with
/// `0xE7` burst reads. The pre-flash GPIO state is restored afterwards. Nothing
/// is erased or written.
pub fn read_spi_flash_firmware(
    transport: &mut dyn MsHidTransport,
    timing: MsTiming,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(u8, MsStage),
) -> Result<Vec<u8>, String> {
    const MAX_FLASH_SIZE: u32 = 64 * 1024 * 1024;
    const READ_CHUNK: usize = MS2130S_BURST_PAYLOAD * 8;

    transport
        .open()
        .map_err(|error| format!("Could not begin firmware read: {error}"))?;
    if cancel() {
        transport.close();
        return Err("Cancelled".to_string());
    }
    let mut flash = Ms2130sFlash::new(transport, timing);
    flash.connect_mode = 0;

    progress(0, MsStage::DetectingMode);
    let mode = flash.detect_connect_mode();
    flash.connect_mode = mode;
    if mode == 0 {
        flash.transport.close();
        return Err("MS2130S connect mode detection failed".to_string());
    }
    if mode == 1 {
        flash.transport.close();
        return Err("MS2130S V1 mode is not supported by current updater flow".to_string());
    }

    progress(5, MsStage::InitializingGpio);
    if let Err(error) = flash.initialize_gpio() {
        flash.transport.close();
        return Err(error);
    }
    if cancel() {
        flash.restore_gpio();
        flash.transport.close();
        return Err("Cancelled".to_string());
    }

    progress(8, MsStage::ProbingFlashSize);
    let flash_size = match flash.flash_get_size() {
        Ok(size) if size > 0 && size <= MAX_FLASH_SIZE => size,
        Ok(size) => {
            flash.restore_gpio();
            flash.transport.close();
            return Err(format!(
                "MS2130S flashGetSize returned an invalid size: {size} bytes"
            ));
        }
        Err(error) => {
            flash.restore_gpio();
            flash.transport.close();
            return Err(error);
        }
    };
    std::thread::sleep(timing.flash_verify);
    if cancel() {
        flash.restore_gpio();
        flash.transport.close();
        return Err("Cancelled".to_string());
    }

    let total = flash_size as usize;
    let mut data = Vec::with_capacity(total);
    let mut address = 0u32;
    while data.len() < total {
        if cancel() {
            flash.restore_gpio();
            flash.transport.close();
            return Err("Cancelled".to_string());
        }
        let remaining = total - data.len();
        let take = remaining.min(READ_CHUNK);
        let mut chunk = Vec::new();
        if !flash.flash_burst_read(address, take as u32, &mut chunk, cancel) {
            flash.restore_gpio();
            flash.transport.close();
            return Err(format!("MS2130S burst read failed at 0x{address:08x}"));
        }
        if chunk.len() != take {
            flash.restore_gpio();
            flash.transport.close();
            return Err(format!(
                "MS2130S burst read returned {} bytes at 0x{address:08x}, expected {take}",
                chunk.len()
            ));
        }
        data.extend_from_slice(&chunk);
        address = address.wrapping_add(take as u32);
        let percent = ((data.len() * 100) / total).clamp(1, 100) as u8;
        progress(
            percent,
            MsStage::Reading {
                read: data.len(),
                total,
            },
        );
        std::thread::sleep(timing.read_chunk);
    }

    flash.restore_gpio();
    flash.transport.close();
    progress(100, MsStage::Done);
    Ok(data)
}

/// Back up the firmware image from any supported video chip: EEPROM header
/// probe for MS2109 / MS2109S, full SPI flash dump for MS2130S.
pub fn backup_firmware_for_chip(
    transport: &mut dyn MsHidTransport,
    chip: VideoChipKind,
    timing: MsTiming,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(u8, MsStage),
) -> Result<Vec<u8>, String> {
    match chip {
        VideoChipKind::Ms2109 | VideoChipKind::Ms2109s => {
            backup_firmware(transport, timing, cancel, progress)
        }
        VideoChipKind::Ms2130s => read_spi_flash_firmware(transport, timing, cancel, progress),
        VideoChipKind::Unknown => Err("Unsupported video chip".to_string()),
    }
}

/// Write a firmware image to any supported video chip: EEPROM for MS2109 /
/// MS2109S, SPI flash (with soft reset) for MS2130S.
pub fn write_firmware(
    transport: &mut dyn MsHidTransport,
    chip: VideoChipKind,
    data: &[u8],
    timing: MsTiming,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(u8, MsStage),
) -> Result<FlashOutcome, String> {
    match chip {
        VideoChipKind::Ms2109 | VideoChipKind::Ms2109s => {
            write_eeprom_firmware(transport, data, timing, cancel, progress)?;
            progress(100, MsStage::Done);
            Ok(FlashOutcome {
                write_complete: true,
                verify_passed: false,
                soft_reset: false,
            })
        }
        VideoChipKind::Ms2130s => {
            write_spi_flash_firmware(transport, MS_ADDR_EEPROM, data, timing, cancel, progress)
        }
        VideoChipKind::Unknown => Err("Unsupported video chip".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    #[derive(Clone)]
    enum Step {
        /// Expected report ID and byte 1 (command) check; reply bytes are
        /// copied into the response buffer starting at offset 0.
        Respond { expect_id: u8, reply: Vec<u8> },
        /// Fail the send call for this report ID.
        FailSend { id: u8 },
        /// Fail the get call.
        FailGet,
        /// Accept a send-only report (no following get).
        SendOk { expect_id: u8 },
        /// Fail open.
        FailOpen,
    }

    struct MockTransport {
        steps: Rc<RefCell<VecDeque<Step>>>,
        sent: Rc<RefCell<Vec<Vec<u8>>>>,
        open: bool,
        get_calls: Rc<RefCell<usize>>,
    }

    impl Step {
        fn tag(&self) -> String {
            match self {
                Step::Respond { expect_id, reply } => {
                    format!("Respond(id={expect_id}, reply={})", reply.len())
                }
                Step::FailSend { id } => format!("FailSend(id={id})"),
                Step::FailGet => "FailGet".to_string(),
                Step::SendOk { expect_id } => format!("SendOk(id={expect_id})"),
                Step::FailOpen => "FailOpen".to_string(),
            }
        }
    }

    impl MockTransport {
        fn new(steps: Vec<Step>) -> (Self, Rc<RefCell<Vec<Vec<u8>>>>) {
            let sent = Rc::new(RefCell::new(Vec::new()));
            (
                Self {
                    steps: Rc::new(RefCell::new(steps.into())),
                    sent: sent.clone(),
                    open: true,
                    get_calls: Rc::new(RefCell::new(0)),
                },
                sent,
            )
        }
    }

    impl MsHidTransport for MockTransport {
        fn send_feature(&mut self, report: &[u8]) -> Result<(), String> {
            self.sent.borrow_mut().push(report.to_vec());
            let id = report.first().copied().unwrap_or(0);
            let front = self.steps.borrow().front().cloned();
            match front {
                Some(Step::FailSend { id: fail_id }) if fail_id == id => {
                    self.steps.borrow_mut().pop_front();
                    Err("send failed".to_string())
                }
                Some(Step::SendOk { expect_id }) if expect_id == id => {
                    self.steps.borrow_mut().pop_front();
                    Ok(())
                }
                Some(Step::SendOk { expect_id }) if expect_id != id => {
                    self.steps.borrow_mut().pop_front();
                    Err("unexpected report id".to_string())
                }
                Some(Step::Respond { expect_id, .. }) if expect_id == id => Ok(()),
                Some(Step::Respond { expect_id, .. }) if expect_id != id => {
                    // Wrong report ID: consume it and report send failure like
                    // an unsupported feature report.
                    self.steps.borrow_mut().pop_front();
                    Err("unexpected report id".to_string())
                }
                _ => Err(format!(
                    "unexpected send id={id} len={} front={:?}",
                    report.len(),
                    self.steps.borrow().front().map(Step::tag)
                )),
            }
        }

        fn get_feature(&mut self, buffer: &mut [u8]) -> Result<usize, String> {
            *self.get_calls.borrow_mut() += 1;
            let front = self.steps.borrow_mut().pop_front();
            match front {
                Some(Step::FailGet) => Err("get failed".to_string()),
                Some(Step::Respond { reply, .. }) => {
                    let copy = reply.len().min(buffer.len());
                    buffer[..copy].copy_from_slice(&reply[..copy]);
                    Ok(buffer.len())
                }
                other => Err(format!(
                    "unexpected get len={} step={:?}",
                    buffer.len(),
                    other.map(|step| step.tag())
                )),
            }
        }

        fn open(&mut self) -> Result<(), String> {
            let front = self.steps.borrow().front().cloned();
            if matches!(front, Some(Step::FailOpen)) {
                self.steps.borrow_mut().pop_front();
                return Err("open failed".to_string());
            }
            self.open = true;
            Ok(())
        }

        fn close(&mut self) {
            self.open = false;
        }
    }

    fn reply(id: u8, value_at_4: u8) -> Vec<u8> {
        let mut reply = vec![0u8; 16];
        reply[0] = id;
        reply[4] = value_at_4;
        reply
    }

    #[test]
    fn ms2109_register_read_falls_back_to_report_id_one() {
        // First send (id 0) fails; retry id 1 succeeds with value at [3].
        let mut retry_reply = vec![0u8; 9];
        retry_reply[0] = 0x01;
        retry_reply[3] = 0x42;
        let steps = vec![
            Step::FailSend { id: 0x00 },
            Step::Respond {
                expect_id: 0x01,
                reply: retry_reply,
            },
        ];
        let (mut transport, sent) = MockTransport::new(steps);
        let value = read_register(&mut transport, VideoChipKind::Ms2109, 0xDF00);
        assert_eq!(value, Some(0x42));
        assert_eq!(sent.borrow()[0].len(), 9);
        assert_eq!(&sent.borrow()[0][1..4], &[0xB5, 0xDF, 0x00]);
        assert_eq!(&sent.borrow()[1][1..4], &[0xB5, 0xDF, 0x00]);
    }

    #[test]
    fn ms2109s_register_read_falls_back_through_lengths() {
        let steps = vec![
            Step::FailSend { id: 0x00 },
            Step::FailSend { id: 0x01 },
            Step::Respond {
                expect_id: 0x00,
                reply: reply(0x00, 0x77),
            },
        ];
        let (mut transport, sent) = MockTransport::new(steps);
        let value = read_register(&mut transport, VideoChipKind::Ms2109s, 0xCBDC);
        assert_eq!(value, Some(0x77));
        assert_eq!(sent.borrow()[0].len(), 11);
        assert_eq!(sent.borrow()[1].len(), 11);
        assert_eq!(sent.borrow()[2].len(), 65);
    }

    #[test]
    fn ms2130s_register_read_uses_11_byte_id_one_first() {
        let steps = vec![Step::Respond {
            expect_id: 0x01,
            reply: reply(0x01, 0x09),
        }];
        let (mut transport, sent) = MockTransport::new(steps);
        let value = read_register(&mut transport, VideoChipKind::Ms2130s, 0x1FDC);
        assert_eq!(value, Some(0x09));
        let sent = sent.borrow();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].len(), 11);
        assert_eq!(&sent[0][..4], &[0x01, 0xB5, 0x1F, 0xDC]);
    }

    #[test]
    fn ms2130s_register_write_falls_back_to_65_bytes() {
        let steps = vec![
            Step::FailSend { id: 0x01 },
            Step::SendOk { expect_id: 0x00 },
        ];
        let (mut transport, sent) = MockTransport::new(steps);
        write_register(&mut transport, VideoChipKind::Ms2130s, 0x1234, &[0xAB])
            .expect("fallback write succeeds");
        let sent = sent.borrow();
        assert_eq!(sent[0].len(), 11);
        assert_eq!(sent[1].len(), 65);
        assert_eq!(&sent[1][..5], &[0x00, 0xB6, 0x12, 0x34, 0xAB]);
    }

    #[test]
    fn firmware_version_reads_four_bytes_per_chip_family() {
        let steps = vec![
            Step::Respond {
                expect_id: 0x01,
                reply: reply(0x01, 25),
            },
            Step::Respond {
                expect_id: 0x01,
                reply: reply(0x01, 5),
            },
            Step::Respond {
                expect_id: 0x01,
                reply: reply(0x01, 22),
            },
            Step::Respond {
                expect_id: 0x01,
                reply: reply(0x01, 10),
            },
        ];
        let (mut transport, sent) = MockTransport::new(steps);
        let version = read_firmware_version(&mut transport, VideoChipKind::Ms2130s);
        assert_eq!(version, "25052210");
        let sent = sent.borrow();
        assert_eq!(&sent[0][2..4], &[0x1F, 0xDC]);
        assert_eq!(&sent[3][2..4], &[0x1F, 0xDF]);
    }

    #[test]
    fn eeprom_read_and_size_probe_follow_protocol() {
        // Header: size bytes = 0x0040 -> firmware size 64 + 52 = 116.
        let mut steps = Vec::new();
        for value in [0x00u8, 0x00, 0x00, 0x40] {
            let mut r = reply(0x00, 0);
            r[4] = value;
            steps.push(Step::Respond {
                expect_id: 0x00,
                reply: r,
            });
        }
        let mut expected = Vec::new();
        for index in 0..116u8 {
            let mut r = reply(0x00, 0);
            r[4] = index;
            steps.push(Step::Respond {
                expect_id: 0x00,
                reply: r,
            });
            expected.push(index);
        }
        let (mut transport, sent) = MockTransport::new(steps);
        let mut progress = Vec::new();
        let data = backup_firmware(
            &mut transport,
            MsTiming::instant(),
            &|| false,
            &mut |percent, stage| progress.push((percent, stage)),
        )
        .expect("backup succeeds");
        assert_eq!(data, expected);
        assert_eq!(progress.last().unwrap().0, 100);
        let sent = sent.borrow();
        assert_eq!(sent[0].len(), 9);
        assert_eq!(&sent[0][..4], &[0x00, 0xE5, 0x00, 0x00]);
        assert_eq!(&sent[4][..4], &[0x00, 0xE5, 0x00, 0x00]);
    }

    #[test]
    fn eeprom_read_retries_and_fails_after_three_attempts() {
        let steps = vec![
            Step::FailSend { id: 0x00 },
            Step::FailSend { id: 0x00 },
            Step::FailGet,
        ];
        let (mut transport, _) = MockTransport::new(steps);
        let error = read_firmware_size(
            &mut transport,
            MsTiming::instant(),
            &|| false,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert!(error.starts_with("Failed to read chunk from EEPROM"));
    }

    #[test]
    fn eeprom_write_sends_one_byte_per_report_in_chunks_of_16() {
        let data: Vec<u8> = (0..20u8).collect();
        let mut steps = Vec::new();
        for _ in 0..data.len() {
            steps.push(Step::SendOk { expect_id: 0x00 });
        }
        let (mut transport, sent) = MockTransport::new(steps);
        let mut last_progress = 0u8;
        write_eeprom_firmware(
            &mut transport,
            &data,
            MsTiming::instant(),
            &|| false,
            &mut |percent, stage| {
                assert!(matches!(stage, MsStage::Write { .. }));
                last_progress = percent;
            },
        )
        .expect("write succeeds");
        assert_eq!(last_progress, 100);
        let sent = sent.borrow();
        assert_eq!(sent.len(), 20);
        assert_eq!(&sent[0][..5], &[0x00, 0xE6, 0x00, 0x00, 0x00]);
        assert_eq!(&sent[19][..5], &[0x00, 0xE6, 0x00, 0x13, 0x13]);
    }

    /// Initial steps for an MS2130S V2/V3 device (V1 probe fails, then the
    /// V2/V3 probe reply matches the request in bytes 0..4).
    fn spi_device() -> Vec<Step> {
        // detect V2/V3 probe: send [1,B5,FF,01,...] -> reply identical bytes.
        let mut probe = vec![0u8; 16];
        probe[..4].copy_from_slice(&[0x01, 0xB5, 0xFF, 0x01]);
        let steps = vec![
            // V1 probe first send fails -> fallback to V2/V3.
            Step::FailSend { id: 0x00 },
            // V2/V3 probe send-only, then the get receives `probe`.
            Step::SendOk { expect_id: 0x01 },
            Step::Respond {
                expect_id: 0x01,
                reply: probe,
            },
        ];
        steps
    }

    #[test]
    fn spi_flash_flow_erases_writes_verifies_and_resets() {
        let data: Vec<u8> = (0..8192).map(|index| (index % 251) as u8).collect();
        let mut steps = spi_device();
        // initializeGPIO: report ID 1. `Respond` models a send+get pair,
        // `SendOk` a send-only command.
        let r = |id: u8, value_at_4: u8, value_at_3: u8| -> Vec<u8> {
            let mut reply = vec![0u8; 16];
            reply[0] = id;
            reply[3] = value_at_3;
            reply[4] = value_at_4;
            reply
        };
        // read8/write8 0xB0, 0xA0, 0xC7, 0xC8, 0xCA
        steps.push(Step::Respond {
            expect_id: 1,
            reply: r(1, 0, 0xFF),
        });
        steps.push(Step::SendOk { expect_id: 1 });
        steps.push(Step::Respond {
            expect_id: 1,
            reply: r(1, 0, 0xAA),
        });
        steps.push(Step::SendOk { expect_id: 1 });
        for _ in 0..3 {
            steps.push(Step::Respond {
                expect_id: 1,
                reply: r(1, 0, 0x55),
            });
            steps.push(Step::SendOk { expect_id: 1 });
        }
        // read16/write16 0xF01F
        steps.push(Step::Respond {
            expect_id: 1,
            reply: r(1, 0x20, 0),
        });
        steps.push(Step::SendOk { expect_id: 1 });
        // flashGetSize 0xF4 (send+get): flash size 0x00800000
        let mut size_reply = vec![0u8; 16];
        size_reply[0] = 1;
        size_reply[4..8].copy_from_slice(&0x0080_0000u32.to_be_bytes());
        steps.push(Step::Respond {
            expect_id: 1,
            reply: size_reply,
        });
        // 2 sectors erased + extra sector 15 erased
        for _ in 0..3 {
            steps.push(Step::SendOk { expect_id: 1 });
        }
        // Burst write: 0xE7 init + 3 packets (8192 = 4095 + 4095 + 2).
        steps.push(Step::SendOk { expect_id: 1 });
        for _ in 0..3 {
            steps.push(Step::SendOk { expect_id: 3 });
        }
        // Verify: 0xE7 init send, then one 4095-byte read packet (get only).
        steps.push(Step::SendOk { expect_id: 1 });
        let mut read_reply = vec![0u8; 4096];
        read_reply[0] = 0x03;
        read_reply[1..4096].copy_from_slice(&data[..4095]);
        steps.push(Step::Respond {
            expect_id: 1,
            reply: read_reply,
        });
        // Stage 1: clearResetFlag (send+get), 4 write16, close, open succeeds
        // after one failed attempt.
        steps.push(Step::Respond {
            expect_id: 1,
            reply: r(1, 0, 0),
        });
        for _ in 0..4 {
            steps.push(Step::SendOk { expect_id: 1 });
        }
        steps.push(Step::FailOpen);
        // Stage 2: clearResetFlag (send+get), 4 write16.
        steps.push(Step::Respond {
            expect_id: 1,
            reply: r(1, 0, 0),
        });
        for _ in 0..4 {
            steps.push(Step::SendOk { expect_id: 1 });
        }

        let (mut transport, sent) = MockTransport::new(steps);
        let mut progress = Vec::new();
        let outcome = write_spi_flash_firmware(
            &mut transport,
            0,
            &data,
            MsTiming::instant(),
            &|| false,
            &mut |percent, stage| progress.push((percent, stage)),
        )
        .expect("spi flash succeeds");
        assert!(outcome.write_complete);
        assert!(outcome.verify_passed);
        assert!(outcome.soft_reset);
        assert_eq!(progress.last().unwrap().0, 100);
        assert!(progress
            .iter()
            .any(|(_, stage)| matches!(stage, MsStage::Erase { index: 0, total: 2 })));

        // Check the erase packet addresses.
        let sent = sent.borrow();
        let erases: Vec<&Vec<u8>> = sent
            .iter()
            .filter(|packet| packet.len() == 9 && packet[1] == 0xFB)
            .collect();
        assert_eq!(erases.len(), 3);
        assert_eq!(&erases[0][..5], &[0x01, 0xFB, 0x00, 0x00, 0x00]);
        assert_eq!(&erases[1][..5], &[0x01, 0xFB, 0x00, 0x10, 0x00]);
        assert_eq!(&erases[2][..5], &[0x01, 0xFB, 0x00, 0xF0, 0x00]);
        // Check 4096-byte burst packets start with 0x03 and carry data.
        let bursts: Vec<&Vec<u8>> = sent.iter().filter(|packet| packet.len() == 4096).collect();
        assert_eq!(bursts.len(), 3);
        assert_eq!(bursts[0][0], 0x03);
        assert_eq!(&bursts[0][1..11], &data[..10]);
        assert_eq!(&bursts[2][1..3], &data[8190..8192]);
        // Reset registers written last: 0xFF11 = 0x01, 0xFFFF = 0x01.
        let resets: Vec<&Vec<u8>> = sent
            .iter()
            .filter(|packet| packet.len() == 9 && packet[1] == 0xB6 && packet[2] == 0xFF)
            .collect();
        assert!(resets.iter().any(|p| p[3] == 0x11 && p[4] == 0x01));
        assert!(resets.iter().any(|p| p[3] == 0xFF && p[4] == 0x01));
    }

    #[test]
    fn spi_flash_backup_reads_full_capacity_and_restores_gpio() {
        let data: Vec<u8> = (0..8192).map(|index| (index % 241) as u8).collect();
        let mut steps = spi_device();
        let r = |id: u8, value_at_4: u8, value_at_3: u8| -> Vec<u8> {
            let mut reply = vec![0u8; 16];
            reply[0] = id;
            reply[3] = value_at_3;
            reply[4] = value_at_4;
            reply
        };
        // initializeGPIO register reads/writes.
        steps.push(Step::Respond {
            expect_id: 1,
            reply: r(1, 0, 0xFF),
        });
        steps.push(Step::SendOk { expect_id: 1 });
        steps.push(Step::Respond {
            expect_id: 1,
            reply: r(1, 0, 0xAA),
        });
        steps.push(Step::SendOk { expect_id: 1 });
        for _ in 0..3 {
            steps.push(Step::Respond {
                expect_id: 1,
                reply: r(1, 0, 0x55),
            });
            steps.push(Step::SendOk { expect_id: 1 });
        }
        steps.push(Step::Respond {
            expect_id: 1,
            reply: r(1, 0x20, 0),
        });
        steps.push(Step::SendOk { expect_id: 1 });
        // flashGetSize 0xF4 reports an 8 KiB flash.
        let mut size_reply = vec![0u8; 16];
        size_reply[0] = 1;
        size_reply[4..8].copy_from_slice(&8192u32.to_be_bytes());
        steps.push(Step::Respond {
            expect_id: 1,
            reply: size_reply,
        });
        // Burst read: 0xE7 init + 3 data packets (4095 + 4095 + 2 bytes).
        steps.push(Step::SendOk { expect_id: 0x01 });
        let mut first = vec![0u8; 4096];
        first[0] = 0x03;
        first[1..1 + MS2130S_BURST_PAYLOAD].copy_from_slice(&data[..MS2130S_BURST_PAYLOAD]);
        steps.push(Step::Respond {
            expect_id: 0x03,
            reply: first,
        });
        let mut second = vec![0u8; 4096];
        second[0] = 0x03;
        second[1..1 + MS2130S_BURST_PAYLOAD]
            .copy_from_slice(&data[MS2130S_BURST_PAYLOAD..MS2130S_BURST_PAYLOAD * 2]);
        steps.push(Step::Respond {
            expect_id: 0x03,
            reply: second,
        });
        let mut tail = vec![0u8; 4096];
        tail[0] = 0x03;
        tail[1..3].copy_from_slice(&data[8190..8192]);
        steps.push(Step::Respond {
            expect_id: 0x03,
            reply: tail,
        });
        // restore_gpio: 0xB6 0xF01F + 5 x 0xC6 writes.
        for _ in 0..6 {
            steps.push(Step::SendOk { expect_id: 1 });
        }

        let (mut transport, sent) = MockTransport::new(steps);
        let mut progress = Vec::new();
        let backup = read_spi_flash_firmware(
            &mut transport,
            MsTiming::instant(),
            &|| false,
            &mut |percent, stage| progress.push((percent, stage)),
        )
        .expect("spi backup succeeds");
        assert_eq!(backup, data);
        assert_eq!(progress.last().unwrap().0, 100);
        let sent = sent.borrow();
        let init = sent
            .iter()
            .find(|packet| packet.len() == 9 && packet[1] == 0xE7)
            .expect("burst read init");
        assert_eq!(&init[..8], &[0x01, 0xE7, 0, 0, 0, 0, 0x20, 0x00]);
        assert!(sent.iter().any(|packet| packet.len() == 9
            && packet[1] == 0xB6
            && packet[2] == 0xF0
            && packet[3] == 0x1F));
    }

    #[test]
    fn backup_firmware_for_chip_dispatches_by_chip_kind() {
        let steps = vec![Step::FailSend { id: 0x00 }];
        let (mut transport, _) = MockTransport::new(steps);
        let error = backup_firmware_for_chip(
            &mut transport,
            VideoChipKind::Ms2109,
            MsTiming::instant(),
            &|| false,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert!(error.contains("Failed to read chunk from EEPROM"));

        let (mut transport, _) = MockTransport::new(Vec::new());
        let error = backup_firmware_for_chip(
            &mut transport,
            VideoChipKind::Unknown,
            MsTiming::instant(),
            &|| false,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(error, "Unsupported video chip");
    }

    #[test]
    fn spi_flash_rejects_v1_mode_and_reports_cancel() {
        // V1 mode detected: first probe succeeds with [4] == 0x13.
        let steps = vec![
            Step::SendOk { expect_id: 0x00 },
            Step::SendOk { expect_id: 0x00 },
            Step::Respond {
                expect_id: 0x00,
                reply: reply(0x00, 0x13),
            },
        ];
        let (mut transport, _) = MockTransport::new(steps);
        let error = write_spi_flash_firmware(
            &mut transport,
            0,
            &[1, 2, 3],
            MsTiming::instant(),
            &|| false,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert!(error.contains("V1 mode is not supported"));

        // Cancel is honoured before any USB traffic.
        let (mut transport, sent) = MockTransport::new(Vec::new());
        let error = write_spi_flash_firmware(
            &mut transport,
            0,
            &[1, 2, 3],
            MsTiming::instant(),
            &|| true,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(error, "Cancelled");
        assert!(sent.borrow().is_empty());
    }

    #[test]
    fn spi_flash_get_size_accepts_shorter_firmware_response_layout() {
        // Firmware 25.05.22.10 returns [01, F4, 00, 20, 00, ...] so the
        // capacity (2 MiB) is at bytes 2..6 rather than QT's bytes 4..8.
        let mut reply = vec![0u8; 16];
        reply[0] = 0x01;
        reply[1] = 0xF4;
        reply[2..6].copy_from_slice(&0x0020_0000u32.to_be_bytes());
        let steps = vec![Step::Respond {
            expect_id: 0x01,
            reply,
        }];
        let (mut transport, _) = MockTransport::new(steps);
        let mut flash = Ms2130sFlash::new(&mut transport, MsTiming::instant());
        let size = flash.flash_get_size().expect("flash size");
        assert_eq!(size, 2 * 1024 * 1024);
    }

    #[test]
    fn write_firmware_dispatches_by_chip_kind() {
        let steps = vec![Step::FailSend { id: 0x00 }];
        let (mut transport, _) = MockTransport::new(steps);
        let error = write_firmware(
            &mut transport,
            VideoChipKind::Ms2109,
            &[1, 2, 3],
            MsTiming::instant(),
            &|| false,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert!(error.contains("Failed to write chunk"));

        let (mut transport, _) = MockTransport::new(Vec::new());
        let error = write_firmware(
            &mut transport,
            VideoChipKind::Unknown,
            &[1],
            MsTiming::instant(),
            &|| false,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(error, "Unsupported video chip");
    }
}
