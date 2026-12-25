//! The active account in the terminal title (`src/terminal-title.js`). The caller owns the TTY gate and the
//! interval.

use crate::js::{self, utf16_len, utf16_slice};

/// The xterm title stack: save the shell's title on start, restore it on exit.
pub const TITLE_STACK_PUSH: &str = "\x1b[22;2t";
pub const TITLE_STACK_POP: &str = "\x1b[23;2t";

const NAME_WIDTH: usize = 24;

fn truncate(s: &str, max: usize) -> String {
    if utf16_len(s) <= max { s.to_string() } else { format!("{}…", utf16_slice(s, 0, max - 1)) }
}

/// `teamrouter <pos>/<total> <name>`; `index` is 0-based.
pub fn format_terminal_title(index: usize, total: usize, name: Option<&str>) -> String {
    let position = if total > 0 { format!("{}/{total}", index + 1) } else { "0/0".into() };
    let who = name.filter(|n| !n.is_empty()).map(|n| format!(" {}", truncate(n, NAME_WIDTH))).unwrap_or_default();
    format!("teamrouter {position}{who}")
}

/// The OSC 0 sequence, with control characters blanked so a crafted name cannot break out of it.
pub fn title_sequence(title: &str) -> String {
    let safe: String = title.chars().map(|c| if c.is_ascii_control() { ' ' } else { c }).collect();
    format!("\x1b]0;{}\x07", js::string::trim_end(&safe))
}

#[cfg(test)]
mod tests;
