//! A removal made here and what the other installs make of it.

use super::*;

fn year_long(extra: Value) -> Value {
    let base =
        json!({"accessToken": "at-a-year", "refreshToken": null, "longLived": true, "expiresAt": T0 + 300.0 * DAY});
    claude_with("a", with(base, extra))
}

/// An ordinary login of `a`, stored earlier on another install.
fn stored_login(store: &Store) -> String {
    let ordinary = claude_with("a", json!({"accessToken": "at-a-0", "refreshToken": "rt-a-0"}));
    let key = key_of(&ordinary);
    store.put(&key, &office_blob(&ordinary));
    key
}

// js: credential-sync.test.js:252
// js: credential-sync.test.js:268
#[tokio::test(flavor = "local")]
async fn removing_a_long_lived_account_removes_the_identity_it_carries() {
    let store = Store::new();
    let key = stored_login(&store);
    let i = install_on(&store, json!([year_long(json!({}))]));
    i.sync.sync("start").await.unwrap();
    assert!(i.account(0).borrow().long_lived);
    i.am.remove_account(0);
    assert_eq!(i.settled().await, [true]);
    assert!(store.tombstoned(&key));
    store.tick(60_000.0);
    assert_eq!(i.sync.sync("interval").await.unwrap().added, 0);
    assert!(i.names().is_empty());

    // `teamclaude remove`, which has no accounts of its own.
    let store = Store::new();
    let key = stored_login(&store);
    let (cli, ..) = cli_on(&store, "cli");
    assert!(cli.on_entry_removed(&year_long(json!({}))).await.unwrap());
    assert!(store.tombstoned(&key));
}

/// The rows one person's logins are stored under.
fn row_of(which: &str) -> Value {
    let org = match which {
        "org1" => json!({"orgUuid": "org-1", "orgName": "Org 1"}),
        "org2" => json!({"orgUuid": "org-2", "orgName": "Org 2"}),
        "org2_by_name" => json!({"orgUuid": null, "orgName": "Org 2"}),
        _ => json!({"orgUuid": null, "orgName": null}),
    };
    claude_with("p", org)
}

const UNRECORDED: &str = "was not recorded for your other installs";

struct Removed {
    written: Vec<bool>,
    tombstoned: Vec<&'static str>,
    line: Option<String>,
}

