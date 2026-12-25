use std::cell::Cell;

use super::*;
use crate::account_manager::{AccountManager, ManagerOptions, make_account};
use crate::clock::now_ms;
use crate::config::live;
use crate::console::capture;
use crate::resolve_accounts::resolve_accounts;
use crate::support::{Gate, TempHome, eventually, within};

fn ids(accounts: &Value) -> Vec<&str> {
    rows(accounts).iter().map(|a| row_id(a).unwrap_or("")).collect()
}

fn names(accounts: &Value) -> Vec<&str> {
    rows(accounts).iter().map(|a| a["name"].as_str().unwrap()).collect()
}

fn merge(accounts: &Value, managed: &[AccountRef], disk: &Value) -> Value {
    merge_accounts_for_save(accounts, managed, disk, &HashSet::new())
}

fn tokens(access: &str, refresh: &str, expires_at: f64) -> Tokens {
    Tokens {
        access_token: Some(access.into()),
        refresh_token: Some(refresh.into()),
        expires_at: Some(expires_at),
        refresh_token_expires_at: None,
    }
}

fn account(id: &str, credential: &str, refresh: &str, expires_at: f64) -> AccountRef {
    AccountRef::new(Account {
        id: Some(id.into()),
        name: "a".into(),
        credential: credential.into(),
        refresh_token: Some(refresh.into()),
        expires_at: Some(expires_at),
        ..Account::default()
    })
}

// ── From a config to its running accounts and back ───────────

/// The two lists as a start makes them: entry 0 has no token and gets no account, so account 0 is entry 1.
async fn startup(entries: Value) -> (Value, Vec<AccountRef>) {
    let mut entries = entries;
    ensure_account_ids(&mut entries);
    let printed = capture();
    let resolved = resolve_accounts(&json!({"accounts": entries})).await;
    drop(printed);
    let manager = AccountManager::new(&resolved, json!(0.98), ManagerOptions::default());
    (entries, manager.list())
}

fn dropped_entry_ahead() -> Value {
    json!([
        {"name": "tokenless@example.com", "type": "oauth"},
        {"name": "first@example.com", "type": "oauth", "accessToken": "t-first", "refreshToken": "r-first", "expiresAt": 1000},
        {"name": "second@example.com", "type": "oauth", "accessToken": "t-second", "refreshToken": "r-second", "expiresAt": 1000},
    ])
}

fn access_tokens(accounts: &Value) -> Vec<Option<&str>> {
    rows(accounts).iter().map(|a| a["accessToken"].as_str()).collect()
}

// js: account-pairing.test.js:40
// js: account-pairing.test.js:82
#[tokio::test(flavor = "local")]
async fn a_refreshed_token_goes_onto_the_entry_its_account_came_from() {
    let (mut config, managed) = startup(dropped_entry_ahead()).await;
    let fresh = tokens("t-first-fresh", "r-first-fresh", 2_000.0);
    assert_eq!(sync_refreshed_tokens(&mut config, &managed, 0, &fresh), Some(1));
    assert_eq!(access_tokens(&config), [None, Some("t-first-fresh"), Some("t-second")]);

    managed[0].update(|a| a.id = Some("no-entry-holds-this".into()));
    let orphan = tokens("t-orphan", "r-orphan", 2_000.0);
    assert_eq!(sync_refreshed_tokens(&mut config, &managed, 0, &orphan), None);
    assert_eq!(access_tokens(&config), [None, Some("t-first-fresh"), Some("t-second")]);
}

// js: account-pairing.test.js:99
#[tokio::test(flavor = "local")]
async fn a_save_gives_each_account_its_own_tokens() {
    let (config, managed) = startup(dropped_entry_ahead()).await;
    managed[0].update(|a| a.credential = "t-first-live".into());
    managed[1].update(|a| a.credential = "t-second-live".into());
    let saved = merge(&config, &managed, &json!([]));
    assert_eq!(access_tokens(&saved), [None, Some("t-first-live"), Some("t-second-live")]);
}

