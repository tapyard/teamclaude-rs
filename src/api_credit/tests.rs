use std::cell::Cell;
use std::collections::VecDeque;

use serde_json::{Value, json};

use super::*;
use crate::account_manager::make_account;
use crate::anthropic_cost_report::{FailureKind, SpendFailure, SpendReading};
use crate::console;
use crate::js::value::deep_equal;

const KEY: &str = "sk-ant-admin01-report-test-secret-0123456789abcdef";
const DAY: f64 = 86_400_000.0;
const NOW: &str = "2026-11-12T12:00:00Z";

fn at(s: &str) -> f64 {
    js::date::parse(s)
}

fn day(ms: f64) -> String {
    js::date::iso_string(ms)[..10].to_string()
}

fn bounds_days(anchor: i64, now: &str) -> (String, String) {
    let (start, end) = cycle_bounds(anchor, at(now));
    (day(start), day(end))
}

fn pair(a: &str, b: &str) -> (String, String) {
    (a.to_string(), b.to_string())
}

// js: api-credit-cycle.test.js:13
#[test]
fn the_cycle_runs_from_the_anchor_day_to_the_same_day_next_month() {
    let (start, end) = cycle_bounds(2, at("2026-11-06T12:00:00Z"));
    assert_eq!(js::date::iso_string(start), "2026-11-02T00:00:00.000Z");
    assert_eq!(js::date::iso_string(end), "2026-12-02T00:00:00.000Z");
}

// js: api-credit-cycle.test.js:19
#[test]
fn before_the_anchor_day_the_cycle_began_last_month() {
    assert_eq!(bounds_days(2, "2026-11-01T23:59:59.999Z"), pair("2026-10-02", "2026-11-02"));
}

// js: api-credit-cycle.test.js:25
#[test]
fn the_anchor_instant_itself_starts_the_new_cycle() {
    let (start, _) = cycle_bounds(2, at("2026-11-02T00:00:00Z"));
    assert_eq!(js::date::iso_string(start), "2026-11-02T00:00:00.000Z");
}

// js: api-credit-cycle.test.js:30
#[test]
fn an_anchor_of_the_31st_falls_on_the_last_day_of_a_shorter_month() {
    assert_eq!(bounds_days(31, "2026-02-15T00:00:00Z"), pair("2026-01-31", "2026-02-28"));
    assert_eq!(bounds_days(31, "2026-03-10T00:00:00Z"), pair("2026-02-28", "2026-03-31"));
    assert_eq!(bounds_days(31, "2026-05-01T00:00:00Z"), pair("2026-04-30", "2026-05-31"));
}

// js: api-credit-cycle.test.js:36
#[test]
fn a_leap_year_gives_february_its_29th() {
    assert_eq!(bounds_days(31, "2028-03-01T00:00:00Z"), pair("2028-02-29", "2028-03-31"));
    assert_eq!(bounds_days(30, "2028-02-29T12:00:00Z").0, "2028-02-29");
}

// js: api-credit-cycle.test.js:43
#[test]
fn the_cycle_crosses_the_year() {
    assert_eq!(bounds_days(15, "2026-12-20T00:00:00Z"), pair("2026-12-15", "2027-01-15"));
    assert_eq!(bounds_days(15, "2027-01-03T00:00:00Z"), pair("2026-12-15", "2027-01-15"));
}

// js: api-credit-cycle.test.js:48
#[test]
fn cycles_chain_end_to_start_for_every_anchor_day() {
    for anchor in 1..=31 {
        let mut now = at("2026-01-01T00:00:00Z");
        let mut previous_end = None;
        for _ in 0..30 {
            let (start, end) = cycle_bounds(anchor, now);
            if let Some(previous) = previous_end {
                assert_eq!(start, previous, "anchor {anchor}: a gap before {}", day(start));
            }
            let fields = js::date::utc_fields(start).unwrap();
            let last = days_in_month(fields.year, i64::from(fields.month));
            assert_eq!(i64::from(fields.day), anchor.min(last), "anchor {anchor}: {} drifted", day(start));
            assert_eq!(fields.hour + fields.minute, 0);
            assert!(start <= now && now < end);
            previous_end = Some(end);
            now = end;
        }
    }
}

fn quiet(acct: &Value) -> (Value, Vec<String>) {
    let captured = console::capture();
    let value = account_credit(acct);
    (value, captured.lines())
}