/// Remove a long-lived `ci` of the person, with `org` on its entry, over a store that holds `rows`.
async fn removal_over(rows: &[&'static str], org: Value, emptied: &str, others: &[Value]) -> Removed {
    let store = Store::new();
    for which in rows {
        let entry = row_of(which);
        let blob = office_blob(&entry);
        let blob = if *which == emptied { with(blob, json!({"refreshToken": ""})) } else { blob };
        store.put(&key_of(&entry), &blob);
    }
    let ci = json!({"name": "ci", "type": "oauth", "accountUuid": "uuid-p", "accessToken": "at-year", "longLived": true, "expiresAt": T0 + 300.0 * DAY});
    let mut entries = vec![with(ci, org)];
    entries.extend_from_slice(others);
    let i = install_on(&store, json!(entries));
    i.sync.sync("start").await.unwrap();
    i.am.remove_account(0);
    let written = i.settled().await;
    let tombstoned = rows.iter().copied().filter(|which| store.tombstoned(&key_of(&row_of(which)))).collect();
    let line = i.logs.borrow().iter().find(|line| line.contains(UNRECORDED)).cloned();
    Removed { written, tombstoned, line }
}

// js: credential-sync.test.js:286
#[tokio::test(flavor = "local")]
async fn a_long_lived_removal_goes_only_into_the_row_under_its_own_key() {
    let org2 = || json!({"orgUuid": "org-2", "orgName": "Org 2"});
    for (rows, org, own) in [
        (["org1", "orgless"], json!({}), "orgless"),
        (["orgless", "org1"], json!({}), "orgless"),
        (["orgless", "org2"], org2(), "org2"),
        (["org2", "orgless"], org2(), "org2"),
    ] {
        let done = removal_over(&rows, org, "", &[]).await;
        assert_eq!((done.written, done.tombstoned, done.line), (vec![true], vec![own], None), "{rows:?}");
    }

    // None under its key: nothing is written, and the line names what comes back.
    let done = removal_over(&["org2_by_name"], json!({"orgUuid": "org-2"}), "", &[]).await;
    assert_eq!((done.written, done.tombstoned), (vec![false], vec![]));
    let line = done.line.unwrap();
    assert!(line.ends_with("the removal of \"ci\" was not recorded for your other installs: the store holds no row under its account and organization. The account of that person it holds is added here at the next pass, and removing one removes it on every install"), "{line}");
    let done = removal_over(&["org1", "org2"], json!({}), "", &[]).await;
    assert_eq!((done.written, done.tombstoned), (vec![false], vec![]));
    let line = done.line.unwrap();
    assert!(line.contains("The 2 accounts of that person it holds are added here at the next pass"), "{line}");
    assert!(!line.contains("remove it again"));
    // One that an ordinary account here holds already does not come back.
    let line = removal_over(&["org1", "org2"], json!({}), "", &[row_of("org1")]).await.line.unwrap();
    assert!(line.contains("The account of that person it holds is added here at the next pass"), "{line}");

    // Another person's row does not count.
    let store = Store::new();
    for entry in [row_of("org1"), row_of("org2"), claude("q")] {
        store.put(&key_of(&entry), &office_blob(&entry));
    }
    let (cli, logs, _) = cli_on(&store, "cli");
    let ci =
        json!({"name": "ci", "type": "oauth", "accountUuid": "uuid-p", "accessToken": "at-year", "longLived": true});
    assert!(!cli.on_entry_removed(&ci).await.unwrap());
    let text = logs.borrow().join("\n");
    assert!(text.contains("The 2 accounts of that person it holds are added here at the next pass"), "{text}");
    // Nothing the pass would add: nothing to say.
    for (rows, org, emptied) in [(&[][..], org2(), ""), (&["org2"][..], json!({}), "org2")] {
        let done = removal_over(rows, org, emptied, &[]).await;
        assert_eq!((done.written, done.tombstoned, done.line), (vec![false], vec![], None));
    }
}

// js: credential-sync.test.js:399
#[tokio::test(flavor = "local")]
async fn a_removal_reaches_the_other_installs_with_their_next_pass() {
    let store = Store::new();
    let both = || json!([claude("a"), claude("b")]);
    let (home, office) = (install_on(&store, both()), install_on(&store, both()));
    home.pass().await;
    office.pass().await;
    let key = key_of(&claude("b"));
    home.am.remove_account(1);
    home.settled().await;
    assert_eq!(store.blob(&key), tombstone(store.now()));
    assert_eq!(home.pass().await, SyncResult { rows: 2, ..NOTHING });
    assert_eq!(home.names(), ["a"]);

    assert_eq!(office.sync.sync("daily").await.unwrap().evicted, 1);
    assert_eq!((office.evicted.borrow().clone(), office.names()), (vec!["b".into()], vec!["a".into()]));
    office.said("\"b\" was removed on another install (");
    office.said("; removing it here");
    // The eviction writes no second tombstone.
    office.settled().await;
    assert_eq!(store.blob(&key), tombstone(store.now()));
    let stones = store
        .calls
        .borrow()
        .iter()
        .filter(|c| c.method == "PATCH" && c.params["Data"].as_str().unwrap().contains("_deleted"))
        .count();
    assert_eq!(stones, 1);
    let expected = json!({"lastSyncAt": store.now(), "lastError": null, "rows": 1, "tombstones": 1, "signInNeeded": 0});
    same(&office.sync.summary(), &expected);
}

// js: credential-sync.test.js:427
#[tokio::test(flavor = "local")]
async fn a_sign_in_brings_a_removed_account_back_and_a_refresh_does_not() {
    let store = Store::new();
    let key = key_of(&claude("a"));
    let (home, office) = (install_on(&store, json!([claude("a")])), install_on(&store, json!([claude("a")])));
    home.pass().await;
    office.pass().await;
    home.am.remove_account(0);
    home.settled().await;

    // The lock finds the tombstone: the request is served with a plain renewal, and the pass takes the account out.
    office.refresh(true).await;
    assert_eq!(office.refreshed(), ["rt-a-1"]);
    turns().await;
    office.pass().await;
    assert!(office.names().is_empty() && store.tombstoned(&key));

    // Nor does a change of tokens that is no sign-in.
    let third = install_on(&store, json!([claude("a")]));
    third.am.update_account_tokens(0, &tokens("at-a-5", "rt-a-5", T0 + 30.0 * H));
    turns().await;
    assert!(store.tombstoned(&key));

    store.tick(H);
    let entry = claude_with("a", pair("a-new", store.now() + 8.0 * H));
    assert!(home.sync.store_sign_in(&entry).await.unwrap());
    assert_eq!(store.blob(&key)["accessToken"], "at-a-new");
    assert_eq!(office.pass().await.added, 1);
    assert_eq!(office.credential(0), "at-a-new");
    // Not for an account the sync does not carry, and not when signed out.
    assert!(!home.sync.store_sign_in(&json!({"name": "k", "type": "apikey", "apiKey": "k"})).await.unwrap());
    home.sign_out();
    assert!(!home.sync.store_sign_in(&entry).await.unwrap());
}

// js: credential-sync.test.js:467
#[tokio::test(flavor = "local")]
async fn a_removal_waits_for_the_lock_of_a_renewal() {
    let store = Store::new();
    let key = key_of(&claude("a"));
    let (home, office) = (install_on(&store, json!([claude("a")])), install_on(&store, json!([claude("a")])));
    home.pass().await;
    office.pass().await;
    // Home's waits end only once the renewal is stored and the lock released.
    let stored = Gate::new();
    let waiting = home.hold_sleep(&stored);
    {
        // The account is removed at home while the grant is out, and home goes as far as it can.
        let (am, store, key) = (home.am.clone(), store.clone(), key.clone());
        office.provider.set(Rc::new(move |rt| {
            let (am, waiting, store, key) = (am.clone(), waiting.clone(), store.clone(), key.clone());
            Box::pin(async move {
                am.remove_account(0);
                until("home waits or writes", || waiting.get() || store.tombstoned(&key)).await;
                Ok(renewed(&rt, store.now()))
            })
        }));
    }
    office.refresh(true).await;
    assert_eq!(office.refreshed(), ["rt-a-1"]);
    assert_eq!(store.blob(&key)["accessToken"], "rt-a-1-renewed-at");
    stored.open();
    assert_eq!(home.settled().await, [true]);
    assert_eq!(*home.sleeps.borrow(), [5000.0]);
    assert!(store.tombstoned(&key) && !store.is_locked(&key));
    assert_eq!(office.pass().await.evicted, 1);
    assert!(office.names().is_empty());
}

// js: credential-sync.test.js:503
#[tokio::test(flavor = "local")]
async fn a_renewal_past_its_lease_does_not_write_over_a_tombstone() {
    let store = Store::new();
    let key = key_of(&claude("a"));
    let (home, office) = (install_on(&store, json!([claude("a")])), install_on(&store, json!([claude("a")])));
    home.pass().await;
    office.pass().await;
    let (am, removals, clock) = (home.am.clone(), home.removals.clone(), store.clone());
    office.provider.set(Rc::new(move |rt| {
        // The lease runs out while the grant is out, and the removal at home takes the lock.
        clock.tick(31_000.0);
        am.remove_account(0);
        let (removal, now) = (removals.borrow()[0].clone(), clock.now());
        Box::pin(async move {
            removal.await?;
            Ok(renewed(&rt, now))
        })
    }));
    office.refresh(true).await;
    assert_eq!(office.refreshed(), ["rt-a-1"]);
    let served: Vec<_> = office.persisted.borrow().iter().map(|(_, t)| t.access_token.clone().unwrap()).collect();
    assert_eq!(served, ["rt-a-1-renewed-at"]);
    assert_eq!(home.settled().await, [true]);
    assert!(store.tombstoned(&key));
    office.said("outlasted the callback.net lock");
    office.pass().await;
    assert!(office.names().is_empty());
}

// js: credential-sync.test.js:530
#[tokio::test(flavor = "local")]
async fn a_removal_finds_a_row_stored_since_the_last_pass() {
    let store = Store::new();
    install_on(&store, json!([claude("a")])).pass().await;
    let home = unminted_on(&store, json!([claude("a"), claude("b")]));
    home.pass().await;
    let later = install_on(&store, json!([claude("b")]));
    later.pass().await;
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [true]);
    assert!(store.tombstoned(&key_of(&claude("b"))));
    assert_eq!((home.pass().await.added, home.names()), (0, vec!["a".into()]));
    assert_eq!(later.pass().await.evicted, 1);
}