// js: account-pairing.test.js:111
// js: account-pairing.test.js:124
// js: account-pairing.test.js:132
#[tokio::test(flavor = "local")]
async fn nothing_is_paired_without_an_id_on_both_sides() {
    let (mut config, managed) = startup(dropped_entry_ahead()).await;
    assert_eq!(config_index_for(&config, &managed, -1), None);
    assert_eq!(config_index_for(&config, &managed, 2), None);
    assert_eq!(config_index_for(&config, &managed, 1), Some(2));

    managed[0].update(|a| a.id = None);
    let mut nameless = config[1].clone();
    nameless["id"] = json!(null);
    assert_eq!(manager_account_for(&managed, &nameless), None);
    config[0]["id"] = json!(null);
    assert_eq!(config_index_for(&config, &managed, 0), None);
    assert_eq!(sync_refreshed_tokens(&mut config, &managed, 0, &tokens("t-nowhere", "r", 2_000.0)), None);
    assert_eq!(access_tokens(&config)[0], None);
}

// js: account-pairing.test.js:144
#[tokio::test(flavor = "local")]
async fn two_entries_alike_keep_their_own_accounts() {
    let twin = json!({"name": "user@example.com", "type": "oauth", "accountUuid": "uuid-a", "orgUuid": "org-a", "accessToken": "t", "refreshToken": "r", "expiresAt": 1000});
    let (mut config, managed) = startup(json!([twin, twin])).await;
    assert_eq!(sync_refreshed_tokens(&mut config, &managed, 1, &tokens("t-fresh", "r-fresh", 2_000.0)), Some(1));
    assert_eq!(access_tokens(&config), [Some("t"), Some("t-fresh")]);
    assert_eq!(sync_refreshed_tokens(&mut config, &managed, 0, &tokens("t-other", "r-other", 3_000.0)), Some(0));
    assert_eq!(access_tokens(&config), [Some("t-other"), Some("t-fresh")]);
}

// js: account-pairing.test.js:217
// js: account-pairing.test.js:229
#[tokio::test(flavor = "local")]
async fn a_save_keeps_what_only_the_disk_or_the_entry_knows() {
    let entry = |name: &str, t: &str| json!({"name": name, "type": "oauth", "accessToken": t, "refreshToken": "r", "expiresAt": 1000});
    let (config, managed) = startup(json!([entry("delegated", "t-a")])).await;
    let mut disk = config.clone();
    disk[0]["importFrom"] = json!("~/.claude/.credentials.json");
    let saved = merge(&config, &managed, &disk);
    assert_eq!(saved[0]["importFrom"], json!("~/.claude/.credentials.json"));
    assert_eq!(ids(&saved), ids(&config));

    let (config, mut managed) = startup(json!([entry("a@example.com", "t-a"), entry("b@example.com", "t-b")])).await;
    managed.remove(0);
    assert_eq!(access_tokens(&merge(&config, &managed, &json!([]))), [Some("t-a"), Some("t-b")]);
}

// ── Which tokens a save writes ───────────────────────────────

// js: save-credential-mirroring.test.js:10
// js: save-credential-mirroring.test.js:20
// js: save-credential-mirroring.test.js:29
// js: save-credential-mirroring.test.js:37
// js: save-credential-mirroring.test.js:45
#[test]
fn only_an_entry_that_holds_its_token_gets_the_live_one() {
    let key = json!([{"id": "i1", "name": "a", "type": "apikey", "apiKey": "k-old"}]);
    let saved = merge(&key, &[account("i1", "k-old", "r", 123.0)], &json!([]));
    assert_eq!(saved, key);
    let mut rotated = saved[0].clone();
    rotated["apiKey"] = json!("k-new");
    assert_eq!(make_account(&rotated, 0, None).credential, "k-new");

    let managed = [account("i1", "live-secret", "r", 123.0)];
    let delegated = json!([{"id": "i1", "name": "a", "type": "oauth", "importFrom": "~/.claude/.credentials.json"}]);
    assert_eq!(merge(&delegated, &managed, &json!([])), delegated);

    let ordinary = json!([{"id": "i1", "name": "a", "type": "oauth", "accessToken": "stale", "refreshToken": "old", "expiresAt": 1}]);
    let saved = &merge(&ordinary, &managed, &json!([]))[0];
    assert_eq!(Tokens::of(saved), tokens("live-secret", "r", 123.0));

    let gone = json!([{"id": "zz", "name": "gone", "type": "oauth", "accessToken": "kept"}]);
    assert_eq!(merge(&gone, &[], &json!([])), gone);
}