const CYCLE_KEY: &str = "sk-ant-admin01-cycle-test-secret-0123456789";

fn apikey(credit: Value) -> Value {
    json!({"name": "credit", "type": "apikey", "apiKey": "k", "credit": credit})
}

// js: api-credit-cycle.test.js:77
#[test]
fn a_valid_credit_setting_is_normalized() {
    let (value, _) = quiet(&apikey(json!(
        {"amount": 200, "currency": "usd", "cycleStart": "2026-11-02", "adminKey": CYCLE_KEY, "refreshMinutes": 30}
    )));
    let want = json!({"amountMinor": 20000, "currency": "USD", "exponent": 2, "anchorDay": 2,
        "cycleStart": "2026-11-02", "adminKey": CYCLE_KEY, "refreshMs": 30 * 60_000});
    assert!(deep_equal(&value, &want), "{value}");
    let (plain, _) = quiet(&apikey(json!({"amount": 100, "cycleStart": "2026-01-31"})));
    assert_eq!(plain["currency"], "USD");
    assert_eq!(plain["adminKey"], Value::Null);
    assert_eq!(plain["refreshMs"].as_f64(), Some(15.0 * 60_000.0));
    assert_eq!(plain["anchorDay"].as_f64(), Some(31.0));
}

// js: api-credit-cycle.test.js:89
#[test]
fn a_setting_that_cannot_be_used_is_dropped_with_a_line_that_never_names_the_key() {
    let good = |extra: Value| {
        let mut credit = json!({"amount": 200, "cycleStart": "2026-11-02", "adminKey": CYCLE_KEY});
        for (k, v) in extra.as_object().into_iter().flatten() {
            credit[k] = v.clone();
        }
        credit
    };
    let mut third_party = apikey(good(json!({})));
    third_party["upstream"] = json!("https://api.deepseek.com/anthropic");
    for (label, acct) in [
        ("not an object", apikey(json!(200))),
        ("an OAuth account", json!({"name": "o", "type": "oauth", "accessToken": "t", "credit": good(json!({}))})),
        ("a third-party upstream", third_party),
        ("no amount", apikey(json!({"cycleStart": "2026-11-02", "adminKey": CYCLE_KEY}))),
        ("a negative amount", apikey(good(json!({"amount": -5})))),
        ("another currency", apikey(good(json!({"currency": "EUR"})))),
        ("an impossible date", apikey(good(json!({"cycleStart": "2026-02-30"})))),
        ("a non-date", apikey(good(json!({"cycleStart": "monthly"})))),
    ] {
        let (value, lines) = quiet(&acct);
        assert_eq!(value, Value::Null, "{label}");
        assert_eq!(lines.len(), 1, "{label}: one line");
        assert!(lines[0].contains("ignoring credit"), "{label}");
        assert!(!lines[0].contains(CYCLE_KEY), "{label}: the line names the admin key");
    }
    let (value, lines) = quiet(&json!({"name": "credit", "type": "apikey", "apiKey": "k"}));
    assert_eq!((value, lines.len()), (Value::Null, 0));
}

// js: api-credit-cycle.test.js:111
#[test]
fn a_key_that_is_not_an_admin_key_is_kept_with_a_warning_that_does_not_print_it() {
    let not_admin = "sk-ant-api03-not-an-admin-key-0123456789";
    let (value, lines) = quiet(&apikey(json!({"amount": 200, "cycleStart": "2026-11-02", "adminKey": not_admin})));
    assert_eq!(value["adminKey"], not_admin);
    assert_eq!(lines.len(), 1);
    assert!(!lines[0].contains(not_admin));
}

// ----- the monitor that schedules the read -----

fn anchor_date() -> String {
    day(clock::now_ms() - 10.0 * DAY)
}

/// The account the sample's manager would build.
fn account(mut entry: Value, credit: Value) -> AccountRef {
    let mut setting = json!({"amount": 200, "cycleStart": anchor_date(), "adminKey": KEY});
    for (k, v) in credit.as_object().into_iter().flatten() {
        setting[k] = v.clone();
    }
    entry["name"] = json!("credit-key");
    entry["type"] = json!("apikey");
    entry["apiKey"] = json!("sk-ant-api03-k");
    entry["credit"] = setting;
    let mut account = make_account(&entry, 0, None);
    account.credit_config = account_credit(&entry);
    account.credit_state = empty_credit_state();
    AccountRef::new(account)
}

