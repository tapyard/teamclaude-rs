use super::*;
use crate::account_manager::{ManagerOptions, RefreshFn, WindowReading};
use crate::clock::{ClockGuard, freeze};
use crate::codex_usage::CodexUsage;
use crate::config::live;
use crate::console::{Console, capture, replace};
use crate::error::Error;
use crate::js::date;
use crate::reset_readings::reset_reading;
use crate::support::Gate;

mod profile;

const HOUR: f64 = 3_600_000.0;

type Log<T> = Rc<RefCell<Vec<T>>>;

fn oauth(name: &str, extra: Value) -> Value {
    let mut entry =
        json!({"name": name, "type": "oauth", "accessToken": format!("t-{name}"), "expiresAt": now_ms() + HOUR});
    for (key, value) in extra.as_object().unwrap() {
        entry[key] = value.clone();
    }
    entry
}

fn manager(accounts: Value) -> Rc<AccountManager> {
    AccountManager::new(accounts.as_array().unwrap(), json!(0.98), ManagerOptions::default())
}

fn manager_with_refresh(accounts: Value, refresh_fn: RefreshFn) -> Rc<AccountManager> {
    let options = ManagerOptions { refresh_fn: Some(refresh_fn), ..ManagerOptions::default() };
    AccountManager::new(accounts.as_array().unwrap(), json!(0.98), options)
}

fn window(utilization: f64, reset_at: f64) -> Option<WindowReading> {
    Some(WindowReading { utilization: Some(utilization), reset_at: Some(reset_at) })
}

fn weekly(utilization: f64, reset_at: f64) -> Usage {
    Usage { seven_day: window(utilization, reset_at), ..Usage::default() }
}

fn refused(status: u16) -> UsageError {
    UsageError { error: format!("HTTP {status}"), status: Some(status), retry_at: None }
}

/// A usage read that answers by the token it was sent, and the tokens it saw.
fn reads(answer: impl Fn(&str) -> Result<Usage, UsageError> + 'static) -> (ProbeFn, Log<String>) {
    let seen: Log<String> = Rc::default();
    let log = seen.clone();
    let probe: ProbeFn = Rc::new(move |token, _, _| {
        log.borrow_mut().push(token.clone());
        Box::pin(std::future::ready(answer(&token)))
    });
    (probe, seen)
}

fn quiet() -> ProberOptions {
    ProberOptions { log: Rc::new(|_| {}), ..ProberOptions::default() }
}

fn prober(am: &Rc<AccountManager>, probe_fn: ProbeFn) -> Rc<Prober> {
    Prober::new(am.clone(), ProberOptions { probe_fn, ..quiet() })
}

fn rows(prober: &Prober) -> Vec<Value> {
    prober.get_status()["accounts"].as_array().unwrap().clone()
}

fn statuses(prober: &Prober) -> Vec<String> {
    rows(prober).iter().map(|r| r["status"].as_str().unwrap().to_string()).collect()
}

fn used(am: &AccountManager, index: i64, bucket: &str) -> Option<f64> {
    am.account(index).unwrap().borrow().quota.utilization(bucket)
}

const DEEPSEEK: &str = "https://api.deepseek.com/anthropic";

// js: quota-probe.test.js:272
#[tokio::test(flavor = "local")]
async fn a_probe_applies_what_it_reads() {
    let am = manager(json!([oauth("a", json!({}))]));
    let (probe, seen) = reads(|_| Ok(Usage { five_hour: window(0.1, 1000.0), ..weekly(0.2, 2000.0) }));
    prober(&am, probe).probe_all(false).await;
    assert_eq!(seen.borrow().len(), 1);
    assert_eq!((used(&am, 0, "unified5h"), used(&am, 0, "unified7d")), (Some(0.1), Some(0.2)));
}

