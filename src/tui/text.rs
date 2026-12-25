//! ANSI text: widths, padding, cutting, scrubbing (`src/tui.js`, 32–275).

use serde_json::Value;

use crate::js::{self, utf16_slice};
use crate::safe_text::{csi_len, is_control_like, safe_line};

pub const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// The spinner is drawn only beside in-flight requests; animating it on an idle proxy wakes the process to redraw
/// the same frame, which keeps a laptop from sleeping. So the tick is fast only while there is something to animate.
pub const SPIN_MS: f64 = 500.0;
pub const IDLE_TICK_MS: f64 = 5_000.0;
/// An unchanged frame is still repainted now and then: something else may have written over the terminal.
pub const FORCE_REPAINT_MS: f64 = 60_000.0;

pub const ESC: &str = "\x1b[";
pub const RESET: &str = "\x1b[0m";
pub const BOLD: &str = "\x1b[1m";
pub const DIM: &str = "\x1b[2m";
/// Reverse video, the BIOS-style settings cursor.
pub const REV: &str = "\x1b[7m";

pub fn bold(s: &str) -> String {
    format!("{BOLD}{s}{RESET}")
}

pub fn dim(s: &str) -> String {
    format!("{DIM}{s}{RESET}")
}

pub fn fg(code: u32, s: &str) -> String {
    format!("{ESC}{code}m{s}{RESET}")
}

pub fn green(s: &str) -> String {
    fg(32, s)
}

pub fn yellow(s: &str) -> String {
    fg(33, s)
}

pub fn red(s: &str) -> String {
    fg(31, s)
}

pub fn cyan(s: &str) -> String {
    fg(36, s)
}

pub fn gray(s: &str) -> String {
    fg(90, s)
}

/// The colour of a request line's cache figures, by the state `cache_usage_state` gives.
pub fn cache_paint(state: &str) -> fn(&str) -> String {
    match state {
        "hit" => green,
        "partial" => yellow,
        "miss" => red,
        _ => dim,
    }
}

/// The foreground colours a route's `color` can name. Bright variants tell several routes apart.
pub const NAMED_FG: [(&str, u32); 13] = [
    ("red", 31),
    ("green", 32),
    ("yellow", 33),
    ("blue", 34),
    ("magenta", 35),
    ("cyan", 36),
    ("white", 37),
    ("brightred", 91),
    ("brightgreen", 92),
    ("brightyellow", 93),
    ("brightblue", 94),
    ("brightmagenta", 95),
    ("brightcyan", 96),
];

fn named_fg(name: &str) -> Option<u32> {
    let lower = name.to_lowercase();
    NAMED_FG.iter().find(|(n, _)| *n == lower).map(|(_, code)| *code)
}

pub fn is_route_color(name: &str) -> bool {
    named_fg(name).is_some()
}

/// The code a route is painted with: its own colour, else cyan.
pub fn route_color_code(name: Option<&str>) -> u32 {
    name.and_then(named_fg).unwrap_or(36)
}

/// Stable colours that tell concurrent sessions apart. Red (errors) and gray (timestamps) are left out.
const SESSION_FG: [u32; 9] = [36, 35, 34, 33, 94, 95, 96, 93, 92];
/// Enough of a session id to tell a handful apart.
pub const SESSION_ID_LEN: usize = 6;

pub fn session_color_code(sid: &str) -> u32 {
    let h = sid.encode_utf16().fold(0u32, |h, unit| h.wrapping_mul(31).wrapping_add(u32::from(unit)));
    SESSION_FG.get(h as usize % SESSION_FG.len()).copied().unwrap_or(36)
}

/// The id is a client header, and C1 bytes pass Node's parser, so only the shape Claude Code sends is shown as is.
pub fn short_sid(sid: &str) -> String {
    let safe = !sid.is_empty() && sid.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    let shown = if safe {
        sid.to_string()
    } else {
        Some(safe_line(sid, 64)).filter(|s| !s.is_empty()).unwrap_or_else(|| "?".into())
    };
    utf16_slice(&shown, 0, SESSION_ID_LEN)
}

/// The coloured session column: the title Claude Code holds for the session, else the short id, in `width` display
/// columns; blank without a session.
pub fn session_tag(sid: Option<&str>, title: Option<&str>, width: usize) -> String {
    let Some(sid) = sid.filter(|s| !s.is_empty()) else { return " ".repeat(width) };
    let label = title.filter(|t| !t.is_empty()).map_or_else(|| short_sid(sid), str::to_string);
    fg(session_color_code(sid), &rpad(&truncate(&label, width), width))
}

/// Which quota family (`fable`, `sonnet`) a route belongs beside, `None` for a general one. Auto routes are named
/// so; a configured route is judged by its globs.
pub fn route_family(route: &Value) -> Option<&'static str> {
    let name = route.get("name").map_or_else(|| "undefined".to_string(), js::string_of);
    let globs: Vec<String> = route["match"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|g| if g.is_null() { String::new() } else { js::string_of(g) })
        .collect();
    let hay = format!("{name} {}", globs.join(" ")).to_lowercase();
    ["fable", "sonnet"].into_iter().find(|family| hay.contains(family))
}

