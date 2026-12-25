//! A refresh through the store's lock.

use super::*;

const A: &str = "teamrouter.anthropic.uuid-a.org-a";

fn soon() -> f64 {
    now_ms() + 2.0 * 60_000.0
}

/// `a` as another install stored it after renewing.
fn renewal_by(by: &str, what: &str, expires_at: f64) -> Value {
    blob_by(&claude_with("a", pair(what, expires_at)), by)
}

/// An install whose one account is stored, on its own store.
async fn stored(extra: Value) -> Install {
    let i = install(json!([claude_with("a", extra)]));
    i.pass().await;
    i
}

/// A store whose row of `a` was written by the office, holding the very tokens `a` starts with.
fn shared_row() -> Rc<Store> {
    let store = Store::new();
    store.put(A, &office_blob(&claude("a")));
    store
}

/// One which has renewed `a` while signed out, so that the row still holds the tokens it renewed from.
async fn renewed_signed_out(store: &Rc<Store>) -> Install {
    let i = unminted_on(store, json!([claude("a")]));
    i.sign_out();
    i.refresh(true).await;
    i.sign_in();
    // The next refresh is not a second answer to the same 401.
    i
}

/// Locks answer that another install holds them, however long.
fn never_unlocked(i: &Install) {
    i.intercept(|call| call.path.ends_with(":lock").then(|| Err(locked_error())));
}

/// The holder of `a`'s lock stores `renewal` once `due` says so, seen at the next read of the row.
fn holder_stores(i: &Install, renewal: Value, due: impl Fn(&Store, usize) -> bool + 'static) {
    let (store, sleeps, done) = (i.store.clone(), i.sleeps.clone(), Cell::new(false));
    i.intercept(move |call| {
        if call.method == "GET" && !call.envelope && !done.get() && due(&store, sleeps.borrow().len()) {
            done.set(true);
            store.write(A, &renewal);
            store.release(A);
        }
        None
    });
}

// js: credential-sync.test.js:1678
#[tokio::test(flavor = "local")]
async fn a_refresh_locks_renews_once_stores_and_releases() {
    let i = stored(json!({})).await;
    let before = i.store.call_count();
    i.refresh(true).await;
    assert_eq!((i.refreshed(), i.credential(0)), (vec!["rt-a-1".into()], "rt-a-1-renewed-at".into()));
    turns().await;
    // The listener that hears of the new tokens does not write them a second time.
    assert_eq!(i.store.paths_since(before), ["POST ID:lock", "PATCH ID", "POST ID:unlock"]);
    assert!(!i.store.is_locked(A));
    let blob = i.store.blob(A);
    assert_eq!(
        (&blob["accessToken"], &blob["refreshToken"]),
        (&json!("rt-a-1-renewed-at"), &json!("rt-a-1-renewed-rt"))
    );
}

// js: credential-sync.test.js:1696
// js: credential-sync.test.js:1711
#[tokio::test(flavor = "local")]
async fn a_row_another_install_renewed_is_taken_whatever_its_expiry() {
    for hours in [16.0, 7.0] {
        let i = stored(json!({})).await;
        i.store.write(A, &renewal_by("office", "a-office", T0 + hours * H));
        i.refresh(true).await;
        assert!(i.refreshed().is_empty());
        assert_eq!((i.credential(0).as_str(), i.refresh_token(0).as_str()), ("at-a-office", "rt-a-office"));
        assert!(!i.store.is_locked(A));
        i.said("already renewed on office; taking that token");
    }
}

// js: credential-sync.test.js:1727
#[tokio::test(flavor = "local")]
async fn this_installs_own_older_write_is_renewed_over() {
    let i = stored(json!({})).await;
    i.store.write(A, &renewal_by("this-box", "a-0", T0));
    i.refresh(true).await;
    assert_eq!((i.refreshed(), i.credential(0)), (vec!["rt-a-1".into()], "rt-a-1-renewed-at".into()));
    assert_eq!(i.store.blob(A)["accessToken"], "rt-a-1-renewed-at");
}