// js: quota-probe.test.js:283
#[tokio::test(flavor = "local")]
async fn the_first_probe_learns_the_plan() {
    let am = manager(json!([oauth("a", json!({}))]));
    let profile = json!({"organizationType": "claude_team", "rateLimitTier": "default_raven", "seatTier": "team_standard", "hasClaudeMax": true, "hasClaudePro": false});
    let options = ProberOptions {
        probe_fn: reads(|_| Ok(weekly(0.2, 2000.0))).0,
        profile_fn: Some(Rc::new(move |_, _| Box::pin(std::future::ready(profile.clone())))),
        ..quiet()
    };
    Prober::new(am.clone(), options).probe_all(false).await;
    am.account(0).unwrap().with(|a| {
        assert_eq!(a.organization_type.as_deref(), Some("claude_team"));
        assert_eq!(
            (a.rate_limit_tier.as_deref(), a.seat_tier.as_deref()),
            (Some("default_raven"), Some("team_standard"))
        );
    });
    assert_eq!(am.get_quota_summary()["accounts"][0]["tier"]["weight"].as_f64(), Some(1.0));
}

// js: quota-probe.test.js:307
#[tokio::test(flavor = "local")]
async fn a_third_party_key_never_goes_to_anthropic() {
    let am = manager(json!([oauth("claude", json!({})), oauth("deepseek", json!({"upstream": DEEPSEEK}))]));
    let (probe_fn, seen) = reads(|_| Ok(Usage { five_hour: window(0.1, 1.0), ..Usage::default() }));
    let asked: Log<String> = Rc::default();
    let log = asked.clone();
    let backend_fn: BackendFn = Rc::new(move |account| {
        log.borrow_mut().push(account.name());
        Box::pin(std::future::ready(Some(Err("stub".into()))))
    });
    Prober::new(am.clone(), ProberOptions { probe_fn, backend_fn, ..quiet() }).probe_all(false).await;
    assert_eq!((seen.borrow().clone(), asked.borrow().clone()), (vec!["t-claude".into()], vec!["deepseek".into()]));
    assert_eq!(used(&am, 1, "unified5h"), None);
}

// js: quota-probe.test.js:327
// js: quota-probe.test.js:344
// js: backend-quota.test.js:113
#[tokio::test(flavor = "local")]
async fn an_account_with_nothing_to_read_is_not_applicable() {
    let silent = "https://api.example.invalid/anthropic";
    let key = |name: &str, extra: Value| {
        let mut entry = json!({"name": name, "type": "apikey", "apiKey": "sk"});
        entry.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        entry
    };
    let am = manager(json!([
        oauth("claude", json!({})),
        oauth("codex", json!({"provider": "codex", "accountId": "acct-1"})),
        key("deepseek", json!({"upstream": DEEPSEEK})),
        key("silent", json!({"upstream": silent})),
        key("key", json!({})),
        oauth("other", json!({"upstream": silent})),
        oauth("deepseek-oauth", json!({"upstream": DEEPSEEK})),
        oauth("muse", json!({"upstream": "https://api.meta.ai"})),
    ]));
    let expected = [true, true, true, false, false, false, true, false];
    let prober = Prober::new(am.clone(), ProberOptions { interval_ms: 300_000.0, ..quiet() });
    let shown = expected.map(|yes| if yes { "never" } else { "not-applicable" });
    assert_eq!(statuses(&prober), shown);
    let applicable: Vec<bool> = am.list().iter().map(|a| probe_applicable(&a.borrow())).collect();
    assert_eq!(applicable, expected);
}

// js: quota-probe.test.js:357
#[tokio::test(flavor = "local")]
async fn an_api_key_is_skipped() {
    let am = manager(json!([{"name": "k", "type": "apikey", "apiKey": "sk"}]));
    let (probe, seen) = reads(|_| Ok(Usage::default()));
    prober(&am, probe).probe_all(false).await;
    assert!(seen.borrow().is_empty());
}

