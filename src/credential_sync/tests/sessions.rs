//! A pending removal and the callback.net session it was made under. A session since may be another user's, and their
//! store must not get this install's tombstone.

use super::*;
use crate::callback_auth::save_callback_token;
use crate::support::TempHome;

const B: &str = "teamrouter.anthropic.uuid-b.org-b";
const SIGNED_OUT: &str = "this install is signed out of callback.net";
const SIGNED_IN_AGAIN: &str = "this install was signed in to callback.net again since";

/// How often the log says that the removal of `name` was given up, and why.
fn given_up(home: &Install, name: &str, why: &str) -> usize {
    home.logged(&format!(
        "the removal of \"{name}\" was not recorded for your other installs ({why}); the account comes back here from its row, if the store holds one, at the next pass: remove it again then"
    ))
}

fn both() -> Value {
    json!([claude("a"), claude("b")])
}

async fn home_on(store: &Rc<Store>) -> Install {
    let home = install_on(store, both());
    home.pass().await;
    home
}

/// The store of another callback.net user, which holds the same Claude account b, signed in by an install of theirs.
/// With `x` it lists another account first; the row ids of the two stores then collide, so that a call made after the
/// switch would land on their row.
struct Theirs {
    store: Rc<Store>,
    install: Install,
}

async fn theirs(others: &[Value]) -> Theirs {
    let store = Store::new();
    let mut entries = others.to_vec();
    entries.push(claude_with("b", pair("b-2", store.now() + 9.0 * H)));
    let install = install_on(&store, json!(entries));
    install.pass().await;
    Theirs { store, install }
}

impl Theirs {
    /// Nothing reached their row of b, and home said once that it gave the removal up.
    async fn untouched(&self, home: &Install) {
        assert_eq!(self.store.blob(B)["accessToken"], "at-b-2");
        assert_eq!(home.pending(), 0);
        assert_eq!(given_up(home, "b", SIGNED_IN_AGAIN), 1, "{}", home.logs.borrow().join("\n"));
        assert_eq!(self.install.pass().await.evicted, 0);
    }
}

// js: credential-sync.test.js:980
#[tokio::test(flavor = "local")]
async fn a_sign_out_ends_a_pending_removal() {
    let store = Store::new();
    let home = home_on(&store).await;
    let down = home.outage();
    let session = home.session.clone();
    home.on_sleep(move |_| {
        session.replace(None);
        down.set(false);
    });
    home.am.remove_account(1);
    assert_eq!((home.settled().await, home.pending()), (vec![false], 0));
    assert_eq!(*home.sleeps.borrow(), [60_000.0]);
    assert_eq!(given_up(&home, "b", SIGNED_OUT), 1);
    home.sign_in();
    assert_eq!((home.pass().await.added, home.names()), (1, vec!["a".into(), "b".into()]));
    assert!(!store.tombstoned(B));
}

// js: credential-sync.test.js:1000
#[tokio::test(flavor = "local")]
async fn a_pass_that_finds_the_sign_out_ends_it_too() {
    let store = Store::new();
    let home = home_on(&store).await;
    let down = home.outage();
    home.am.remove_account(1);
    assert_eq!((home.settled().await, home.pending()), (vec![false], 1));
    down.set(false);
    home.sign_out();
    assert!(!home.pass().await.signed_in);
    assert_eq!((home.pending(), given_up(&home, "b", SIGNED_OUT)), (0, 1));
    home.sign_in();
    assert_eq!(home.pass().await.added, 1);
    assert!(!store.tombstoned(B));
}

// js: credential-sync.test.js:1020
#[tokio::test(flavor = "local")]
async fn a_pass_and_a_retry_that_both_find_the_sign_out_say_so_once() {
    let store = Store::new();
    let home = home_on(&store).await;
    home.outage();
    let pass: Shared<Option<Pass>> = Rc::default();
    let (sync, is_signed_in, started) = (home.sync.clone(), home.is_signed_in.clone(), pass.clone());
    home.on_sleep(move |ms| {
        if ms != 60_000.0 {
            return;
        }
        // A pass starts, the retry comes round, and each has asked before either is answered.
        let (asked, both) = (Rc::new(Cell::new(0)), Gate::new());
        is_signed_in.set(Rc::new(move || {
            asked.set(asked.get() + 1);
            if asked.get() == 2 {
                both.open();
            }
            let both = both.clone();
            Box::pin(async move {
                both.opened().await;
                Ok(false)
            })
        }));
        started.replace(Some(sync.sync("manual")));
    });
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [false]);
    let pass = pass.take().unwrap();
    assert!(!pass.await.unwrap().signed_in);
    assert_eq!((home.pending(), given_up(&home, "b", SIGNED_OUT)), (0, 1));
    assert!(!store.tombstoned(B));
}

