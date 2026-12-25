use super::*;

const URL: &str = "https://claude.ai/oauth/authorize?code=true&client_id=abc&state=xyz";

// js: osc.test.js:11
#[test]
fn hyperlink_opens_writes_the_text_and_closes() {
    assert_eq!(hyperlink(URL, "Open", None), format!("\x1b]8;;{URL}\x1b\\Open\x1b]8;;\x1b\\"));
}

// js: osc.test.js:15
#[test]
fn an_id_joins_pieces_into_one_link() {
    assert_eq!(hyperlink(URL, "a", Some("login-1")), format!("\x1b]8;id=login-1;{URL}\x1b\\a\x1b]8;;\x1b\\"));
    assert!(hyperlink(URL, "a", Some("x;y:z")).starts_with("\x1b]8;id=xyz;"));
}

// js: osc.test.js:21
#[test]
fn nothing_in_the_url_can_end_the_sequence_early() {
    let seq = hyperlink("https://example.test/a b\x1b\\\x07é", "x", None);
    let uri = &seq["\x1b]8;;".len()..seq.find("\x1b\\").unwrap()];
    assert_eq!(uri, "https://example.test/a%20b%1B\\%07%C3%A9");
    assert_eq!(seq.matches('\x1b').count(), 4);
}

// js: osc.test.js:29
#[test]
fn clipboard_is_osc_52_base64_ended_by_bel() {
    assert_eq!(clipboard_sequence(URL, false), format!("\x1b]52;c;{}\x07", base64(URL)));
}

// js: osc.test.js:34
#[test]
fn inside_tmux_the_plain_and_the_wrapped_sequence_are_both_sent() {
    let plain = clipboard_sequence(URL, false);
    let seq = clipboard_sequence(URL, true);
    let wrapped = seq.strip_prefix(&plain).expect("plain first");
    assert_eq!(wrapped, format!("\x1bPtmux;\x1b{plain}\x1b\\"));
}

// js: osc.test.js:42
#[test]
fn tmux_passthrough_doubles_every_esc() {
    assert_eq!(tmux_passthrough("\x1b]8;;u\x1b\\"), "\x1bPtmux;\x1b\x1b]8;;u\x1b\x1b\\\x1b\\");
}