// js: quota-probe.test.js:365
#[tokio::test(flavor = "local")]
async fn a_codex_account_goes_to_its_own_endpoint() {
    let am = manager(json!([oauth("codex", json!({"provider": "codex", "accountId": "acct-codex"}))]));
    let (probe_fn, seen) = reads(|_| Err(refused(401)));
    let asked: Log<Option<String>> = Rc::default();
    let log = asked.clone();
    let codex_probe_fn: CodexProbeFn = Rc::new(move |account| {
        log.borrow_mut().push(account.borrow().account_id.clone());
        Box::pin(std::future::ready(Ok(CodexUsage { seven_day: window(0.2, 123.0), ..CodexUsage::default() })))
    });
    let prober = Prober::new(am.clone(), ProberOptions { probe_fn, codex_probe_fn, ..quiet() });
    prober.probe_all(false).await;
    assert_eq!((seen.borrow().len(), asked.borrow().clone()), (0, vec![Some("acct-codex".into())]));
    assert_eq!((statuses(&prober), used(&am, 0, "unified7d")), (vec!["ok".into()], Some(0.2)));
}

// js: quota-probe.test.js:382
#[tokio::test(flavor = "local")]
async fn a_401_is_tried_once_more() {
    let am = manager(json!([oauth("a", json!({}))]));
    let first = Cell::new(true);
    let (probe, seen) = reads(move |_| if first.replace(false) { Err(refused(401)) } else { Ok(weekly(0.3, 5000.0)) });
    prober(&am, probe).probe_all(false).await;
    assert_eq!((seen.borrow().len(), used(&am, 0, "unified7d")), (2, Some(0.3)));
}

// js: quota-probe.test.js:395
#[tokio::test(flavor = "local")]
async fn status_records_the_results() {
    let am = manager(json!([oauth("a", json!({})), {"name": "k", "type": "apikey", "apiKey": "sk"}]));
    let (probe_fn, _) = reads(|_| Ok(weekly(0.3, 5000.0)));
    let prober = Prober::new(am, ProberOptions { interval_ms: 300_000.0, probe_fn, ..quiet() });
    prober.probe_all(false).await;
    let status = prober.get_status();
    assert_eq!((&status["enabled"], status["intervalSeconds"].as_f64()), (&json!(true), Some(300.0)));
    let row = &status["accounts"][0];
    assert_eq!((&row["name"], &row["status"], row["lastProbedAt"].is_string()), (&json!("a"), &json!("ok"), true));
    assert_eq!(status["accounts"][1]["status"], "not-applicable");
}

fn fresh_tokens(access: &str, refresh: &str) -> crate::refresh_token_expiry::Tokens {
    crate::refresh_token_expiry::Tokens {
        access_token: Some(access.into()),
        refresh_token: Some(refresh.into()),
        expires_at: Some(now_ms() + HOUR),
        refresh_token_expires_at: None,
    }
}

/// An account whose access token has expired.
fn expired(refresh_token: &str) -> Value {
    json!([oauth("a", json!({"refreshToken": refresh_token, "expiresAt": now_ms() - 1000.0}))])
}

// js: quota-probe.test.js:413
#[tokio::test(flavor = "local")]
async fn an_expired_token_is_refreshed_first() {
    let refresh: RefreshFn = Rc::new(|_, _| Box::pin(std::future::ready(Ok(fresh_tokens("fresh", "refresh2")))));
    let am = manager_with_refresh(expired("refresh"), refresh);
    let (probe, seen) = reads(|_| Ok(weekly(0.3, 5000.0)));
    prober(&am, probe).probe_all(false).await;
    assert_eq!(*seen.borrow(), ["fresh"]);
}

