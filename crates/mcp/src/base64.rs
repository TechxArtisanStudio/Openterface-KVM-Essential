//! Minimal standard base64 (RFC 4648 alphabet, `=` padding) without extra
//! dependencies. Used by `capture_screen` / `capture_last_image` image content.

use std::fmt;

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Why a base64 string could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Base64Error {
    InvalidLength,
    InvalidChar(char),
    InvalidPadding,
}

impl fmt::Display for Base64Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Base64Error::InvalidLength => write!(f, "invalid base64 length"),
            Base64Error::InvalidChar(ch) => write!(f, "invalid base64 character {ch:?}"),
            Base64Error::InvalidPadding => write!(f, "invalid base64 padding"),
        }
    }
}

impl std::error::Error for Base64Error {}

/// Encode bytes as standard padded base64.
pub fn encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut chunks = input.chunks_exact(3);
    for chunk in &mut chunks {
        let value = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.push(ALPHABET[((value >> 18) & 0x3F) as usize] as char);
        out.push(ALPHABET[((value >> 12) & 0x3F) as usize] as char);
        out.push(ALPHABET[((value >> 6) & 0x3F) as usize] as char);
        out.push(ALPHABET[(value & 0x3F) as usize] as char);
    }
    match chunks.remainder() {
        [first] => {
            let value = u32::from(*first) << 16;
            out.push(ALPHABET[((value >> 18) & 0x3F) as usize] as char);
            out.push(ALPHABET[((value >> 12) & 0x3F) as usize] as char);
            out.push('=');
            out.push('=');
        }
        [first, second] => {
            let value = (u32::from(*first) << 16) | (u32::from(*second) << 8);
            out.push(ALPHABET[((value >> 18) & 0x3F) as usize] as char);
            out.push(ALPHABET[((value >> 12) & 0x3F) as usize] as char);
            out.push(ALPHABET[((value >> 6) & 0x3F) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

fn decode_char(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Decode standard padded base64. Whitespace is not accepted.
pub fn decode(input: &str) -> Result<Vec<u8>, Base64Error> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if bytes.len() % 4 != 0 {
        return Err(Base64Error::InvalidLength);
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for (index, chunk) in bytes.chunks_exact(4).enumerate() {
        let last = index + 1 == bytes.len() / 4;
        if chunk[0] == b'=' || chunk[1] == b'=' {
            return Err(Base64Error::InvalidPadding);
        }
        let pad_count = match (chunk[2], chunk[3]) {
            (b'=', b'=') => 2,
            (_, b'=') => 1,
            (b'=', _) => return Err(Base64Error::InvalidPadding),
            _ => 0,
        };
        if pad_count > 0 && !last {
            return Err(Base64Error::InvalidPadding);
        }
        let mut values = [0u8; 4];
        for (slot, &byte) in values.iter_mut().zip(chunk) {
            if byte == b'=' {
                continue;
            }
            *slot = decode_char(byte).ok_or_else(|| {
                Base64Error::InvalidChar(if byte.is_ascii() {
                    byte as char
                } else {
                    '\u{FFFD}'
                })
            })?;
        }
        let value = (u32::from(values[0]) << 18)
            | (u32::from(values[1]) << 12)
            | (u32::from(values[2]) << 6)
            | u32::from(values[3]);
        out.push(((value >> 16) & 0xFF) as u8);
        if pad_count < 2 {
            out.push(((value >> 8) & 0xFF) as u8);
        }
        if pad_count == 0 {
            out.push((value & 0xFF) as u8);
        }
        // Non-zero padding bits are a canonical-encoding violation:
        // one `=` leaves 2 bits from values[2], two `=` leave 4 bits from
        // values[1], both occupying the low bits of their 6-bit slots.
        if pad_count == 1 && (value & 0xC0) != 0 {
            return Err(Base64Error::InvalidPadding);
        }
        if pad_count == 2 && (value & 0xF000) != 0 {
            return Err(Base64Error::InvalidPadding);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_rfc_4648_vectors() {
        let cases: &[(&[u8], &str)] = &[
            (b"", ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
            (&[0xFF, 0x00, 0xAB], "/wCr"),
        ];
        for (bytes, encoded) in cases {
            assert_eq!(encode(bytes), *encoded);
            assert_eq!(decode(encoded).unwrap(), *bytes);
        }
    }

    #[test]
    fn rejects_invalid_input() {
        assert_eq!(decode("Zg"), Err(Base64Error::InvalidLength));
        assert!(matches!(decode("Z==="), Err(Base64Error::InvalidPadding)));
        assert!(matches!(decode("Zm9*"), Err(Base64Error::InvalidChar('*'))));
        assert!(matches!(
            decode("Zg==Zg=="),
            Err(Base64Error::InvalidPadding)
        ));
        assert!(matches!(decode("Zg="), Err(Base64Error::InvalidLength)));
        assert!(matches!(decode("Zh=="), Err(Base64Error::InvalidPadding)));
    }

    #[test]
    fn encodes_binary_round_trip() {
        let data: Vec<u8> = (0..=255).collect();
        let encoded = encode(&data);
        assert_eq!(decode(&encoded).unwrap(), data);
    }
}