// js: credential-sync.test.js:1742
// js: credential-sync.test.js:1758
#[tokio::test(flavor = "local")]
async fn tokens_this_install_has_used_up_are_not_taken_back() {
    // The second time the lock is held by an install that stopped, and the row is read while waiting for it.
    for held in [false, true] {
        let store = shared_row();
        let i = renewed_signed_out(&store).await;
        if held {
            store.take_lock(A);
        }
        i.refresh(false).await;
        assert_eq!(i.refreshed(), ["rt-a-1", "rt-a-1-renewed-rt"]);
        assert_eq!(i.refresh_token(0), "rt-a-1-renewed-rt-renewed-rt");
        assert_eq!(store.blob(A)["refreshToken"], "rt-a-1-renewed-rt-renewed-rt");
    }
}

// js: credential-sync.test.js:1772
#[tokio::test(flavor = "local")]
async fn used_tokens_written_back_by_another_install_are_not_taken_either() {
    let store = shared_row();
    let unminted = |by| Setup { store: store.clone(), minted: false, by, ..Setup::default() };
    let laptop = install_with(json!([claude("a")]), unminted("this-box"));
    let office = install_with(json!([claude("a")]), unminted("office"));
    laptop.refresh(true).await;
    office.refresh(true).await; // takes the laptop's
    office.refresh(false).await; // renews it
    laptop.refresh(false).await; // takes the office's
    let taken = laptop.refresh_token(0);
    assert_eq!(taken, "rt-a-1-renewed-rt-renewed-rt");
    // A stale sign-in on the office, an import of an old file, brings the first token back.
    office.sync.store_sign_in(&claude("a")).await.unwrap();
    assert_eq!(store.blob(A)["refreshToken"], "rt-a-1");
    laptop.refresh(false).await;
    assert_eq!(laptop.refreshed(), ["rt-a-1".to_string(), taken.clone()]);
    assert_eq!(laptop.refresh_token(0), format!("{taken}-renewed-rt"));
    assert_eq!(store.blob(A)["refreshToken"], format!("{taken}-renewed-rt"));
}

// js: credential-sync.test.js:1796
#[tokio::test(flavor = "local")]
async fn a_renewal_that_fails_for_now_keeps_the_note_of_the_last_one() {
    let store = shared_row();
    let i = renewed_signed_out(&store).await;
    let (unavailable, clock) = (Cell::new(true), store.clone());
    i.provide(move |rt| {
        if unavailable.replace(false) {
            return Err(Error::new("Token refresh failed (503): unavailable").with_status(503));
        }
        Ok(renewed(rt, clock.now()))
    });
    i.refresh(false).await;
    i.refresh(false).await;
    assert_eq!(i.refreshed(), ["rt-a-1", "rt-a-1-renewed-rt", "rt-a-1-renewed-rt"]);
    assert_eq!(i.refresh_token(0), "rt-a-1-renewed-rt-renewed-rt");
    assert_eq!(store.blob(A)["refreshToken"], "rt-a-1-renewed-rt-renewed-rt");
}

// js: credential-sync.test.js:1822
// js: credential-sync.test.js:1871
// js: credential-sync.test.js:2306
#[tokio::test(flavor = "local")]
async fn a_dead_token_waits_for_what_the_lock_holder_stores() {
    // A forced refresh, one of an expired token, and a forced one while the clock calls the token good.
    for (extra, force, looks) in [
        (json!({}), true, 3),
        (json!({"expiresAt": now_ms() - 60_000.0}), false, 2),
        (json!({"expiresAt": soon()}), true, 1),
    ] {
        let i = stored(extra).await;
        i.store.take_lock(A);
        holder_stores(&i, renewal_by("mac", "a-mac", now_ms() + 8.0 * H), move |_, slept| slept >= looks);
        i.refresh(force).await;
        assert!(i.refreshed().is_empty());
        assert_eq!(i.credential(0), "at-a-mac");
        assert_eq!(*i.sleeps.borrow(), vec![5000.0; looks]);
        i.said("renewed on mac while this install waited");
    }
}