// js: credential-sync.test.js:792
#[tokio::test(flavor = "local")]
async fn a_cli_command_makes_one_attempt() {
    let store = Store::new();
    let key = key_of(&claude("b"));
    install_on(&store, json!([claude("a"), claude("b")])).pass().await;
    store.take_lock(&key);
    let (cli, _, sleeps) = cli_on(&store, "cli");
    assert!(!cli.on_entry_removed(&claude("b")).await.unwrap());
    assert!(sleeps.borrow().is_empty() && cli.has_pending_removals());
    store.release(&key);
    assert!(cli.on_entry_removed(&claude("b")).await.unwrap());
    assert!(store.tombstoned(&key) && !cli.has_pending_removals());
}

// js: credential-sync.test.js:809
#[tokio::test(flavor = "local")]
async fn an_eviction_is_no_removal_of_its_own() {
    let (store, key) = (Store::new(), key_of(&claude("b")));
    let both = || json!([claude("a"), claude("b")]);
    let (office, home) = (install_on(&store, both()), install_on(&store, both()));
    office.pass().await;
    home.pass().await;
    office.am.remove_account(1);
    office.settled().await;
    // Every call on a single row fails while home's pass evicts b.
    home.intercept(|call| call.path.starts_with("User/Credential/").then(|| Err(Error::new("fetch failed"))));
    assert_eq!(home.pass().await.evicted, 1);
    assert_eq!((home.settled().await, home.pending()), (vec![false], 0));
    home.api.set(store.api());
    // Signed in again on office: home adds it back, and writes no tombstone over it.
    let entry = claude_with("b", pair("b-new", store.now() + 8.0 * H));
    assert!(office.sync.store_sign_in(&entry).await.unwrap());
    assert_eq!(home.pass().await.added, 1);
    assert!(!store.tombstoned(&key));
}

