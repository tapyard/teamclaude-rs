//! Open requests, outside spend, forecasts, tokens.

use super::*;
use crate::codex_usage::CodexUsage;
use crate::forecast::ForecastView;
use crate::oauth::Usage;
use crate::outside_spend::{OUTSIDE_SPEND_SETTLE_MS, OutsideSpendState, OutsideSpendView};

fn one(extra: Value) -> (Rc<AccountManager>, AccountRef) {
    let m = manager(json!([oauth("a", extra)]));
    let account = m.account(0).unwrap();
    (m, account)
}

fn reset() -> f64 {
    ((now_ms() + 5.0 * DAY) / 3_600_000.0).floor() * 3_600_000.0
}

fn window(used: f64) -> Option<WindowReading> {
    Some(WindowReading { utilization: Some(used), reset_at: Some(reset()) })
}

fn probe(m: &AccountManager, used: f64) {
    m.apply_usage_data(0, &Usage { seven_day: window(used), ..Default::default() });
}

fn outside(m: &AccountManager, bucket: &str) -> OutsideSpendView {
    m.outside_spend_status(&m.account(0).unwrap(), now_ms())[bucket].clone()
}

/// The state, and the share in tenths of a percent.
fn week(m: &AccountManager) -> (OutsideSpendState, Option<f64>) {
    let view = outside(m, "unified7d");
    (view.state, view.share.map(|s| (s * 1000.0).round()))
}

use OutsideSpendState::{Measured, NotMeasurable, NotObserved};

// js: outside-spend.test.js:149
// js: outside-spend.test.js:159
// js: outside-spend.test.js:220
// js: outside-spend.test.js:229
#[test]
fn only_a_rise_while_nothing_was_served_is_outside_spend() {
    let (m, _) = one(json!({}));
    probe(&m, 0.30);
    assert_eq!(week(&m), (NotObserved, None));
    probe(&m, 0.33);
    assert_eq!(week(&m), (Measured, Some(30.0)));

    let (m, _) = one(json!({}));
    probe(&m, 0.30);
    m.begin_activity(0);
    m.update_quota(0, &unified(&[("7d-utilization", "0.35"), ("7d-reset", &seconds(reset()))]), None, None);
    m.end_activity(0);
    probe(&m, 0.40);
    assert_eq!(week(&m), (NotMeasurable, None));

    // The spend of a request that has just ended may land in the next reading.
    let (m, _) = one(json!({}));
    m.begin_activity(0);
    m.end_activity(0);
    probe(&m, 0.30);
    probe(&m, 0.34);
    assert_eq!(week(&m), (NotMeasurable, None));

    let (m, _) = one(json!({}));
    for used in [0.2, 0.25] {
        m.apply_codex_usage_data(0, &CodexUsage { seven_day: window(used), ..Default::default() });
    }
    assert_eq!(week(&m), (Measured, Some(50.0)));
}

// js: outside-spend.test.js:169
#[test]
fn an_open_stream_keeps_the_account_busy() {
    let (m, a) = one(json!({}));
    m.begin_activity(0);
    probe(&m, 0.30);
    probe(&m, 0.38);
    m.end_activity(0);
    a.update(|a| a.activity_ended_at = now_ms() - OUTSIDE_SPEND_SETTLE_MS - 1.0);
    assert_eq!(week(&m).0, NotMeasurable);
    probe(&m, 0.40);
    assert_eq!(week(&m).0, NotMeasurable, "it may have spent after the last reading too");
    probe(&m, 0.42);
    assert_eq!(week(&m), (Measured, Some(20.0)));
    m.end_activity(0);
    assert_eq!((a.borrow().activity_open, a.borrow().activity_seq), (0, 1));
}

