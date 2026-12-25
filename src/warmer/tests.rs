use super::*;
use crate::account_manager::{EntitlementRefusal, ManagerOptions, RefreshFn};
use crate::console::{Console, capture, replace};
use crate::js::string::decode_uri_component;
use crate::refresh_token_expiry::Tokens;
use crate::support::{Gate, TempDir};
use crate::transport::Headers;

mod command;
mod delayed;
mod schedule;

const HOUR: f64 = 3_600_000.0;

type Log<T> = Rc<RefCell<Vec<T>>>;

fn oauth(name: &str, extra: Value) -> Value {
    let mut entry = json!({"name": name, "type": "oauth", "accessToken": format!("t-{name}"), "refreshToken": "r", "expiresAt": now_ms() + HOUR});
    for (key, value) in extra.as_object().unwrap() {
        entry[key] = value.clone();
    }
    entry
}

fn manager(accounts: &[Value]) -> Rc<AccountManager> {
    AccountManager::new(accounts, json!(0.98), ManagerOptions::default())
}

fn named(names: &[&str]) -> Rc<AccountManager> {
    manager(&names.iter().map(|name| oauth(name, json!({}))).collect::<Vec<_>>())
}

fn set_session_reset(am: &AccountManager, index: i64, at: f64) {
    am.account(index).unwrap().update(|a| a.quota.unified_5h_reset = Some(at));
}

fn set_status(am: &AccountManager, index: i64, status: AccountStatus) {
    am.account(index).unwrap().update(|a| a.status = status);
}

/// Deny the account's organization for `seconds`; the end of the cooldown.
fn deny(am: &AccountManager, seconds: f64) -> f64 {
    am.mark_entitlement_denied(0, EntitlementRefusal { seconds: Some(seconds), ..EntitlementRefusal::default() })
        .unwrap()
}

fn end_denial(am: &AccountManager) {
    am.account(0).unwrap().update(|a| a.entitlement_denied_until = Some(now_ms() - 1.0));
}

/// A `claude` that ends at once in this way, and what was run.
fn spawner(outcome: Result<i32>) -> (SpawnFn, Log<SpawnSpec>) {
    let calls: Log<SpawnSpec> = Rc::default();
    let log = calls.clone();
    let spawn: SpawnFn = Rc::new(move |spec| {
        log.borrow_mut().push(spec);
        Box::pin(std::future::ready(outcome.clone()))
    });
    (spawn, calls)
}

fn env_of(spec: &SpawnSpec, name: &str) -> String {
    spec.env.iter().find(|(key, _)| key == name).unwrap().1.clone()
}

/// The pins the runs carried, as the last part of their base URL.
fn sent(calls: &Log<SpawnSpec>) -> Vec<String> {
    let pin = |spec: &SpawnSpec| env_of(spec, "ANTHROPIC_BASE_URL").rsplit('/').next().unwrap().to_string();
    calls.borrow().iter().map(pin).collect()
}

fn options(spawn_fn: SpawnFn) -> WarmerOptions {
    WarmerOptions {
        port: 3456,
        api_key: Some("tc-key".into()),
        spawn_fn,
        log: Rc::new(|_| {}),
        ..WarmerOptions::default()
    }
}

/// Warm the accounts of `am` once; who was warmed.
async fn warm(am: &Rc<AccountManager>) -> Vec<String> {
    let (spawn, calls) = spawner(Ok(0));
    Warmer::new(am.clone(), options(spawn)).warm_all().await;
    sent(&calls)
}

fn row(warmer: &Warmer, index: usize) -> Value {
    warmer.get_status()["accounts"][index].clone()
}

// ── Who is warmed ────────────────────────────────────────────

