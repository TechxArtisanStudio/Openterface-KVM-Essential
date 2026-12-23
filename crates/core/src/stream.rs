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
    /// Index of the first unconsumed byte in `buffer`.
    start: usize,
    dropped_bytes: usize,
}

impl StreamParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append received bytes.
    pub fn push(&mut self, data: &[u8]) {
        self.reclaim();
        self.buffer.extend_from_slice(data);
    }

    /// Number of garbage bytes skipped so far.
    pub fn dropped_bytes(&self) -> usize {
        self.dropped_bytes
    }

    /// Number of bytes currently buffered (incomplete packet).
    pub fn buffered(&self) -> usize {
        self.buffer.len() - self.start
    }

    /// Move the unconsumed tail to the front once enough leading bytes have
    /// been consumed, keeping consumption amortized O(1) per byte.
    fn reclaim(&mut self) {
        if self.start == 0 {
            return;
        }
        if self.start == self.buffer.len() {
            self.buffer.clear();
            self.start = 0;
        } else if self.start >= 4096 && self.start * 2 >= self.buffer.len() {
            self.buffer.copy_within(self.start.., 0);
            self.buffer.truncate(self.buffer.len() - self.start);
            self.start = 0;
        }
    }

    /// Pop the next complete frame, or `None` if more bytes are needed.
    pub fn next_frame(&mut self) -> Option<Frame> {
        let pending = &self.buffer[self.start..];
        match find_header(pending) {
            Some(0) => {}
            Some(index) => {
                self.dropped_bytes += index;
                self.start += index;
            }
            None => {
                // Keep a trailing 0x57: it may be the first header byte.
                let keep = usize::from(pending.last() == Some(&HEADER_0));
                let drop = pending.len() - keep;
                self.dropped_bytes += drop;
                self.start += drop;
                self.reclaim();
                return None;
            }
        }

        let pending = &self.buffer[self.start..];
        if pending.len() < HEADER_LEN {
            self.reclaim();
            return None;
        }

        let payload_len = usize::from(pending[4]);
        let total = HEADER_LEN + payload_len + 1;
        debug_assert!(total <= MAX_PACKET_SIZE);
        if pending.len() < total {
            self.reclaim();
            return None;
        }

        let raw = pending[..total].to_vec();
        self.start += total;
        self.reclaim();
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
