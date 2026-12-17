//! Incremental CH9329 stream framing.
//!
//! Core's `op_ch9329_parse_packet` expects exactly one complete packet. This
//! parser turns an arbitrary serial byte stream (half packets, sticky packets,
//! garbage prefixes) into framed packets while preserving the legacy tolerance
//! rules: garbage is skipped, packets are framed by the header length field,
//! and checksum failures still yield a usable frame.

use crate::protocol::{parse_ch9329_packet_lenient, ParsedPacket};
use crate::status::Status;

const HEADER_0: u8 = 0x57;
const HEADER_1: u8 = 0xAB;
const HEADER_LEN: usize = 5;
/// 5 header bytes + max 255 payload + 1 checksum.
const MAX_PACKET_SIZE: usize = 5 + 255 + 1;

/// One framed CH9329 packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Complete raw packet bytes as framed (header + payload + checksum).
    pub raw: Vec<u8>,
    /// Decoded packet fields (filled whenever framing succeeded).
    pub packet: ParsedPacket,
    /// Core parse status (`Ok` only when checksum matches).
    pub status: Status,
}

impl Frame {
    pub fn is_valid(&self) -> bool {
        self.status.is_ok()
    }
}

/// Streaming CH9329 packet framer.
#[derive(Debug, Default)]
pub struct StreamParser {
    buffer: Vec<u8>,
    dropped_bytes: usize,
}

impl StreamParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append received bytes.
    pub fn push(&mut self, data: &[u8]) {
        self.buffer.extend_from_slice(data);
    }

    /// Number of garbage bytes skipped so far.
    pub fn dropped_bytes(&self) -> usize {
        self.dropped_bytes
    }

    /// Number of bytes currently buffered (incomplete packet).
    pub fn buffered(&self) -> usize {
        self.buffer.len()
    }

    /// Pop the next complete frame, or `None` if more bytes are needed.
    pub fn next_frame(&mut self) -> Option<Frame> {
        match find_header(&self.buffer) {
            Some(0) => {}
            Some(index) => {
                self.dropped_bytes += index;
                self.buffer.drain(..index);
            }
            None => {
                // Keep a trailing 0x57: it may be the first header byte.
                let keep = usize::from(self.buffer.last() == Some(&HEADER_0));
                let drop = self.buffer.len() - keep;
                self.dropped_bytes += drop;
                self.buffer.drain(..drop);
                return None;
            }
        }

        if self.buffer.len() < HEADER_LEN {
            return None;
        }

        let payload_len = usize::from(self.buffer[4]);
        let total = HEADER_LEN + payload_len + 1;
        debug_assert!(total <= MAX_PACKET_SIZE);
        if self.buffer.len() < total {
            return None;
        }

        let raw: Vec<u8> = self.buffer.drain(..total).collect();
        let (packet, status) = parse_ch9329_packet_lenient(&raw);
        Some(Frame {
            raw,
            packet,
            status,
        })
    }
}

fn find_header(buffer: &[u8]) -> Option<usize> {
    if buffer.len() < 2 {
        return None;
    }
    buffer
        .windows(2)
        .position(|pair| pair[0] == HEADER_0 && pair[1] == HEADER_1)
}