// js: credential-sync.test.js:1845
#[tokio::test(flavor = "local")]
async fn a_good_token_is_kept_while_another_install_renews() {
    let soon = soon();
    let i = stored(json!({"expiresAt": soon})).await;
    i.store.take_lock(A);
    i.refresh(false).await;
    assert!(i.refreshed().is_empty() && i.sleeps.borrow().is_empty() && i.persisted.borrow().is_empty());
    let held = i.account(0).with(|a| (a.credential.clone(), a.expires_at, a.last_refresh_at));
    assert_eq!(held, ("at-a-1".into(), Some(soon), None));
    i.said("another install is renewing its token; keeping the current one");
    // The holder stores its renewal, and the next request takes it.
    i.store.write(A, &renewal_by("office", "a-office", now_ms() + 8.0 * H));
    i.store.release(A);
    i.refresh(false).await;
    assert_eq!((i.credential(0).as_str(), i.refreshed().len()), ("at-a-office", 0));
}

// js: credential-sync.test.js:1891
#[tokio::test(flavor = "local")]
async fn a_holder_that_stores_nothing_loses_the_lock_after_30s() {
    let i = stored(json!({})).await;
    i.store.take_lock(A);
    i.refresh(true).await;
    assert_eq!(*i.sleeps.borrow(), [5000.0; 6]);
    assert_eq!((i.refreshed(), i.credential(0)), (vec!["rt-a-1".into()], "rt-a-1-renewed-at".into()));
    assert_eq!(i.store.blob(A)["accessToken"], "rt-a-1-renewed-at");
    i.said("stored no renewal in 30s; trying the lock again");
}

// js: credential-sync.test.js:1905
#[tokio::test(flavor = "local")]
async fn a_store_out_of_reach_renews_nothing() {
    let i = stored(json!({"expiresAt": soon()})).await;
    let down = i.outage();
    i.refresh(false).await;
    assert_eq!((i.refreshed().len(), i.credential(0).as_str()), (0, "at-a-1"));
    i.said("not renewing, the callback.net lock could not be taken (fetch failed); keeping the current token");
    // Rejected by upstream: still none, and the account is not in error for it.
    i.refresh(true).await;
    assert_eq!((i.refreshed().len(), i.status(0)), (0, AccountStatus::Active));
    assert_eq!(i.account(0).borrow().dead_refresh_token, None);
    down.set(false);
    i.refresh(true).await;
    assert_eq!(i.refreshed(), ["rt-a-1"]);
    assert_eq!(i.store.blob(A)["accessToken"], "rt-a-1-renewed-at");
}

// js: credential-sync.test.js:1930
// js: credential-sync.test.js:1939
// js: credential-sync.test.js:1950
#[tokio::test(flavor = "local")]
async fn without_the_lock_nothing_is_renewed() {
    // The first listing fails, before there is a row to lock.
    let i = install(json!([claude("a")]));
    i.outage();
    i.refresh(true).await;
    assert_eq!((i.refreshed().len(), i.status(0)), (0, AccountStatus::Active));

    let i = stored(json!({})).await;
    i.intercept(|call| {
        call.path.ends_with(":lock").then(|| Err(api_error(Some("error_login_required"), "Login required")))
    });
    i.refresh(true).await;
    assert!(i.refreshed().is_empty());

    // A holder that takes the lock again whenever it lapses.
    let i = stored(json!({})).await;
    never_unlocked(&i);
    i.refresh(true).await;
    assert_eq!((i.refreshed().len(), i.status(0)), (0, AccountStatus::Active));
    i.said("not renewing, the callback.net lock was not to be had in 3 rounds");
}

