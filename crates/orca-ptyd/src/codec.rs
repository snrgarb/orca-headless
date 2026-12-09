//! Minimal standard-alphabet base64.
//!
//! The daemon protocol carries PTY bytes as base64 inside NDJSON. A
//! dependency-free implementation keeps the daemon small; decoding is strict so
//! malformed input is a `bad_request` rather than garbage written to a PTY.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Why a base64 string could not be decoded.
#[derive(Debug, PartialEq, Eq)]
pub struct DecodeError;

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid base64")
    }
}

impl std::error::Error for DecodeError {}

/// Encode bytes as standard base64 with padding.
pub fn encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let a = u32::from(chunk[0]);
        let b = chunk.get(1).copied().map(u32::from);
        let c = chunk.get(2).copied().map(u32::from);
        let triple = (a << 16) | (b.unwrap_or(0) << 8) | c.unwrap_or(0);
        out.push(ALPHABET[(triple >> 18) as usize & 0x3f] as char);
        out.push(ALPHABET[(triple >> 12) as usize & 0x3f] as char);
        out.push(if b.is_some() {
            ALPHABET[(triple >> 6) as usize & 0x3f] as char
        } else {
            '='
        });
        out.push(if c.is_some() {
            ALPHABET[triple as usize & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

/// Decode standard base64, with or without padding.
pub fn decode(text: &str) -> Result<Vec<u8>, DecodeError> {
    let bytes = text.as_bytes();
    let unpadded = bytes.iter().rev().take_while(|b| **b == b'=').count();
    if unpadded > 2 {
        return Err(DecodeError);
    }
    let body = &bytes[..bytes.len() - unpadded];
    if body.len() % 4 == 1 {
        return Err(DecodeError);
    }
    let mut out = Vec::with_capacity(body.len() / 4 * 3 + 3);
    let mut buffer: u32 = 0;
    let mut bits = 0u32;
    for byte in body {
        let value = decode_symbol(*byte)?;
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Ok(out)
}

fn decode_symbol(byte: u8) -> Result<u32, DecodeError> {
    match byte {
        b'A'..=b'Z' => Ok(u32::from(byte - b'A')),
        b'a'..=b'z' => Ok(u32::from(byte - b'a') + 26),
        b'0'..=b'9' => Ok(u32::from(byte - b'0') + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(DecodeError),
    }
}

/// The number of bytes a standard base64 string decodes to, without decoding.
///
/// Saturating on malformed input: the caller uses it for offsets, and a hostile
/// or buggy peer must not be able to underflow it into a panic.
pub fn decoded_len(text: &str) -> usize {
    let padding = text
        .bytes()
        .rev()
        .take_while(|byte| *byte == b'=')
        .count()
        .min(2);
    (text.len() / 4 * 3).saturating_sub(padding)
}

#[cfg(test)]
mod tests {
    use super::{decode, encode};

    #[test]
    fn round_trips_every_remainder() {
        for len in 0..32 {
            let data: Vec<u8> = (0..len).map(|i| (i * 37 % 256) as u8).collect();
            let encoded = encode(&data);
            assert_eq!(decode(&encoded).expect("decode own encoding"), data);
        }
    }

    #[test]
    fn encodes_known_vectors() {
        assert_eq!(encode(b""), "");
        assert_eq!(encode(b"f"), "Zg==");
        assert_eq!(encode(b"fo"), "Zm8=");
        assert_eq!(encode(b"foo"), "Zm9v");
        assert_eq!(encode(b"foob"), "Zm9vYg==");
        assert_eq!(encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn decodes_binary_bytes() {
        let data = [0u8, 255, 128, 17, 0, 7];
        assert_eq!(decode(&encode(&data)).expect("round trip"), data);
    }

    #[test]
    fn rejects_garbage() {
        assert!(decode("****").is_err());
        assert!(decode("Z").is_err());
        assert!(decode("Zg===").is_err());
        assert!(decode("Zg=$").is_err());
    }

    #[test]
    fn decoded_len_matches_decode() {
        for len in 0..32 {
            let data: Vec<u8> = (0..len).map(|i| (i * 37 % 256) as u8).collect();
            assert_eq!(crate::codec::decoded_len(&encode(&data)), data.len());
        }
    }

    #[test]
    fn decoded_len_never_underflows_on_garbage() {
        for text in ["", "=", "==", "===", "Z", "%%%%", "aGk"] {
            assert!(crate::codec::decoded_len(text) <= text.len());
        }
    }
}