// js: credential-sync.test.js:1051
#[tokio::test(flavor = "local")]
async fn another_users_store_gets_no_tombstone() {
    let store = Store::new();
    let home = home_on(&store).await;
    let theirs = theirs(&[]).await;
    home.outage();
    home.am.remove_account(1);
    assert_eq!((home.settled().await, home.pending()), (vec![false], 1));
    // `callback login --force` as them; the reload it sends runs a pass, which adds the account from their row.
    home.sign_in_as("session-2");
    home.api.set(theirs.store.api());
    assert_eq!(home.sync.sync("reload").await.unwrap().added, 1);
    theirs.untouched(&home).await;
}

// js: credential-sync.test.js:1079
// js: credential-sync.test.js:1377
#[tokio::test(flavor = "local")]
async fn a_retry_under_a_new_session_makes_no_call() {
    for minted in [true, false] {
        let store = Store::new();
        let home = install_with(both(), Setup { store: store.clone(), minted, ..Setup::default() });
        home.pass().await;
        // The second time the rows come from another install, after home's pass, so that home has seen none.
        install_on(&store, both()).pass().await;
        assert_eq!(home.sync.rows.borrow().is_empty(), !minted);
        let down = home.outage();
        let after = Rc::new(Cell::new(None));
        let (session, clock, seen) = (home.session.clone(), store.clone(), after.clone());
        home.on_sleep(move |_| {
            session.replace(Some("session-2".into()));
            down.set(false);
            seen.set(Some(clock.call_count()));
        });
        home.am.remove_account(1);
        assert_eq!((home.settled().await, home.pending()), (vec![false], 0));
        assert_eq!(*home.sleeps.borrow(), [60_000.0]);
        assert!(store.paths_since(after.get().unwrap()).is_empty());
        assert!(!store.tombstoned(B));
        assert_eq!(given_up(&home, "b", SIGNED_IN_AGAIN), 1);
        // The retry read the new session, so a removal made now belongs to it.
        home.am.remove_account(0);
        assert_eq!(home.settled().await, [false, true]);
        assert!(store.tombstoned(&key_of(&claude("a"))));
    }
}

/// The next sign-in check finds that the user has just signed in as `session-2`.
fn sign_in_at_first_check(home: &Install) {
    let (first, session) = (Cell::new(true), home.session.clone());
    home.is_signed_in.set(Rc::new(move || {
        if first.replace(false) {
            session.replace(Some("session-2".into()));
        }
        later(Ok(session.borrow().is_some()))
    }));
}

// js: credential-sync.test.js:1130
// js: credential-sync.test.js:1333
#[tokio::test(flavor = "local")]
async fn a_sign_in_before_the_first_check_ends_the_removal() {
    // The second time from a token saved before sign-ins were stamped.
    for session in ["session-1", ""] {
        let store = Store::new();
        let home = install_on(&store, both());
        home.sign_in_as(session);
        home.pass().await;
        let theirs = theirs(&[]).await;
        home.outage();
        sign_in_at_first_check(&home);
        home.am.remove_account(1);
        assert_eq!(home.settled().await, [false]);
        home.api.set(theirs.store.api());
        assert_eq!(home.sync.sync("reload").await.unwrap().added, 1);
        theirs.untouched(&home).await;
    }
}

/// Signed in as them; the reload that login sends finds b gone from the config, drops the account and runs its pass.
async fn removed_by_the_reload_after(home: &Install, theirs: &Theirs) {
    home.sign_in_as("session-2");
    home.api.set(theirs.store.api());
    home.am.remove_account(1);
    let pass = home.sync.sync("reload").await.unwrap();
    assert_eq!(home.settled().await, [false]);
    theirs.untouched(home).await;
    assert_eq!(pass.added, 1);
}

// js: credential-sync.test.js:1155
// js: credential-sync.test.js:1279
// js: credential-sync.test.js:1295
#[tokio::test(flavor = "local")]
async fn a_removal_learned_of_after_the_sign_in_is_given_up() {
    let store = Store::new();
    let home = home_on(&store).await;
    removed_by_the_reload_after(&home, &theirs(&[]).await).await;

    // Started signed out: the first sign-in is a change.
    let home = install_with(both(), Setup { signed_in: false, ..Setup::default() });
    assert!(!home.sync.sync("start").await.unwrap().signed_in);
    removed_by_the_reload_after(&home, &theirs(&[]).await).await;

    // Signed out after a pass.
    let home = home_on(&Store::new()).await;
    home.sign_out();
    assert!(!home.sync.sync("daily").await.unwrap().signed_in);
    removed_by_the_reload_after(&home, &theirs(&[]).await).await;
}

