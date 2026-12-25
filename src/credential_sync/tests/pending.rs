//! A removal the store does not take at once.

use super::*;

const B: &str = "teamrouter.anthropic.uuid-b.org-b";
const RETRIES: [f64; 4] = [60_000.0, 300_000.0, 900_000.0, 1_800_000.0];
const LAPSED: &str = "the removal of \"b\" was not recorded for your other installs (callback.net did not take it within an hour); the account comes back here from its row, if the store holds one, at the next pass: remove it again then";

fn both() -> Value {
    json!([claude("a"), claude("b")])
}

fn sign_in_b(store: &Store) -> Value {
    claude_with("b", pair("b-new", store.now() + 8.0 * H))
}

/// Home, after a pass that stored both its accounts.
async fn home_on(store: &Rc<Store>) -> Install {
    let home = install_on(store, both());
    home.pass().await;
    home
}

// js: credential-sync.test.js:548
#[tokio::test(flavor = "local")]
async fn the_next_pass_records_a_removal_the_store_could_not_take() {
    let store = Store::new();
    let office = home_on(&store).await;
    let home = home_on(&store).await;
    let down = home.outage();
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [false]);
    home.said("could not record the removal of \"b\" yet; it is tried again later");
    assert_eq!(*home.sleeps.borrow(), RETRIES);
    assert!(!store.tombstoned(B));
    down.set(false);
    assert_eq!((home.pass().await.added, home.names()), (0, vec!["a".into()]));
    assert!(store.tombstoned(B));
    assert_eq!(home.pending(), 0);
    home.said("\"b\": its removal here is now recorded on callback.net");
    assert_eq!(office.pass().await.evicted, 1);
}

// js: credential-sync.test.js:573
#[tokio::test(flavor = "local")]
async fn a_sign_in_replaces_a_removal_still_pending() {
    let store = Store::new();
    let home = home_on(&store).await;
    let down = home.outage();
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [false]);
    down.set(false);
    store.tick(H);
    assert!(home.sync.store_sign_in(&sign_in_b(&store)).await.unwrap());
    assert_eq!(home.pending(), 0);
    home.pass().await;
    assert_eq!(store.blob(B)["accessToken"], "at-b-new");
}

/// Home removes b while another install holds b's lock: the removal waits until `gate` opens.
async fn waiting_on_lock() -> (Rc<Store>, Install, Gate) {
    let store = Store::new();
    let home = home_on(&store).await;
    store.take_lock(B);
    let gate = Gate::new();
    let waiting = home.hold_sleep(&gate);
    home.am.remove_account(1);
    until("the removal waits for the lock", || waiting.get()).await;
    (store, home, gate)
}

fn release(store: &Store, gate: &Gate) {
    store.release(B);
    gate.open();
}

// js: credential-sync.test.js:628
#[tokio::test(flavor = "local")]
async fn a_pass_during_the_wait_does_not_add_the_account_back() {
    let (store, home, gate) = waiting_on_lock().await;
    // The pass tries once, and does not wait on the held lock.
    let waits = home.sleeps.borrow().len();
    assert_eq!((home.pass().await.added, home.names()), (0, vec!["a".into()]));
    assert_eq!((home.sleeps.borrow().len(), home.pending()), (waits, 1));
    release(&store, &gate);
    assert_eq!(home.settled().await, [true]);
    assert!(store.tombstoned(B));
}

// js: credential-sync.test.js:648
#[tokio::test(flavor = "local")]
async fn a_sign_in_during_the_wait_ends_it() {
    let (store, home, gate) = waiting_on_lock().await;
    assert!(home.sync.store_sign_in(&sign_in_b(&store)).await.unwrap());
    let after = store.call_count();
    release(&store, &gate);
    assert_eq!(home.settled().await, [false]);
    assert_eq!(store.blob(B)["accessToken"], "at-b-new");
    assert!(!store.paths_since(after).iter().any(|c| c.ends_with(":lock")));
    assert_eq!(home.logged("could not record the removal"), 0);
}

// js: credential-sync.test.js:661
// js: credential-sync.test.js:874
#[tokio::test(flavor = "local")]
async fn the_account_back_here_during_the_wait_ends_it() {
    // From the config, say; the second time from an entry whose key names the organization by its name.
    for back in [claude("b"), claude_with("b", json!({"orgUuid": null}))] {
        let (store, home, gate) = waiting_on_lock().await;
        home.am.add_account(&back);
        release(&store, &gate);
        assert_eq!(home.settled().await, [false]);
        assert!(!store.tombstoned(B));
        assert_eq!(home.pending(), 0);
    }
}