// js: credential-sync.test.js:1968
#[tokio::test(flavor = "local")]
async fn a_hold_on_a_refused_token_is_not_the_adopted_ones() {
    let i = stored(json!({"expiresAt": now_ms() - 60_000.0})).await;
    i.provide(|rt| {
        if rt == "rt-a-1" {
            let mut err = Error::new("Token refresh failed (403): <html>Access denied</html>").with_status(403);
            err.extra.insert("grantRefused".into(), json!(false));
            return Err(err);
        }
        Ok(renewed(rt, now_ms()))
    });
    i.refresh(false).await;
    assert_eq!((i.refreshed(), i.status(0)), (vec!["rt-a-1".into()], AccountStatus::Active));
    // Another install renewed; its access token is due for renewal in turn.
    i.store.write(A, &renewal_by("office", "a-office", now_ms() + 60_000.0));
    i.pass().await;
    assert_eq!(i.refresh_token(0), "rt-a-office");
    i.refresh(false).await;
    assert_eq!(i.refreshed(), ["rt-a-1", "rt-a-office"]);
    assert_eq!(i.credential(0), "rt-a-office-renewed-at");
    assert_eq!(i.store.blob(A)["refreshToken"], "rt-a-office-renewed-rt");
}

// js: credential-sync.test.js:1991
#[tokio::test(flavor = "local")]
async fn an_account_without_a_row_gets_one_to_lock() {
    let i = install(json!([claude("a")]));
    i.refresh(true).await;
    assert_eq!((i.refreshed(), i.sent.borrow()[0].1), (vec!["rt-a-1".into()], true));
    let expected = ["GET User/Credential", "POST User/Credential", "POST ID:lock", "PATCH ID", "POST ID:unlock"];
    assert_eq!(i.store.paths_since(0), expected);
    assert_eq!(i.store.blob(A)["accessToken"], "rt-a-1-renewed-at");
}

/// Two installs renew one account at once: `first` holds the lock with its grant out until `second` has to wait.
async fn race(first: &Install, second: &Install) {
    let gate = Gate::new();
    let (answer, clock) = (gate.clone(), first.store.clone());
    first.provider.set(Rc::new(move |_| {
        let (answer, clock) = (answer.clone(), clock.clone());
        Box::pin(async move {
            answer.opened().await;
            Ok(tokens("at-first", "rt-first", clock.now() + 8.0 * H))
        })
    }));
    let renewing = first.am.ensure_token_fresh(0, true).shared();
    turns().await;
    assert!(first.store.is_locked(A));
    // The second one's first wait is where the grant of the first returns and is stored.
    let (store, done) = (first.store.clone(), renewing.clone());
    second.sleep.set(Rc::new(move |ms| {
        store.tick(ms);
        gate.open();
        Box::pin(done.clone())
    }));
    second.refresh(true).await;
    renewing.await;
    assert_eq!((first.refreshed(), second.refreshed()), (vec!["rt-a-1".into()], vec![]));
    assert_eq!((second.credential(0).as_str(), second.refresh_token(0).as_str()), ("at-first", "rt-first"));
    assert_eq!(first.store.rows.borrow().len(), 1);
    assert_eq!(first.store.blob(A)["accessToken"], "at-first");
}

// js: credential-sync.test.js:2002
// js: credential-sync.test.js:2512
// js: credential-sync.test.js:2650
#[tokio::test(flavor = "local")]
async fn of_two_installs_that_renew_at_once_one_does_and_the_other_takes_it() {
    // Neither has run a pass: the row is made by the first, with its token or, not renewed there, without.
    for minted in [true, false] {
        let store = Store::new();
        let one = || install_with(json!([claude("a")]), Setup { store: store.clone(), minted, ..Setup::default() });
        race(&one(), &one()).await;
    }
    let store = Store::new();
    let (first, second) = (install_on(&store, json!([claude("a")])), install_on(&store, json!([claude("a")])));
    first.pass().await;
    second.pass().await;
    race(&first, &second).await;
}

// js: credential-sync.test.js:2023
#[tokio::test(flavor = "local")]
async fn a_create_that_loses_a_race_with_a_plain_error_finds_the_row() {
    let i = install(json!([claude("a")]));
    let store = i.store.clone();
    i.intercept(move |call| {
        (call.method == "POST" && call.path == "User/Credential").then(|| {
            store.put(A, &renewal_by("office", "a-office", T0 + 16.0 * H));
            Err(api_error(None, "There was a database error while processing your request"))
        })
    });
    i.refresh(true).await;
    assert_eq!((i.refreshed().len(), i.credential(0).as_str()), (0, "at-a-office"));
}