// js: outside-spend.test.js:186
// js: outside-spend.test.js:202
// js: outside-spend.test.js:237
// js: outside-spend.test.js:245
#[test]
fn each_weekly_window_is_tracked_once_under_a_safe_name() {
    let read = |m: &AccountManager, shared: f64, fable: f64, fable_reset: f64, twice: bool| {
        let reading = WindowReading { utilization: Some(fable), reset_at: Some(fable_reset) };
        let usage = Usage {
            five_hour: Some(WindowReading { utilization: Some(0.9), reset_at: Some(now_ms() + HOUR) }),
            seven_day: window(shared),
            seven_day_fable: Some(reading),
            scoped_weekly: if twice { [("fable".to_string(), reading)].into_iter().collect() } else { IndexMap::new() },
            scoped_weekly_listed: twice,
            ..Default::default()
        };
        m.apply_usage_data(0, &usage);
    };
    let share = |m: &AccountManager, bucket: &str| (outside(m, bucket).share.unwrap() * 1000.0).round();
    for twice in [true, false] {
        let (m, a) = one(json!({}));
        read(&m, 0.30, 0.10, reset(), twice);
        read(&m, 0.30, 0.25, reset(), twice);
        let status = m.outside_spend_status(&a, now_ms());
        let mut keys: Vec<&String> = status.keys().collect();
        keys.sort();
        assert_eq!(keys, ["unified7d", "unified7dFable"]);
        assert_eq!((share(&m, "unified7d"), share(&m, "unified7dFable")), (0.0, 150.0));
    }

    let (m, _) = one(json!({}));
    let own_reset = reset() - 3.0 * DAY;
    read(&m, 0.3, 0.10, own_reset, false);
    read(&m, 0.3, 0.15, own_reset, false);
    m.begin_activity(0);
    let answer = unified(&[("7d-utilization", "0.3"), ("7d-reset", &seconds(reset())), ("7d_oi-utilization", "0.2")]);
    m.update_quota(0, &answer, None, None);
    m.end_activity(0);
    assert_eq!((outside(&m, "unified7dFable").state, share(&m, "unified7dFable")), (Measured, 50.0));

    let (m, a) = one(json!({}));
    let hostile = [("evil\x1b[2J".to_string(), WindowReading { utilization: Some(0.1), reset_at: Some(reset()) })];
    m.apply_usage_data(0, &Usage { scoped_weekly: hostile.into_iter().collect(), ..Default::default() });
    let status = m.outside_spend_status(&a, now_ms());
    assert!(status.len() == 1 && !status.keys().any(|key| key.contains('\x1b')));
}

// js: outside-spend.test.js:260
// js: outside-spend.test.js:268
#[test]
fn a_window_nobody_read_again_is_not_observed_and_sums_survive_a_restart() {
    let (m, a) = one(json!({}));
    assert!(m.outside_spend_status(&a, now_ms()).is_empty());
    set_quota(&a, json!({"unified7d": 0.5}));
    assert_eq!(outside(&m, "unified7d"), OutsideSpendView { share: None, state: NotObserved, since: None });

    let (m, _) = one(json!({"accountUuid": "u1"}));
    probe(&m, 0.30);
    probe(&m, 0.36);
    let (after, _) = one(json!({"accountUuid": "u1"}));
    after.restore_quota_state(&m.export_quota_state());
    assert_eq!(week(&after), (Measured, Some(60.0)));
    probe(&after, 0.50);
    assert_eq!(week(&after), (Measured, Some(60.0)), "the interval over the restart is not attributed");
}

const LEARNED_AT: f64 = 1.8e12;

/// Teach the learner `per_hour` for a window.
fn learn(m: &AccountManager, bucket: &str, per_hour: f64) {
    let mut learner = m.burn_rate_learner.borrow_mut();
    learner.observe_utilization(0, bucket, 0.10, LEARNED_AT);
    learner.observe_utilization(0, bucket, 0.10 + per_hour / 12.0, LEARNED_AT + 5.0 * 60_000.0);
}

fn forecast(m: &AccountManager) -> IndexMap<String, ForecastView> {
    m.forecast_status(&m.account(0).unwrap(), now_ms())
}

