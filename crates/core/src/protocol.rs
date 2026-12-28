//! CH9329 protocol helpers (`op_ch9329_*`).

use openterface_kvm_essential_core_sys as sys;

use crate::status::{check, CoreError, CoreResult, Status};

/// CH9329 USB switch packet size (11 bytes).
pub const USB_SWITCH_PKT_SIZE: usize = 11;
/// CH9329 USB switch response size (7 bytes).
pub const USB_SWITCH_RESPONSE_SIZE: usize = 7;

/// `GET_INFO` request command code (`0x01`).
pub const CMD_GET_INFO: u8 = 0x01;
/// `GET_INFO` response command code (`0x81`).
pub const RESP_GET_INFO: u8 = 0x81;
/// `GET_INFO` reply payload size (8 bytes).
pub const GET_INFO_DATA_SIZE: usize = 8;
/// Complete `GET_INFO` response packet size (5 header + 8 payload + checksum).
pub const PKT_GET_INFO_SIZE: usize = 14;
/// `GET_INFO` reply `data[4]` capability bit: mouse extension (payload
/// buttons bit3 = Button 4/Back, bit4 = Button 5/Forward; payload `data[0]`
/// = AC Pan in `0x04`/`0x05` frames). `0x00` on legacy firmware / stock CH9329.
pub const CAP_MOUSE_EXT: u8 = sys::OP_CH9329_CAP_MOUSE_EXT as u8;

/// Request types for the USB switch command (`0x17`).
pub mod usb_switch_request {
    pub const HOST: u8 = 0x00;
    pub const TARGET: u8 = 0x01;
    pub const QUERY: u8 = 0x03;
}

/// Decoded CH9329 packet, mirroring `op_ch9329_parsed_packet_t`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPacket {
    pub header: [u8; 5],
    pub data: Vec<u8>,
    pub checksum: u8,
    pub checksum_calc: u8,
    pub valid: bool,
}

/// Strict parse through `op_ch9329_parse_packet` (length must match exactly,
/// checksum must be valid).
pub fn parse_ch9329_packet(raw: &[u8]) -> CoreResult<ParsedPacket> {
    if raw.is_empty() {
        return Err(CoreError::Status(Status::InvalidArgument));
    }
    let mut out = unsafe { std::mem::zeroed::<sys::op_ch9329_parsed_packet_t>() };
    check(unsafe { sys::op_ch9329_parse_packet(raw.as_ptr(), raw.len() as i32, &mut out) })?;
    Ok(ParsedPacket {
        header: out.header,
        data: out.data[..usize::from(out.data_len).min(out.data.len())].to_vec(),
        checksum: out.checksum,
        checksum_calc: out.checksum_calc,
        valid: out.valid,
    })
}

/// Lenient parse: always returns the packet fields that Core filled in, plus
/// the Core status. For a well-framed packet with a bad checksum, `valid` is
/// `false` and the status is `IO_ERROR` — the payload is still usable.
pub fn parse_ch9329_packet_lenient(raw: &[u8]) -> (ParsedPacket, Status) {
    let mut out = unsafe { std::mem::zeroed::<sys::op_ch9329_parsed_packet_t>() };
    let raw_status =
        unsafe { sys::op_ch9329_parse_packet(raw.as_ptr(), raw.len() as i32, &mut out) };
    let status = Status::from_raw(raw_status);
    let data_len = usize::from(out.data_len).min(out.data.len());
    let packet = ParsedPacket {
        header: out.header,
        data: out.data[..data_len].to_vec(),
        checksum: out.checksum,
        checksum_calc: out.checksum_calc,
        valid: out.valid,
    };
    (packet, status)
}

/// Build the CH9329 USB switch command packet (`CMD = 0x17`).
pub fn build_usb_switch_packet(request_type: u8) -> CoreResult<[u8; USB_SWITCH_PKT_SIZE]> {
    let mut out = [0u8; USB_SWITCH_PKT_SIZE];
    let returned =
        unsafe { sys::op_ch9329_build_usb_switch_packet(out.as_mut_ptr(), request_type) };
    if returned as usize != USB_SWITCH_PKT_SIZE {
        return Err(CoreError::Status(Status::InvalidArgument));
    }
    Ok(out)
}

/// Parse a USB switch response packet; returns the status byte.
pub fn parse_usb_switch_response(packet: &[u8]) -> CoreResult<u8> {
    let mut status_byte = 0u8;
    check(unsafe {
        sys::op_ch9329_parse_usb_switch_response(packet.as_ptr(), packet.len(), &mut status_byte)
    })?;
    Ok(status_byte)
}

/// Decoded `GET_INFO` (`0x81`) reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GetInfo {
    /// `data[0]`: hardware selector / board version on Openterface firmware
    /// (1 = KVM-GO, 2 = MiniKVM, 3 = KeyMod; chip version on stock CH9329).
    pub version: u8,
    /// `data[1]`: target USB port enumerated (`0x01`).
    pub target_connected: bool,
    /// `data[2]`: keyboard LED bitmap.
    pub indicators: u8,
    /// `data[3]`: firmware version (`0` on legacy firmware / stock CH9329).
    pub firmware_version: u8,
    /// `data[4]`: capability bitmap (`0` on legacy firmware / stock CH9329).
    pub capabilities: u8,
}

impl GetInfo {
    /// True when the firmware advertises the mouse extension (Button 4/5 and
    /// AC Pan), so the `*_ext` mouse packet builders should be used.
    pub fn has_mouse_ext(&self) -> bool {
        unsafe { sys::op_ch9329_has_mouse_ext(self.capabilities) }
    }
}

/// Parse a `GET_INFO` response packet (`0x81`, 8-byte payload).
pub fn parse_get_info_response(raw: &[u8]) -> CoreResult<GetInfo> {
    let mut out = unsafe { std::mem::zeroed::<sys::op_ch9329_get_info_t>() };
    check(unsafe { sys::op_ch9329_parse_get_info_response(raw.as_ptr(), raw.len(), &mut out) })?;
    Ok(GetInfo {
        version: out.version,
        target_connected: out.target_connected == 0x01,
        indicators: out.indicators,
        firmware_version: out.firmware_version,
        capabilities: out.capabilities,
    })
}