// js: credential-sync.test.js:670
#[tokio::test(flavor = "local")]
async fn a_pending_removal_matches_its_row_by_identity() {
    let store = Store::new();
    // Written by an install whose entry has no organization id: the key has its name.
    let bare = claude_with("b", json!({"orgUuid": null}));
    let key = key_of(&bare);
    assert_ne!(key, B);
    store.put(&key, &office_blob(&bare));
    let home = home_on(&store).await;
    let down = home.outage();
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [false]);
    down.set(false);
    assert_eq!(home.pass().await.added, 0);
    assert!(store.tombstoned(&key));
}

// js: credential-sync.test.js:687
#[tokio::test(flavor = "local")]
async fn a_sign_in_under_another_key_replaces_the_removal_too() {
    let store = Store::new();
    let home = home_on(&store).await;
    let down = home.outage();
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [false]);
    down.set(false);
    let entry = with(sign_in_b(&store), json!({"orgUuid": null}));
    assert_ne!(key_of(&entry), B);
    assert!(home.sync.store_sign_in(&entry).await.unwrap());
    assert_eq!(home.pending(), 0);
    home.pass().await;
    assert_eq!(store.blob(B)["accessToken"], "at-b-new");
}

// js: credential-sync.test.js:707
#[tokio::test(flavor = "local")]
async fn a_removal_without_a_row_settles_at_once() {
    let store = Store::new();
    let home = unminted_on(&store, both());
    home.pass().await;
    home.am.remove_account(1);
    assert_eq!((home.settled().await, home.pending()), (vec![false], 0));
    assert!(home.sleeps.borrow().is_empty());
    // A sign-in elsewhere later is added, not removed.
    let office = install_on(&store, json!([]));
    assert!(office.sync.store_sign_in(&sign_in_b(&store)).await.unwrap());
    assert_eq!(home.pass().await.added, 1);
    assert!(!store.tombstoned(B));
}

// js: credential-sync.test.js:723
#[tokio::test(flavor = "local")]
async fn a_row_gone_since_it_was_read_settles_the_removal() {
    let store = Store::new();
    let home = home_on(&store).await;
    store.rows.borrow_mut().retain(|r| r.key != B);
    home.am.remove_account(1);
    assert_eq!((home.settled().await, home.pending()), (vec![false], 0));
    assert!(!store.has(B));
}

// js: credential-sync.test.js:735
#[tokio::test(flavor = "local")]
async fn a_second_removal_made_while_the_first_takes_the_lock_writes() {
    let store = Store::new();
    let home = home_on(&store).await;
    let (first, am, inner) = (Cell::new(true), home.am.clone(), store.clone());
    home.api.set(Rc::new(move |call| {
        let locks = call.path.ends_with(":lock");
        let answer = inner.call(call);
        if locks && first.replace(false) {
            // While the first removal's lock call is out: back, then removed again.
            am.add_account(&claude("b"));
            am.remove_account(1);
        }
        later(answer)
    }));
    home.am.remove_account(1);
    home.settled().await;
    assert_eq!(home.settled().await, [false, true]);
    assert!(store.tombstoned(B));
    assert_eq!(home.pending(), 0);
}

// js: credential-sync.test.js:759
#[tokio::test(flavor = "local")]
async fn a_lock_held_for_a_whole_lease_is_waited_out() {
    let store = Store::new();
    let home = home_on(&store).await;
    store.take_lock(B);
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [true]);
    assert_eq!(*home.sleeps.borrow(), [5000.0; 6]);
    assert!(store.tombstoned(B));
}

// js: credential-sync.test.js:771
#[tokio::test(flavor = "local")]
async fn a_lock_held_throughout_leaves_the_removal_pending() {
    let store = Store::new();
    let home = home_on(&store).await;
    let attempts = Rc::new(Cell::new(0));
    let count = attempts.clone();
    home.intercept(move |call| {
        call.path.ends_with(":lock").then(|| {
            count.set(count.get() + 1);
            Err(locked_error())
        })
    });
    let removed_at = store.now();
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [false]);
    // Eight attempts over 35 s, at first and after each of the four pauses, all within the hour.
    assert_eq!(attempts.get(), 5 * 8);
    assert!(store.now() - removed_at < H);
    home.said("could not record the removal of \"b\" yet: its lock is held; it is tried again later");
    assert_eq!(home.pending(), 1);
    assert!(!store.tombstoned(B));
}

