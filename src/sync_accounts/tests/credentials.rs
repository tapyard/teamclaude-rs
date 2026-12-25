//! Which credential a reload leaves the account with.

use super::*;
use crate::account_manager::ErrorReason;
use crate::account_refusal::AccountRefusal;

const YEAR: f64 = 365.0 * DAY;

/// Tokens handed to the listener that saves them.
fn persisted(am: &AccountManager) -> Rc<RefCell<Vec<Tokens>>> {
    let seen: Rc<RefCell<Vec<Tokens>>> = Rc::default();
    let sink = seen.clone();
    am.on_token_refresh.set(Rc::new(move |_, tokens, _| sink.borrow_mut().push(tokens.clone())));
    seen
}

// js: reload-keeps-error.test.js:15
// js: reload-keeps-error.test.js:25
#[tokio::test(flavor = "local")]
async fn only_another_token_brings_an_account_back_from_error() {
    let _quiet = capture();
    let entry = |token: &str| json!([{"name": "token-only@example.com", "type": "oauth", "accessToken": token, "expiresAt": now_ms() + HOUR}]);
    let rejected = || {
        let (config, am) = running(entry("t-1"));
        let (code, detail) = ("credential_rejected".into(), "rejected".into());
        am.account(0).unwrap().update(|a| {
            a.status = AccountStatus::Error;
            a.error_reason = Some(ErrorReason { code, detail, ..ErrorReason::default() });
        });
        (config, am)
    };
    let (config, am) = rejected();
    reload(&entry("t-1"), &config, &am).await;
    assert_eq!(am.account(0).unwrap().borrow().status, AccountStatus::Error);

    let (config, am) = rejected();
    reload(&entry("t-2"), &config, &am).await;
    let account = am.account(0).unwrap();
    assert_eq!((account.borrow().status, account.borrow().credential.as_str()), (AccountStatus::Active, "t-2"));
}

fn entry(fields: Value) -> Value {
    with(&json!({"id": "a", "name": "a@example.com", "type": "oauth", "accountUuid": "ua", "orgUuid": "oa"}), fields)
}

fn long_lived(extra: Value) -> Value {
    with(&entry(json!({"accessToken": "at-long", "expiresAt": now_ms() + YEAR, "longLived": true})), extra)
}

fn ordinary(extra: Value) -> Value {
    with(&entry(json!({"accessToken": "at-old", "refreshToken": "rt-old", "expiresAt": now_ms() + HOUR})), extra)
}

/// A login made while the server runs.
fn new_login() -> Value {
    ordinary(json!({"accessToken": "at-new", "refreshToken": "rt-new", "expiresAt": now_ms() + 8.0 * HOUR}))
}

// js: reload-refresh-less.test.js:24
// js: reload-refresh-less.test.js:39
#[tokio::test(flavor = "local")]
async fn only_a_long_lived_login_drops_the_refresh_token() {
    let (config, am) = running(json!([ordinary(json!({}))]));
    let saved = persisted(&am);
    reload(&json!([long_lived(json!({}))]), &config, &am).await;
    let account = am.account(0).unwrap();
    assert_eq!((account.borrow().credential.as_str(), account.borrow().long_lived), ("at-long", true));
    assert_eq!(account.borrow().refresh_token, None);
    assert_eq!(saved.borrow().iter().map(|t| t.refresh_token.clone()).collect::<Vec<_>>(), [None]);

    // A refresh token that is only missing on disk is no decision to drop it.
    let (config, am) = running(json!([ordinary(json!({}))]));
    let disk = entry(json!({"accessToken": "at-new", "expiresAt": now_ms() + 2.0 * HOUR}));
    reload(&json!([disk]), &config, &am).await;
    let account = am.account(0).unwrap();
    let a = account.borrow();
    assert_eq!((a.credential.as_str(), a.refresh_token.as_deref()), ("at-new", Some("rt-old")));
}

