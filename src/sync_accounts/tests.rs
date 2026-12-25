use std::cell::RefCell;
use std::rc::Rc;

use super::*;
use crate::account_manager::ManagerOptions;
use crate::account_pairing::{
    mark_account_added, mark_account_removed, merge_accounts_for_save, sync_refreshed_tokens,
};
use crate::clock::now_ms;
use crate::config::{LiveConfig, live};
use crate::console::capture;
use crate::js::date;
use crate::resolve_accounts::resolve_accounts;

mod credentials;
mod save;
mod settings;

const HOUR: f64 = 3_600_000.0;
const DAY: f64 = 24.0 * HOUR;

fn manager(accounts: &Value) -> Rc<AccountManager> {
    AccountManager::new(accounts.as_array().unwrap(), json!(0.98), ManagerOptions::default())
}

/// The running accounts and the config in memory of a server started from `accounts`, which all have a credential.
fn running(accounts: Value) -> (LiveConfig, Rc<AccountManager>) {
    let am = manager(&accounts);
    (live(json!({"accounts": accounts})), am)
}

/// A reload that finds `accounts` on disk.
async fn reload(accounts: &Value, config: &Live, am: &AccountManager) -> Reloaded {
    sync_accounts_from_disk(&json!({"accounts": accounts}), config, am).await
}

/// `entry` with `extra` over it; a `null` there stays one.
fn with(entry: &Value, extra: Value) -> Value {
    let mut entry = entry.clone();
    for (key, value) in extra.as_object().unwrap() {
        entry[key] = value.clone();
    }
    entry
}

fn without(entry: &Value, key: &str) -> Value {
    let mut entry = entry.clone();
    entry.as_object_mut().unwrap().shift_remove(key);
    entry
}

fn entries(config: &Live) -> Value {
    config.borrow()["accounts"].clone()
}

fn entry_names(config: &Live) -> Vec<String> {
    entries(config).as_array().unwrap().iter().map(|a| a["name"].as_str().unwrap().to_string()).collect()
}

fn names(am: &AccountManager) -> Vec<String> {
    am.list().iter().map(AccountRef::name).collect()
}

fn api_key(name: &str, key: &str) -> Value {
    json!({"name": name, "type": "apikey", "apiKey": key})
}

// ── Which entry a row belongs to ─────────────────────────────

/// `null`, a number or text among the accounts: left by a hand edit, and like a nameless entry in that it has no name.
#[tokio::test(flavor = "local")]
async fn what_is_no_entry_is_nobodys() {
    let nameless = json!({"type": "apikey", "apiKey": "k", "disabled": true, "cordoned": true});
    let odd = json!([5, null, "text", [1], nameless]);
    let config = live(json!({"accounts": odd}));
    let am = manager(&json!([nameless]));
    reload(&json!([7, with(&nameless, json!({"disabled": false, "cordoned": true})), null, "x"]), &config, &am).await;
    let kept = entries(&config);
    assert_eq!((&kept[0], &kept[1], &kept[2], &kept[3]), (&json!(5), &json!(null), &json!("text"), &json!([1])));
    assert_eq!((&kept[4]["disabled"], &kept[4]["cordoned"]), (&Value::Null, &json!(true)));
    assert_eq!(am.list().len(), 1);
}

// js: sync-accounts-pairing.test.js:42
#[tokio::test(flavor = "local")]
async fn two_organizations_of_one_person_keep_their_own_settings() {
    let row = |org: &str, key: &str| {
        with(
            &api_key(&format!("user@example.com ({org})"), key),
            json!({"accountUuid": "uuid-shared", "orgUuid": format!("org-{org}")}),
        )
    };
    let mut disk = json!([row("Acme", "k-acme"), row("Globex", "k-globex")]);
    // The first entry is from before its organization was known, so it matches both rows.
    let (config, am) = running(json!([without(&disk[0], "orgUuid"), disk[1]]));
    disk[1]["upstream"] = json!("https://api.example.test/anthropic");
    disk[1]["modelMap"] = json!({"claude-sonnet-4-6": "other-model"});
    reload(&disk, &config, &am).await;
    let mem = entries(&config);
    assert_eq!(mem[1]["upstream"], "https://api.example.test/anthropic");
    assert_eq!((mem[0].get("upstream"), mem[0].get("modelMap")), (None, None));
    let upstream = |i| am.account(i).unwrap().borrow().upstream.clone();
    assert_eq!((upstream(0), upstream(1).as_deref()), (None, Some("https://api.example.test/anthropic")));
}