// js: credential-sync.test.js:836
// js: credential-sync.test.js:850
#[tokio::test(flavor = "local")]
async fn a_timed_retry_lands_once_the_store_is_back() {
    for (back_after, pauses) in [(60_000.0, 1), (30.0 * 60_000.0, 4)] {
        let store = Store::new();
        let office = home_on(&store).await;
        let home = home_on(&store).await;
        let down = home.outage();
        let (removed_at, clock) = (store.now(), store.clone());
        home.on_sleep(move |_| {
            if clock.now() - removed_at >= back_after {
                down.set(false);
            }
        });
        home.am.remove_account(1);
        assert_eq!(home.settled().await, [true]);
        assert_eq!(*home.sleeps.borrow(), RETRIES[..pauses]);
        assert!(store.tombstoned(B));
        assert_eq!((home.pending(), office.pass().await.evicted), (0, 1));
    }
}

/// How the other installs find a long-lived login that is removed and made again here: with the lock free, or while the
/// removal waits for a lock, at its first look (5 s) or in its first timed pause (60 s).
async fn long_lived_relogin(held_until: Option<f64>) {
    let store = Store::new();
    let key = key_of(&claude("a"));
    let year = |access: &str, days: f64| {
        claude_with(
            "a",
            json!({"accessToken": access, "refreshToken": null, "longLived": true, "expiresAt": T0 + days * DAY}),
        )
    };
    let office = install_on(&store, json!([claude("a")]));
    office.pass().await;
    let home = install_on(&store, json!([year("at-a-year", 300.0)]));
    home.pass().await;
    let held = Rc::new(Cell::new(held_until.is_some()));
    let is_held = held.clone();
    home.intercept(move |call| (is_held.get() && call.path.ends_with(":lock")).then(|| Err(locked_error())));
    // Its own sync is asked to store the sign-in, and stores nothing; then the reload adds the entry here.
    let relogin = {
        let (am, held, entry) = (home.am.clone(), held.clone(), year("at-a-year-2", 365.0));
        let (cli, ..) = cli_on(&store, "cli");
        move || {
            assert_eq!(cli.store_sign_in(&entry).result(), Some(&Ok(false)));
            am.add_account(&entry);
            held.set(false);
        }
    };
    let relogin = Rc::new(relogin);
    let on_pause = relogin.clone();
    home.on_sleep(move |ms| {
        if held.get() && held_until == Some(ms) {
            on_pause();
        }
    });
    home.am.remove_account(0);
    assert_eq!(home.settled().await, [true]);
    if held_until.is_none() {
        relogin();
    }
    home.sync.sync("reload").await.unwrap();
    assert!(store.tombstoned(&key));
    assert_eq!(office.pass().await.evicted, 1);
    assert_eq!((home.names(), home.account(0).borrow().long_lived), (vec!["a".into()], true));
}

// js: credential-sync.test.js:943
// js: credential-sync.test.js:947
// js: credential-sync.test.js:951
#[tokio::test(flavor = "local")]
async fn a_long_lived_relogin_brings_the_account_back_here_only() {
    for held_until in [None, Some(5_000.0), Some(60_000.0)] {
        long_lived_relogin(held_until).await;
    }
}

// js: credential-sync.test.js:955
#[tokio::test(flavor = "local")]
async fn a_removal_settled_during_its_pause_does_nothing_more() {
    let store = Store::new();
    let home = home_on(&store).await;
    let down = home.outage();
    let checks = Rc::new(Cell::new(0));
    let asked = checks.clone();
    home.is_signed_in.set(Rc::new(move || {
        asked.set(asked.get() + 1);
        later(Ok(true))
    }));
    // During the first pause the store comes back and a pass writes the tombstone.
    let after = Rc::new(Cell::new(0));
    let (sync, clock, seen, zeroed) = (home.sync.clone(), store.clone(), after.clone(), checks.clone());
    home.sleep.set(Rc::new(move |ms| {
        assert_eq!(ms, 60_000.0);
        down.set(false);
        let (pass, clock, seen, zeroed) = (sync.sync("manual"), clock.clone(), seen.clone(), zeroed.clone());
        Box::pin(async move {
            pass.await.unwrap();
            seen.set(clock.call_count());
            zeroed.set(0);
            clock.tick(ms);
        })
    }));
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [false]);
    assert!(store.tombstoned(B) && after.get() > 0);
    assert!(store.paths_since(after.get()).is_empty());
    assert_eq!(checks.get(), 0);
}

