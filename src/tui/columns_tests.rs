use regex_lite::Regex;
use serde_json::{Value, json};

use super::*;
use crate::api_credit::sanitize_credit_view;
use crate::clock;
use crate::tui::text::strip;

#[track_caller]
fn matches(text: &str, pattern: &str) {
    assert!(Regex::new(pattern).unwrap().is_match(text), "no /{pattern}/ in {text:?}");
}

// js: tui-display-width.test.js:47
#[test]
fn fit_line_pads_the_column_a_dropped_wide_glyph_leaves() {
    let out = fit_line("中文中", 3);
    assert_eq!(display_width(&out), 3);
    assert_eq!(strip(&out), "中 ");
}

// js: tui-display-width.test.js:55
#[test]
fn fit_line_leaves_an_exact_line_and_pads_a_short_one() {
    assert_eq!(strip(&fit_line("ab", 2)), "ab");
    assert_eq!(strip(&fit_line("中", 4)), "中  ");
}

// ── bar ──────────────────────────────────────────────────────

const WINDOW: f64 = 3_600_000.0;
const H: f64 = 3_600_000.0;

/// `bar(ratio, w, resetTs, windowMs, threshold)`.
fn drawn(ratio: f64, w: usize, reset: Option<f64>, window: Option<f64>, threshold: Option<f64>) -> String {
    bar(Some(ratio), w, reset, window, threshold, true)
}

fn simple(ratio: f64) -> String {
    drawn(ratio, 10, None, None, None)
}

fn paced(ratio: f64, reset_in: f64) -> String {
    drawn(ratio, 10, Some(now_ms() + reset_in), Some(WINDOW), None)
}

fn plain(bar: &str) -> String {
    strip(bar).trim().to_string()
}

// js: tui-bar.test.js:10
#[test]
fn green_and_yellow_fills_use_a_black_label() {
    matches(&simple(0.5), r"\x1b\[42;30m");
    matches(&simple(0.8), r"\x1b\[43;30m");
}

// js: tui-bar.test.js:15
#[test]
fn red_fill_keeps_a_white_label() {
    matches(&simple(0.95), r"\x1b\[41;97m");
}

// js: tui-bar.test.js:19
#[test]
fn the_empty_portion_is_gray_on_gray() {
    matches(&simple(0.5), r"\x1b\[100;37m");
}

// js: tui-bar.test.js:29
#[test]
fn under_pace_is_green_even_at_high_fill() {
    matches(&paced(0.3, WINDOW / 2.0), r"\x1b\[42;30m");
    matches(&paced(0.88, WINDOW * 0.1), r"\x1b\[42;30m");
}

// js: tui-bar.test.js:38
#[test]
fn slightly_ahead_of_pace_is_yellow() {
    matches(&paced(0.54, WINDOW / 2.0), r"\x1b\[43;30m");
}

// js: tui-bar.test.js:43
#[test]
fn well_ahead_of_pace_is_orange() {
    matches(&paced(0.62, WINDOW / 2.0), r"\x1b\[48;5;208;30m");
}

// js: tui-bar.test.js:48
#[test]
fn far_ahead_of_pace_is_red() {
    matches(&paced(0.70, WINDOW / 2.0), r"\x1b\[41;97m");
}

// js: tui-bar.test.js:53
#[test]
fn without_a_window_raw_use_decides() {
    matches(&simple(0.88), r"\x1b\[43;30m");
}

// js: tui-bar.test.js:63
#[test]
fn at_the_switch_threshold_a_bar_is_red_however_good_the_pace() {
    let almost_over = Some(now_ms() + WINDOW * 0.01);
    matches(&drawn(0.98, 10, almost_over, Some(WINDOW), None), r"\x1b\[42;30m");
    matches(&drawn(0.98, 10, almost_over, Some(WINDOW), Some(0.98)), r"\x1b\[41;97m");
}

// js: tui-bar.test.js:70
#[test]
fn below_the_threshold_pace_decides() {
    let reset = Some(now_ms() + WINDOW * 0.01);
    matches(&drawn(0.9, 10, reset, Some(WINDOW), Some(0.98)), r"\x1b\[42;30m");
}