/// Whole hours until the threshold is reached.
fn hours(view: &ForecastView) -> f64 {
    ((view.reaches_threshold_at.unwrap() - now_ms()) / HOUR).round()
}

// js: forecast.test.js:96
// js: forecast.test.js:110
// js: forecast.test.js:198
// js: forecast.test.js:120
// js: forecast.test.js:141
#[test]
fn a_weeks_forecast_goes_by_the_learned_rate_and_the_accounts_threshold() {
    let _clock = crate::clock::freeze(now_ms());
    for (extra, threshold, expected) in
        [(json!({}), 0.98, 48.0), (json!({"switchThreshold": {"unified7d": 0.9}}), 0.9, 40.0)]
    {
        let (m, a) = one(extra);
        assert!(forecast(&m).is_empty() && !m.distribute_sessions());
        learn(&m, "unified7d", 0.01);
        probe(&m, 0.5);
        let view = forecast(&m)["unified7d"];
        assert!((view.rate_per_hour.unwrap() - 0.01).abs() < 1e-12);
        assert_eq!((view.threshold, view.reset_at, hours(&view)), (threshold, Some(reset()), expected));
        set_quota(&a, json!({"unified7dSeenAt": now_ms() - 10.0 * HOUR}));
        assert_eq!(hours(&forecast(&m)["unified7d"]), expected - 10.0);
    }
    let (m, _) = one(json!({}));
    probe(&m, 0.5);
    let view = &forecast(&m)["unified7d"];
    assert_eq!((view.rate_per_hour, view.reaches_threshold_at), (None, None));
}

// js: forecast.test.js:128
// js: forecast.test.js:208
// js: forecast.test.js:215
#[test]
fn a_family_takes_its_rate_under_either_name() {
    let _clock = crate::clock::freeze(now_ms());
    let (m, a) = one(json!({"switchThreshold": {"unified7d": 0.9}}));
    learn(&m, "scoped:fable", 0.02);
    let scoped = |used: f64| json!({"utilization": used, "resetAt": now_ms() + 3.0 * DAY});
    set_quota(
        &a,
        json!({"unified7d": 0.3, "unified7dFable": 0.4, "scopedWeekly": {"fable": scoped(0.4), "opus": scoped(0.5)}}),
    );
    let views = forecast(&m);
    assert_eq!(views.keys().collect::<Vec<_>>(), ["unified7d", "unified7dFable", "scoped:opus"]);
    assert!((views["unified7dFable"].rate_per_hour.unwrap() - 0.02).abs() < 1e-12);
    assert_eq!((views["unified7d"].rate_per_hour, views["scoped:opus"].threshold), (None, 0.9));

    let (m, a) = one(json!({}));
    let seen = now_ms() - 10.0 * HOUR;
    {
        let mut learner = m.burn_rate_learner.borrow_mut();
        learner.observe_utilization(0, "scoped:opus", 0.40, seen - 5.0 * 60_000.0);
        learner.observe_utilization(0, "scoped:opus", 0.40 + 0.01 / 12.0, seen);
    }
    set_quota(&a, json!({"scopedWeekly": {"opus": scoped(0.5)}}));
    assert_eq!(hours(&forecast(&m)["scoped:opus"]), 38.0);
}

fn usage(cache_read: u32) -> Value {
    json!({"input_tokens": 12, "cache_read_input_tokens": cache_read, "cache_creation_input_tokens": 300, "output_tokens": 1})
}