// js: quota-probe.test.js:436
// js: quota-probe.test.js:447
#[tokio::test(flavor = "local")]
async fn disabled_accounts_are_read_only_when_the_config_says_so() {
    let am = manager(json!([oauth("a", json!({})), oauth("b", json!({}))]));
    am.set_disabled(0, true);
    let (probe, seen) = reads(|_| Ok(Usage::default()));
    prober(&am, probe).probe_all(false).await;
    assert_eq!(*seen.borrow(), ["t-b"]);

    let config = live(json!({"probeDisabledAccounts": true}));
    let (probe_fn, seen) = reads(|_| Ok(Usage::default()));
    let prober = Prober::new(am, ProberOptions { probe_fn, config: Some(config.clone()), ..quiet() });
    prober.probe_all(false).await;
    assert_eq!(*seen.borrow(), ["t-a", "t-b"]);
    config.borrow_mut()["probeDisabledAccounts"] = json!(false);
    seen.borrow_mut().clear();
    prober.probe_all(false).await;
    assert_eq!(*seen.borrow(), ["t-b"]);
}

/// A token endpoint that calls every token dead, and how often it was asked.
fn rejecting() -> (RefreshFn, Log<String>) {
    let seen: Log<String> = Rc::default();
    let log = seen.clone();
    let refresh: RefreshFn = Rc::new(move |token, _| {
        log.borrow_mut().push(token);
        Box::pin(std::future::ready(Err(Error::new("invalid_grant").with_status(400))))
    });
    (refresh, seen)
}

// js: quota-probe.test.js:462
// js: quota-probe.test.js:477
#[tokio::test(flavor = "local")]
async fn a_rejected_refresh_token_is_skipped_until_another_arrives() {
    let _quiet = capture();
    for disabled in [true, false] {
        let (refresh, refreshes) = rejecting();
        let am = manager_with_refresh(expired("rt-dead"), refresh);
        am.set_disabled(0, disabled);
        let (probe_fn, seen) = reads(|_| Ok(Usage::default()));
        let config = Some(live(json!({"probeDisabledAccounts": disabled})));
        let prober = Prober::new(am.clone(), ProberOptions { probe_fn, config, ..quiet() });
        prober.probe_all(false).await;
        assert_eq!(*refreshes.borrow(), ["rt-dead"]);
        assert_eq!(am.account(0).unwrap().borrow().dead_refresh_token.as_deref(), Some("rt-dead"));
        let after = seen.borrow().len();
        prober.probe_all(false).await;
        prober.probe_all(false).await;
        assert_eq!((seen.borrow().len(), refreshes.borrow().len()), (after, 1));

        am.update_account_tokens(0, &fresh_tokens("at-new", "rt-new"));
        prober.probe_all(false).await;
        assert_eq!(seen.borrow().len(), after + 1);
    }
}

// js: quota-probe.test.js:507
#[tokio::test(flavor = "local")]
async fn a_kept_token_is_left_alone_inside_its_hold() {
    let _quiet = capture();
    let sent: Log<String> = Rc::default();
    let log = sent.clone();
    let refresh: RefreshFn = Rc::new(move |token, _| {
        log.borrow_mut().push(token.clone());
        let answer = if token == "rt-kept" {
            let mut err = Error::new("Token refresh failed (403): <html>Access denied</html>").with_status(403);
            err.extra.insert("grantRefused".into(), json!(false));
            Err(err)
        } else {
            Ok(fresh_tokens("at-renewed", "rt-renewed"))
        };
        Box::pin(std::future::ready(answer))
    });
    let am = manager_with_refresh(expired("rt-kept"), refresh);
    let (probe, read) = reads(|_| Err(refused(401)));
    let prober = prober(&am, probe);
    prober.probe_all(false).await;
    prober.probe_all(false).await;
    assert_eq!(*sent.borrow(), ["rt-kept"]);
    let due =
        crate::refresh_token_expiry::Tokens { expires_at: Some(now_ms() - 1000.0), ..fresh_tokens("at-new", "rt-new") };
    am.update_account_tokens(0, &due);
    prober.probe_all(false).await;
    assert_eq!(*sent.borrow(), ["rt-kept", "rt-new"]);
    assert_eq!(read.borrow().last().unwrap(), "at-renewed");
}