/// The `►` of a route on an account: bold for its manual pin, dim while the member is ineligible.
pub fn route_glyph(paint: impl Fn(&str) -> String, eligible: bool, pinned: bool) -> String {
    let marker = paint("►");
    if pinned {
        bold(&marker)
    } else if eligible {
        marker
    } else {
        dim(&marker)
    }
}

/// Length of an SGR sequence (`ESC [ digits ; m`) at the start of `s`.
fn sgr_len(s: &str) -> Option<usize> {
    let rest = s.strip_prefix(ESC)?;
    let params = rest.bytes().take_while(|b| b.is_ascii_digit() || *b == b';').count();
    (rest.as_bytes().get(params) == Some(&b'm')).then_some(ESC.len() + params + 1)
}

/// Length of an OSC sequence through its BEL or ST terminator, or up to where it breaks off.
fn osc_len(s: &str) -> Option<usize> {
    let rest = s.strip_prefix("\x1b]")?;
    let body = rest.find(['\x07', '\x1b']).unwrap_or(rest.len());
    let after = rest.get(body..).unwrap_or("");
    let terminator = if after.starts_with('\x07') {
        1
    } else if after.starts_with("\x1b\\") {
        2
    } else {
        0
    };
    Some(2 + body + terminator)
}

/// `s` without its SGR sequences.
pub fn strip(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        let len = match sgr_len(rest) {
            Some(len) => len,
            None => {
                out.push(c);
                c.len_utf8()
            }
        };
        rest = rest.get(len..).unwrap_or("");
    }
    out
}

/// What a composed line may still carry when it reaches the frame: SGR colour and nothing else a terminal would act
/// on. Every other escape form came from a value that was not ours.
pub fn scrub_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        let len = if let Some(len) = sgr_len(rest) {
            out.push_str(rest.get(..len).unwrap_or(""));
            len
        } else if let Some(len) = osc_len(rest).or_else(|| csi_len(rest)) {
            len
        } else {
            if !is_control_like(c) {
                out.push(c);
            }
            c.len_utf8()
        };
        rest = rest.get(len..).unwrap_or("");
    }
    out
}

/// Terminal columns of one code point: 0 for combining and zero-width marks, 2 for East Asian wide and fullwidth
/// characters and emoji, else 1. A compact subset of the Unicode ranges; a ZWJ emoji counts per component.
pub fn char_width(c: char) -> usize {
    match u32::from(c) {
        0 => 0,
        0x0300..=0x036f
        | 0x0483..=0x0489
        | 0x0591..=0x05bd
        | 0x0610..=0x061a
        | 0x064b..=0x065f
        | 0x0e31..=0x0e3a
        | 0x200b
        | 0x200d..=0x200f
        | 0x20d0..=0x20ff
        | 0xfe00..=0xfe0f => 0,
        0x1100..=0x115f
        | 0x2e80..=0x303e
        | 0x3041..=0x33ff
        | 0x3400..=0x4dbf
        | 0x4e00..=0x9fff
        | 0xa000..=0xa4cf
        | 0xac00..=0xd7a3
        | 0xf900..=0xfaff
        | 0xfe30..=0xfe4f
        | 0xff00..=0xff60
        | 0xffe0..=0xffe6
        | 0x1f300..=0x1faff
        | 0x20000..=0x3fffd => 2,
        _ => 1,
    }
}

/// Visible width of a string: SGR stripped, each code point measured.
pub fn display_width(s: &str) -> usize {
    strip(s).chars().map(char_width).sum()
}

/// `s` padded with spaces to `w` columns.
pub fn rpad(s: &str, w: usize) -> String {
    let gap = w.saturating_sub(display_width(s));
    format!("{s}{}", " ".repeat(gap))
}

/// A comma-separated input (route globs, account names) as trimmed, non-empty tokens.
pub fn split_csv(value: &str) -> Vec<String> {
    value.split(',').map(js::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
}

/// Cut a string with ANSI codes to at most `w` columns and reset. Only a well-formed SGR is copied through; copying
/// "ESC up to the next m" would carry an erase or a clipboard write into the frame.
pub fn truncate(s: &str, w: usize) -> String {
    let mut width = 0;
    let mut out = String::new();
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        if c == '\x1b' {
            let sgr = sgr_len(rest);
            out.push_str(rest.get(..sgr.unwrap_or(0)).unwrap_or(""));
            rest = rest.get(sgr.unwrap_or(1)..).unwrap_or("");
            continue;
        }
        rest = rest.get(c.len_utf8()..).unwrap_or("");
        // A stray control (BEL, a C1 byte) is dropped, not drawn.
        let cp = u32::from(c);
        if cp < 0x20 || (0x7f..=0x9f).contains(&cp) {
            continue;
        }
        // A wide glyph that would cross the limit is dropped whole; the caller's padding fills the column.
        let cw = char_width(c);
        if width + cw > w {
            break;
        }
        out.push(c);
        width += cw;
    }
    out.push_str(RESET);
    out
}

#[cfg(test)]
#[path = "text_tests.rs"]
mod tests;