// js: credential-sync.test.js:2041
#[tokio::test(flavor = "local")]
async fn a_grant_gets_what_is_left_of_the_lease_and_a_lapsed_one_is_not_released() {
    let i = stored(json!({})).await;
    i.refresh(true).await;
    // 30 s, less 2 for the clocks and 8 to store the answer.
    assert_eq!(i.sent.borrow()[0].0, Some(20_000.0));

    // A grant that overruns anyway: the lease has lapsed, and another install has the lock.
    i.account(0).update(|a| a.last_refresh_at = None);
    let store = i.store.clone();
    i.provide(move |rt| {
        store.tick(31_000.0);
        store.take_lock(A);
        Ok(renewed(rt, store.now()))
    });
    let before = i.store.call_count();
    i.refresh(true).await;
    assert_eq!(i.refreshed().len(), 2);
    assert!(i.store.is_locked(A));
    assert!(!i.store.paths_since(before).iter().any(|c| c.ends_with(":unlock")));
}

// js: credential-sync.test.js:2065
#[tokio::test(flavor = "local")]
async fn a_lock_call_that_eats_the_lease_is_made_again() {
    let i = stored(json!({})).await;
    let (slow, store) = (Cell::new(true), i.store.clone());
    i.api.set(Rc::new(move |call| {
        let locks = call.path.ends_with(":lock");
        let answer = store.call(call);
        if locks && slow.replace(false) {
            store.tick(20_000.0);
        }
        later(answer)
    }));
    i.refresh(true).await;
    assert_eq!((i.refreshed().len(), i.store.count("POST ID:lock")), (1, 2));
}

// js: credential-sync.test.js:2080
#[tokio::test(flavor = "local")]
async fn a_removed_account_is_renewed_under_the_lock() {
    let store = Store::new();
    let (home, office) = (install_on(&store, json!([claude("a")])), install_on(&store, json!([claude("a")])));
    home.pass().await;
    office.pass().await;
    home.am.remove_account(0);
    home.settled().await;
    let before = store.call_count();
    office.refresh(true).await;
    assert_eq!((office.refreshed(), office.sent.borrow()[0].1), (vec!["rt-a-1".into()], true));
    assert!(!store.is_locked(A));
    let calls = store.paths_since(before);
    assert!(calls.contains(&"POST ID:lock".into()) && calls.contains(&"POST ID:unlock".into()), "{calls:?}");
}

// js: credential-sync.test.js:2116
#[tokio::test(flavor = "local")]
async fn a_late_renewal_whose_second_read_fails_is_stored() {
    let i = stored(json!({})).await;
    let fail = Rc::new(Cell::new(false));
    let (store, late) = (i.store.clone(), fail.clone());
    i.provide(move |rt| {
        store.tick(31_000.0);
        late.set(true);
        Ok(renewed(rt, store.now()))
    });
    let failing = fail.clone();
    i.intercept(move |call| {
        (call.method == "GET" && !call.envelope && failing.replace(false)).then(|| Err(Error::new("fetch failed")))
    });
    i.refresh(true).await;
    assert!(!fail.get());
    assert_eq!(i.store.blob(A)["accessToken"], "rt-a-1-renewed-at");
    assert_eq!(i.persisted.borrow()[0].1.access_token.as_deref(), Some("rt-a-1-renewed-at"));
}

// js: credential-sync.test.js:2139
#[tokio::test(flavor = "local")]
async fn a_row_gone_before_its_lock_is_made_again() {
    let i = stored(json!({})).await;
    i.store.rows.borrow_mut().clear();
    i.refresh(true).await;
    assert_eq!((i.refreshed(), i.sent.borrow()[0].1), (vec!["rt-a-1".into()], true));
    assert_eq!(i.store.blob(A)["accessToken"], "rt-a-1-renewed-at");
}

// ── What a write keeps of the row ────────────────────────────

