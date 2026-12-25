//! Accounts whose token upstream rejected, and tokens not renewed on this install.

use super::*;
use crate::account_refusal::AccountRefusal;

const A: &str = "teamrouter.anthropic.uuid-a.org-a";
const B: &str = "teamrouter.anthropic.uuid-b.org-b";

fn rejected() -> Error {
    Error::new("refresh 400").with_status(400)
}

/// Put an account in error, over its refresh token when `dead` is given.
fn break_account(i: &Install, index: i64, dead: Option<&str>) {
    i.account(index).update(|a| {
        a.status = AccountStatus::Error;
        a.dead_refresh_token = dead.map(str::to_string);
    });
}

async fn recovered(i: &Install, nth: usize) -> bool {
    let recovery = i.recoveries.borrow()[nth].clone();
    recovery.await
}

// js: credential-sync.test.js:592
#[tokio::test(flavor = "local")]
async fn an_account_in_error_finds_a_row_stored_since_the_last_pass() {
    let store = Store::new();
    let office = install_on(&store, json!([claude("a")]));
    office.pass().await;
    let home = unminted_on(&store, json!([claude("a"), claude("b")]));
    home.pass().await;
    let elsewhere = claude_with("b", pair("b-new", store.now() + 9.0 * H));
    assert!(office.sync.store_sign_in(&elsewhere).await.unwrap());
    home.am.mark_credential_rejected(1, "401");
    assert!(recovered(&home, 0).await);
    assert_eq!((home.status(1), home.credential(1).as_str()), (AccountStatus::Active, "at-b-new"));
}

// js: credential-sync.test.js:2360
#[tokio::test(flavor = "local")]
async fn a_rejected_refresh_empties_the_row_that_holds_the_token() {
    let i = install(json!([claude("a")]));
    i.pass().await;
    i.provide(|_| Err(rejected()));
    i.refresh(true).await;
    assert_eq!(i.status(0), AccountStatus::Error);
    assert!(!recovered(&i, 0).await);
    assert!(!i.store.is_locked(A));
    let data = i.store.row(A, |r| json!(r.data));
    assert!(needs_sign_in(decode_blob(&data).as_ref()));
    // Under a lock of its own, taken after the refresh released its.
    let calls = i.store.paths_since(0);
    assert_eq!(calls[calls.len() - 3..], ["POST ID:lock", "PATCH ID", "POST ID:unlock"]);
    assert_eq!(i.sync.summary()["signInNeeded"], 1);
}

// js: credential-sync.test.js:2376
#[tokio::test(flavor = "local")]
async fn a_row_held_or_renewed_by_another_install_is_not_emptied() {
    let i = install(json!([claude("a")]));
    i.pass().await;
    i.provide(|_| Err(rejected()));
    i.refresh(true).await;
    recovered(&i, 0).await;
    let row = i.sync.rows.borrow()[A].clone();

    i.store.write(A, &office_blob(&claude("a")));
    i.store.take_lock(A);
    assert!(!i.sync.empty_row(&i.account(0), &row).await);
    assert_eq!(i.store.blob(A)["refreshToken"], "rt-a-1");

    // A working token stored between the read and the lock is taken.
    i.store.release(A);
    i.store.write(A, &office_blob(&claude_with("a", pair("a-new", T0 + 9.0 * H))));
    assert!(!i.sync.empty_row(&i.account(0), &row).await);
    assert_eq!(i.store.blob(A)["refreshToken"], "rt-a-new");
    assert_eq!((i.refresh_token(0).as_str(), i.status(0)), ("rt-a-new", AccountStatus::Active));
    assert!(!i.store.is_locked(A));
}

// js: credential-sync.test.js:2402
#[tokio::test(flavor = "local")]
async fn a_pass_empties_only_the_row_of_a_rejected_refresh_token() {
    let store = Store::new();
    store.put(A, &office_blob(&claude("a")));
    store.put(B, &office_blob(&claude("b")));
    let i = install_on(&store, json!([claude("a"), claude("b")]));
    break_account(&i, 0, Some("rt-a-1"));
    // A 401 on the access token says nothing of the refresh token.
    break_account(&i, 1, None);
    assert_eq!(i.pass().await.emptied, 1);
    let held = |key| store.blob(key)["refreshToken"].clone();
    assert_eq!((held(A), held(B)), (json!(""), json!("rt-b-1")));
    assert_eq!(i.pass().await.emptied, 0);
}