// js: warmer.test.js:30
#[tokio::test(flavor = "local")]
async fn only_healthy_idle_claude_accounts_are_warmed() {
    let am = manager(&[
        oauth("idle", json!({})),
        oauth("active", json!({})),
        oauth("third-party", json!({"upstream": "https://api.deepseek.com/anthropic"})),
        oauth("disabled", json!({"disabled": true})),
        oauth("throttled", json!({})),
    ]);
    set_session_reset(&am, 1, now_ms() + HOUR);
    set_status(&am, 4, AccountStatus::Throttled);
    assert_eq!(warm(&am).await, ["idle"]);
}

// js: warmer.test.js:51
#[tokio::test(flavor = "local")]
async fn a_codex_subscription_is_no_target() {
    let am = manager(&[oauth("codex", json!({"provider": "codex", "accountId": "acct-1"}))]);
    let (spawn, calls) = spawner(Ok(0));
    let warmer = Warmer::new(am, options(spawn));
    warmer.warm_all().await;
    assert!(calls.borrow().is_empty());
    assert_eq!(row(&warmer, 0)["status"], "not-applicable");
}

// js: warmer.test.js:63
// js: warmer.test.js:71
#[tokio::test(flavor = "local")]
async fn a_window_that_has_reset_is_started_again_and_a_sick_account_left_alone() {
    let am = named(&["a"]);
    set_session_reset(&am, 0, now_ms() - 1000.0);
    assert_eq!(warm(&am).await, ["a"]);
    let am = named(&["err", "spent"]);
    set_status(&am, 0, AccountStatus::Error);
    set_status(&am, 1, AccountStatus::Exhausted);
    assert!(warm(&am).await.is_empty());
}

// js: account-cordon.test.js:350
#[tokio::test(flavor = "local")]
async fn a_cordoned_account_gets_no_window() {
    let am = manager(&[oauth("kept", json!({})), oauth("cordoned", json!({"cordoned": true}))]);
    let warmer = Warmer::new(am.clone(), options(spawner(Ok(0)).0));
    let candidates: Vec<bool> = am.list().iter().map(|a| warmer.is_warm_candidate(&a.borrow())).collect();
    assert_eq!(candidates, [true, false]);
}

// js: claude-session-window.test.js:413
#[tokio::test(flavor = "local")]
async fn an_account_without_a_five_hour_window_is_skipped_until_it_has_one() {
    let am = named(&["ultra", "max"]);
    let headers = |fields: &[(&str, String)]| {
        let mut headers = Headers::new();
        for (name, value) in fields {
            headers.set(&format!("anthropic-ratelimit-unified-{name}"), value.clone());
        }
        headers
    };
    let seconds = |ms: f64| to_string((ms / 1000.0).floor());
    let weekly = [
        ("status", "allowed".to_string()),
        ("7d-utilization", "0.4".into()),
        ("7d-reset", seconds(now_ms() + 72.0 * HOUR)),
    ];
    am.update_quota(0, &headers(&weekly), None, None);
    let (spawn, calls) = spawner(Ok(0));
    let warmer = Warmer::new(am.clone(), options(spawn));
    warmer.warm_all().await;
    assert_eq!(sent(&calls), ["max"]);
    assert_eq!(row(&warmer, 0)["status"], "not-applicable");

    // The window is stated again, and has reset already.
    let session = [("5h-utilization", "0.1".to_string()), ("5h-reset", seconds(now_ms() - 1000.0))];
    am.update_quota(0, &headers(&[&weekly[..], &session[..]].concat()), None, None);
    calls.borrow_mut().clear();
    warmer.warm_all().await;
    assert!(sent(&calls).contains(&"ultra".into()));
}

// js: warmer.test.js:83
// js: warmer.test.js:93
#[tokio::test(flavor = "local")]
async fn an_entitlement_cooldown_is_sat_out() {
    let _quiet = capture();
    let am = named(&["denied", "ok"]);
    deny(&am, 300.0);
    assert_eq!(warm(&am).await, ["ok"]);
    let am = named(&["denied"]);
    deny(&am, 300.0);
    end_denial(&am);
    assert_eq!(warm(&am).await, ["denied"]);
}