// js: credential-sync.test.js:1496
#[tokio::test(flavor = "local")]
async fn a_removal_older_than_an_hour_does_not_undo_a_sign_in_made_since() {
    let store = Store::new();
    let office = home_on(&store).await;
    let home = home_on(&store).await;
    let down = home.outage();
    let removed_at = store.now();
    home.am.remove_account(1);
    assert_eq!((home.settled().await, home.pending()), (vec![false], 1));
    // Past the hour by the least the clock can tell; the number is the test's own, so that the bound is pinned.
    store.clock.set(removed_at + H + 1.0);
    assert!(office.sync.store_sign_in(&sign_in_b(&store)).await.unwrap());
    down.set(false);
    assert_eq!((home.pass().await.added, home.pending()), (1, 0));
    assert_eq!(home.logged(LAPSED), 1);
    assert_eq!(store.blob(B)["accessToken"], "at-b-new");
    assert_eq!(home.credential(1), "at-b-new");
    assert_eq!((office.pass().await.evicted, office.names()), (0, vec!["a".into(), "b".into()]));
    assert_eq!(home.pass().await.added, 0);
    assert!(!store.tombstoned(B));
}

// js: credential-sync.test.js:1531
#[tokio::test(flavor = "local")]
async fn an_account_that_comes_back_has_no_settings_of_its_own() {
    let store = Store::new();
    let set = json!({"priority": 7, "disabled": true, "routing": "socks5://127.0.0.1:1080"});
    let home = install_on(&store, json!([claude("a"), claude_with("b", set)]));
    home.pass().await;
    assert!(home.account(1).borrow().routing.is_some());
    let down = home.outage();
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [false]);
    store.tick(2.0 * H);
    down.set(false);
    assert_eq!(home.pass().await.added, 1);
    let b = home.account(1);
    let b = b.borrow();
    assert_eq!((b.name.as_str(), b.disabled, b.priority, b.status), ("b", false, 0.0, AccountStatus::Active));
    assert!(b.routing.is_none());
}

// js: credential-sync.test.js:1548
#[tokio::test(flavor = "local")]
async fn a_removal_of_exactly_an_hour_is_still_written() {
    let store = Store::new();
    let office = home_on(&store).await;
    let home = home_on(&store).await;
    let down = home.outage();
    let removed_at = store.now();
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [false]);
    store.clock.set(removed_at + H);
    down.set(false);
    assert_eq!((home.pass().await.added, home.pending()), (0, 0));
    assert!(store.tombstoned(B));
    assert_eq!(home.logged("was not recorded for your other installs"), 0);
    assert_eq!(office.pass().await.evicted, 1);
}

// js: credential-sync.test.js:1569
#[tokio::test(flavor = "local")]
async fn a_retry_after_the_hour_makes_no_call() {
    let store = Store::new();
    let home = home_on(&store).await;
    let down = home.outage();
    let after = Rc::new(Cell::new(None));
    let (seen, clock) = (after.clone(), store.clone());
    // The pause runs long (the machine slept, say), and the store is back when it ends.
    home.on_sleep(move |ms| {
        if ms == 15.0 * 60_000.0 {
            clock.tick(REMOVAL_PENDING_MAX_MS);
            down.set(false);
            seen.set(Some(clock.call_count()));
        }
    });
    home.am.remove_account(1);
    assert_eq!((home.settled().await, home.pending()), (vec![false], 0));
    assert!(store.paths_since(after.get().unwrap()).is_empty());
    assert!(!store.tombstoned(B));
    assert_eq!(home.logged(LAPSED), 1);
    assert_eq!(home.pass().await.added, 1);
}

// js: credential-sync.test.js:1592
#[tokio::test(flavor = "local")]
async fn a_removal_that_passes_the_hour_on_the_lock_writes_nothing_and_releases_it() {
    let (store, home, gate) = waiting_on_lock().await;
    store.tick(REMOVAL_PENDING_MAX_MS);
    release(&store, &gate);
    assert_eq!((home.settled().await, home.pending()), (vec![false], 0));
    assert!(!store.tombstoned(B) && !store.is_locked(B));
    assert_eq!(home.logged(LAPSED), 1);
}

// js: credential-sync.test.js:1616
#[tokio::test(flavor = "local")]
async fn a_sign_in_while_the_removal_takes_the_lock_is_not_written_over() {
    let store = Store::new();
    let home = home_on(&store).await;
    let (first, sync, inner, entry) = (Rc::new(Cell::new(true)), home.sync.clone(), store.clone(), sign_in_b(&store));
    home.api.set(Rc::new(move |call| {
        let locks = call.path.ends_with(":lock");
        let answer = inner.call(call);
        let sign_in = (locks && first.replace(false)).then(|| sync.store_sign_in(&entry));
        Box::pin(async move {
            if let Some(sign_in) = sign_in {
                sign_in.await?;
            }
            answer
        })
    }));
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [false]);
    assert_eq!(store.blob(B)["accessToken"], "at-b-new");
}