// js: tui-bar.test.js:79
#[test]
fn a_window_without_a_reset_uses_the_raw_scale() {
    matches(&drawn(0.95, 10, None, Some(WINDOW), None), r"\x1b\[41;97m");
    matches(&drawn(0.5, 10, None, Some(WINDOW), None), r"\x1b\[42;30m");
}

// js: tui-bar.test.js:84
#[test]
fn the_threshold_overrides_the_raw_scale_too() {
    matches(&simple(0.65), r"\x1b\[42;30m");
    matches(&drawn(0.65, 10, None, None, Some(0.6)), r"\x1b\[41;97m");
}

/// Two and a half hours away: five columns, as wide as a countdown of these windows gets.
fn in_two_and_a_half_hours() -> Option<f64> {
    Some(now_ms() + 2.5 * H)
}

// js: tui-bar.test.js:107
#[test]
fn a_wide_bar_carries_percentage_and_countdown() {
    let _clock = clock::freeze(1e12);
    assert_eq!(plain(&drawn(0.97, 20, in_two_and_a_half_hours(), None, None)), "97% · 2h30m");
}

// js: tui-bar.test.js:114
#[test]
fn a_bar_exactly_wide_enough_keeps_both() {
    let _clock = clock::freeze(1e12);
    assert_eq!(plain(&drawn(1.0, 12, in_two_and_a_half_hours(), None, None)), "100% · 2h30m");
}

// js: tui-bar.test.js:118
#[test]
fn one_column_short_the_percentage_yields() {
    let _clock = clock::freeze(1e12);
    assert_eq!(plain(&drawn(1.0, 11, in_two_and_a_half_hours(), None, None)), "2h30m");
    assert_eq!(plain(&drawn(0.97, 10, in_two_and_a_half_hours(), None, None)), "2h30m");
}

// js: tui-bar.test.js:128
#[test]
fn no_width_from_the_minimum_up_cuts_a_countdown() {
    let _clock = clock::freeze(1e12);
    for w in 5..=20 {
        let label = plain(&drawn(0.97, w, in_two_and_a_half_hours(), None, None));
        assert!(label == "97% · 2h30m" || label == "2h30m", "width {w} drew {label:?}");
    }
}

// js: tui-bar.test.js:138
#[test]
fn the_percentage_can_be_turned_off() {
    let _clock = clock::freeze(1e12);
    let out = bar(Some(0.97), 20, in_two_and_a_half_hours(), None, None, false);
    assert_eq!(plain(&out), "2h30m");
}

// js: tui-bar.test.js:144
#[test]
fn without_a_countdown_the_percentage_stays_when_off() {
    assert_eq!(plain(&bar(Some(0.45), 10, None, None, None, false)), "45%");
}

// js: tui-bar.test.js:148
#[test]
fn without_a_countdown_the_percentage_is_the_label() {
    assert_eq!(plain(&simple(0.45)), "45%");
    assert_eq!(plain(&drawn(0.45, 10, Some(now_ms() - 60_000.0), None, None)), "45%");
}

// js: tui-bar.test.js:153
#[test]
fn a_bar_without_a_reading() {
    let _clock = clock::freeze(1e12);
    assert_eq!(plain(&bar(None, 10, None, None, None, true)), "-");
    assert_eq!(plain(&bar(Some(f64::NAN), 10, None, None, None, true)), "-");
    assert_eq!(plain(&bar(None, 10, in_two_and_a_half_hours(), None, None, true)), "2h30m");
}

// ── Row tags ─────────────────────────────────────────────────

// js: tui-row-width.test.js:171
#[test]
fn blocked_families_are_those_barred_by_their_own_bucket() {
    let blocked = |quota: Value| blocked_families(&quota, |_| 0.98);
    assert_eq!(blocked(json!({"unified7dFable": 0.99, "unified7dSonnet": 0.2})), ["Fable"]);
    assert_eq!(blocked(json!({"unified7dFable": 0.99, "unified7dSonnet": 1})), ["Sonnet", "Fable"]);
    assert!(blocked(json!({"unified7dFable": 0.5})).is_empty());
    assert!(blocked(json!({})).is_empty());
}