// js: reload-refresh-less.test.js:49
// js: reload-refresh-less.test.js:58
#[tokio::test(flavor = "local")]
async fn an_unchanged_long_lived_entry_rewrites_nothing() {
    for disk in [long_lived(json!({})), long_lived(json!({"refreshToken": "rt-stray"}))] {
        let (config, am) = running(json!([disk]));
        let saved = persisted(&am);
        reload(&json!([disk]), &config, &am).await;
        assert!(saved.borrow().is_empty());
        assert_eq!(am.account(0).unwrap().borrow().refresh_token, None);
    }
}

// js: reload-refresh-less.test.js:70
#[tokio::test(flavor = "local")]
async fn an_ordinary_login_replaces_a_long_lived_one_that_outlasts_it() {
    let (config, am) = running(json!([long_lived(json!({}))]));
    reload(&json!([new_login()]), &config, &am).await;
    let account = am.account(0).unwrap();
    let a = account.borrow();
    assert_eq!((a.credential.as_str(), a.refresh_token.as_deref(), a.long_lived), ("at-new", Some("rt-new"), false));
}

/// The row a save writes after a reload of `disk` into a server whose entry is `mem`.
async fn saved_after(mem: Value, am: &AccountManager, disk: &Value) -> Value {
    let config = live(json!({"accounts": [mem]}));
    let disk = json!([disk]);
    reload(&disk, &config, am).await;
    merge_accounts_for_save(&entries(&config), &am.list(), &disk, &HashSet::new())[0].clone()
}

// js: reload-refresh-less.test.js:84
// js: reload-refresh-less.test.js:99
// js: reload-refresh-less.test.js:114
#[tokio::test(flavor = "local")]
async fn a_save_after_the_reload_does_not_bring_the_old_source_back() {
    let _quiet = capture();
    let source = json!({"importFrom": "~/.claude/.credentials.json"});
    let long = long_lived(json!({}));
    let mem = ordinary(source.clone());
    let row = saved_after(mem.clone(), &manager(&json!([mem])), &long).await;
    assert_eq!(
        (row.get("importFrom"), &row["longLived"], &row["accessToken"]),
        (None, &json!(true), &json!("at-long"))
    );

    // The same for an account that was dropped at the start, its file being missing.
    let am = manager(&json!([]));
    let row = saved_after(entry(source), &am, &long).await;
    assert!(am.account(0).unwrap().borrow().long_lived);
    assert_eq!((row.get("importFrom"), &row["longLived"]), (None, &json!(true)));

    // And back: a mark put back would stop the account refreshing for good.
    let row = saved_after(long.clone(), &manager(&json!([long])), &new_login()).await;
    assert_eq!((row.get("longLived"), &row["refreshToken"]), (None, &json!("rt-new")));
}

/// One account running from an entry with `mem`, reloaded against its row with `over` over it: its refresh token and
/// that token's date.
async fn reloaded(mem: Value, over: Value) -> (String, Option<f64>) {
    let base = json!({"name": "a@example.com", "type": "oauth", "accessToken": "at-1", "refreshToken": "rt-1"});
    let mut mem = json!([with(&base, mem)]);
    ensure_account_ids(&mut mem);
    let (config, am) = running(mem.clone());
    reload(&json!([with(&mem[0], over)]), &config, &am).await;
    am.account(0).unwrap().with(|a| (a.refresh_token.clone().unwrap(), a.refresh_token_expires_at))
}