#[test]
fn an_unknown_token_or_date_is_written_as_null_and_the_order_of_keys_kept() {
    let config = json!([{"id": "i1", "name": "a", "type": "oauth", "accessToken": "at", "priority": 1}]);
    let managed = [AccountRef::new(Account {
        id: Some("i1".into()),
        credential: "at-2".into(),
        refresh_token_expires_at: Some(1_800_000_000_000.0),
        ..Account::default()
    })];
    let disk = json!([{"type": "oauth", "future": {"b": 1, "a": 2}, "id": "i1", "longLived": true, "name": "a", "refreshTokenExpiresAt": 5}]);
    assert_eq!(
        crate::js::stringify(&merge(&config, &managed, &disk)),
        "[{\"type\":\"oauth\",\"future\":{\"b\":1,\"a\":2},\"id\":\"i1\",\"name\":\"a\",\"refreshTokenExpiresAt\":1800000000000,\"accessToken\":\"at-2\",\"priority\":1,\"refreshToken\":null,\"expiresAt\":null}]"
    );
}

// js: account-ends-at.test.js:377
#[test]
fn the_end_time_on_disk_decides_both_ways() {
    const START: f64 = 1_899_374_400_000.0;
    let entry = |ends_at: Option<f64>| {
        let mut row = json!({"id": "a-id", "name": "a@example.com", "type": "oauth", "accessToken": "at", "refreshToken": "rt", "expiresAt": START});
        if let Some(at) = ends_at {
            row["endsAt"] = json!(at);
        }
        json!([row])
    };
    let managed = [account("a-id", "at", "rt", START)];
    assert_eq!(merge(&entry(None), &managed, &entry(Some(START)))[0]["endsAt"], json!(START));
    assert_eq!(merge(&entry(Some(START)), &managed, &entry(None))[0].get("endsAt"), None);
    // An entry without a row yet keeps its own.
    assert_eq!(merge(&entry(Some(START)), &managed, &json!([]))[0]["endsAt"], json!(START));
}

// ── Rows only the disk has ───────────────────────────────────

fn key_entry(id: &str, name: &str) -> Value {
    json!({"id": id, "name": name, "type": "apikey", "apiKey": "k"})
}

// js: save-disk-entries.test.js:18
// js: save-disk-entries.test.js:25
// js: save-disk-entries.test.js:38
// js: save-disk-entries.test.js:136
#[test]
fn a_row_another_process_added_is_kept_and_a_removed_one_is_not() {
    let memory = json!([key_entry("i1", "a")]);
    let disk = json!([key_entry("i1", "a"), key_entry("i2", "added-by-login")]);
    assert_eq!(names(&merge(&memory, &[], &disk)), ["a", "added-by-login"]);

    let config = live(json!({"accounts": memory}));
    mark_account_removed(&config, Some("i2"));
    let save =
        |disk: Value| merge_accounts_for_save(&config.borrow()["accounts"], &[], &disk, &removed_account_ids(&config));
    let doomed = json!([key_entry("i1", "a"), key_entry("i2", "doomed")]);
    assert_eq!(names(&save(doomed)), ["a"]);
    let both = json!([key_entry("i1", "a"), key_entry("i2", "doomed"), key_entry("i3", "new")]);
    assert_eq!(names(&save(both)), ["a", "new"]);
    let nameless =
        json!([{"name": "a", "type": "apikey", "apiKey": "k"}, {"name": "doomed", "type": "apikey", "apiKey": "k"}]);
    assert_eq!(names(&save(nameless)), ["a"]);
}

// js: save-disk-entries.test.js:50
// js: save-disk-entries.test.js:64
#[test]
fn the_records_end_with_the_save_and_are_never_written() {
    let config = live(json!({"accounts": [key_entry("i1", "a")], "proxy": {"port": 3456}}));
    let written = crate::js::stringify(&config.borrow());
    mark_account_removed(&config, Some("i2"));
    mark_account_removed(&config, None);
    mark_account_added(&config, Some("i3"));
    assert_eq!(crate::js::stringify(&config.borrow()), written);
    assert_eq!(removed_account_ids(&config), HashSet::from(["i2".to_string()]));
    assert_eq!(added_account_ids(&config), HashSet::from(["i3".to_string()]));
    clear_removed_account_ids(&config);
    clear_added_account_ids(&config);
    assert!(removed_account_ids(&config).is_empty() && added_account_ids(&config).is_empty());
    let back = json!([key_entry("i2", "back-again")]);
    assert_eq!(names(&merge_accounts_for_save(&json!([]), &[], &back, &removed_account_ids(&config))), ["back-again"]);
}