// js: sync-accounts-pairing.test.js:60
#[tokio::test(flavor = "local")]
async fn two_api_keys_of_one_name_keep_their_own_settings() {
    let mut disk = json!([api_key("shared-name", "k-first"), api_key("shared-name", "k-second")]);
    let (config, am) = running(disk.clone());
    disk[1]["upstream"] = json!("https://api.example.test/anthropic");
    reload(&disk, &config, &am).await;
    let mem = entries(&config);
    assert_eq!((mem[0].get("upstream"), &mem[1]["upstream"]), (None, &disk[1]["upstream"]));
    let upstream = |i| am.account(i).unwrap().borrow().upstream.clone();
    assert_eq!((upstream(0), upstream(1).as_deref()), (None, Some("https://api.example.test/anthropic")));
}

// js: sync-accounts-pairing.test.js:77
#[tokio::test(flavor = "local")]
async fn an_entry_without_an_account_shifts_nothing() {
    let mut disk = json!([{"name": "tokenless@example.com", "type": "oauth"}, api_key("live@example.com", "k-live")]);
    let (config, am) = (live(json!({"accounts": disk})), manager(&json!([disk[1]])));
    disk[1]["upstream"] = json!("https://api.example.test/anthropic");
    reload(&disk, &config, &am).await;
    let mem = entries(&config);
    assert_eq!((mem[0].get("upstream"), &mem[1]["upstream"]), (None, &disk[1]["upstream"]));
}

/// The lists as a start makes them: entry 0 has no token and gets no account.
async fn started() -> (LiveConfig, Rc<AccountManager>) {
    let mut accounts = json!([
        {"name": "tokenless@example.com", "type": "oauth"},
        {"name": "first@example.com", "type": "oauth", "accessToken": "t-first", "refreshToken": "r-first", "expiresAt": 1000},
        {"name": "second@example.com", "type": "oauth", "accessToken": "t-second", "refreshToken": "r-second", "expiresAt": 1000},
    ]);
    ensure_account_ids(&mut accounts);
    let printed = capture();
    let resolved = resolve_accounts(&json!({"accounts": accounts})).await;
    drop(printed);
    (live(json!({"accounts": accounts})), manager(&json!(resolved)))
}

fn by_credential(am: &AccountManager, credential: &str) -> AccountRef {
    am.list().into_iter().find(|a| a.borrow().credential == credential).expect("the account is running")
}

/// Put new tokens on the entry of a running account; that entry.
fn refreshed_entry(config: &Live, am: &AccountManager, account: &AccountRef, access: &str) -> Value {
    let tokens = Tokens {
        access_token: Some(access.into()),
        refresh_token: Some("r".into()),
        expires_at: Some(6_000.0),
        ..Tokens::default()
    };
    let written = sync_refreshed_tokens(&mut config.borrow_mut()["accounts"], &am.list(), account.index(), &tokens);
    entries(config)[written.unwrap()].clone()
}

// js: account-pairing.test.js:167
#[tokio::test(flavor = "local")]
async fn an_account_admitted_from_disk_is_paired_with_the_entry_admitted_with_it() {
    let (config, am) = started().await;
    let mut disk = entries(&config);
    disk.as_array_mut().unwrap().push(json!({"name": "late@example.com", "type": "oauth", "accessToken": "t-late", "refreshToken": "r-late", "expiresAt": 5000}));
    reload(&disk, &config, &am).await;
    let late = by_credential(&am, "t-late");
    let entry = refreshed_entry(&config, &am, &late, "t-late-fresh");
    assert_eq!((entry["id"].as_str(), &entry["name"]), (late.borrow().id.as_deref(), &json!("late@example.com")));
    let holders = entries(&config).as_array().unwrap().iter().filter(|a| a["accessToken"] == "t-late-fresh").count();
    assert_eq!(holders, 1);
}