/// `AccountManager#creditStatus`.
fn status(account: &AccountRef) -> Value {
    let now = clock::now_ms();
    account.update(|a| {
        roll_credit_cycle(&a.credit_config, &mut a.credit_state, now);
        credit_view(&a.credit_config, &a.credit_state, now).unwrap_or_default()
    })
}

fn monitor(account: &AccountRef, fetch_spend: SpendFetch, log: Rc<dyn Fn(&str)>) -> Rc<CreditMonitor> {
    let account = account.clone();
    let options = CreditMonitorOptions { fetch_spend, log, ..CreditMonitorOptions::default() };
    CreditMonitor::new(Rc::new(move || vec![account.clone()]), options)
}

fn silent() -> Rc<dyn Fn(&str)> {
    Rc::new(|_| {})
}

fn reading(spent_minor: f64, buckets: u32) -> SpendResult {
    Ok(SpendReading { spent_minor, buckets, pages: 1 })
}

fn failure(kind: FailureKind, status: u16, message: &str) -> SpendResult {
    Err(SpendFailure { kind, status: Some(status), message: message.to_string() })
}

/// Answers in order, the last one for ever, and keeps the requests.
fn answers(list: Vec<SpendResult>) -> (SpendFetch, Rc<RefCell<Vec<SpendRequest>>>) {
    let calls: Rc<RefCell<Vec<SpendRequest>>> = Rc::default();
    let seen = calls.clone();
    let left = RefCell::new(VecDeque::from(list));
    let fetch: SpendFetch = Rc::new(move |request| {
        seen.borrow_mut().push(request);
        let mut left = left.borrow_mut();
        let answer = if left.len() > 1 { left.pop_front() } else { left.front().cloned() }.unwrap();
        async move { answer }.boxed_local()
    });
    (fetch, calls)
}

// js: api-credit-cost-report.test.js:138
#[tokio::test(flavor = "local")]
async fn a_disabled_account_still_gets_its_admin_read() {
    let _clock = clock::freeze(at(NOW));
    let a = account(json!({"disabled": true}), json!({}));
    assert!(a.with(|a| a.disabled));
    let (fetch, calls) = answers(vec![reading(4321.6, 5)]);
    let monitor = monitor(&a, fetch, silent());
    monitor.tick(clock::now_ms()).await;
    assert_eq!(calls.borrow().len(), 1, "the disabled account was not read");
    assert_eq!(calls.borrow()[0].admin_key, KEY);
    let (start, end) = a.with(|a| cycle_bounds(anchor_of(&a.credit_config), clock::now_ms()));
    assert_eq!((calls.borrow()[0].start_ms, calls.borrow()[0].end_ms), (start, Some(end)));
    let credit = status(&a);
    assert_eq!(credit["source"], "admin");
    assert_eq!(credit["spentMinor"].as_f64(), Some(4322.0));
    assert_eq!(credit["remainingMinor"].as_f64(), Some(20000.0 - 4322.0));
    assert!(credit["asOf"].is_string());
    // Read once per interval, not once per tick.
    monitor.tick(clock::now_ms()).await;
    assert_eq!(calls.borrow().len(), 1);
}

// js: api-credit-cost-report.test.js:162
#[tokio::test(flavor = "local")]
async fn an_account_without_an_admin_key_is_never_read() {
    let _clock = clock::freeze(at(NOW));
    let a = account(json!({}), json!({"adminKey": null, "amount": 100}));
    let (fetch, calls) = answers(vec![reading(0.0, 0)]);
    monitor(&a, fetch, silent()).tick(clock::now_ms()).await;
    assert_eq!(calls.borrow().len(), 0);
    assert_eq!(status(&a)["source"], "local");
}