// js: warmer.test.js:112
#[tokio::test(flavor = "local")]
async fn a_cooldown_is_read_on_the_managers_clock() {
    let _quiet = capture();
    // A warmer whose clock runs ahead of the manager's, and one behind it whose cooldown is over.
    for (skew, ended) in [(10.0 * 60_000.0, false), (-10.0 * 60_000.0, true)] {
        let am = named(&["denied"]);
        let until = deny(&am, 300.0);
        if ended {
            end_denial(&am);
        }
        let (spawn, calls) = spawner(Ok(0));
        let options = WarmerOptions { now_fn: Rc::new(move || now_ms() + skew), ..options(spawn) };
        Warmer::new(am.clone(), options).warm_all().await;
        assert_eq!(calls.borrow().len(), usize::from(ended));
        if !ended {
            assert_eq!(am.account(0).unwrap().borrow().entitlement_denied_until, Some(until));
            assert!(am.is_entitlement_denied(0));
        }
    }
}

// ── What is run, and what status says ────────────────────────

// js: warmer.test.js:130
#[tokio::test(flavor = "local")]
async fn the_run_is_minimal_and_pinned_to_the_account() {
    let (spawn, calls) = spawner(Ok(0));
    let options = WarmerOptions {
        port: 9999,
        api_key: Some("tc-secret".into()),
        command_fn: Rc::new(|| "claude".into()),
        ..options(spawn)
    };
    Warmer::new(named(&["solo"]), options).warm_all().await;
    let calls = calls.borrow();
    assert_eq!(calls[0].command, "claude");
    assert_eq!(calls[0].args, ["-p", "--bare", "--model", "haiku", "--output-format", "text", "hi"]);
    assert_eq!(env_of(&calls[0], "ANTHROPIC_BASE_URL"), "http://127.0.0.1:9999/tc-acct/solo");
    assert_eq!(env_of(&calls[0], "ANTHROPIC_API_KEY"), "tc-secret");
}

/// The pin keeps one person's organizations apart; that the server resolves it to each account is for the pins' tests.
#[tokio::test(flavor = "local")]
async fn a_pin_names_the_organization_too() {
    let person = |org: &str| {
        oauth(
            &format!("person@example.com ({org})"),
            json!({"accountUuid": "account-1", "orgUuid": format!("org-{org}")}),
        )
    };
    let pins = warm(&manager(&[person("personal"), person("work")])).await;
    let read: Vec<String> = pins.iter().map(|pin| decode_uri_component(pin).unwrap()).collect();
    assert_eq!(read, ["account-1/org-personal", "account-1/org-work"]);
}

// js: warmer.test.js:162
#[tokio::test(flavor = "local")]
async fn status_shows_a_warm_up_that_went_well() {
    let am =
        manager(&[oauth("idle", json!({})), oauth("ds", json!({"upstream": "https://api.deepseek.com/anthropic"}))]);
    let warmer = Warmer::new(am, options(spawner(Ok(0)).0));
    warmer.warm_all().await;
    assert_eq!(row(&warmer, 0)["status"], "ok");
    assert!(row(&warmer, 0)["lastWarmedAt"].is_string());
    assert_eq!(row(&warmer, 1)["status"], "not-applicable");
}

// js: warmer.test.js:178
// js: warmer.test.js:231
#[tokio::test(flavor = "local")]
async fn a_failed_run_is_recorded() {
    for (outcome, error) in
        [(Ok(1), "claude exited 1"), (Err(Error::new("spawn claude ENOENT")), "spawn claude ENOENT")]
    {
        let warmer = Warmer::new(named(&["a"]), options(spawner(outcome).0));
        warmer.warm_all().await;
        assert_eq!((&row(&warmer, 0)["status"], &row(&warmer, 0)["error"]), (&json!("error"), &json!(error)));
    }
}

// ── The interval ─────────────────────────────────────────────