// js: refresh-token-expiry.test.js:269
// js: refresh-token-expiry.test.js:283
#[tokio::test(flavor = "local")]
async fn a_newer_login_brings_its_own_date_and_an_older_copy_nothing() {
    let at = now_ms();
    let login = |date: Value| json!({"accessToken": "at-login", "refreshToken": "rt-login", "expiresAt": at + 8.0 * HOUR, "refreshTokenExpiresAt": date});
    let mem = json!({"expiresAt": at + HOUR, "refreshTokenExpiresAt": at + 2.0 * DAY});
    assert_eq!(reloaded(mem.clone(), login(json!(at + 30.0 * DAY))).await, ("rt-login".into(), Some(at + 30.0 * DAY)));
    assert_eq!(reloaded(mem, login(Value::Null)).await, ("rt-login".into(), None));

    let mem = json!({"expiresAt": at + 8.0 * HOUR, "refreshTokenExpiresAt": at + 2.0 * DAY});
    let stale = json!({"accessToken": "at-stale", "refreshToken": "rt-stale", "expiresAt": at + HOUR,
        "refreshTokenExpiresAt": at + 30.0 * DAY});
    assert_eq!(reloaded(mem, stale).await, ("rt-1".into(), Some(at + 2.0 * DAY)));
}

// js: account-refusal.test.js:293
#[tokio::test(flavor = "local")]
async fn a_new_login_brings_a_refused_account_back_and_the_same_tokens_do_not() {
    let _quiet = capture();
    let login = |name: &str| {
        json!({"name": name, "type": "oauth", "accessToken": format!("{name}-token"), "refreshToken": format!("r{name}"),
            "expiresAt": now_ms() + HOUR})
    };
    let mut disk = json!([login("a"), login("b")]);
    ensure_account_ids(&mut disk);
    let (config, am) = running(disk.clone());
    let account = am.account(0).unwrap();
    let link = "https://claude.ai/restricted";
    let message = format!("Your account is on hold and can't use Claude Code. View details or appeal: {link}");
    am.mark_refused(&account, &AccountRefusal { code: "account_on_hold".into(), message, link: Some(link.into()) });
    reload(&disk, &config, &am).await;
    assert_eq!(account.borrow().error_reason.as_ref().unwrap().code, "account_on_hold");
    let login = json!({"accessToken": "a-login", "refreshToken": "ra-login", "expiresAt": now_ms() + 8.0 * HOUR});
    disk[0] = with(&disk[0], login);
    reload(&disk, &config, &am).await;
    // An account that is not in error has no reason to show.
    assert_eq!((account.borrow().status, account.borrow().credential.as_str()), (AccountStatus::Active, "a-login"));
}

#[tokio::test(flavor = "local")]
async fn a_rotated_api_key_ends_the_hold_of_the_old_one() {
    let printed = capture();
    let (config, am) = running(json!([api_key("k", "sk-old")]));
    am.mark_credential_rejected(0, "401");
    reload(&json!([api_key("k", "sk-new")]), &config, &am).await;
    let account = am.account(0).unwrap();
    assert_eq!((account.borrow().credential.as_str(), account.borrow().credential_rejected_until), ("sk-new", None));
    assert_eq!(printed.lines().last().unwrap(), "[TeamClaude] Updated API key for \"k\"");
}

#[tokio::test(flavor = "local")]
async fn an_imported_credential_is_read_again_and_a_missing_file_is_said() {
    let printed = capture();
    let dir = crate::support::TempDir::new();
    let creds = json!({"claudeAiOauth": {"accessToken": "at-file", "refreshToken": "r", "expiresAt": now_ms() + HOUR}});
    let path = dir.write("creds.json", js::stringify(&creds));
    let entry = json!({"name": "i", "type": "oauth", "importFrom": path.to_str().unwrap()});
    let am = manager(&json!([with(&entry, json!({"accessToken": "at-old", "refreshToken": "r0"}))]));
    let config = live(json!({"accounts": [entry]}));
    reload(&json!([entry]), &config, &am).await;
    assert_eq!(am.account(0).unwrap().borrow().credential, "at-file");
    std::fs::remove_file(&path).unwrap();
    reload(&json!([entry]), &config, &am).await;
    assert_eq!(am.account(0).unwrap().borrow().credential, "at-file");
    assert!(printed.text().contains("Re-import failed for \"i\": ENOENT"), "{}", printed.text());
}