// js: credential-sync.test.js:1173
#[tokio::test(flavor = "local")]
async fn without_a_row_in_hand_their_store_is_not_even_listed() {
    let store = Store::new();
    let home = home_on(&store).await;
    let theirs = theirs(&[]).await;
    home.sign_out();
    assert!(!home.pass().await.signed_in);
    assert!(home.sync.rows.borrow().is_empty());
    home.sign_in_as("session-2");
    home.api.set(theirs.store.api());
    let before = theirs.store.call_count();
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [false]);
    assert!(theirs.store.paths_since(before).is_empty());
    theirs.untouched(&home).await;
}

// js: credential-sync.test.js:1191
#[tokio::test(flavor = "local")]
async fn a_sign_in_during_the_wait_for_the_lock_is_found_under_it() {
    let store = Store::new();
    let home = home_on(&store).await;
    let theirs = theirs(&[claude("x")]).await;
    let id = |store: &Store| store.row(B, |r| r.id.clone());
    assert_eq!(id(&store), id(&theirs.store));
    store.take_lock(B);
    let (switched, session, api, their_store) =
        (Cell::new(false), home.session.clone(), home.api.clone(), theirs.store.clone());
    home.on_sleep(move |ms| {
        their_store.tick(ms);
        if !switched.replace(true) {
            session.replace(Some("session-2".into()));
            api.set(their_store.api());
        }
    });
    let before = theirs.store.call_count();
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [false]);
    assert_eq!(theirs.store.paths_since(before), ["POST ID:lock", "POST ID:unlock"]);
    assert!(!theirs.store.is_locked(B));
    theirs.untouched(&home).await;
}

// js: credential-sync.test.js:1218
#[tokio::test(flavor = "local")]
async fn a_pass_that_gives_it_up_while_the_lock_is_held_is_seen() {
    let store = Store::new();
    let home = home_on(&store).await;
    let theirs = theirs(&[claude("x")]).await;
    let given_up = Gate::new();
    let (logs, seen) = (home.logs.clone(), given_up.clone());
    home.said.set(Rc::new(move |line| {
        logs.borrow_mut().push(line.into());
        if line.contains("was not recorded") {
            seen.open();
        }
    }));
    // The removal's second read of the session, with the lock held: the sign-in as them lands, and the pass its reload
    // runs gives the removal up before the read answers.
    let pass: Shared<Option<Pass>> = Rc::default();
    let (reads, session, api) = (Cell::new(0), home.session.clone(), home.api.clone());
    let (their_api, sync, started) = (theirs.store.api(), home.sync.clone(), pass.clone());
    home.read_session.set(Rc::new(move || {
        reads.set(reads.get() + 1);
        let gate = (reads.get() == 2).then(|| {
            session.replace(Some("session-2".into()));
            api.set(their_api.clone());
            started.replace(Some(sync.sync("reload")));
            given_up.clone()
        });
        let session = session.clone();
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.opened().await;
            }
            later(()).await;
            Ok(session.borrow().clone())
        })
    }));
    let patches = store.count("PATCH ID") + theirs.store.count("PATCH ID");
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [false]);
    let pass = pass.take().unwrap();
    // Their x, and b from their row.
    assert_eq!(pass.await.unwrap().added, 2);
    assert_eq!(store.count("PATCH ID") + theirs.store.count("PATCH ID"), patches);
    assert!(!store.tombstoned(B));
    theirs.untouched(&home).await;
}

// js: credential-sync.test.js:1254
#[tokio::test(flavor = "local")]
async fn a_removal_is_tied_to_a_session_when_it_is_made() {
    let store = Store::new();
    let home = home_on(&store).await;
    let theirs = theirs(&[claude("x")]).await;
    home.sign_in_as("session-2");
    home.api.set(theirs.store.api());
    // The removal's first check answers only once the reload's pass is over.
    let over = Gate::new();
    let (first, gate) = (Cell::new(true), over.clone());
    home.is_signed_in.set(Rc::new(move || {
        let gate = first.replace(false).then(|| gate.clone());
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.opened().await;
            }
            Ok(true)
        })
    }));
    home.am.remove_account(1);
    let pass = home.sync.sync("reload").await.unwrap();
    over.open();
    assert_eq!(home.settled().await, [false]);
    theirs.untouched(&home).await;
    assert_eq!(pass.added, 2);
}