// js: warmer.test.js:242
#[tokio::test(flavor = "local")]
async fn status_reports_the_interval_and_0_turns_it_off() {
    let warmer = Warmer::new(named(&["a"]), WarmerOptions { interval_ms: 600_000.0, ..options(spawner(Ok(0)).0) });
    let status = warmer.get_status();
    assert_eq!((&status["enabled"], status["intervalSeconds"].as_f64()), (&json!(true), Some(600.0)));
    warmer.reschedule(0.0);
    assert_eq!(warmer.get_status()["enabled"], false);
    assert!(warmer.timer.borrow().is_none());
}

// js: warmer.test.js:252
#[tokio::test(flavor = "local")]
async fn a_cycle_is_skipped_while_one_runs() {
    let warmer = Warmer::new(named(&["a"]), options(spawner(Ok(0)).0));
    warmer.running.set(true);
    warmer.warm_all().await;
    assert_eq!(warmer.last_run_started_at.get(), None);
}

// js: warmer.test.js:260
#[tokio::test(flavor = "local")]
async fn stopping_ends_the_sweep_in_flight() {
    let started = Rc::new(Cell::new(0));
    let count = started.clone();
    // A `claude` that runs until it is ended.
    let spawn: SpawnFn = Rc::new(move |spec| {
        count.set(count.get() + 1);
        Box::pin(async move {
            spec.signal.wait().await;
            Err(Error::new("aborted"))
        })
    });
    let warmer = Warmer::new(named(&["a", "b"]), options(spawn));
    let sweep = warmer.warm_all();
    tokio::task::yield_now().await;
    assert!(sweep.result().is_none());
    warmer.stop();
    sweep.await;
    assert_eq!(started.get(), 1);
    assert_eq!(row(&warmer, 0)["error"], "aborted");
}

// js: warmer.test.js:280
#[tokio::test(flavor = "local")]
async fn a_change_of_the_interval_warms_nobody() {
    let (spawn, calls) = spawner(Ok(0));
    let warmer = Warmer::new(named(&["a"]), WarmerOptions { interval_ms: 600_000.0, ..options(spawn) });
    warmer.start().unwrap();
    tokio::task::yield_now().await;
    assert_eq!(calls.borrow().len(), 1);
    warmer.reschedule(300_000.0);
    tokio::task::yield_now().await;
    assert_eq!(calls.borrow().len(), 1);
}

// js: log-after-tui-patch.test.js:141
#[tokio::test(flavor = "local")]
async fn a_notice_goes_to_the_console_in_force_then() {
    let am = manager(&[json!({"name": "a", "type": "apikey", "apiKey": "k"})]);
    let warmer = Warmer::new(am, WarmerOptions { port: 1, spawn_fn: spawner(Ok(0)).0, ..WarmerOptions::default() });
    let seen: Log<String> = Rc::default();
    let sink = seen.clone();
    let previous = replace(Console::all(Rc::new(move |line| sink.borrow_mut().push(line.into()))));
    warmer.reschedule_schedule(Some(json!({"resetTime": "16:30", "timezone": "Europe/Moscow"}))).unwrap();
    replace(previous);
    warmer.stop();
    assert!(seen.borrow()[0].starts_with("[TeamClaude] Keep-warm scheduled for "), "{seen:?}");
}

// js: warmer.test.js:144
#[tokio::test(flavor = "local")]
async fn a_pin_tells_the_organizations_of_one_user_apart() {
    let member = |org: &str, name: &str| oauth(name, json!({"accountUuid": "account-1", "orgUuid": org}));
    let am = manager(&[
        member("org-personal", "person@example.com (Personal)"),
        member("org-work", "person@example.com (Work)"),
    ]);
    let (spawn, calls) = spawner(Ok(0));
    Warmer::new(am.clone(), options(spawn)).warm_all().await;
    let resolve = |pin: &String| crate::server::resolve_account_pin(&am, &decode_uri_component(pin).unwrap());
    assert_eq!(sent(&calls).iter().map(resolve).collect::<Vec<_>>(), [Some(0), Some(1)]);
}
