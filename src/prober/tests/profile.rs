//! When the OAuth profile is read, and what a rejected token does.

use super::*;

fn max() -> Value {
    json!({"organizationType": "claude_max", "rateLimitTier": "default_claude_max_20x", "hasClaudeMax": true, "hasClaudePro": false})
}

fn free() -> Value {
    json!({"organizationType": "claude_free", "rateLimitTier": "default_claude_ai", "hasClaudeMax": false, "hasClaudePro": false})
}

fn start_time() -> f64 {
    date::parse("2026-01-01T00:00:00Z")
}

/// An account whose plan is known, on a clock that stands at the start.
fn on_max() -> (ClockGuard, Rc<AccountManager>) {
    let clock = freeze(start_time());
    let am = manager(json!([oauth("a", max())]));
    (clock, am)
}

/// A profile read that gives these answers in turn, the last one for ever, and the tokens it saw.
fn profiles(answers: Vec<Value>) -> (ProfileFn, Log<String>) {
    let seen: Log<String> = Rc::default();
    let log = seen.clone();
    let read: ProfileFn = Rc::new(move |token, _| {
        let nth = log.borrow().len().min(answers.len() - 1);
        log.borrow_mut().push(token);
        Box::pin(std::future::ready(answers[nth].clone()))
    });
    (read, seen)
}

fn session_usage() -> ProbeFn {
    reads(|_| Ok(Usage { five_hour: window(0.1, 1000.0), ..Usage::default() })).0
}

fn prober_with(am: &Rc<AccountManager>, probe_fn: ProbeFn, profile_fn: ProfileFn) -> Rc<Prober> {
    Prober::new(am.clone(), ProberOptions { probe_fn, profile_fn: Some(profile_fn), ..quiet() })
}

fn limited() -> UsageError {
    let error = "HTTP 429: Rate limited. Please try again later.".into();
    UsageError { error, status: Some(429), retry_at: None }
}

fn rejected() -> Value {
    json!({"error": "HTTP 401: OAuth access token has been revoked.", "status": 401})
}

fn error_code(am: &AccountManager) -> Option<String> {
    am.account(0).unwrap().borrow().error_reason.as_ref().map(|r| r.code.clone())
}

// js: profile-recheck.test.js:21
// js: profile-recheck.test.js:224
#[tokio::test(flavor = "local")]
async fn a_known_plan_is_read_again_once_an_hour_or_when_forced() {
    let (clock, am) = on_max();
    let (profile, seen) = profiles(vec![max()]);
    let prober = prober_with(&am, session_usage(), profile);
    prober.probe_all(false).await;
    assert_eq!(seen.borrow().len(), 1);
    clock.set(start_time() + PROFILE_RECHECK_MS - 1.0);
    prober.probe_all(false).await;
    assert_eq!(seen.borrow().len(), 1);
    prober.probe_all(true).await;
    assert_eq!(seen.borrow().len(), 2);

    let (clock, am) = on_max();
    let (profile, seen) = profiles(vec![max()]);
    let prober = prober_with(&am, session_usage(), profile);
    prober.probe_all(false).await;
    clock.set(start_time() + PROFILE_RECHECK_MS);
    prober.probe_all(false).await;
    assert_eq!(seen.borrow().len(), 2);
}

// js: profile-recheck.test.js:36
#[tokio::test(flavor = "local")]
async fn accounts_of_one_name_keep_their_own_schedule() {
    let mut other = max();
    other["accessToken"] = json!("t-other");
    let am = manager(json!([oauth("same", max()), oauth("same", other)]));
    let (profile, seen) = profiles(vec![max()]);
    prober_with(&am, session_usage(), profile).probe_all(false).await;
    assert_eq!(*seen.borrow(), ["t-same", "t-other"]);
}

