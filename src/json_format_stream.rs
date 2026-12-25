//! Streaming JSON pretty-printer for the request log (`src/json-format-stream.js`).
//!
//! One pass, keeping only the depth and the string state, so a body is readable on disk as it streams. It works
//! on bytes (the sample on latin1), so a UTF-8 sequence split across chunks survives.

/// Deepest indentation written. The sample has no bound and dies of its own output on a body of nested
/// brackets; here that would take the server down with it.
const MAX_INDENT_DEPTH: usize = 128;

#[derive(Debug)]
pub struct JsonStreamFormatter {
    indent: usize,
    pub depth: usize,
    in_str: bool,
    esc: bool,
    /// Just opened `{` or `[`: the first element needs a newline and indent.
    fresh_container: bool,
}

impl Default for JsonStreamFormatter {
    fn default() -> Self {
        Self::new(2)
    }
}

impl JsonStreamFormatter {
    pub fn new(indent: usize) -> Self {
        Self { indent, depth: 0, in_str: false, esc: false, fresh_container: false }
    }

    fn newline(&self, out: &mut Vec<u8>) {
        out.push(b'\n');
        out.resize(out.len() + self.indent * self.depth.min(MAX_INDENT_DEPTH), b' ');
    }

    /// Feed a chunk; returns the formatted bytes for it.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(chunk.len() + chunk.len() / 4);
        for &ch in chunk {
            if self.in_str {
                out.push(ch);
                if self.esc {
                    self.esc = false;
                } else if ch == b'\\' {
                    self.esc = true;
                } else if ch == b'"' {
                    self.in_str = false;
                }
                continue;
            }
            // White space outside strings is dropped and re-inserted.
            if matches!(ch, b' ' | b'\t' | b'\n' | b'\r') {
                continue;
            }
            if ch == b'}' || ch == b']' {
                // Floored at zero: a client may send more closers than openers.
                self.depth = self.depth.saturating_sub(1);
                if self.fresh_container {
                    self.fresh_container = false;
                } else {
                    self.newline(&mut out);
                }
                out.push(ch);
                continue;
            }
            if self.fresh_container {
                self.newline(&mut out);
                self.fresh_container = false;
            }
            out.push(ch);
            match ch {
                b'{' | b'[' => {
                    self.depth += 1;
                    self.fresh_container = true;
                }
                b',' => self.newline(&mut out),
                b':' => out.push(b' '),
                b'"' => self.in_str = true,
                _ => {}
            }
        }
        out
    }
}

#[cfg(test)]
mod tests;
