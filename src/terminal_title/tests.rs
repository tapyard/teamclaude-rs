use super::*;

// js: terminal-title.test.js:5
#[test]
fn a_zero_based_index_is_shown_one_based_with_the_name() {
    assert_eq!(format_terminal_title(0, 4, Some("work")), "teamclaude 1/4 work");
    assert_eq!(format_terminal_title(3, 4, Some("personal")), "teamclaude 4/4 personal");
}

// js: terminal-title.test.js:10
#[test]
fn the_name_is_omitted_when_absent() {
    assert_eq!(format_terminal_title(1, 2, None), "teamclaude 2/2");
}

// js: terminal-title.test.js:14
#[test]
fn no_accounts_does_not_go_negative() {
    assert_eq!(format_terminal_title(0, 0, None), "teamclaude 0/0");
}

// js: terminal-title.test.js:19
#[test]
fn a_long_account_name_is_truncated() {
    let out = format_terminal_title(0, 1, Some("user@example.com (Some Very Long Org Name)"));
    assert!(utf16_len(&out) <= "teamclaude 1/1 ".len() + 24, "{out}");
    assert!(out.ends_with('…'), "{out}");
}

// js: terminal-title.test.js:25
#[test]
fn title_sequence_wraps_in_osc_0_and_bel() {
    assert_eq!(title_sequence("teamclaude 1/4 work"), "\x1b]0;teamclaude 1/4 work\x07");
}

// js: terminal-title.test.js:29
#[test]
fn title_sequence_strips_control_characters() {
    let seq = title_sequence("evil\x07\x1b]0;pwned\x1b[31m");
    assert_eq!(seq.matches("\x1b]0;").count(), 1);
    assert_eq!(seq.matches('\x07').count(), 1);
    assert!(!seq.contains("\x1b[31m"));
}

// js: terminal-title.test.js:37
#[test]
fn title_stack_push_and_pop_are_the_xterm_sequences() {
    assert_eq!(TITLE_STACK_PUSH, "\x1b[22;2t");
    assert_eq!(TITLE_STACK_POP, "\x1b[23;2t");
}
