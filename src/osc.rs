//! The two OSC sequences the TUI writes on purpose (`src/osc.js`): a hyperlink (OSC 8) and a clipboard write
//! (OSC 52), for the sign-in link of the login panel. Everything foreign in a frame is scrubbed elsewhere; these
//! only take values the TUI composed itself.

use crate::crypto::base64;

const ESC: &str = "\x1b";
const ST: &str = "\x1b\\";
const BEL: &str = "\x07";

/// Anything outside printable ASCII, percent-encoded as UTF-8: ESC or BEL inside a URI would end the sequence.
fn ascii_only(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii_graphic() {
            out.push(c);
        } else {
            for b in c.encode_utf8(&mut [0; 4]).bytes() {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

/// `text` as a terminal hyperlink to `url`. `id` joins the pieces of a wrapped URL into one link. `text` is drawn
/// as given.
pub fn hyperlink(url: &str, text: &str, id: Option<&str>) -> String {
    // `:` and `;` separate the params themselves.
    let params = match id.filter(|id| !id.is_empty()) {
        Some(id) => format!("id={}", ascii_only(id).replace([':', ';'], "")),
        None => String::new(),
    };
    format!("{ESC}]8;{params};{}{ST}{text}{ESC}]8;;{ST}", ascii_only(url))
}

/// Wrap a sequence in tmux's DCS passthrough; every ESC inside is doubled.
pub fn tmux_passthrough(seq: &str) -> String {
    format!("{ESC}Ptmux;{}{ST}", seq.replace(ESC, "\x1b\x1b"))
}

/// Ask the terminal to put `text` on the clipboard. Inside tmux both the plain and the wrapped form are sent,
/// since either of two options may be the one set.
pub fn clipboard_sequence(text: &str, tmux: bool) -> String {
    let osc = format!("{ESC}]52;c;{}{BEL}", base64(text));
    if tmux { format!("{osc}{}", tmux_passthrough(&osc)) } else { osc }
}

#[cfg(test)]
mod tests;