fn oauth(id: &str, name: &str) -> Value {
    json!({"id": id, "name": name, "type": "oauth", "accountUuid": format!("u-{name}"), "orgUuid": "o-1", "accessToken": format!("disk-{id}")})
}

// js: save-disk-entries.test.js:72
// js: save-disk-entries.test.js:91
// js: save-disk-entries.test.js:104
// js: save-disk-entries.test.js:125
#[test]
fn a_row_the_merge_used_is_not_appended_as_well() {
    let pre_id = json!([{"name": "a", "type": "apikey", "apiKey": "k"}]);
    assert_eq!(rows(&merge(&json!([key_entry("i1", "a")]), &[], &pre_id)).len(), 1);

    let managed = [account("x1", "live-a", "r-x1", 1.0), account("x2", "live-b", "r-x2", 1.0)];
    let memory = json!([oauth("x1", "a"), oauth("x2", "b")]);
    let saved = merge(&memory, &managed, &json!([oauth("y1", "a"), oauth("y2", "b")]));
    assert_eq!((names(&saved), ids(&saved)), (vec!["a", "b"], vec!["x1", "x2"]));
    assert_eq!(access_tokens(&saved), [Some("live-a"), Some("live-b")]);

    let twins = json!([oauth("x1", "p"), oauth("x2", "p")]);
    assert_eq!(ids(&merge(&twins, &[], &json!([oauth("y1", "p"), oauth("y2", "p")]))), ["x1", "x2"]);

    let added = json!([oauth("y1", "a"), oauth("y2", "added-by-login")]);
    assert_eq!(names(&merge(&json!([oauth("x1", "a")]), &[], &added)), ["a", "added-by-login"]);
}

fn with(mut row: Value, key: &str, value: &str) -> Value {
    row[key] = json!(value);
    row
}

// js: save-disk-entries.test.js:114
// js: save-disk-entries.test.js:154
// js: save-disk-entries.test.js:222
// js: save-disk-entries.test.js:235
#[test]
fn a_row_goes_to_the_entry_with_the_best_evidence() {
    let sources = |saved: &Value| -> Vec<Option<String>> {
        rows(saved).iter().map(|a| a["importFrom"].as_str().map(str::to_string)).collect()
    };
    let some = |s: &str| Some(s.to_string());

    let memory = json!([oauth("x1", "p"), oauth("x2", "p")]);
    let disk = json!([with(oauth("x2", "p"), "importFrom", "/second"), with(oauth("x1", "p"), "importFrom", "/first")]);
    assert_eq!(sources(&merge(&memory, &[], &disk)), [some("/first"), some("/second")]);

    let memory = json!([
        {"id": "x2", "name": "p@example.com", "type": "oauth", "accountUuid": "U", "orgUuid": "o1"},
        {"id": "x1", "name": "p@example.com", "type": "oauth"},
    ]);
    let disk = json!([
        {"id": "y0", "name": "p@example.com", "type": "oauth", "importFrom": "/hand-added"},
        {"id": "y1", "name": "p@example.com", "type": "oauth", "accountUuid": "U", "orgUuid": "o1", "importFrom": "/logged-in"},
    ]);
    let saved = merge(&memory, &[], &disk);
    assert_eq!(sources(&saved), [some("/logged-in"), some("/hand-added")]);
    assert_eq!(saved[1].get("accountUuid"), None);

    let memory = json!([{"id": "x1", "name": "p@example.com", "type": "oauth", "accountUuid": "U", "orgUuid": "O", "accessToken": "t"}]);
    let disk = json!([{"id": "y1", "name": "p@example.com", "type": "oauth", "accountUuid": "U", "orgName": "Acme", "importFrom": "/creds"}]);
    assert_eq!(sources(&merge(&memory, &[], &disk)), [some("/creds")]);

    let memory = json!([
        {"id": "x1", "name": "p@example.com", "type": "oauth", "accountUuid": "U", "accessToken": "t-legacy"},
        {"id": "x2", "name": "p@example.com (Acme)", "type": "oauth", "accountUuid": "U", "orgUuid": "O", "accessToken": "t-acme"},
    ]);
    let disk = json!([
        {"id": "y1", "name": "p@example.com (Acme)", "type": "oauth", "accountUuid": "U", "orgUuid": "O", "importFrom": "/acme-creds"},
        {"id": "y2", "name": "p@example.com", "type": "oauth", "accountUuid": "U"},
    ]);
    let saved = merge(&memory, &[], &disk);
    assert_eq!((ids(&saved), sources(&saved)), (vec!["x1", "x2"], vec![None, some("/acme-creds")]));
}