// js: profile-recheck.test.js:44
// js: profile-recheck.test.js:58
#[tokio::test(flavor = "local")]
async fn a_plan_that_turned_free_is_found_even_when_the_usage_read_is_refused() {
    let _quiet = capture();
    for probe in [session_usage(), reads(|_| Err(refused(403))).0] {
        let am = manager(json!([oauth("a", max())]));
        let before = now_ms();
        prober_with(&am, probe, profiles(vec![free()]).0).probe_all(false).await;
        let account = am.account(0).unwrap();
        account.with(|a| {
            let lost = a.subscription_lost.as_ref().unwrap();
            assert_eq!((lost.plan.as_str(), lost.since >= before), ("Max", true));
            assert_eq!((a.status, a.has_claude_max), (AccountStatus::Active, Some(false)));
            assert_eq!(a.rate_limit_tier.as_deref(), Some("default_claude_ai"));
        });
        assert_eq!(am.unavailable_reason(&account, None, None), None);
    }
}

// js: profile-recheck.test.js:174
// js: profile-recheck.test.js:183
#[tokio::test(flavor = "local")]
async fn a_401_takes_a_token_with_nothing_to_refresh_it_out() {
    let _quiet = capture();
    let revoked = || UsageError { error: "HTTP 401: OAuth access token has been revoked.".into(), ..refused(401) };
    for (probe, profile) in [(reads(|_| Err(limited())).0, rejected()), (reads(move |_| Err(revoked())).0, max())] {
        let am = manager(json!([oauth("a", max())]));
        prober_with(&am, probe, profiles(vec![profile]).0).probe_all(false).await;
        assert_eq!(am.account(0).unwrap().borrow().status, AccountStatus::Error);
        assert_eq!(error_code(&am).as_deref(), Some("credential_rejected"));
    }
}

// js: profile-recheck.test.js:190
#[tokio::test(flavor = "local")]
async fn an_account_with_a_refresh_token_is_left_to_the_refresh() {
    let _quiet = capture();
    let refresh: RefreshFn =
        Rc::new(|_, _| Box::pin(std::future::ready(Err(Error::new("Token refresh failed (503)").with_status(503)))));
    let mut extra = max();
    extra["refreshToken"] = json!("r-a");
    let am = manager_with_refresh(json!([oauth("a", extra)]), refresh);
    let (probe, _) = reads(|_| Err(limited()));
    prober_with(&am, probe, profiles(vec![rejected()]).0).probe_all(false).await;
    assert_eq!(am.account(0).unwrap().borrow().status, AccountStatus::Active);
}

// js: profile-recheck.test.js:197
#[tokio::test(flavor = "local")]
async fn a_rejected_token_is_not_sent_again_until_it_changes() {
    let _quiet = capture();
    let am = manager(json!([oauth("a", max())]));
    let (probe, seen) = reads(|_| Err(limited()));
    let prober = prober_with(&am, probe, profiles(vec![rejected()]).0);
    prober.probe_all(false).await;
    let since = || am.account(0).unwrap().borrow().error_reason.as_ref().unwrap().since;
    let first = since();
    prober.probe_all(false).await;
    assert_eq!((seen.borrow().len(), since()), (1, first));
    let new = crate::refresh_token_expiry::Tokens { refresh_token: None, ..fresh_tokens("t-new", "") };
    am.update_account_tokens(0, &new);
    prober.probe_all(false).await;
    assert_eq!(seen.borrow().len(), 2);
}

// js: profile-recheck.test.js:236
#[tokio::test(flavor = "local")]
async fn a_forced_probe_behind_a_running_cycle_runs_once_after_it() {
    let (_clock, am) = on_max();
    let gate = Gate::new();
    let usage_reads = Rc::new(Cell::new(0));
    let (count, held) = (usage_reads.clone(), gate.clone());
    let probe: ProbeFn = Rc::new(move |_, _, _| {
        count.set(count.get() + 1);
        let gate = (count.get() == 1).then(|| held.clone());
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.opened().await;
            }
            Ok(Usage { five_hour: window(0.1, 1000.0), ..Usage::default() })
        })
    });
    let (profile, seen) = profiles(vec![max()]);
    let prober = prober_with(&am, probe, profile);
    let first = prober.probe_all(false);
    assert_eq!((usage_reads.get(), &prober.get_status()["running"]), (1, &json!(true)));
    // A scheduled tick is skipped.
    prober.probe_all(false).await;
    let forced = [prober.probe_all(true), prober.probe_all(true)];
    assert!(forced.iter().all(|p| p.result().is_none()));
    gate.open();
    first.await;
    join_all(forced).await;
    assert_eq!((usage_reads.get(), seen.borrow().len()), (2, 2));
    assert_eq!(prober.get_status()["running"], false);
}

