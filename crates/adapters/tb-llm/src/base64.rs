//! Pure-Rust RFC 4648 base64 encoder (`#![forbid(unsafe_code)]`, zero external deps).

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encode raw bytes as standard padded RFC 4648 base64.
#[must_use]
pub fn encode(input: &[u8]) -> String {
    if input.is_empty() {
        return String::new();
    }
    let out_len = input.len().div_ceil(3) * 4;
    let mut out = String::with_capacity(out_len);
    for chunk in input.chunks(3) {
        let b0 = usize::from(chunk[0]);
        let b1 = usize::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = usize::from(chunk.get(2).copied().unwrap_or(0));
        let combined = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(ALPHABET[(combined >> 18) & 0x3f]));
        out.push(char::from(ALPHABET[(combined >> 12) & 0x3f]));
        out.push(if chunk.len() > 1 {
            char::from(ALPHABET[(combined >> 6) & 0x3f])
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            char::from(ALPHABET[combined & 0x3f])
        } else {
            '='
        });
    }
    out
}