// js: save-disk-entries.test.js:173
#[test]
fn a_disk_without_a_list_has_no_rows() {
    for disk in [json!(null), json!("not a list"), json!({})] {
        assert_eq!(names(&merge(&json!([key_entry("i1", "a")]), &[], &disk)), ["a"], "{disk}");
    }
    let removed = HashSet::from(["i2".to_string()]);
    assert_eq!(merge_accounts_for_save(&json!([]), &[], &json!(null), &removed), json!([]));
}

// js: save-disk-entries.test.js:191
// js: save-disk-entries.test.js:203
#[test]
fn a_removed_row_is_claimed_by_nobody() {
    let removed = HashSet::from(["gone".to_string()]);
    let memory = json!([{"name": "p@example.com", "type": "oauth"}]);
    let disk =
        json!([{"id": "gone", "name": "p@example.com", "type": "oauth", "importFrom": "/removed-account-creds"}]);
    assert_eq!(merge_accounts_for_save(&memory, &[], &disk, &removed), memory);

    let memory = json!([{"id": "new", "name": "p@example.com", "type": "oauth", "accountUuid": "u1"}]);
    let disk = json!([
        {"id": "gone", "name": "p@example.com", "type": "oauth", "accountUuid": "u1", "importFrom": "/removed-account-creds"},
        {"id": "new", "name": "p@example.com", "type": "oauth", "accountUuid": "u1", "refreshToken": "r-new"},
    ]);
    let saved = merge_accounts_for_save(&memory, &[], &disk, &removed);
    assert_eq!(ids(&saved), ["new"]);
    assert_eq!((saved[0].get("importFrom"), &saved[0]["refreshToken"]), (None, &json!("r-new")));
}

// ── Rotations ────────────────────────────────────────────────

fn accepting(accept: &[&str], no_inline: Option<SourceMode>) -> PendingRotation {
    PendingRotation {
        tokens: tokens("at-2", "rt-2", 3.0),
        accept: accept.iter().map(|t| (*t).to_string()).collect(),
        no_inline,
    }
}

// js: config-lock-file.test.js:534
#[test]
fn a_rotation_is_written_only_onto_a_row_it_descends_from() {
    let pending = accepting(&["rt-0", "rt-1", "rt-2"], None);
    for held in ["rt-0", "rt-1", "rt-2"] {
        let mut row = json!({"refreshToken": held});
        assert!(apply_refreshed_tokens(&mut row, &pending), "{held}");
        assert_eq!(row["refreshToken"], json!("rt-2"));
    }
    let newer = json!({"refreshToken": "rt-relogin", "accessToken": "at-relogin"});
    let mut row = newer.clone();
    assert!(!apply_refreshed_tokens(&mut row, &pending));
    assert_eq!(row, newer);
    // From a row without a token of its own: only onto one that still has none, and the same source.
    let file = "~/.claude/.credentials.json";
    let pending = accepting(&["rt-2"], Some(SourceMode { import_from: Some(file.into()), long_lived: false }));
    let mut delegated = json!({"importFrom": file});
    assert!(apply_refreshed_tokens(&mut delegated, &pending));
    assert_eq!(delegated["refreshToken"], json!("rt-2"));
    assert!(!apply_refreshed_tokens(&mut json!({"refreshToken": "rt-relogin"}), &pending));
    let long_lived = json!({"accessToken": "year-token", "longLived": true});
    let mut row = long_lived.clone();
    assert!(!apply_refreshed_tokens(&mut row, &pending));
    assert_eq!(row, long_lived);
}

fn accepted(pending: &PendingRotation) -> Vec<&str> {
    let mut accept: Vec<&str> = pending.accept.iter().map(String::as_str).collect();
    accept.sort_unstable();
    accept
}