// js: credential-sync.test.js:2150
#[tokio::test(flavor = "local")]
async fn an_account_without_an_identity_locks_the_row_that_holds_its_token() {
    let nameless = json!({"accountUuid": null, "orgUuid": null});
    let i = install_on(&shared_row(), json!([claude_with("a", nameless.clone())]));
    i.refresh(true).await;
    assert_eq!((i.refreshed(), i.sent.borrow()[0].1), (vec!["rt-a-1".into()], true));
    // One whose token is nowhere in the store has nothing to race.
    let lone = install_on(&i.store, json!([claude_with("n", nameless)]));
    lone.refresh(true).await;
    assert_eq!(lone.refreshed(), ["rt-n-1"]);
}

/// A provider call for `refresh_outside_proxy`; the budgets it was called with.
fn grant(answer: Tokens) -> (crate::account_manager::Refresh, Shared<Vec<Option<f64>>>) {
    let calls: Shared<Vec<Option<f64>>> = Rc::default();
    let seen = calls.clone();
    let refresh = Rc::new(move |budget| {
        seen.borrow_mut().push(budget);
        later(Ok(answer.clone()))
    });
    (refresh, calls)
}

/// `teamrouter import` of an expired token renews it before it has read the profile.
fn imported() -> Value {
    json!({"name": "imported account", "type": "oauth", "accessToken": "at-a-1", "refreshToken": "rt-a-1", "expiresAt": T0 - H})
}

// js: credential-sync.test.js:2168
#[tokio::test(flavor = "local")]
async fn a_renewal_without_an_identity_keeps_the_rows() {
    let store = Store::new();
    let a = claude_with("a", json!({"hasClaudeMax": true, "rateLimitTier": "tier-a", "expiresAt": T0 - H}));
    store.put(A, &office_blob(&a));
    let (refresh, _) = grant(tokens("at-a-2", "rt-a-2", T0 + 8.0 * H));
    let (options, ..) = cli_options(&store, "laptop");
    let renewed = refresh_outside_proxy(&imported(), refresh, true, options).await.unwrap().unwrap();
    assert_eq!(renewed.refresh_token.as_deref(), Some("rt-a-2"));
    let blob = store.blob(A);
    assert_eq!((&blob["refreshToken"], &blob["name"]), (&json!("rt-a-2"), &json!("a")));
    for field in ["accountUuid", "orgUuid", "orgName", "hasClaudeMax", "rateLimitTier"] {
        assert_eq!(blob[field], a[field], "{field}");
    }
    // Another install adds the account whole.
    let other = install_on(&store, json!([]));
    other.pass().await;
    let admitted = other.admitted.borrow();
    assert_eq!((admitted.len(), &admitted[0]["name"], is_syncable(&admitted[0])), (1, &json!("a"), true));
}

// js: credential-sync.test.js:2190
#[tokio::test(flavor = "local")]
async fn what_an_account_says_decides_and_the_rest_comes_from_the_row() {
    let store = Store::new();
    store.put(A, &office_blob(&claude_with("a", json!({"hasClaudeMax": true, "rateLimitTier": "tier-a"}))));
    let i = install_on(&store, json!([claude_with("a", json!({"orgName": null, "hasClaudeMax": false}))]));
    i.refresh(true).await;
    let blob = store.blob(A);
    assert_eq!(blob["refreshToken"], "rt-a-1-renewed-rt");
    assert_eq!((&blob["orgName"], &blob["rateLimitTier"]), (&json!("Org a"), &json!("tier-a")));
    assert_eq!(blob["hasClaudeMax"], false);
}