// js: credential-sync.test.js:2418
#[tokio::test(flavor = "local")]
async fn an_emptied_row_is_never_taken_and_any_renewed_token_replaces_it() {
    let store = Store::new();
    let emptied = |name: &str| {
        office_blob(&claude_with(
            name,
            json!({"accessToken": format!("at-{name}-0"), "refreshToken": "", "expiresAt": T0 + 50.0 * H}),
        ))
    };
    store.put(A, &emptied("a"));
    store.put(&key_of(&claude("n")), &emptied("n"));
    let held = || store.blob(A)["refreshToken"].clone();

    let fresh = unminted_on(&store, json!([claude("a")]));
    assert_eq!(fresh.pass().await, SyncResult { rows: 2, ..NOTHING });
    assert_eq!((fresh.names().len(), fresh.credential(0).as_str(), held()), (1, "at-a-1", json!("")));
    fresh.refresh(true).await;
    assert_eq!((fresh.refreshed(), held()), (vec!["rt-a-1".into()], json!("rt-a-1-renewed-rt")));

    // A pass of an install that has renewed its token replaces the mark too, and so does a renewal under the lock.
    store.write(A, &emptied("a"));
    let renewing = install_on(&store, json!([claude("a")]));
    assert_eq!((renewing.pass().await.pushed, held()), (1, json!("rt-a-1")));
    store.write(A, &emptied("a"));
    renewing.refresh(true).await;
    assert_eq!((renewing.refreshed(), held()), (vec!["rt-a-1".into()], json!("rt-a-1-renewed-rt")));
}

// ── Tokens not renewed here ──────────────────────────────────

// js: credential-sync.test.js:2452
// js: credential-sync.test.js:2472
#[tokio::test(flavor = "local")]
async fn a_pass_stores_no_token_that_was_not_renewed_here() {
    let store = Store::new();
    let c = key_of(&claude("c"));
    store.put(B, &office_blob(&claude_with("b", pair("b-9", T0 + 20.0 * H))));
    store.put(&c, &office_blob(&claude_with("c", pair("c-0", T0))));
    let i = unminted_on(&store, json!([claude("a"), claude("b"), claude("c")]));
    let done = i.sync.sync("start").await.unwrap();
    assert_eq!((done.created, done.pushed, done.adopted), (0, 0, 1));
    assert_eq!(i.credential(1), "at-b-9");

    // That it works does not make it one.
    let usage = crate::oauth::normalize_usage_payload(&json!({"five_hour": {"utilization": 10}}), now_ms());
    i.am.apply_usage_data(0, &usage);
    i.am.apply_usage_data(2, &usage);
    turns().await;
    let done = i.sync.sync("daily").await.unwrap();
    assert_eq!((done.created, done.pushed), (0, 0));
    assert!(!store.has(A));
    assert_eq!((&store.blob(&c)["accessToken"], store.writes()), (&json!("at-c-0"), 0));
}

// js: credential-sync.test.js:2490
#[tokio::test(flavor = "local")]
async fn a_launch_token_is_renewed_under_a_placeholder_that_holds_none() {
    let store = Store::new();
    let i = unminted_on(&store, json!([claude("a")]));
    let at_grant: Shared<Option<Value>> = Rc::default();
    let (seen, inner) = (at_grant.clone(), store.clone());
    i.provide(move |rt| {
        seen.replace(Some(inner.blob(A)));
        Ok(renewed(rt, inner.now()))
    });
    i.refresh(true).await;
    assert_eq!((i.refreshed(), i.sent.borrow()[0].1), (vec!["rt-a-1".into()], true));
    let held = at_grant.take().unwrap();
    assert_eq!((&held["pending"], &held["accountUuid"]), (&json!(true), &json!("uuid-a")));
    assert_eq!((held.get("accessToken"), held.get("refreshToken")), (None, None));
    assert_eq!(decode_blob(&json!(js::stringify(&held))), None);
    assert_eq!(store.blob(A)["accessToken"], "rt-a-1-renewed-at");
    assert!(!store.is_locked(A) && i.account(0).borrow().minted);
}

// js: credential-sync.test.js:2533
#[tokio::test(flavor = "local")]
async fn a_placeholder_left_behind_is_no_account() {
    let store = Store::new();
    let one = unminted_on(&store, json!([claude("a")]));
    one.provide(|_| Err(Error::new("Token refresh failed (429)").with_status(429)));
    one.refresh(true).await;
    assert_ne!(one.status(0), AccountStatus::Error);
    assert_eq!(store.blob(A)["pending"], true);
    one.pass().await;
    assert_eq!((&one.sync.summary()["signInNeeded"], &store.blob(A)["pending"]), (&json!(0), &json!(true)));
    assert_eq!(install_on(&store, json!([claude("b")])).pass().await.added, 0);

    let two = unminted_on(&store, json!([claude("a")]));
    two.refresh(true).await;
    assert_eq!(two.refreshed(), ["rt-a-1"]);
    assert_eq!((store.count("POST ID:lock"), store.rows.borrow().len()), (2, 2));
    assert_eq!(store.blob(A)["accessToken"], "rt-a-1-renewed-at");
}