// js: token-persist-before-publish.test.js:409
#[test]
fn a_rotation_of_an_imported_entry_never_overwrites_a_later_credential() {
    let file = "~/.claude/.credentials.json";
    let row = json!({"id": "a-id", "importFrom": file});
    let baseline = rotation_baseline(Some(&row), None);
    let pending = pending_rotation(None, &baseline, tokens("at-1", "rt-1", 2.0));
    assert_eq!(pending.no_inline, Some(SourceMode { import_from: Some(file.into()), long_lived: false }));
    assert_eq!(accepted(&pending), ["rt-1"]);
    let mut untouched = row.clone();
    assert!(apply_refreshed_tokens(&mut untouched, &pending));
    // Its own earlier write is no obstacle either.
    let next = pending_rotation(Some(&pending), &baseline, tokens("at-2", "rt-2", 2.0));
    assert!(apply_refreshed_tokens(&mut untouched, &next));
    for later in [
        json!({"id": "a-id", "accessToken": "year", "longLived": true}),
        json!({"id": "a-id", "importFrom": file, "refreshToken": "rt-signin"}),
        json!({"id": "a-id", "importFrom": "/other/file.json"}),
    ] {
        let mut row = later.clone();
        assert!(!apply_refreshed_tokens(&mut row, &pending));
        assert_eq!(row, later);
    }
}

// js: token-persist-before-publish.test.js:508
#[test]
fn the_baseline_is_copied_when_the_rotation_begins() {
    let mut row = json!({"refreshToken": "rt-0"});
    let baseline = rotation_baseline(Some(&row), None);
    row["refreshToken"] = json!("rt-S");
    let pending = pending_rotation(None, &baseline, tokens("at", "rt-S", 1.0));
    assert_eq!(accepted(&pending), ["rt-0", "rt-S"]);
    assert_eq!(
        rotation_baseline(None, Some("rt-sent")),
        RotationBaseline { from: vec!["rt-sent".into()], no_inline: None }
    );
    assert_eq!(rotation_baseline(Some(&row), Some("rt-S")).from, ["rt-S"]);
}

// ── The persistence on a real file ───────────────────────────

/// The part of an `AccountManager` the persistence sees.
struct FakePool {
    accounts: RefCell<Vec<AccountRef>>,
    updated: RefCell<Vec<(i64, Tokens)>>,
}

impl FakePool {
    fn new(entries: &Value) -> Rc<Self> {
        let pool = Self { accounts: RefCell::default(), updated: RefCell::default() };
        rows(entries).iter().for_each(|entry| pool.add_account(entry));
        Rc::new(pool)
    }
}

impl TokenPool for FakePool {
    fn accounts(&self) -> Vec<AccountRef> {
        self.accounts.borrow().clone()
    }

    fn add_account(&self, entry: &Value) {
        let mut accounts = self.accounts.borrow_mut();
        let index = accounts.len() as i64;
        accounts.push(AccountRef::new(make_account(entry, index, None)));
    }

    fn update_account_tokens(&self, index: i64, tokens: &Tokens) {
        self.updated.borrow_mut().push((index, tokens.clone()));
    }
}

fn old_row() -> Value {
    json!({"id": "a-id", "name": "a", "type": "oauth", "accessToken": "at-old", "refreshToken": "rt-old", "expiresAt": 1000})
}

fn config_of(accounts: Value) -> Value {
    json!({"proxy": {"port": 1, "apiKey": "k"}, "upstreamProxy": false, "accounts": accounts})
}

struct Fixture {
    home: TempHome,
    pool: Rc<FakePool>,
    config: LiveConfig,
    persistence: Rc<TokenPersistence>,
    log: Rc<RefCell<Vec<String>>>,
    reloads: Rc<Cell<u32>>,
    /// Lets the next retry go.
    retry: Rc<RefCell<Gate>>,
}

/// A running server whose memory holds `memory` and whose file holds `disk`.
fn fixture(memory: Value, disk: Value) -> Fixture {
    let home = TempHome::new();
    home.write_config(&config_of(disk));
    let pool = FakePool::new(&memory);
    let config = live(config_of(memory));
    let log = Rc::new(RefCell::new(Vec::new()));
    let sink = log.clone();
    let reloads = Rc::new(Cell::new(0));
    let count = reloads.clone();
    let reload: ReloadFn = Rc::new(move || {
        count.set(count.get() + 1);
        Box::pin(async { Err(Error::new("no such luck")) })
    });
    let retry: Rc<RefCell<Gate>> = Rc::default();
    let pause = retry.clone();
    let persistence = TokenPersistence::new(
        pool.clone(),
        config.clone(),
        reload,
        Some(Rc::new(move |line| sink.borrow_mut().push(line.to_string()))),
        |options| {
            options.log = Rc::new(|_| {});
            options.sleep = Rc::new(move |_| {
                let gate = Gate::new();
                pause.replace(gate.clone());
                Box::pin(async move { gate.opened().await })
            });
        },
    );
    Fixture { home, pool, config, persistence, log, reloads, retry }
}