// js: session-token-accounting.test.js:162
// js: session-token-accounting.test.js:172
// js: session-token-accounting.test.js:179
// js: session-token-accounting.test.js:187
// js: session-token-accounting.test.js:201
// js: session-token-accounting.test.js:213
#[test]
fn cache_tokens_are_booked_on_the_account_and_the_session_by_family() {
    let entries = || json!([api_key("a", json!({})), api_key("b", json!({}))]);
    let m = manager(entries());
    let totals = |i: i64| m.account(i).unwrap().borrow().usage.clone();
    m.session_tracker.borrow_mut().touch("s", None, None, now_ms());
    m.record_token_usage(0, Some("s"), OPUS, &usage(4000));
    m.record_token_usage(0, Some("s"), FABLE, &usage(90));
    m.record_token_usage(0, None, OPUS, &usage(4000));
    m.record_token_usage(0, Some("s"), OPUS, &Value::Null);
    let a = totals(0);
    assert_eq!((a.total_cache_read_tokens, a.total_cache_creation_tokens), (8090.0, 900.0));
    assert_eq!(
        (a.by_bucket["unified7d"].cache_read_tokens, a.by_bucket["unified7dFable"].cache_read_tokens),
        (8000.0, 90.0)
    );
    assert_eq!((a.total_input_tokens, a.total_output_tokens), (0.0, 0.0), "those are update_usage's");
    assert_eq!(totals(1), AccountUsage::default());
    m.update_usage(0, 5.0, f64::NAN);
    m.update_usage(0, 5.0, 2.0);
    assert_eq!((totals(0).total_input_tokens, totals(0).total_output_tokens), (10.0, 2.0));
    {
        let tracker = m.session_tracker.borrow();
        let tokens = &tracker.sessions["s"].tokens;
        assert_eq!((tokens["unified7d"].cache_read, tokens["unified7dFable"].cache_read), (4000.0, 90.0));
    }

    let routes = json!([{"name": "r", "match": "*fable*", "bucket": "unified7d"}]);
    let m = manager_with(entries(), json!(0.98), ManagerOptions { routes, ..Default::default() });
    m.session_tracker.borrow_mut().touch("s", None, None, now_ms());
    m.record_token_usage(0, Some("s"), FABLE, &usage(4000));
    let a = m.account(0).unwrap().borrow().usage.clone();
    assert_eq!(a.by_bucket.keys().collect::<Vec<_>>(), ["unified7d"]);
    assert_eq!(m.session_tracker.borrow().sessions["s"].tokens["unified7d"].cache_read, 4000.0);
}

// js: adaptive-distribution.test.js:285
// js: adaptive-distribution.test.js:297
// js: adaptive-distribution.test.js:309
#[tokio::test(flavor = "local")]
async fn a_429_teaches_the_load_the_account_was_running_at() {
    for (in_flight, lower) in [(4, true), (10, false)] {
        let (m, a) = one(json!({}));
        let cap = || m.concurrency_learner.borrow().cap(0);
        let before = cap();
        assert!(before > 4.0);
        a.update(|a| a.in_flight = in_flight);
        m.pause_account(0, 5.0, None);
        assert!(if lower { cap() < before } else { cap() <= before });
    }
    let (m, _) = one(json!({}));
    let before = m.concurrency_learner.borrow().cap(0);
    assert!(m.admit(0, || false).await);
    let load = m.release(0, false);
    m.pause_account(0, 5.0, load);
    assert_eq!(load, Some(1.0));
    assert!(m.concurrency_learner.borrow().cap(0) < before);
}

#[test]
fn a_cordon_is_the_last_reason_and_a_pin_does_not_ask_it() {
    use super::super::availability::AvailabilityQuery;
    let (m, a) = one(json!({}));
    m.set_cordoned(0, true);
    assert_eq!(m.unavailable_reason(&a, OPUS, None), Some("cordoned"));
    let named = AvailabilityQuery { named: true, ..Default::default() };
    assert_eq!(m.unavailable_reason_for(&a, OPUS, None, named), None);
    m.set_disabled(0, true);
    assert_eq!(m.unavailable_reason(&a, OPUS, None), Some("disabled"));
    assert_eq!(m.unavailable_reason_for(&a, OPUS, None, named), None);
    m.set_disabled(0, false);
    m.set_cordoned(0, false);
    assert_eq!(m.unavailable_reason(&a, OPUS, None), None);
}