// ── An account in error ──────────────────────────────────────

// js: credential-sync.test.js:2557
#[tokio::test(flavor = "local")]
async fn an_account_in_error_takes_another_token_whatever_its_expiry_and_writes_none() {
    let store = Store::new();
    store.put(A, &office_blob(&claude_with("a", pair("a-elsewhere", T0 + 2.0 * H))));
    let i = install_on(&store, json!([claude("a")]));
    break_account(&i, 0, Some("rt-a-1"));
    let done = i.pass().await;
    assert_eq!((done.adopted, done.pushed, store.count("PATCH ID")), (1, 0, 0));
    assert_eq!(store.blob(A)["accessToken"], "at-a-elsewhere");
    assert_eq!((i.credential(0).as_str(), i.refresh_token(0).as_str()), ("at-a-elsewhere", "rt-a-elsewhere"));
    assert_eq!(i.status(0), AccountStatus::Active);
}

// js: credential-sync.test.js:2578
#[tokio::test(flavor = "local")]
async fn the_rejected_token_in_the_row_brings_nothing_back() {
    let store = Store::new();
    store.put(
        A,
        &office_blob(&claude_with("a", json!({"accessToken": "at-a-0", "refreshToken": "rt-a-dead", "expiresAt": T0}))),
    );
    let i = install_on(&store, json!([claude("a")]));
    break_account(&i, 0, Some("rt-a-dead"));
    let done = i.pass().await;
    assert_eq!((done.adopted, done.pushed, store.count("PATCH ID")), (0, 0, 0));
    assert_eq!((i.status(0), i.credential(0).as_str()), (AccountStatus::Error, "at-a-1"));
}

// js: credential-sync.test.js:2592
#[tokio::test(flavor = "local")]
async fn neither_an_account_in_error_nor_its_rejected_token_is_stored() {
    let i = install(json!([claude("a"), claude("b")]));
    break_account(&i, 0, None);
    assert_eq!(i.pass().await.created, 1);
    assert!(!i.store.has(A));
    // An import brings a new access token beside the refresh token that was rejected.
    i.account(1).update(|a| a.dead_refresh_token = Some("rt-b-1".into()));
    i.am.update_account_tokens(1, &tokens("at-b-2", "rt-b-1", T0 + 30.0 * H));
    turns().await;
    assert_eq!(i.store.blob(B)["accessToken"], "at-b-1");
}

// js: credential-sync.test.js:2606
#[tokio::test(flavor = "local")]
async fn an_account_that_goes_into_error_takes_a_token_stored_meanwhile() {
    let i = install(json!([claude("a")]));
    i.pass().await;
    // Signed in on another install while this one's refresh is out.
    let store = i.store.clone();
    i.provide(move |_| {
        store.write(A, &office_blob(&claude_with("a", pair("a-new", T0 + 9.0 * H))));
        Err(rejected())
    });
    i.account(0).update(|a| a.expires_at = Some(T0 + 50.0 * H));
    i.refresh(true).await;
    assert!(recovered(&i, 0).await);
    assert_eq!(i.recoveries.borrow().len(), 1);
    assert_eq!((i.status(0), i.credential(0).as_str()), (AccountStatus::Active, "at-a-new"));
    assert_eq!(i.refresh_token(0), "rt-a-new");
    assert_eq!(i.store.blob(A)["accessToken"], "at-a-new");
    // A rejection with nothing new in the store leaves it in error.
    i.am.mark_credential_rejected(0, "401");
    assert!(!recovered(&i, 1).await);
    assert_eq!(i.status(0), AccountStatus::Error);
}

// js: credential-sync.test.js:2636
#[tokio::test(flavor = "local")]
async fn a_sign_in_elsewhere_brings_a_refused_account_back() {
    let store = Store::new();
    let home = install_on(&store, json!([claude("a")]));
    home.pass().await;
    let refusal = AccountRefusal { code: "account_on_hold".into(), message: "on hold".into(), link: None };
    home.am.mark_refused(&home.account(0), &refusal);
    home.pass().await;
    assert_eq!(home.status(0), AccountStatus::Error);
    let office = install_on(&store, json!([]));
    office.sync.store_sign_in(&claude_with("a", pair("a-login", T0 + 8.0 * H))).await.unwrap();
    home.pass().await;
    assert_eq!((home.status(0), home.credential(0).as_str()), (AccountStatus::Active, "at-a-login"));
}