// js: quota-probe.test.js:533
#[tokio::test(flavor = "local")]
async fn an_interval_is_clamped_to_what_a_timer_takes() {
    let am = manager(json!([oauth("a", json!({}))]));
    let (probe_fn, _) = reads(|_| Ok(Usage::default()));
    let options = |interval_ms| ProberOptions { interval_ms, probe_fn: probe_fn.clone(), ..quiet() };
    let prober = Prober::new(am.clone(), options(0.0));
    prober.reschedule(365.0 * 24.0 * HOUR);
    assert_eq!(prober.interval_ms(), MAX_PROBE_INTERVAL_MS);
    assert!(prober.interval_ms() <= clock::MAX_TIMER_MS);
    assert_eq!(prober.get_status()["intervalSeconds"].as_f64(), Some(MAX_PROBE_INTERVAL_MS / 1000.0));
    assert!(prober.next_run_at.get().unwrap() - now_ms() <= MAX_PROBE_INTERVAL_MS);
    prober.stop();
    assert_eq!(Prober::new(am.clone(), options(9_007_199_254_740_991.0)).interval_ms(), MAX_PROBE_INTERVAL_MS);
    assert_eq!(Prober::new(am, options(f64::NAN)).interval_ms(), 0.0);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn the_interval_probes_at_once_when_turned_on_and_then_by_the_timer() {
    let printed = capture();
    let am = manager(json!([oauth("a", json!({}))]));
    let (probe_fn, seen) = reads(|_| Ok(Usage::default()));
    let prober = Prober::new(am, ProberOptions { interval_ms: 60_000.0, probe_fn, ..ProberOptions::default() });
    prober.start();
    assert_eq!(seen.borrow().len(), 1);
    clock::sleep(60_001.0).await;
    assert_eq!(seen.borrow().len(), 2);
    // A mere change of the interval probes nothing now.
    prober.reschedule(120_000.0);
    assert_eq!(seen.borrow().len(), 2);
    prober.reschedule(0.0);
    assert!(prober.timer.borrow().is_none());
    assert_eq!(
        printed.lines(),
        [
            "[TeamRouter] Quota probe enabled (every 60s)",
            "[TeamRouter] Quota probe enabled (every 120s)",
            "[TeamRouter] Quota probe disabled",
        ]
    );
}

// ── Backends and long-lived accounts ─────────────────────────

fn balance(at: f64) -> BackendQuota {
    BackendQuota { label: "Balance".into(), text: "$26.11".into(), at, ..BackendQuota::default() }
}

// js: backend-quota.test.js:82
#[tokio::test(flavor = "local")]
async fn a_backend_is_read_from_its_provider() {
    let am = manager(json!([oauth("claude", json!({})), oauth("deepseek", json!({"upstream": DEEPSEEK}))]));
    let (probe_fn, seen) = reads(|_| Ok(weekly(0.2, 1.0)));
    let reading = balance(now_ms());
    let answer = reading.clone();
    let backend_fn: BackendFn = Rc::new(move |_| Box::pin(std::future::ready(Some(Ok(answer.clone())))));
    Prober::new(am.clone(), ProberOptions { probe_fn, backend_fn, ..quiet() }).probe_all(false).await;
    assert_eq!(*seen.borrow(), ["t-claude"]);
    assert_eq!(am.account(1).unwrap().borrow().quota.backend, Some(reading));
    assert_eq!(used(&am, 1, "unified7d"), None);
}

// js: backend-quota.test.js:100
#[tokio::test(flavor = "local")]
async fn a_failed_backend_read_keeps_the_last_value() {
    let am = manager(json!([oauth("deepseek", json!({"upstream": DEEPSEEK}))]));
    am.apply_backend_quota(0, balance(1.0));
    let backend_fn: BackendFn = Rc::new(|_| Box::pin(std::future::ready(Some(Err("HTTP 500".into())))));
    let prober = Prober::new(am.clone(), ProberOptions { backend_fn, ..quiet() });
    prober.probe_all(false).await;
    assert_eq!(am.account(0).unwrap().borrow().quota.backend, Some(balance(1.0)));
    let row = &rows(&prober)[0];
    assert_eq!((&row["status"], &row["error"]), (&json!("error"), &json!("HTTP 500")));
}

// js: long-lived-account.test.js:101
#[tokio::test(flavor = "local")]
async fn a_long_lived_account_is_not_read_at_all() {
    let long = json!({"id": "a", "accountUuid": "ua", "accessToken": "at-long", "expiresAt": now_ms() + 365.0 * 24.0 * HOUR, "longLived": true});
    let am = manager(json!([oauth("a@example.com", long), oauth("b", json!({"accountUuid": "ub"}))]));
    let (probe_fn, usage_read) = reads(|_| Ok(weekly(0.2, 2000.0)));
    let profile_read: Log<String> = Rc::default();
    let log = profile_read.clone();
    let profile_fn: ProfileFn = Rc::new(move |token, _| {
        log.borrow_mut().push(token);
        Box::pin(std::future::ready(json!({"hasClaudeMax": true, "hasClaudePro": false})))
    });
    let prober = Prober::new(am.clone(), ProberOptions { probe_fn, profile_fn: Some(profile_fn), ..quiet() });
    prober.probe_all(false).await;
    assert_eq!((usage_read.borrow().clone(), profile_read.borrow().clone()), (vec!["t-b".into()], vec!["t-b".into()]));
    let applicable: Vec<bool> = am.list().iter().map(|a| probe_applicable(&a.borrow())).collect();
    assert_eq!(applicable, [false, true]);
    assert_eq!(statuses(&prober), ["not-applicable", "ok"]);
    assert_eq!(used(&am, 0, "unified7d"), None);
}

// ── Reset details and the log ────────────────────────────────

#[tokio::test(flavor = "local")]
async fn the_payloads_reset_block_is_remembered_and_so_is_a_failed_read() {
    let am = manager(json!([oauth("a", json!({}))]));
    let fails = Rc::new(Cell::new(false));
    let failing = fails.clone();
    let probe_fn: ProbeFn = Rc::new(move |_, _, on_payload| {
        if failing.get() {
            return Box::pin(std::future::ready(Err(refused(429))));
        }
        on_payload(&json!({"cedar_ember": {"grants": [1, 2]}}));
        Box::pin(std::future::ready(Ok(Usage::default())))
    });
    let parse: ResetParser = Rc::new(|block| json!({"grants": block["grants"]}));
    let prober = Prober::new(am.clone(), ProberOptions { probe_fn, parse_resets: Some(parse), ..quiet() });
    prober.probe_all(false).await;
    let account = am.account(0).unwrap();
    assert_eq!(reset_reading(&account).unwrap().reset, Some(json!({"grants": [1, 2]})));
    fails.set(true);
    prober.probe_all(false).await;
    let reading = reset_reading(&account).unwrap();
    assert_eq!((reading.reset, reading.error.as_deref()), (Some(json!({"grants": [1, 2]})), Some("HTTP 429")));
}

// js: log-after-tui-patch.test.js:124
#[tokio::test(flavor = "local")]
async fn a_notice_goes_to_the_console_in_force_then() {
    let _first = capture();
    let am = manager(json!([{"name": "a", "type": "apikey", "apiKey": "k"}]));
    let prober = Prober::new(am, ProberOptions::default());
    let seen: Log<String> = Rc::default();
    let sink = seen.clone();
    let previous = replace(Console::all(Rc::new(move |line| sink.borrow_mut().push(line.into()))));
    prober.reschedule(3_600_000.0);
    replace(previous);
    prober.stop();
    assert_eq!(*seen.borrow(), ["[TeamRouter] Quota probe enabled (every 3600s)"]);
}
