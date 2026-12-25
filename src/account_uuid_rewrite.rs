//! Rewrite `account_uuid` inside `metadata.user_id` to the account whose token is injected
//! (`src/account-uuid-rewrite.js`).
//!
//! A streaming, byte-exact scan, not a parse: only the 36-byte value inside that one string is replaced, so the
//! length does not change and a stray `account_uuid` elsewhere in the body is never touched. The sample writes into a
//! copy; here the scan says where the value is and the rest of the body stays shared (`Parts`): a body is held until
//! its answer begins, and a copy would double that for nearly every request.
//!
//! The sample overwrites 36 bytes whatever is there. A client that is not signed in sends an empty value, and the bytes
//! after it would be lost; here only a UUID is replaced (docs/differences.md).

use bytes::Bytes;

use crate::transport::Parts;

/// `account_uuid":"` as it appears inside the escaped `user_id` string.
const PREFIX: &[u8] = b"account_uuid\\\":\\\"";

const UUID_LEN: usize = 36;

/// The keys the scan cares about; a longer key is `Other`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Key {
    #[default]
    Other,
    Metadata,
    UserId,
}

/// The longest of the keys above.
const KEY_LIMIT: usize = 8;

#[derive(Debug)]
struct Frame {
    is_obj: bool,
    /// The container is the value of a `metadata` key.
    is_metadata: bool,
    key: Key,
    awaiting_key: bool,
}

/// Looks for the one `account_uuid` of a body that comes in chunks.
#[derive(Debug, Default)]
pub struct AccountUuidFinder {
    frames: Vec<Frame>,
    in_str: bool,
    esc: bool,
    reading_key: bool,
    key_buf: Vec<u8>,
    /// Inside the `metadata.user_id` string value.
    target: bool,
    match_pos: usize,
    /// The value, from its first byte on; `None` outside it.
    value: Option<Vec<u8>>,
    /// The bytes of the chunks before this one.
    passed: usize,
    done: bool,
}

/// `8-4-4-4-12` hexadecimal digits.
fn is_uuid(value: &[u8]) -> bool {
    value.len() == UUID_LEN
        && value.iter().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

impl AccountUuidFinder {
    /// Feed a chunk. The answer is where the UUID begins, counted from the first chunk on, and which it is; it comes
    /// once, when the byte after it was seen.
    pub fn push(&mut self, chunk: &[u8]) -> Option<(usize, Vec<u8>)> {
        let mut found = None;
        let mut i = 0;
        while !self.done {
            // Jump over strings nobody reads: message text, a base64 image.
            if self.in_str && !self.esc && !self.reading_key && !self.target {
                let rest = chunk.get(i..).unwrap_or_default();
                i += rest.iter().position(|&b| b == b'"' || b == b'\\').unwrap_or(rest.len());
            }
            let Some(&b) = chunk.get(i) else { break };
            i += 1;
            self.byte(b);
            if self.done {
                found = self.value.take().map(|value| (self.passed + i - 1 - value.len(), value));
            }
        }
        self.passed += chunk.len();
        found
    }

    fn byte(&mut self, b: u8) {
        if self.target {
            return self.target_byte(b);
        }
        if self.in_str {
            if self.esc {
                self.esc = false;
            } else if b == b'\\' {
                self.esc = true;
                return;
            } else if b == b'"' {
                self.in_str = false;
                if self.reading_key {
                    let key = match self.key_buf.as_slice() {
                        b"metadata" => Key::Metadata,
                        b"user_id" => Key::UserId,
                        _ => Key::Other,
                    };
                    if let Some(top) = self.frames.last_mut() {
                        top.key = key;
                    }
                    self.key_buf.clear();
                    self.reading_key = false;
                }
                return;
            }
            // One byte past the limit is enough to know the key is neither.
            if self.reading_key && self.key_buf.len() <= KEY_LIMIT {
                self.key_buf.push(b);
            }
            return;
        }
        match b {
            b'{' | b'[' => {
                let is_obj = b == b'{';
                let is_metadata = self.frames.last().is_some_and(|t| t.key == Key::Metadata);
                self.frames.push(Frame { is_obj, is_metadata, key: Key::Other, awaiting_key: is_obj });
            }
            b'}' | b']' => {
                self.frames.pop();
            }
            b':' => {
                if let Some(top) = self.frames.last_mut() {
                    top.awaiting_key = false;
                }
            }
            b',' => {
                if let Some(top) = self.frames.last_mut().filter(|t| t.is_obj) {
                    top.awaiting_key = true;
                }
            }
            b'"' => {
                let depth = self.frames.len();
                self.in_str = true;
                self.esc = false;
                self.reading_key = false;
                match self.frames.last() {
                    Some(top) if top.is_obj && top.awaiting_key => {
                        self.reading_key = true;
                        self.key_buf.clear();
                    }
                    Some(top) if top.is_obj && top.is_metadata && top.key == Key::UserId && depth == 2 => {
                        self.target = true;
                        self.match_pos = 0;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// Inside the `user_id` value: match the `account_uuid` key and collect the value that follows.
    fn target_byte(&mut self, b: u8) {
        if let Some(value) = &mut self.value {
            // Only one account_uuid per body, and one that is no UUID is not rewritten.
            if value.len() < UUID_LEN && (b.is_ascii_hexdigit() || b == b'-') {
                value.push(b);
            } else {
                self.done = true;
                self.value = self.value.take().filter(|value| b == b'\\' && is_uuid(value));
            }
            return;
        }
        if self.esc {
            self.esc = false;
        } else if b == b'\\' {
            self.esc = true;
        } else if b == b'"' {
            self.target = false;
            self.match_pos = 0;
            return;
        }
        self.match_prefix(b);
    }

    fn match_prefix(&mut self, b: u8) {
        if PREFIX.get(self.match_pos) == Some(&b) {
            self.match_pos += 1;
            if self.match_pos == PREFIX.len() {
                self.value = Some(Vec::with_capacity(UUID_LEN));
                self.match_pos = 0;
            }
        } else {
            self.match_pos = usize::from(PREFIX.first() == Some(&b));
        }
    }
}

/// The body with the account's UUID in the place of the client's; `body` itself when there is nothing to replace.
/// Anything but a 36-character `new_uuid` changes nothing.
pub fn patch_account_uuid(body: Parts, new_uuid: Option<&str>) -> Parts {
    // `Buffer.from(s, 'latin1')`: the low byte of each UTF-16 unit.
    let Some(new_uuid) = new_uuid
        .filter(|u| u.encode_utf16().count() == UUID_LEN)
        .map(|u| u.encode_utf16().map(|unit| unit as u8).collect::<Vec<u8>>())
    else {
        return body;
    };
    let mut finder = AccountUuidFinder::default();
    match body.iter().find_map(|part| finder.push(part)) {
        Some((at, value)) if value != new_uuid => body.overwritten(at, Bytes::from(new_uuid)),
        _ => body,
    }
}

#[cfg(test)]
mod tests;