// js: api-credit-cost-report.test.js:174
#[tokio::test(flavor = "local")]
async fn a_rejected_admin_key_shows_as_a_credential_error_and_backs_off_doubling() {
    let _clock = clock::freeze(at(NOW));
    let a = account(json!({}), json!({"refreshMinutes": 10}));
    let (fetch, calls) =
        answers(vec![failure(FailureKind::Credential, 401, &format!("Admin API key rejected (HTTP 401): {KEY}"))]);
    let lines: Rc<RefCell<Vec<String>>> = Rc::default();
    let sink = lines.clone();
    let monitor = monitor(&a, fetch, Rc::new(move |line| sink.borrow_mut().push(line.to_string())));
    let mut waits = Vec::new();
    for _ in 0..7 {
        // Due now, whatever the backoff said.
        a.update(|a| {
            if !a.credit_state["admin"].is_null() {
                a.credit_state["admin"]["nextAt"] = json!(0);
            }
        });
        monitor.poll(&a).await;
        let next = a.with(|a| a.credit_state["admin"]["nextAt"].as_f64().unwrap());
        waits.push((next - clock::now_ms()) / 60_000.0);
    }
    assert_eq!(calls.borrow().len(), 7);
    assert_eq!(waits, [10.0, 20.0, 40.0, 80.0, 160.0, 320.0, MAX_CREDIT_BACKOFF_MS / 60_000.0]);
    let credit = status(&a);
    assert_eq!(credit["spentMinor"], Value::Null, "a rejected key read as a spend");
    assert_eq!(credit["remainingMinor"], Value::Null);
    assert_eq!(credit["error"]["kind"], "credential");
    assert_eq!(credit["error"]["status"], 401);
    assert!(!credit["error"]["message"].as_str().unwrap().contains(KEY));
    // One line for the streak, and never the key.
    assert_eq!(lines.borrow().len(), 1);
    assert!(!lines.borrow()[0].contains(KEY));
}

// js: api-credit-cost-report.test.js:203
#[tokio::test(flavor = "local")]
async fn a_failure_after_a_good_read_keeps_the_reading_and_recovery_clears_the_error() {
    let _clock = clock::freeze(at(NOW));
    let a = account(json!({}), json!({}));
    let (fetch, _) = answers(vec![
        reading(1000.0, 1),
        failure(FailureKind::Http, 503, "cost report answered HTTP 503"),
        reading(1500.0, 1),
    ]);
    let monitor = monitor(&a, fetch, silent());
    monitor.poll(&a).await;
    monitor.poll(&a).await;
    let credit = status(&a);
    assert_eq!(credit["spentMinor"].as_f64(), Some(1000.0));
    assert_eq!(credit["error"]["kind"], "http");
    monitor.poll(&a).await;
    let credit = status(&a);
    assert_eq!(credit["spentMinor"].as_f64(), Some(1500.0));
    assert_eq!(credit["error"], Value::Null);
}

// js: api-credit-cost-report.test.js:223
#[tokio::test(flavor = "local")]
async fn spend_past_the_amount_shows_nothing_left_and_the_excess() {
    let _clock = clock::freeze(at(NOW));
    let a = account(json!({}), json!({}));
    let (fetch, _) = answers(vec![reading(21230.0, 3)]);
    monitor(&a, fetch, silent()).tick(clock::now_ms()).await;
    let credit = status(&a);
    assert_eq!(credit["remainingMinor"].as_f64(), Some(0.0));
    assert_eq!(credit["exceededMinor"].as_f64(), Some(1230.0));
    assert!(credit["usedFraction"].as_f64().unwrap() > 1.0);
}

