//! Which conversation a request belongs to, for session-aware routing (`src/conversation.js`).
//!
//! A client session id names a client, not a conversation: subagents share it. The prompt cache is keyed on the
//! start of the request, in practice the first message, so that is what identifies a conversation. The digest is
//! over the raw bytes: `cache_control` markers do not sit on the first message, so parsing would buy nothing.

use ring::digest::{Context, SHA256};

use crate::crypto::base64url;

/// How much of a conversation's opening is read; a pasted file must not set the cost of routing.
pub const MAX_CONVERSATION_BYTES: usize = 64 * 1024;

/// How far into a body the opening is looked for before giving up.
pub const MAX_SCAN_PREFIX_BYTES: usize = 1024 * 1024;

/// 132 bits of SHA-256.
const DIGEST_CHARS: usize = 22;

/// Outside the characters a session id may hold, so an id can never spell a composite key itself.
const SEPARATOR: char = '/';

fn is_json_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

/// The byte range of the first element of the top-level `messages` array. Scans rather than parses, and stops at
/// the first `messages` key (`JSON.parse` would take the last of a repeated one).
fn first_message_range(body: &[u8]) -> Option<(usize, usize)> {
    // `true` for an object. `depth` is kept apart: stray closers drive it below zero.
    let mut stack: Vec<bool> = Vec::new();
    let mut depth: i64 = 0;
    let mut in_string = false;
    let mut escaped = false;
    let mut awaiting_key = false;
    let mut key_start: Option<usize> = None;
    let mut key_is_messages = false;
    // Depth inside the messages array, once found.
    let mut array_depth: Option<i64> = None;
    let mut start: Option<usize> = None;

    // The element ends at its own last byte, not where the delimiter after it begins: a pretty-printed body puts
    // white space before the `]` of the first turn and none before the `,` of later ones.
    let up_to = |from: usize, mut to: usize| {
        while to > from && body.get(to - 1).is_some_and(|b| is_json_space(*b)) {
            to -= 1;
        }
        (from, to)
    };

    for (i, &b) in body.iter().enumerate() {
        match start {
            Some(start) if i - start >= MAX_CONVERSATION_BYTES => return Some((start, start + MAX_CONVERSATION_BYTES)),
            None if i >= MAX_SCAN_PREFIX_BYTES => return None,
            _ => {}
        }

        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
                if let Some(from) = key_start.take() {
                    key_is_messages = body.get(from..i) == Some(b"messages");
                } else if let Some(start) = start
                    && Some(depth) == array_depth
                {
                    return Some(up_to(start, i + 1));
                }
            }
            continue;
        }

        if start.is_none() && Some(depth) == array_depth && !is_json_space(b) {
            if b == b']' {
                return None;
            }
            start = Some(i);
        }

        match b {
            b'{' => {
                stack.push(true);
                depth += 1;
                awaiting_key = true;
                key_is_messages = false;
            }
            b'[' => {
                stack.push(false);
                depth += 1;
                awaiting_key = false;
                if array_depth.is_none() && depth == 2 && key_is_messages {
                    array_depth = Some(depth);
                }
            }
            b'}' | b']' => {
                stack.pop();
                depth -= 1;
                key_is_messages = false;
                if let (Some(start), Some(array)) = (start, array_depth)
                    && depth < array
                {
                    return Some(up_to(start, i));
                }
                if depth == 0 {
                    return None;
                }
            }
            b':' => awaiting_key = false,
            b',' => {
                if let Some(start) = start
                    && Some(depth) == array_depth
                {
                    return Some(up_to(start, i));
                }
                awaiting_key = stack.last() == Some(&true);
            }
            b'"' => {
                in_string = true;
                if awaiting_key && stack.last() == Some(&true) {
                    key_start = Some(i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// A digest of the conversation's opening, or `None` when the body names none; routing then falls back to the
/// session id.
pub fn conversation_digest(body: &[u8]) -> Option<String> {
    let (from, to) = first_message_range(body)?;
    let mut hash = Context::new(&SHA256);
    hash.update(body.get(from..to)?);
    // The length goes in too, so an opening is not confused with one that merely starts the same way.
    hash.update(format!("|{}", to - from).as_bytes());
    let mut digest = base64url(hash.finish().as_ref());
    digest.truncate(DIGEST_CHARS);
    Some(digest)
}

/// The key session-aware routing pins on: the session id, narrowed to the conversation within it.
pub fn pin_key_for(session_id: Option<&str>, digest: Option<&str>) -> Option<String> {
    let session_id = session_id.filter(|s| !s.is_empty())?;
    Some(match digest.filter(|d| !d.is_empty()) {
        Some(digest) => format!("{session_id}{SEPARATOR}{digest}"),
        None => session_id.to_string(),
    })
}

#[cfg(test)]
mod tests;
