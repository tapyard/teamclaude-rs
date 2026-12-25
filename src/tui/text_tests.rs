use super::*;

// js: tui-display-width.test.js:7
#[test]
fn ascii_width_is_the_character_count() {
    assert_eq!(display_width("hello@example.com"), 17);
}

// js: tui-display-width.test.js:11
#[test]
fn cjk_characters_are_two_columns() {
    assert_eq!(display_width("中文"), 4);
    assert_eq!(display_width("한글"), 4);
    assert_eq!(display_width("あ"), 2);
}

// js: tui-display-width.test.js:17
#[test]
fn fullwidth_forms_are_two_columns() {
    assert_eq!(display_width("ＡＢ"), 4);
}

// js: tui-display-width.test.js:21
#[test]
fn combining_marks_add_no_width() {
    assert_eq!(display_width("e\u{301}"), 1);
    assert_eq!(display_width("a\u{300}b"), 2);
}

// js: tui-display-width.test.js:26
#[test]
fn a_variation_selector_is_zero_width() {
    assert_eq!(display_width("❤\u{fe0f}"), 1);
}

// js: tui-display-width.test.js:30
#[test]
fn an_emoji_outside_the_bmp_is_two_columns() {
    assert_eq!(display_width("\u{1F7E2}"), 2);
}

// js: tui-display-width.test.js:34
#[test]
fn ansi_escapes_do_not_count() {
    assert_eq!(display_width("\x1b[42;30mok\x1b[0m"), 2);
}

// js: tui-display-width.test.js:38
#[test]
fn truncate_stops_before_a_wide_glyph_that_would_overflow() {
    assert_eq!(strip(&truncate("中文中", 3)), "中");
}

// js: tui-display-width.test.js:43
#[test]
fn truncate_keeps_a_wide_glyph_that_fits() {
    assert_eq!(strip(&truncate("中文", 4)), "中文");
}

const CLIP: &str = "\x1b]52;c;aGVsbG8=\x07";
const CLEAR: &str = "\x1b[2J\x1b[1;1H";

// js: tui-hostile-input.test.js:94
#[test]
fn scrub_line_and_truncate_refuse_non_sgr_escapes() {
    assert_eq!(scrub_line(&format!("a{CLIP}b{CLEAR}c\u{9b}d\x07e")), "abcde");
    assert_eq!(scrub_line("\x1b]0;title\x1b\\x"), "x");
    let cut = truncate(&format!("\x1b[31m{CLIP}red{CLEAR}\x07"), 20);
    assert!(!strip(&cut).contains(['\x1b', '\x07']), "{cut:?}");
    assert!(cut.starts_with("\x1b[31m"), "{cut:?}");
}