// js: credential-sync.test.js:1312
#[tokio::test(flavor = "local")]
async fn a_sign_out_during_the_wait_for_the_lock_gives_it_up() {
    let store = Store::new();
    let home = home_on(&store).await;
    store.take_lock(B);
    let session = home.session.clone();
    home.on_sleep(move |_| {
        session.replace(None);
    });
    let before = store.count("PATCH ID");
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [false]);
    assert_eq!(store.count("PATCH ID"), before);
    assert!(!store.tombstoned(B));
    assert_eq!(given_up(&home, "b", SIGNED_OUT), 1);
}

// js: credential-sync.test.js:1355
#[tokio::test(flavor = "local")]
async fn a_removal_before_any_check_is_tied_by_its_first_one() {
    let store = Store::new();
    home_on(&store).await;
    // Just started: no pass has read the session yet.
    let home = install_on(&store, both());
    let down = home.outage();
    let session = home.session.clone();
    home.on_sleep(move |_| {
        session.replace(Some("session-2".into()));
        down.set(false);
    });
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [false]);
    assert_eq!(*home.sleeps.borrow(), [60_000.0]);
    assert!(!store.tombstoned(B));
    assert_eq!(given_up(&home, "b", SIGNED_IN_AGAIN), 1);
}

// js: credential-sync.test.js:1401
#[tokio::test(flavor = "local")]
async fn a_pass_reads_the_session_before_the_rows() {
    let store = Store::new();
    let home = home_on(&store).await;
    let theirs = theirs(&[]).await;
    home.outage();
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [false]);
    // The listing goes out under this install's session; the sign-in as them is saved before it answers.
    let (session, api, own, their_api) = (home.session.clone(), home.api.clone(), store.clone(), theirs.store.api());
    home.api.set(Rc::new(move |call| {
        assert_eq!((call.method, call.path.as_str()), ("GET", "User/Credential"));
        session.replace(Some("session-2".into()));
        api.set(their_api.clone());
        later(own.call(call))
    }));
    assert_eq!((home.pass().await.added, home.names()), (0, vec!["a".into()]));
    assert!(!store.tombstoned(B));
    theirs.untouched(&home).await;
    assert_eq!(home.pass().await.added, 1);
}

// js: credential-sync.test.js:1450
#[tokio::test(flavor = "local")]
async fn a_renewed_session_keeps_a_removal_and_a_new_one_ends_it() {
    let _home = TempHome::new();
    let sign_in = json!({"access_token": "cb-at-1", "refresh_token": "cb-rt-1", "client_id": "oaap-test", "obtained_at": 1, "signed_in_at": 1});
    let renewed = |n: u32, extra: Value| {
        with(
            with(
                sign_in.clone(),
                json!({"access_token": format!("cb-at-{n}"), "refresh_token": format!("cb-rt-{n}"), "obtained_at": n}),
            ),
            extra,
        )
    };
    save_callback_token(&sign_in).await.unwrap();
    let store = Store::new();
    let entries = json!([claude("a"), claude("b"), claude("c")]);
    let home = install_with(entries, Setup { store: store.clone(), from_file: true, ..Setup::default() });
    home.pass().await;
    let down = home.outage();
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [false]);
    // callback.net renewed this install's session: other tokens, the same sign-in.
    save_callback_token(&renewed(2, json!({}))).await.unwrap();
    down.set(false);
    assert_eq!(home.pass().await.added, 0);
    assert!(store.tombstoned(B));
    down.set(true);
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [false, false]);
    // `callback login` again, whoever it signs in as.
    save_callback_token(&renewed(3, json!({"signed_in_at": 3}))).await.unwrap();
    down.set(false);
    assert_eq!((home.pass().await.added, home.pending()), (1, 0));
    assert!(!store.tombstoned(&key_of(&claude("c"))));
    assert_eq!(given_up(&home, "c", SIGNED_IN_AGAIN), 1);
}

// js: credential-sync.test.js:1478
#[tokio::test(flavor = "local")]
async fn a_token_without_a_stamp_is_the_same_session_once_renewed() {
    let _home = TempHome::new();
    let unstamped =
        json!({"access_token": "cb-at-1", "refresh_token": "cb-rt-1", "client_id": "oaap-test", "obtained_at": 1});
    save_callback_token(&unstamped).await.unwrap();
    let store = Store::new();
    let home = install_with(both(), Setup { store: store.clone(), from_file: true, ..Setup::default() });
    home.pass().await;
    let down = home.outage();
    home.am.remove_account(1);
    assert_eq!(home.settled().await, [false]);
    let renewed = json!({"access_token": "cb-at-2", "refresh_token": "cb-rt-2", "obtained_at": 2});
    save_callback_token(&with(unstamped, renewed)).await.unwrap();
    down.set(false);
    assert_eq!(home.pass().await.added, 0);
    assert!(store.tombstoned(B));
    assert_eq!(home.logged("was not recorded"), 0);
}