// js: credential-sync.test.js:1603
#[tokio::test(flavor = "local")]
async fn a_namesake_is_not_the_removed_account() {
    let store = Store::new();
    let namesake = json!({"name": "b", "type": "apikey", "apiKey": "k-b"});
    let home = install_on(&store, json!([claude("a"), claude("b"), namesake]));
    let office = install_on(&store, json!([claude("a"), claude("b")]));
    home.pass().await;
    office.pass().await;
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [true]);
    assert!(store.tombstoned(&key_of(&claude("b"))));
    assert_eq!(office.pass().await.evicted, 1);
}

// js: credential-sync.test.js:1635
#[tokio::test(flavor = "local")]
async fn a_tombstone_older_than_a_week_is_deleted() {
    let store = Store::new();
    let (old, recent) = (key_of(&claude("old")), key_of(&claude("recent")));
    store.put(&old, &tombstone(store.now() - TOMBSTONE_TTL_MS - 1.0));
    store.put(&recent, &tombstone(store.now() - TOMBSTONE_TTL_MS + 60_000.0));
    let i = install_on(&store, json!([]));
    let done = i.pass().await;
    assert_eq!((done.expired, done.rows), (1, 1));
    assert!(!store.has(&old) && store.has(&recent));
    store.tick(2.0 * 60_000.0);
    assert_eq!(i.pass().await.expired, 1);
    assert!(store.rows.borrow().is_empty());
}

// js: credential-sync.test.js:1652
#[tokio::test(flavor = "local")]
async fn a_removal_while_signed_out_records_nothing() {
    let i = install(json!([claude("a"), claude("b")]));
    i.pass().await;
    i.sign_out();
    i.am.remove_account(1);
    i.settled().await;
    assert!(!i.store.tombstoned(&key_of(&claude("b"))));
    assert_eq!(i.pending(), 0);
    assert!(!i.sync.on_entry_removed(&json!({"name": "k", "type": "apikey"})).await.unwrap());
}

// js: credential-sync.test.js:2098
#[tokio::test(flavor = "local")]
async fn a_tombstone_written_since_the_last_read_stands_as_written() {
    let store = Store::new();
    let key = key_of(&claude("a"));
    let (home, office) = (install_on(&store, json!([claude("a")])), install_on(&store, json!([claude("a")])));
    home.pass().await;
    office.pass().await;
    home.am.remove_account(0);
    home.settled().await;
    let first = store.blob(&key);
    store.tick(60_000.0);
    // Office still holds the row as its pass read it: live.
    office.am.remove_account(0);
    assert_eq!(office.settled().await, [false]);
    assert_eq!(store.blob(&key), first);
    assert!(!store.is_locked(&key));
}
