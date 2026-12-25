use super::*;
use crate::transport::Headers;

fn headers(pairs: &[(&str, &str)]) -> Headers {
    let mut out = Headers::new();
    for (name, value) in pairs {
        out.set(name, *value);
    }
    out
}

/// The header set of a live response, with synthetic values: the account-wide family has its 7-day window in
/// `primary`, the named one a 5-hour window there.
fn live() -> Headers {
    headers(&[
        ("x-codex-active-limit", "premium"),
        ("x-codex-plan-type", "pro"),
        ("x-codex-primary-used-percent", "42"),
        ("x-codex-secondary-used-percent", "0"),
        ("x-codex-primary-window-minutes", "10080"),
        ("x-codex-primary-over-secondary-limit-percent", "0"),
        ("x-codex-secondary-window-minutes", "0"),
        ("x-codex-primary-reset-after-seconds", "300000"),
        ("x-codex-secondary-reset-after-seconds", "0"),
        ("x-codex-primary-reset-at", "1900000000"),
        ("x-codex-secondary-reset-at", ""),
        ("x-codex-credits-has-credits", "False"),
        ("x-codex-credits-balance", "0"),
        ("x-codex-credits-unlimited", "False"),
        ("x-codex-bengalfox-primary-used-percent", "0"),
        ("x-codex-bengalfox-secondary-used-percent", "0"),
        ("x-codex-bengalfox-primary-window-minutes", "300"),
        ("x-codex-bengalfox-primary-over-secondary-limit-percent", "0"),
        ("x-codex-bengalfox-secondary-window-minutes", "10080"),
        ("x-codex-bengalfox-primary-reset-at", "1900001111"),
        ("x-codex-bengalfox-secondary-reset-at", "1900002222"),
        ("x-codex-bengalfox-limit-name", "GPT-5.3-Codex-Spark"),
    ])
}

// js: codex-quota.test.js:39
#[test]
fn the_account_wide_weekly_window_is_read_by_duration() {
    let q = parse_codex_quota(&live());
    assert_eq!(q.unified_7d, Some(0.42));
    assert_eq!(q.unified_7d_reset, Some(1_900_000_000_000.0));
    assert_eq!(q.unified_5h, Some(0.0));
}

// js: codex-quota.test.js:50
#[test]
fn a_zero_length_window_is_dropped() {
    let q = parse_codex_quota(&headers(&[
        ("x-codex-primary-used-percent", "42"),
        ("x-codex-primary-window-minutes", "10080"),
        ("x-codex-secondary-used-percent", "0"),
        ("x-codex-secondary-window-minutes", "0"),
    ]));
    assert_eq!(q.unified_5h, None);
}

// js: codex-quota.test.js:65
#[test]
fn a_model_familys_five_hour_window_becomes_the_accounts() {
    let q = parse_codex_quota(&live());
    assert_eq!(q.unified_5h, Some(0.0));
    assert_eq!(q.unified_5h_reset, Some(1_900_001_111_000.0));
}

// js: codex-quota.test.js:92
#[test]
fn a_named_family_never_overwrites_an_account_wide_reading() {
    let q = parse_codex_quota(&headers(&[
        ("x-codex-primary-used-percent", "10"),
        ("x-codex-primary-window-minutes", "300"),
        ("x-codex-primary-reset-at", "1900003333"),
        ("x-codex-bengalfox-primary-used-percent", "99"),
        ("x-codex-bengalfox-primary-window-minutes", "300"),
        ("x-codex-bengalfox-primary-reset-at", "1900004444"),
    ]));
    assert_eq!(q.unified_5h, Some(0.1));
    assert_eq!(q.unified_5h_reset, Some(1_900_003_333_000.0));
}

// js: codex-quota.test.js:105
#[test]
fn a_named_family_becomes_a_model_scoped_weekly_bucket() {
    let q = parse_codex_quota(&live());
    let bucket = ModelBucket {
        slug: "bengalfox".into(),
        name: "GPT-5.3-Codex-Spark".into(),
        utilization: 0.0,
        reset_at: Some(1_900_002_222_000.0),
    };
    assert_eq!(q.model_buckets, [bucket]);
}

// js: codex-quota.test.js:116
#[test]
fn percentages_become_fractions() {
    let q = parse_codex_quota(&headers(&[
        ("x-codex-primary-used-percent", "98"),
        ("x-codex-primary-window-minutes", "10080"),
    ]));
    assert_eq!(q.unified_7d, Some(0.98));
}

// js: codex-quota.test.js:124
#[test]
fn a_five_hour_account_window_lands_in_the_five_hour_bucket() {
    let q = parse_codex_quota(&headers(&[
        ("x-codex-primary-used-percent", "50"),
        ("x-codex-primary-window-minutes", "300"),
        ("x-codex-primary-reset-at", "1900001111"),
    ]));
    assert_eq!((q.unified_5h, q.unified_5h_reset, q.unified_7d), (Some(0.5), Some(1_900_001_111_000.0), None));
}

// js: codex-quota.test.js:135
#[test]
fn an_unrecognised_window_duration_is_ignored() {
    let q = parse_codex_quota(&headers(&[
        ("x-codex-primary-used-percent", "50"),
        ("x-codex-primary-window-minutes", "42"),
    ]));
    assert_eq!(q, CodexQuota::default());
}