// js: account-pairing.test.js:193
#[tokio::test(flavor = "local")]
async fn a_copied_section_gets_an_id_of_its_own_before_its_account_is_built() {
    let (config, am) = started().await;
    let mut disk = entries(&config);
    let copy = with(&disk[1], json!({"name": "copy@example.com", "accessToken": "t-copy"}));
    disk.as_array_mut().unwrap().push(copy);
    reload(&disk, &config, &am).await;
    let copy = by_credential(&am, "t-copy");
    let mem = entries(&config);
    assert_ne!(copy.borrow().id.as_deref(), mem[1]["id"].as_str());
    let ids: HashSet<&str> = mem.as_array().unwrap().iter().map(|a| a["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), mem.as_array().unwrap().len());
    assert_eq!(refreshed_entry(&config, &am, &copy, "t-copy-fresh")["name"], "copy@example.com");
    assert_eq!(entries(&config)[1]["accessToken"], "t-first");
}

// ── Accounts that come and go ────────────────────────────────

/// What the TUI's removal of `b` has done when a reload arrives before its save.
fn removing(marked: bool) -> (Value, LiveConfig, Rc<AccountManager>) {
    let entry = |id: &str| with(&api_key(&format!("{id}@example.com"), &format!("k-{id}")), json!({"id": id}));
    let disk = json!([entry("a"), entry("b")]);
    let (config, am) = running(disk.clone());
    am.remove_account(1);
    config.borrow_mut()["accounts"].as_array_mut().unwrap().remove(1);
    if marked {
        mark_account_removed(&config, Some("b"));
    }
    (disk, config, am)
}

// js: sync-removed-in-flight.test.js:28
// js: sync-removed-in-flight.test.js:38
#[tokio::test(flavor = "local")]
async fn a_row_whose_removal_is_not_saved_yet_is_not_a_new_account() {
    let (disk, config, am) = removing(true);
    assert_eq!(reload(&disk, &config, &am).await.added, 0);
    assert_eq!((names(&am), entry_names(&config)), (vec!["a@example.com".into()], vec!["a@example.com".into()]));
    // Without the record the same row is one.
    let (disk, config, am) = removing(false);
    assert_eq!(reload(&disk, &config, &am).await.added, 1);
    assert_eq!(names(&am), ["a@example.com", "b@example.com"]);
}

/// A live account beside one that lost its credential file, as a start leaves them.
fn one_gone() -> (Value, LiveConfig, Rc<AccountManager>) {
    let mut disk = json!([
        api_key("live@example.com", "k"),
        {"name": "gone@example.com", "type": "oauth", "importFrom": "/nonexistent/creds.json"},
    ]);
    ensure_account_ids(&mut disk);
    let (config, am) = (live(json!({"accounts": disk})), manager(&json!([disk[0]])));
    (disk, config, am)
}

// js: reload-duplication.test.js:33
// js: reload-duplication.test.js:42
#[tokio::test(flavor = "local")]
async fn an_entry_without_a_credential_is_not_duplicated() {
    let _quiet = capture();
    let (disk, config, am) = one_gone();
    for _ in 0..5 {
        reload(&disk, &config, &am).await;
    }
    assert_eq!((entry_names(&config).len(), names(&am).len()), (2, 2));

    // A save in between carries the list to disk.
    let (mut disk, config, am) = one_gone();
    for _ in 0..4 {
        reload(&disk, &config, &am).await;
        disk = entries(&config);
    }
    assert_eq!((disk.as_array().unwrap().len(), names(&am).len()), (2, 2));
    assert_eq!(entry_names(&config), ["live@example.com", "gone@example.com"]);
}

// js: reload-duplication.test.js:59
#[tokio::test(flavor = "local")]
async fn an_entry_whose_credential_reappears_serves_after_a_reload() {
    let _quiet = capture();
    let (mut disk, config, am) = one_gone();
    reload(&disk, &config, &am).await;
    assert_eq!(entry_names(&config).len(), 2);
    let login = json!({"accessToken": "fresh-token", "refreshToken": "r", "expiresAt": now_ms() + HOUR});
    disk[1] = with(&without(&disk[1], "importFrom"), login);
    reload(&disk, &config, &am).await;
    assert_eq!(entry_names(&config).len(), 2);
    assert_eq!(by_credential(&am, "fresh-token").name(), "gone@example.com");
}

// js: reload-duplication.test.js:81
#[tokio::test(flavor = "local")]
async fn a_new_account_is_picked_up() {
    let _quiet = capture();
    let (mut disk, config, am) = one_gone();
    reload(&disk, &config, &am).await;
    let before = entry_names(&config).len();
    disk.as_array_mut().unwrap().push(api_key("new@example.com", "k2"));
    ensure_account_ids(&mut disk);
    assert_eq!(reload(&disk, &config, &am).await.added, 1);
    assert_eq!(entry_names(&config).len(), before + 1);
    assert!(names(&am).contains(&"new@example.com".into()));
}

fn login(name: &str) -> Value {
    json!({"id": format!("id-{name}"), "name": format!("{name}@x.com"), "type": "oauth", "accessToken": format!("t-{name}"),
        "refreshToken": "r", "expiresAt": now_ms() + HOUR, "accountUuid": format!("u-{name}")})
}

fn in_place(am: &AccountManager) -> bool {
    am.list().iter().enumerate().all(|(i, a)| a.index() == i as i64)
}

const NONE: Reloaded = Reloaded { added: 0, removed: 0 };

// js: reload-removes-absent.test.js:15
#[tokio::test(flavor = "local")]
async fn an_account_removed_on_disk_stops_serving() {
    let _quiet = capture();
    let (config, am) = running(json!([login("a"), login("b"), login("c")]));
    am.set_current_account(2);
    let done = reload(&json!([login("a"), login("c")]), &config, &am).await;
    assert_eq!(done, Reloaded { added: 0, removed: 1 });
    assert_eq!(
        (names(&am), entry_names(&config)),
        (vec!["a@x.com".into(), "c@x.com".into()], vec!["a@x.com".into(), "c@x.com".into()])
    );
    assert_eq!(am.account(am.current_index.get()).unwrap().name(), "c@x.com");
    assert!(in_place(&am));
}

// js: reload-removes-absent.test.js:32
#[tokio::test(flavor = "local")]
async fn the_entry_dropped_is_the_accounts_own() {
    let _quiet = capture();
    let dead = json!({"id": "id-dead", "name": "dead@x.com", "type": "oauth", "accountUuid": "u-dead@x.com"});
    let config = live(json!({"accounts": [login("a"), dead, login("b"), login("c")]}));
    let am = manager(&json!([login("a"), login("b"), login("c")]));
    let done = reload(&json!([login("a"), login("c")]), &config, &am).await;
    assert_eq!(done, Reloaded { added: 0, removed: 1 });
    let ids: Vec<_> = am.list().iter().map(|a| a.borrow().id.clone().unwrap()).collect();
    assert_eq!(ids, ["id-a", "id-c"]);
    assert_eq!(entry_names(&config), ["a@x.com", "dead@x.com", "c@x.com"]);
    assert!(in_place(&am));
}

// js: reload-removes-absent.test.js:51
#[tokio::test(flavor = "local")]
async fn an_account_whose_addition_is_not_saved_yet_stays() {
    let (config, am) = running(json!([login("a")]));
    config.borrow_mut()["accounts"].as_array_mut().unwrap().push(login("b"));
    am.add_account(&login("b"));
    mark_account_added(&config, Some("id-b"));
    assert_eq!(reload(&json!([login("a")]), &config, &am).await, NONE);
    assert_eq!(
        (names(&am), entry_names(&config)),
        (vec!["a@x.com".into(), "b@x.com".into()], vec!["a@x.com".into(), "b@x.com".into()])
    );
}

// js: reload-removes-absent.test.js:65
// js: reload-removes-absent.test.js:73
#[tokio::test(flavor = "local")]
async fn an_addition_is_reported_and_a_removal_in_flight_is_neither() {
    let disk = json!([login("a"), login("b")]);
    let (config, am) = running(json!([login("a")]));
    assert_eq!(reload(&disk, &config, &am).await, Reloaded { added: 1, removed: 0 });
    assert_eq!(names(&am), ["a@x.com", "b@x.com"]);

    let (config, am) = running(json!([login("a")]));
    mark_account_removed(&config, Some("id-b"));
    assert_eq!(reload(&disk, &config, &am).await, NONE);
    assert_eq!(names(&am), ["a@x.com"]);
}

#[tokio::test(flavor = "local")]
async fn a_row_that_is_no_object_is_passed_over() {
    let (config, am) = running(json!([login("a")]));
    assert_eq!(reload(&json!([null, "text", login("a")]), &config, &am).await, NONE);
    assert_eq!(names(&am), ["a@x.com"]);
}
