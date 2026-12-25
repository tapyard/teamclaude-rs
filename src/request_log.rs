//! Streaming body writer of the request log (`src/request-log.js`).
//!
//! JSON bodies are pretty-printed as they stream, never buffered whole, so a request that blocks leaves its
//! partial body on disk. A body longer than the cap is truncated rather than dropped. What is written are bytes,
//! the body's own.

use crate::json_format_stream::JsonStreamFormatter;

pub fn truncation_note(bytes: u64) -> String {
    format!("... truncated {bytes} bytes ...")
}

/// How one direction's body is written: formatter or raw is decided on the first chunk.
pub struct BodyWriter<W: FnMut(&[u8])> {
    write: W,
    label: String,
    is_stream: bool,
    decided: bool,
    fmt: Option<JsonStreamFormatter>,
    header_written: bool,
    /// Counted in body bytes, not bytes written: pretty-printing expands what it keeps.
    remaining: u64,
    dropped: u64,
}

/// White space as `trimStart` sees it in a latin1 string.
fn is_latin1_space(b: u8) -> bool {
    matches!(b, 9..=13 | b' ' | 0xa0)
}

impl<W: FnMut(&[u8])> BodyWriter<W> {
    /// `max_bytes` of 0 is no cap.
    pub fn new(write: W, label: impl Into<String>, content_type: Option<&str>, max_bytes: u64) -> Self {
        Self {
            write,
            label: label.into(),
            is_stream: content_type.is_some_and(|t| t.contains("event-stream")),
            decided: false,
            fmt: None,
            header_written: false,
            remaining: if max_bytes > 0 { max_bytes } else { u64::MAX },
            dropped: 0,
        }
    }

    pub fn chunk(&mut self, buf: &[u8]) {
        if buf.is_empty() {
            return;
        }
        if self.remaining == 0 {
            self.dropped += buf.len() as u64;
            return;
        }
        if !self.header_written {
            (self.write)(format!("\n\n=== {} ===\n", self.label).as_bytes());
            self.header_written = true;
        }
        if !self.decided {
            let first = buf.iter().find(|b| !is_latin1_space(**b));
            if !self.is_stream && matches!(first, Some(b'{' | b'[')) {
                self.fmt = Some(JsonStreamFormatter::default());
            }
            self.decided = true;
        }
        let take = usize::try_from(self.remaining).map_or(buf.len(), |r| r.min(buf.len()));
        let kept = buf.get(..take).unwrap_or(buf);
        self.dropped += (buf.len() - kept.len()) as u64;
        self.remaining -= kept.len() as u64;
        match &mut self.fmt {
            Some(fmt) => (self.write)(&fmt.push(kept)),
            None => (self.write)(kept),
        }
    }

    /// A streamed body is truncated from the head only: a tail would need a buffer per stream, and a stream that
    /// hangs would lose it.
    pub fn end(&mut self) {
        if self.dropped > 0 {
            (self.write)(format!("\n{}\n", truncation_note(self.dropped)).as_bytes());
        }
    }
}

#[cfg(test)]
mod tests;
