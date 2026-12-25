//! What may reach an operator's terminal or a log file (`src/safe-text.js`).
//!
//! A pin segment, an account name or a session title is somebody else's text. An escape sequence in it would
//! drive the terminal, and a newline would forge a whole log line, so both are stripped once, at the boundary.

use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory};

use crate::js::string::is_space;
use crate::js::{utf16_len, utf16_slice};

/// Whether `c` is in `\p{C}`: controls, format characters, private use and unassigned.
pub fn is_control_like(c: char) -> bool {
    !(' '..='~').contains(&c) && c.general_category_group() == GeneralCategoryGroup::Other
}

/// Length in bytes of a CSI sequence (`ESC [ params intermediates final`) at the start of `s`.
pub fn csi_len(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    if !b.starts_with(b"\x1b[") {
        return None;
    }
    let mut i = 2;
    while matches!(b.get(i), Some(0x30..=0x3f)) {
        i += 1;
    }
    while matches!(b.get(i), Some(0x20..=0x2f)) {
        i += 1;
    }
    matches!(b.get(i), Some(0x40..=0x7e)).then_some(i + 1)
}

/// Strip escape sequences and control characters, and collapse the white space they leave.
pub fn sanitize_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut gap = false;
    let mut rest = value;
    while let Some(c) = rest.chars().next() {
        let (len, blank) = match csi_len(rest) {
            Some(len) => (len, true),
            None => (c.len_utf8(), is_space(c) || is_control_like(c)),
        };
        rest = &rest[len..];
        if blank {
            gap = true;
            continue;
        }
        if gap && !out.is_empty() {
            out.push(' ');
        }
        gap = false;
        out.push(c);
    }
    out
}

/// The bound `safe_line` applies where the sample names none.
pub const SAFE_LINE_MAX: usize = 120;

/// `sanitize_text`, cut to `max` UTF-16 units. `safeLine(x)` is `safe_line(x, SAFE_LINE_MAX)`.
pub fn safe_line(value: &str, max: usize) -> String {
    let cleaned = sanitize_text(value);
    if utf16_len(&cleaned) > max { utf16_slice(&cleaned, 0, max) } else { cleaned }
}

/// `value` as one POSIX shell word: bare when plainly safe, else single-quoted.
pub fn shell_word(value: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '@' | '+' | '-');
    if !value.is_empty() && value.chars().all(safe) {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // js: safe-text.test.js:12
    #[test]
    fn sanitize_text_removes_every_escape_form_not_just_colour() {
        for (dirty, clean) in [
            ("a\x1b[2Jb", "a b"),
            ("a\x1b[1;1Hb", "a b"),
            ("a\x1b[31mb", "a b"),
            ("a\u{9b}b", "a b"),
            ("a\nb\r\nc", "a b c"),
            ("a\u{202e}b", "a b"),
            ("  spaced   out  ", "spaced out"),
            ("\0\x1b\x7f", ""),
        ] {
            assert_eq!(sanitize_text(dirty), clean, "{dirty:?}");
        }
        assert_eq!(sanitize_text("é 😀 \x1b["), "é 😀 [");
    }

    // js: safe-text.test.js:29
    #[test]
    fn safe_line_bounds_the_result_for_a_fixed_width_column() {
        assert_eq!(safe_line(&"x".repeat(300), SAFE_LINE_MAX).len(), 120);
        assert_eq!(safe_line(&"x".repeat(300), 10), "x".repeat(10));
        assert_eq!(safe_line("short", SAFE_LINE_MAX), "short");
    }

    #[test]
    fn shell_words_are_quoted_unless_plain() {
        assert_eq!(shell_word("a.b@c+d-e_1"), "a.b@c+d-e_1");
        assert_eq!(shell_word("it's $HOME"), "'it'\\''s $HOME'");
        assert_eq!(shell_word(""), "''");
    }
}