// js: profile-recheck.test.js:265
#[tokio::test(flavor = "local")]
async fn the_recheck_counts_from_the_start_of_the_cycle() {
    let (clock, am) = on_max();
    let clock = Rc::new(clock);
    let (slow, moved) = (Cell::new(true), clock.clone());
    let (probe, _) = reads(move |_| {
        if slow.replace(false) {
            moved.advance(30_000.0);
        }
        Ok(Usage { five_hour: window(0.1, 1000.0), ..Usage::default() })
    });
    let (profile, seen) = profiles(vec![max()]);
    let prober = prober_with(&am, probe, profile);
    prober.probe_all(false).await;
    clock.set(start_time() + PROFILE_RECHECK_MS);
    prober.probe_all(false).await;
    assert_eq!(seen.borrow().len(), 2);
}

// js: profile-recheck.test.js:280
#[tokio::test(flavor = "local")]
async fn a_failed_profile_read_shows_and_is_tried_again() {
    let (_clock, am) = on_max();
    let (profile, seen) = profiles(vec![json!({"error": "HTTP 503", "status": 503}), max()]);
    let prober = prober_with(&am, session_usage(), profile);
    prober.probe_all(false).await;
    let shown = || (rows(&prober)[0]["status"].clone(), rows(&prober)[0]["error"].clone());
    assert_eq!(shown(), (json!("ok"), json!("profile: HTTP 503")));
    prober.probe_all(false).await;
    assert_eq!((seen.borrow().len(), shown().1), (2, Value::Null));
    prober.probe_all(false).await;
    assert_eq!(seen.borrow().len(), 2);
}

// js: profile-recheck.test.js:298
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_profile_read_that_times_out_is_tried_again() {
    let (_clock, am) = on_max();
    let count = Rc::new(Cell::new(0));
    let reads = count.clone();
    let profile: ProfileFn = Rc::new(move |_, _| {
        reads.set(reads.get() + 1);
        if reads.get() == 1 { Box::pin(std::future::pending()) } else { Box::pin(std::future::ready(max())) }
    });
    let options = ProberOptions { timeout_ms: 1000.0, probe_fn: session_usage(), profile_fn: Some(profile), ..quiet() };
    let prober = Prober::new(am, options);
    let run = prober.probe_all(false);
    assert_eq!((count.get(), run.result().is_none()), (1, true));
    run.await;
    assert_eq!(rows(&prober)[0]["error"], "profile: timed out");
    prober.probe_all(false).await;
    assert_eq!(count.get(), 2);
}

// js: profile-recheck.test.js:318
#[tokio::test(flavor = "local")]
async fn an_answer_about_a_replaced_token_is_dropped() {
    let _quiet = capture();
    let (_clock, am) = on_max();
    let count = Rc::new(Cell::new(0));
    let (reads, accounts) = (count.clone(), am.clone());
    let profile: ProfileFn = Rc::new(move |_, _| {
        reads.set(reads.get() + 1);
        if reads.get() > 1 {
            return Box::pin(std::future::ready(max()));
        }
        let new = crate::refresh_token_expiry::Tokens { refresh_token: None, ..fresh_tokens("t-new", "") };
        accounts.update_account_tokens(0, &new);
        Box::pin(std::future::ready(rejected()))
    });
    let prober = prober_with(&am, session_usage(), profile);
    prober.probe_all(false).await;
    assert_eq!(am.account(0).unwrap().borrow().status, AccountStatus::Active);
    assert_eq!(rows(&prober)[0]["error"], Value::Null);
    prober.probe_all(false).await;
    assert_eq!(count.get(), 2);
}