#[tokio::test(flavor = "local")]
async fn a_key_replaced_while_a_read_is_out_drops_that_read() {
    let _clock = clock::freeze(at(NOW));
    let a = account(json!({}), json!({}));
    let replaced = a.clone();
    let calls = Rc::new(Cell::new(0));
    let count = calls.clone();
    let fetch: SpendFetch = Rc::new(move |_| {
        count.set(count.get() + 1);
        replaced.update(|a| a.credit_config["adminKey"] = json!("sk-ant-admin01-other"));
        async { reading(100.0, 1) }.boxed_local()
    });
    let monitor = monitor(&a, fetch, silent());
    monitor.poll(&a).await;
    assert_eq!(status(&a)["spentMinor"], Value::Null);
    assert!(monitor.due(&a, clock::now_ms()));
    monitor.poll(&a).await;
    assert_eq!(calls.get(), 2, "the account was left marked in flight");
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_monitor_reads_at_start_and_again_when_due() {
    let _clock = clock::follow_tokio(at(NOW));
    let a = account(json!({}), json!({}));
    let (fetch, calls) = answers(vec![reading(1.0, 1)]);
    let monitor = monitor(&a, fetch, silent());
    monitor.start();
    clock::sleep(1.0).await;
    assert_eq!(calls.borrow().len(), 1);
    clock::sleep(16.0 * 60_000.0).await;
    assert_eq!(calls.borrow().len(), 2);
    monitor.stop();
    clock::sleep(60.0 * 60_000.0).await;
    assert_eq!(calls.borrow().len(), 2);
}

// ----- the local ledger -----

fn local_config() -> Value {
    account_credit(&apikey(json!({"amount": 200, "cycleStart": "2026-11-02"})))
}

fn priced_usage() -> Value {
    json!({"input_tokens": 1000, "output_tokens": 2000, "cache_read_input_tokens": 100_000,
        "cache_creation_input_tokens": 6000,
        "cache_creation": {"ephemeral_5m_input_tokens": 4000, "ephemeral_1h_input_tokens": 2000}})
}

#[test]
fn the_ledger_books_exports_and_restores() {
    let config = local_config();
    let mut state = Value::Null;
    let now = at(NOW);
    record_credit_usage(&config, &mut state, Some("claude-opus-5-5"), &priced_usage(), now);
    record_credit_usage(&config, &mut state, Some("claude-nonexistent-9"), &priced_usage(), now);
    record_credit_usage(&config, &mut state, Some("claude-opus-5-5"), &Value::Null, now);
    let view = credit_view(&config, &state, now).unwrap();
    assert_eq!(view["replies"].as_f64(), Some(2.0));
    assert_eq!(view["spentMinor"].as_f64(), Some(10.0));
    assert_eq!(view["remainingMinor"].as_f64(), Some(19990.0));
    let want = json!({"replies": 1, "models": [{"model": "claude-nonexistent-9", "replies": 1, "reason": "no price for this model"}]});
    assert!(deep_equal(&view["incomplete"], &want), "{view}");

    let saved = js::parse(&js::stringify(&export_credit_state(&config, &state))).unwrap();
    let mut restored = empty_credit_state();
    restore_credit_state(&config, &mut restored, &saved);
    assert!(deep_equal(&credit_view(&config, &restored, now).unwrap(), &view));

    // A ledger of an earlier cycle is not this cycle's spend.
    let later = at("2026-12-12T12:00:00Z");
    assert_eq!(credit_view(&config, &restored, later).unwrap()["spentMinor"].as_f64(), Some(0.0));
    roll_credit_cycle(&config, &mut restored, later);
    assert_eq!(restored["local"]["since"].as_f64(), Some(at("2026-12-02T00:00:00Z")));

    let mut untouched = empty_credit_state();
    restore_credit_state(&config, &mut untouched, &json!({"local": {"cycleStart": 1}}));
    assert_eq!(untouched, empty_credit_state());
    assert_eq!(export_credit_state(&Value::Null, &state), Value::Null);
    assert_eq!(credit_view(&Value::Null, &state, now), None);
}

#[test]
fn unpriced_model_names_are_bounded() {
    let config = local_config();
    let mut state = empty_credit_state();
    for i in 0..30 {
        record_credit_usage(&config, &mut state, Some(&format!("m{i}")), &priced_usage(), at(NOW));
    }
    let unpriced = state["local"]["unpriced"].as_object().unwrap();
    assert_eq!(unpriced.len(), MAX_UNPRICED_MODELS + 1);
    assert_eq!(unpriced[OTHER_MODELS]["replies"].as_f64(), Some(14.0));
}

#[test]
fn a_foreign_view_is_made_fit_to_draw() {
    let view = sanitize_credit_view(&json!({
        "source": "other", "estimate": 1, "exponent": -3, "amountMinor": "5", "spentMinor": 7,
        "currency": "U\u{1b}[31mSD", "error": {"message": "a\nb"}, "incomplete": {"models": [null]},
    }));
    assert_eq!(view["source"], Value::Null);
    assert_eq!(view["estimate"], false);
    assert_eq!(view["exponent"], 2);
    assert_eq!(view["amountMinor"], Value::Null);
    assert_eq!(view["spentMinor"], 7);
    assert_eq!(view["currency"], "U SD");
    assert_eq!(view["error"], json!({"kind": "error", "status": null, "message": "a b", "at": null}));
    assert_eq!(view["incomplete"], json!({"replies": 0, "models": [{"model": "?", "replies": 0, "reason": ""}]}));
    assert_eq!(sanitize_credit_view(&Value::Null), Value::Null);
}