// js: codex-quota.test.js:144
#[test]
fn a_response_with_no_quota_headers_yields_nothing() {
    for headers in [Headers::new(), headers(&[("content-type", "application/json")])] {
        assert_eq!(parse_codex_quota(&headers), CodexQuota::default());
    }
}

// js: codex-quota.test.js:150
#[test]
fn an_empty_reset_value_is_absent() {
    let q = parse_codex_quota(&headers(&[
        ("x-codex-primary-used-percent", "10"),
        ("x-codex-primary-window-minutes", "10080"),
        ("x-codex-primary-reset-at", ""),
    ]));
    assert_eq!((q.unified_7d, q.unified_7d_reset), (Some(0.1), None));
}

// js: codex-quota.test.js:160
#[test]
fn header_casing_does_not_matter() {
    let q = parse_codex_quota(&headers(&[
        ("X-Codex-Primary-Used-Percent", "20"),
        ("X-Codex-Primary-Window-Minutes", "10080"),
    ]));
    assert_eq!(q.unified_7d, Some(0.2));
}

// js: codex-quota.test.js:168
#[test]
fn the_plan_type_is_surfaced_when_present() {
    assert_eq!(parse_codex_plan_type(&live()).as_deref(), Some("pro"));
    assert_eq!(parse_codex_plan_type(&Headers::new()), None);
    assert_eq!(parse_codex_active_limit(&live()).as_deref(), Some("premium"));
}

fn spent_weekly() -> Headers {
    headers(&[("x-codex-primary-used-percent", "100"), ("x-codex-primary-window-minutes", "10080")])
}

// js: codex-quota-rejection.test.js:93
#[test]
fn an_account_wide_window_at_its_limit_is_spent() {
    assert_eq!(codex_spent_windows(&spent_weekly()), ["weekly"]);
    for (percent, minutes, label) in [("100", "300", "5h"), ("104.2", "10080", "weekly")] {
        let h = headers(&[("x-codex-primary-used-percent", percent), ("x-codex-primary-window-minutes", minutes)]);
        assert_eq!(codex_spent_windows(&h), [label]);
    }
}

/// The account-wide family has headroom; the 5-hour window in the named family is gone.
fn spent_named_five_hour() -> Headers {
    headers(&[
        ("retry-after", "45"),
        ("x-codex-plan-type", "pro"),
        ("x-codex-primary-used-percent", "42"),
        ("x-codex-primary-window-minutes", "10080"),
        ("x-codex-secondary-used-percent", "0"),
        ("x-codex-secondary-window-minutes", "0"),
        ("x-codex-gpt-5-limit-name", "gpt-5"),
        ("x-codex-gpt-5-primary-used-percent", "100"),
        ("x-codex-gpt-5-primary-window-minutes", "300"),
        ("x-codex-gpt-5-secondary-used-percent", "42"),
        ("x-codex-gpt-5-secondary-window-minutes", "10080"),
    ])
}

/// Only the named family's weekly bucket is spent.
fn spent_named_weekly() -> Headers {
    headers(&[
        ("x-codex-primary-used-percent", "50"),
        ("x-codex-primary-window-minutes", "10080"),
        ("x-codex-secondary-used-percent", "0"),
        ("x-codex-secondary-window-minutes", "0"),
        ("x-codex-gpt-5-limit-name", "gpt-5"),
        ("x-codex-gpt-5-secondary-used-percent", "100"),
        ("x-codex-gpt-5-secondary-window-minutes", "10080"),
    ])
}

// js: codex-quota-rejection.test.js:106
#[test]
fn a_named_family_at_its_limit_is_spent() {
    assert_eq!(codex_spent_windows(&spent_named_five_hour()), ["5h"]);
    assert_eq!(codex_spent_windows(&spent_named_weekly()), ["gpt-5 weekly"]);
}

// js: codex-quota-rejection.test.js:120
#[test]
fn only_the_bare_labels_are_account_wide() {
    assert!(is_account_wide_codex_window("5h"));
    assert!(is_account_wide_codex_window("weekly"));
    assert!(!is_account_wide_codex_window("gpt-5 weekly"));
    assert_eq!(codex_spent_windows(&spent_named_weekly()), ["gpt-5 weekly"]);
}

// js: codex-quota-rejection.test.js:128
#[test]
fn headroom_and_headers_that_state_nothing_are_not_spent() {
    let cases: [&[(&str, &str)]; 6] = [
        &[("x-codex-primary-used-percent", "99.4"), ("x-codex-primary-window-minutes", "10080")],
        &[],
        &[("anthropic-ratelimit-unified-5h-status", "rejected")],
        // A zeroed window is "not applicable", whatever percentage stands beside it.
        &[("x-codex-secondary-used-percent", "100"), ("x-codex-secondary-window-minutes", "0")],
        &[("x-codex-primary-used-percent", "n/a"), ("x-codex-primary-window-minutes", "10080")],
        &[("x-codex-primary-used-percent", "100")],
    ];
    for case in cases {
        assert!(codex_spent_windows(&headers(case)).is_empty(), "{case:?}");
    }
}