// js: tui-row-width.test.js:178
#[test]
fn a_spent_shared_weekly_is_named_itself() {
    let blocked = |quota: Value| blocked_families(&quota, |_| 0.98);
    assert_eq!(blocked(json!({"unified7d": 1, "unified7dFable": 0.83})), ["Wk"]);
    assert_eq!(blocked(json!({"unified7d": 1, "unified7dFable": 0.99, "unified7dSonnet": 1})), ["Wk"]);
    let lower = |key: &str| if key == "unified7dFable" { 0.8 } else { 0.98 };
    assert_eq!(blocked_families(&json!({"unified7d": 0.85, "unified7dFable": 0.5}), lower), ["Fable"]);
}

fn tag(account: Value) -> String {
    switch_threshold_tag(&account, |_| 0.98)
}

// js: tui-row-width.test.js:190
#[test]
fn the_switch_tag_is_silent_without_a_difference() {
    assert_eq!(tag(json!({})), "");
    assert_eq!(tag(json!({"switchThreshold": null})), "");
    assert_eq!(tag(json!({"switchThreshold": 0.98})), "");
    assert_eq!(tag(json!({"switchThreshold": {"unified7d": 0.98}})), "");
}

// js: tui-row-width.test.js:198
#[test]
fn the_switch_tag_names_a_number_at_and_a_table_by_bucket() {
    assert_eq!(tag(json!({"switchThreshold": 1.0})), "switch at 100%");
    assert_eq!(tag(json!({"switchThreshold": {"unified7dFable": 0.8}})), "switch fable 80%");
    assert_eq!(tag(json!({"switchThreshold": {"unified7d": 0.9, "unified7dFable": 0.8}})), "switch 7d 90%, fable 80%");
}

// js: tui-row-width.test.js:211
#[test]
fn the_routing_tag_is_masked_in_both_shapes() {
    assert_eq!(routing_tag(&json!({})), "");
    assert_eq!(routing_tag(&json!({"routing": null})), "");
    let parsed = json!({"routing": {"protocol": "socks5h", "host": "proxy.example.com", "port": 1080,
        "username": "alice", "password": "s3cret"}});
    assert_eq!(routing_tag(&parsed), "via socks5h://alice:***@proxy.example.com:1080");
    assert_eq!(routing_tag(&json!({"routing": "http://proxy.example.com:3128"})), "via http://proxy.example.com:3128");
}

// js: account-ends-at.test.js:467
#[test]
fn the_row_tag_counts_down_to_the_end_time() {
    let start = 1_899_374_400_000.0;
    let (h, day) = (H, 24.0 * H);
    let tag = |account: Value| ends_tag(&account, start);
    let ending = |ends_at: f64| tag(json!({"endsAt": ends_at}));
    assert_eq!(tag(json!({})), "");
    assert_eq!(tag(json!({"endsAt": null})), "");
    assert_eq!(tag(json!({"endsAt": "soon"})), "");
    assert_eq!(ending(start + 6.0 * day + h), "ends 6d");
    assert_eq!(ending(start + 5.0 * h), "ends 5h");
    assert_eq!(ending(start + 12.0 * 60_000.0), "ends 12m");
    assert_eq!(ending(start + 1000.0), "ends 1m");
    assert_eq!(ending(start), "ended");
    assert_eq!(ending(start - day), "ended");
}

/// What `normalizeSpend` makes of the billable payload of `spend-warning.test.js`.
fn billable(used: u32) -> Value {
    json!({"spend": {"enabled": true, "usedMinor": used, "limitMinor": 1000000, "currency": "USD", "exponent": 2,
        "userDisabled": false, "disabledReason": null}})
}

// js: spend-warning.test.js:170
#[test]
fn spend_tag_marks_what_billing_costs_now() {
    assert_eq!(spend_tag(&billable(0), None), "$");
    assert_eq!(spend_tag(&billable(1), None), "$0.01");
    assert_eq!(spend_tag(&billable(1435), None), "$14.35");
    let disabled = json!({"spend": {"enabled": false, "usedMinor": 1500, "currency": "EUR", "exponent": 2}});
    assert_eq!(spend_tag(&disabled, None), "");
    assert_eq!(spend_tag(&json!({"spend": null}), None), "");
    assert_eq!(spend_tag(&json!({}), None), "");
}