#[tokio::test(flavor = "local")]
async fn installed_tokens_are_saved_over_the_row_with_the_old_token() {
    let f = fixture(json!([old_row()]), json!([old_row()]));
    assert!(f.persistence.installed(5, &Tokens::default()).is_none());
    let fresh = tokens("at-S", "rt-S", now_ms() + 3_600_000.0);
    let saved = f.persistence.installed(0, &fresh).unwrap();
    assert_eq!(within("the save", saved).await, WriteOutcome::Committed);
    assert_eq!(Tokens::of(&f.home.read_config()["accounts"][0]), fresh);
    assert_eq!(Tokens::of(&f.config.borrow()["accounts"][0]), fresh);
}

#[tokio::test(flavor = "local")]
async fn a_granted_pair_is_on_disk_when_its_save_is_reported() {
    let f = fixture(
        json!([old_row()]),
        json!([old_row(), {"id": "b-id", "name": "b", "type": "apikey", "apiKey": "k"}, null, "text"]),
    );
    let account = f.pool.accounts()[0].clone();
    let write = f.persistence.persist(&account, &tokens("at-new", "rt-new", 5.0), "rt-old");
    assert_eq!(within("the save", write.first).await, WriteOutcome::Committed);
    assert_eq!(f.home.read_config()["accounts"][0]["refreshToken"], json!("rt-new"));
    // The account another process had added is served from here on.
    assert_eq!(f.pool.accounts().iter().map(AccountRef::name).collect::<Vec<_>>(), ["a", "b"]);
    assert_eq!(ids(&f.config.borrow()["accounts"]), ["a-id", "b-id"]);
}

#[tokio::test(flavor = "local")]
async fn a_row_being_removed_is_not_taken_in_and_a_copied_id_is_replaced() {
    let copy = json!({"id": "a-id", "name": "copy", "type": "apikey", "apiKey": "k"});
    let mut memory = old_row();
    memory["id"] = json!("other");
    // The rows differ from the entry in memory, and the first has the id of nobody here.
    let f = fixture(
        json!([memory, {"id": "a-id", "name": "mine", "type": "apikey", "apiKey": "m"}]),
        json!([
            memory, copy, {"id": "gone", "name": "removed", "type": "apikey", "apiKey": "k"},
        ]),
    );
    mark_account_removed(&f.config, Some("gone"));
    let account = f.pool.accounts()[0].clone();
    within("the save", f.persistence.persist(&account, &tokens("at", "rt", 5.0), "rt-old").last).await;
    let config = f.config.borrow();
    assert_eq!(names(&config["accounts"]), ["a", "mine", "copy"]);
    let minted = ids(&config["accounts"])[2].to_string();
    assert_ne!(minted, "a-id");
    assert_eq!(f.pool.accounts()[2].borrow().id.as_deref(), Some(minted.as_str()));
    assert_eq!(ids(&f.home.read_config()["accounts"]), ["other", &minted, "gone"], "the file has the same id");
}

#[tokio::test(flavor = "local")]
async fn a_save_that_meets_another_credential_keeps_it_and_hands_it_over() {
    let mut signed_in = old_row();
    signed_in["accessToken"] = json!("at-signin");
    signed_in["refreshToken"] = json!("rt-signin");
    let f = fixture(json!([old_row()]), json!([signed_in]));
    let before = f.home.dir.read("config.json");
    let account = f.pool.accounts()[0].clone();
    let write = f.persistence.persist(&account, &tokens("at-new", "rt-new", 5.0), "rt-old");
    assert_eq!(within("the save", write.last).await, WriteOutcome::Superseded);
    assert_eq!(f.home.dir.read("config.json"), before);
    assert_eq!(
        *f.log.borrow(),
        [format!(
            "[TeamRouter] Refreshed token for \"a\" not saved: its row in {} now holds a different credential (signed in or imported again?), which is kept",
            get_config_path().display()
        )]
    );
    f.persistence.superseded(&account);
    assert_eq!(*f.pool.updated.borrow(), [(0, tokens("at-signin", "rt-signin", 1000.0))]);
    assert_eq!(f.reloads.get(), 0);
    // Nothing is known of a second one: then the file is read again.
    f.persistence.superseded(&account);
    eventually("the failed reload to be said", || f.log.borrow().len() == 2).await;
    assert_eq!(f.log.borrow()[1], "[TeamRouter] Reload after a superseded refresh failed: no such luck");
    assert_eq!((f.reloads.get(), f.pool.updated.borrow().len()), (1, 1));
}