// js: credential-sync.test.js:2203
// js: credential-sync.test.js:2217
#[tokio::test(flavor = "local")]
async fn a_row_of_another_identity_gives_nothing() {
    // The row names a, yet holds the refresh token of b.
    let store = Store::new();
    let a = claude_with("a", json!({"hasClaudeMax": true, "rateLimitTier": "tier-a"}));
    store.put(A, &office_blob(&with(a, pair("b-1", T0 + 8.0 * H))));
    let i = install_on(&store, json!([claude("b")]));
    i.refresh(true).await;
    assert_eq!(i.refreshed(), ["rt-b-1"]);
    let blob = store.blob(A);
    assert_eq!(
        (&blob["accountUuid"], blob.get("hasClaudeMax"), blob.get("rateLimitTier")),
        (&json!("uuid-b"), None, None)
    );

    // The same for Codex: its own row keeps the fields it lacks, and is named after it.
    let store = Store::new();
    let c = codex_with("c", json!({"rateLimitTier": "tier-c"}));
    let key = key_of(&c);
    store.put(&key, &office_blob(&with(c.clone(), json!({"name": "c at the office"}))));
    install_on(&store, json!([codex_with("c", json!({}))])).refresh(true).await;
    let blob = store.blob(&key);
    assert_eq!(blob["refreshToken"], "rt-c-1-renewed-rt");
    assert_eq!((&blob["rateLimitTier"], &blob["name"]), (&json!("tier-c"), &json!("c")));
    let c2 = with(with(c, json!({"accountId": "acct-c2", "name": "c2"})), pair("d-1", T0 + 8.0 * H));
    let key = key_of(&c2);
    store.put(&key, &office_blob(&c2));
    install_on(&store, json!([codex_with("d", json!({}))])).refresh(true).await;
    let blob = store.blob(&key);
    assert_eq!((&blob["refreshToken"], &blob["accountId"]), (&json!("rt-d-1-renewed-rt"), &json!("acct-d")));
    assert_eq!(blob.get("rateLimitTier"), None);
}

/// A store whose row of `a` says more than the account below does, and holds these tokens.
fn row_with_more(held: Value) -> (Rc<Store>, Value) {
    let store = Store::new();
    store.put(A, &office_blob(&claude_with("a", with(held, json!({"rateLimitTier": "tier-a"})))));
    (store, json!([claude_with("a", json!({"orgName": null}))]))
}

fn assert_kept(store: &Store, refresh_token: &str) {
    let blob = store.blob(A);
    assert_eq!((&blob["orgName"], &blob["rateLimitTier"]), (&json!("Org a"), &json!("tier-a")));
    assert_eq!(blob["refreshToken"], refresh_token);
}

// js: credential-sync.test.js:2247
// js: credential-sync.test.js:2255
// js: credential-sync.test.js:2265
#[tokio::test(flavor = "local")]
async fn every_write_but_a_sign_in_keeps_the_rows_fields() {
    let (store, entries) = row_with_more(pair("a-0", T0 + H));
    assert_eq!(install_on(&store, entries).pass().await.pushed, 1);
    assert_kept(&store, "rt-a-1");

    let (store, entries) = row_with_more(json!({}));
    let i = unminted_on(&store, entries);
    i.pass().await;
    i.account(0).update(|a| a.minted = true);
    i.sync.on_local_tokens(0, &tokens("at-a-2", "rt-a-2", T0 + 9.0 * H)).await;
    assert_kept(&store, "rt-a-2");

    let (store, entries) = row_with_more(json!({}));
    let i = install_on(&store, entries);
    i.account(0).update(|a| {
        a.status = AccountStatus::Error;
        a.dead_refresh_token = Some("rt-a-1".into());
    });
    assert_eq!(i.pass().await.emptied, 1);
    assert_kept(&store, "");
}

// js: credential-sync.test.js:2277
#[tokio::test(flavor = "local")]
async fn a_renewal_is_stored_over_a_row_that_no_longer_reads() {
    let store = shared_row();
    let (refresh, _) = grant(tokens("at-a-2", "rt-a-2", T0 + 8.0 * H));
    let (mut options, ..) = cli_options(&store, "laptop");
    // Rewritten by another version between the read and the lock.
    let inner = store.clone();
    options.api = Rc::new(move |call| {
        if call.path.ends_with(":lock") {
            inner.write(A, &json!({"v": 2, "by": "newer"}));
        }
        later(inner.call(call))
    });
    let renewed = refresh_outside_proxy(&imported(), refresh, true, options).await.unwrap().unwrap();
    assert_eq!(renewed.refresh_token.as_deref(), Some("rt-a-2"));
    assert_eq!(store.blob(A)["refreshToken"], "rt-a-2");
}