// js: spend-warning.test.js:184
#[test]
fn spend_tag_shows_the_money_cap() {
    assert_eq!(spend_tag(&billable(1435), Some(20.0)), "$14.35/20");
    assert_eq!(spend_tag(&billable(1435), Some(12.5)), "$14.35/12.5");
    assert_eq!(spend_tag(&billable(0), Some(20.0)), "$/20");
    assert_eq!(spend_tag(&billable(1435), Some(-1.0)), "$14.35");
    assert_eq!(spend_tag(&billable(1435), None), "$14.35");
}

// js: tui-credit-row.test.js:149
#[test]
fn credit_tag_shows_source_shortfall_and_failure() {
    let tag = |extra: Value| {
        let mut credit = json!({"currency": "USD", "exponent": 2, "amountMinor": 20000, "remainingMinor": 17655,
            "exceededMinor": 0, "incomplete": null, "error": null});
        for (key, value) in extra.as_object().unwrap() {
            credit[key] = value.clone();
        }
        credit_tag(&credit)
    };
    assert_eq!(credit_tag(&Value::Null), "");
    assert_eq!(tag(json!({"source": "admin"})), "$176.55 left");
    assert_eq!(tag(json!({"source": "local"})), "~$176.55 left");
    assert_eq!(tag(json!({"source": "local", "incomplete": {"replies": 1, "models": []}})), "~$176.55 left?");
    assert_eq!(tag(json!({"source": "admin", "remainingMinor": 0, "exceededMinor": 1230})), "$12.30 over");
    assert_eq!(tag(json!({"source": "local", "remainingMinor": 0, "exceededMinor": 1230})), "~$12.30 over");
    assert_eq!(tag(json!({"source": "admin", "remainingMinor": 0, "exceededMinor": 0})), "$0.00 left");
    let unread = |error: Value| tag(json!({"source": "admin", "remainingMinor": null, "error": error}));
    assert_eq!(unread(json!({"kind": "credential"})), "cr key!");
    assert_eq!(unread(json!({"kind": "http"})), "cr err");
    assert_eq!(unread(Value::Null), "cr ?");
    assert_eq!(tag(json!({"source": "admin", "error": {"kind": "network"}})), "$176.55 left!");
}

// js: tui-credit-row.test.js:164
#[test]
fn a_negative_exponent_off_the_wire_is_not_kept() {
    let view = sanitize_credit_view(&json!({"source": "admin", "currency": "USD", "exponent": -1,
        "amountMinor": 20000, "spentMinor": 100, "remainingMinor": 19900, "exceededMinor": 0}));
    assert_eq!(view["exponent"].as_f64(), Some(2.0));
    assert_eq!(credit_tag(&view), "$199.00 left");
}

// ── What the sample tests only through the TUI ───────────────

#[test]
fn login_panel_and_reset_texts() {
    assert_eq!(mask_key("sk-ant-api03-abcdefgh"), "sk-a…efgh");
    assert_eq!(mask_key("12345678"), "…5678");
    assert_eq!(mask_key("abcd"), "****");
    assert_eq!(marker_tail("abc\x1b[20", &PASTE_MARKERS), 4);
    assert_eq!(marker_tail("abc", &PASTE_MARKERS), 0);
    assert_eq!(wrap_words("one two  three", 7), ["one two", "three"]);
    assert_eq!(tail_text("abcdef", 4), "…def");
    let _zone = crate::env::scoped(&[("TZ", Some("UTC"))]);
    let now = date::utc(2030, 9, 1, 12, 0, 0, 0);
    let later = date::utc(2030, 9, 5, 14, 30, 0, 0);
    assert_eq!(reset_local_date(later, now, true), "Thu 5 Sept 14:30");
    assert_eq!(reset_local_time(now, now, false), "12:00");
    assert_eq!(reset_expiry(later, now), "expires 5 Sept");
    assert_eq!(reset_expiry(now + 90.0 * 60_000.0, now), "expires in 1h30m");
}