#[tokio::test(flavor = "local")]
async fn without_a_row_the_pair_is_kept_and_retried_until_the_account_leaves() {
    let mut other = old_row();
    other["id"] = json!("other-id");
    other["name"] = json!("other");
    let f = fixture(json!([old_row()]), json!([other]));
    let account = f.pool.accounts()[0].clone();
    let write = f.persistence.persist(&account, &tokens("at-new", "rt-new", 5.0), "rt-old");
    assert_eq!(within("the first attempt", write.first).await, WriteOutcome::Pending);
    let first_pause = f.retry.borrow().clone();
    first_pause.open();
    eventually("a second pause", || !f.retry.borrow().is_open()).await;
    assert_eq!(f.persistence.writer.pending_keys(), std::slice::from_ref(&account));
    let said = f.log.borrow().clone();
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].starts_with("[TeamRouter] ERROR: the refreshed token of \"a\" cannot be saved: no row in "));
    f.pool.accounts.borrow_mut().retain(|a| *a != account);
    f.retry.borrow().open();
    assert_eq!(within("the drop", write.last).await, WriteOutcome::Superseded);
    within("the writer to settle", f.persistence.writer.idle()).await;
}

// js: token-persist-before-publish.test.js:243
#[tokio::test(flavor = "local")]
async fn a_newer_rotation_carries_the_baseline_of_the_one_it_replaces() {
    let written = Rc::new(RefCell::new(Vec::new()));
    let (sink, fail_first) = (written.clone(), Cell::new(true));
    let mut options = RetryOptions::new(|key: &&str| (*key).to_string());
    options.log = Rc::new(|_| {});
    options.sleep = Rc::new(|_| Box::pin(std::future::pending()));
    let writer = RetryingWriter::new(
        move |_: &'static str, rotation: PendingRotation| {
            let failed = fail_first.replace(false);
            if !failed {
                sink.borrow_mut().push(rotation);
            }
            Box::pin(async move { if failed { Err(Error::new("EIO")) } else { Ok(WriteOutcome::Committed) } })
        },
        options,
    );
    let rotate = |from: &str, to: &str| {
        let baseline = rotation_baseline(Some(&json!({"refreshToken": from})), None);
        let tokens = tokens("at", to, 1.0);
        writer.write_and_report("a", |pending| pending_rotation(pending, &baseline, tokens))
    };
    let one = rotate("rt-0", "rt-1");
    assert_eq!(one.first.await, WriteOutcome::Pending);
    let two = rotate("rt-1", "rt-2");
    assert_eq!(one.last.await, WriteOutcome::Coalesced);
    assert_eq!(within("the second write", two.last).await, WriteOutcome::Committed);
    assert_eq!(written.borrow().len(), 1);
    // The disk may still hold the first baseline.
    assert_eq!(accepted(&written.borrow()[0]), ["rt-0", "rt-1", "rt-2"]);
}

// ── What a hand edit leaves behind ───────────────────────────

#[test]
fn a_date_nobody_can_read_stays_as_the_file_states_it() {
    let entries = json!([{"id": "1", "name": "a", "type": "oauth", "accessToken": "t", "refreshToken": "r", "expiresAt": "soon"}]);
    let running = [AccountRef::new(make_account(&entries[0], 0, None))];
    running[0].update(|a| a.credential = "t-2".into());
    let saved = merge(&entries, &running, &entries);
    assert_eq!((&saved[0]["accessToken"], &saved[0]["expiresAt"]), (&json!("t-2"), &json!("soon")));
}

#[test]
fn a_priority_written_as_text_is_that_number() {
    let priority =
        |value: Value| make_account(&json!({"name": "k", "type": "apikey", "priority": value}), 0, None).priority;
    let read = [json!("100"), json!(7), json!("-1"), json!("last"), Value::Null].map(priority);
    assert_eq!(read, [100.0, 7.0, -1.0, 0.0, 0.0]);
}
