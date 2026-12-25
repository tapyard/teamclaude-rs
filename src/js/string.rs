//! Strings: JS whitespace, UTF-16 lengths, URI escaping, latin1 and lenient base64.
//!
//! A JS string is a sequence of UTF-16 units, a Rust one of UTF-8 bytes. Where the sample cuts a string or
//! compares `.length`, use the `utf16_*` helpers; a cut through a surrogate pair gives U+FFFD, which is what
//! Node writes for the lone surrogate too.

use crate::error::Error;

/// Whether `c` is in `\s`, which is also the set `String.prototype.trim` strips.
pub fn is_space(c: char) -> bool {
    match c {
        '\u{85}' => false,
        '\u{feff}' => true,
        _ => c.is_whitespace(),
    }
}

/// `s.trim()`.
pub fn trim(s: &str) -> &str {
    s.trim_matches(is_space)
}

/// `s.trimStart()`.
pub fn trim_start(s: &str) -> &str {
    s.trim_start_matches(is_space)
}

/// `s.trimEnd()`.
pub fn trim_end(s: &str) -> &str {
    s.trim_end_matches(is_space)
}

/// `s.length`.
pub fn utf16_len(s: &str) -> usize {
    if s.is_ascii() { s.len() } else { s.chars().map(char::len_utf16).sum() }
}

/// `s.slice(start, end)` for non-negative bounds, in UTF-16 units.
pub fn utf16_slice(s: &str, start: usize, end: usize) -> String {
    if s.is_ascii() {
        let end = end.min(s.len());
        return s.get(start..end).unwrap_or("").to_string();
    }
    let units: Vec<u16> = s.encode_utf16().skip(start).take(end.saturating_sub(start)).collect();
    String::from_utf16_lossy(&units)
}

/// `s.slice(start)`, in UTF-16 units.
pub fn utf16_slice_from(s: &str, start: usize) -> String {
    utf16_slice(s, start, usize::MAX)
}

/// `s.padStart(width)`.
pub fn pad_start(s: &str, width: usize, fill: char) -> String {
    let missing = width.saturating_sub(utf16_len(s));
    let mut out: String = std::iter::repeat_n(fill, missing).collect();
    out.push_str(s);
    out
}

/// `s.padEnd(width)`.
pub fn pad_end(s: &str, width: usize, fill: char) -> String {
    let missing = width.saturating_sub(utf16_len(s));
    let mut out = s.to_string();
    out.extend(std::iter::repeat_n(fill, missing));
    out
}

/// `encodeURIComponent(s)`.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => {
                out.push(char::from(b));
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// `decodeURIComponent(s)`: a malformed escape is an error (`URIError: URI malformed`).
pub fn decode_uri_component(s: &str) -> Result<String, Error> {
    let malformed = || Error::new("URI malformed").with_name("URIError");
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if b != b'%' {
            out.push(b);
            i += 1;
            continue;
        }
        let hex = bytes.get(i + 1..i + 3).and_then(|h| {
            let hi = char::from(h[0]).to_digit(16)?;
            let lo = char::from(h[1]).to_digit(16)?;
            u8::try_from(hi * 16 + lo).ok()
        });
        out.push(hex.ok_or_else(malformed)?);
        i += 3;
    }
    String::from_utf8(out).map_err(|_| malformed())
}

/// Bytes read as latin1, one character per byte (how Node presents header values and `toString('latin1')`).
pub fn latin1_decode(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) if s.is_ascii() => s.to_string(),
        _ => bytes.iter().map(|b| char::from(*b)).collect(),
    }
}

/// The string's characters as latin1 bytes, or `None` when one is outside the range.
pub fn latin1_encode(s: &str) -> Option<Vec<u8>> {
    if s.is_ascii() {
        return Some(s.as_bytes().to_vec());
    }
    s.chars().map(|c| u8::try_from(u32::from(c)).ok()).collect()
}

/// `Buffer.from(s, 'base64')`: both alphabets, characters outside them skipped, reading stops at `=`.
pub fn base64_decode_lenient(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for b in s.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}