// js: credential-sync.test.js:2294
#[tokio::test(flavor = "local")]
async fn a_sign_in_is_stored_as_its_entry_stands() {
    let store = Store::new();
    store.put(
        A,
        &office_blob(&claude_with("a", json!({"seatTier": "team-premium", "organizationType": "claude_team"}))),
    );
    let i = install_on(&store, json!([]));
    let mut entry = claude_with("a", pair("a-login", T0 + 8.0 * H));
    entry["seatTier"] = Value::Null;
    entry["organizationType"] = Value::Null;
    assert!(i.sync.store_sign_in(&entry).await.unwrap());
    let blob = store.blob(A);
    assert_eq!(blob["refreshToken"], "rt-a-login");
    assert_eq!((blob.get("seatTier"), blob.get("organizationType")), (None, None));
}

// js: credential-sync.test.js:2324
#[tokio::test(flavor = "local")]
async fn a_cli_renewal_goes_through_the_same_lock() {
    let i = stored(json!({})).await;
    let store = i.store.clone();
    let (refresh, calls) = grant(tokens("at-cli", "rt-cli", store.now() + 8.0 * H));
    let expiring = |at: f64| claude_with("a", json!({"expiresAt": at}));
    let options = || cli_options(&store, "cli").0;

    // Held: a token still good is kept, and an expired one is given up on after its rounds.
    store.take_lock(A);
    assert_eq!(refresh_outside_proxy(&expiring(soon()), refresh.clone(), false, options()).await.unwrap(), None);
    let mut held = options();
    let inner = store.clone();
    held.api =
        Rc::new(move |call| later(if call.path.ends_with(":lock") { Err(locked_error()) } else { inner.call(call) }));
    let refused = refresh_outside_proxy(&expiring(now_ms() - 1000.0), refresh.clone(), false, held).await.unwrap_err();
    assert_eq!(refused.code(), Some("CALLBACK_LOCK_UNAVAILABLE"));
    assert!(calls.borrow().is_empty());

    // Free: renewed under it, stored, released.
    store.release(A);
    let renewed = refresh_outside_proxy(&expiring(now_ms() - 1000.0), refresh.clone(), true, options()).await.unwrap();
    assert_eq!(renewed.unwrap().access_token.as_deref(), Some("at-cli"));
    assert_eq!((calls.borrow().len(), &store.blob(A)["accessToken"]), (1, &json!("at-cli")));
    assert!(!store.is_locked(A));

    // Signed out: a plain refresh, without the store.
    let before = store.call_count();
    let mut signed_out = options();
    signed_out.is_signed_in = Rc::new(|| later(Ok(false)));
    refresh_outside_proxy(&claude("a"), refresh, false, signed_out).await.unwrap();
    assert_eq!((calls.borrow().len(), store.call_count()), (2, before));
}

// js: refresh-token-expiry.test.js:311
#[tokio::test(flavor = "local")]
async fn a_renewal_outside_the_proxy_keeps_the_earlier_date() {
    let at = now_ms();
    let entry = json!({"name": "a", "type": "oauth", "accessToken": "at-1", "refreshToken": "rt-1", "expiresAt": at - 1000.0, "refreshTokenExpiresAt": at + 6.0 * DAY});
    let answer = Tokens { refresh_token_expires_at: Some(at + 30.0 * DAY), ..tokens("at-2", "rt-2", at + 8.0 * H) };
    let (refresh, _) = grant(answer);
    let (mut options, ..) = cli_options(&Store::new(), "cli");
    options.is_signed_in = Rc::new(|| later(Ok(false)));
    let renewed = refresh_outside_proxy(&entry, refresh, false, options).await.unwrap().unwrap();
    assert_eq!(renewed.refresh_token_expires_at, Some(at + 6.0 * DAY));
}

#[tokio::test(flavor = "local")]
async fn a_caller_that_goes_away_takes_neither_the_grant_nor_the_write_with_it() {
    let store = shared_row();
    let (refresh, calls) = grant(tokens("at-a-2", "rt-a-2", T0 + 8.0 * H));
    let (options, ..) = cli_options(&store, "laptop");
    drop(refresh_outside_proxy(&imported(), refresh, true, options));
    turns().await;
    assert_eq!((calls.borrow().len(), &store.blob(A)["refreshToken"]), (1, &json!("rt-a-2")));
    assert!(!store.is_locked(A));
}
