//! Why an account is in error, on hold, and what a restart keeps of it.

use std::cell::Cell;

use super::*;
use crate::account_id::ensure_account_ids;
use crate::account_pairing::{merge_accounts_for_save, sync_refreshed_tokens};
use crate::account_refusal::AccountRefusal;
use crate::console;
use crate::error::Error;
use crate::js;
use crate::support::{FakeUpstream, Reply, TempHome};

const HOLD_TEXT: &str =
    "Your account is on hold and can't use Claude Code. View details or appeal: https://claude.ai/restricted";
const NO_REFRESH: &str = "upstream rejected its token (401) and it has no refresh token";

fn expiring(extra: Value) -> Value {
    let mut entry = oauth(
        "a",
        json!({"accessToken": "at-secret-value", "refreshToken": "rt-secret-value",
        "expiresAt": now_ms() - 1000.0}),
    );
    for (key, value) in extra.as_object().unwrap() {
        entry[key] = value.clone();
    }
    entry
}

/// The one account whose refresh fails with this.
fn failing(error: impl Fn() -> Error + 'static, calls: &Rc<Cell<usize>>) -> Rc<AccountManager> {
    let calls = calls.clone();
    let refresh: RefreshFn = Rc::new(move |_, _| {
        calls.set(calls.get() + 1);
        Box::pin(std::future::ready(Err(error())))
    });
    let options = ManagerOptions { refresh_fn: Some(refresh), ..Default::default() };
    manager_with(json!([expiring(json!({}))]), json!(0.98), options)
}

fn rejected(status: u16) -> Error {
    Error::new(format!("Token refresh failed ({status}): {{\"error\":\"invalid_grant\"}}")).with_status(status)
}

fn reason_of(m: &AccountManager) -> Option<ErrorReason> {
    m.account(0).unwrap().borrow().error_reason.clone()
}

fn status_of(m: &AccountManager) -> AccountStatus {
    m.account(0).unwrap().borrow().status
}

// js: error-reason.test.js:23
// js: error-reason.test.js:60
#[tokio::test(flavor = "local")]
async fn a_rejected_refresh_leaves_its_reason_and_a_transient_failure_none() {
    let before = now_ms();
    let m = failing(|| rejected(400), &Rc::default());
    m.ensure_token_fresh(0, false).await;
    assert_eq!(status_of(&m), AccountStatus::Error);
    let reason = reason_of(&m).unwrap();
    assert_eq!((reason.code.as_str(), reason.remedy.as_str()), ("refresh_rejected", "teamclaude login"));
    assert_eq!(reason.detail, "upstream rejected its refresh token (400)");
    assert!(reason.since >= before && !format!("{reason:?}").contains("secret-value"));

    let m = failing(|| rejected(503), &Rc::default());
    m.ensure_token_fresh(0, false).await;
    assert_eq!(reason_of(&m), None);
}

// js: error-reason.test.js:37
// js: error-reason.test.js:45
// js: long-lived-account.test.js:49
#[test]
fn a_401_with_nothing_to_refresh_names_the_right_login() {
    let printed = console::capture();
    for (extra, remedy) in [
        (json!({"refreshToken": null}), "teamclaude login"),
        (json!({"refreshToken": null, "provider": "codex", "accountId": "acct"}), "teamclaude login --codex"),
        (json!({"longLived": true}), "teamclaude login --long-lived"),
    ] {
        let m = manager(json!([oauth("a", extra)]));
        m.mark_credential_rejected(0, NO_REFRESH);
        let reason = reason_of(&m).unwrap();
        assert_eq!((reason.code.as_str(), reason.detail.as_str()), ("credential_rejected", NO_REFRESH));
        assert_eq!(reason.remedy, remedy);
        assert!(printed.lines().last().unwrap().ends_with(&format!("run: {remedy}")));
    }
}

fn restart(m: &AccountManager, entry: &Value) -> Rc<AccountManager> {
    let saved = js::stringify(&m.export_quota_state());
    assert!(!saved.contains("secret-value"), "no token in the state file");
    let restarted = manager(json!([entry]));
    restarted.restore_quota_state(&js::parse(&saved).unwrap());
    restarted
}

// js: error-reason.test.js:134
// js: error-reason.test.js:156
// js: error-reason.test.js:165
#[test]
fn a_rejected_token_stays_rejected_over_a_restart_and_a_new_one_does_not() {
    let entry = expiring(json!({"refreshToken": null, "expiresAt": 4e12}));
    let m = manager(json!([entry]));
    m.mark_credential_rejected(0, NO_REFRESH);
    let after = restart(&m, &entry);
    assert_eq!((status_of(&after), reason_of(&after)), (AccountStatus::Error, reason_of(&m)));
    let mut signed_in = entry.clone();
    signed_in["accessToken"] = json!("at-new-value");
    let after = restart(&m, &signed_in);
    assert_eq!((status_of(&after), reason_of(&after)), (AccountStatus::Active, None));

    let m = manager(json!([entry]));
    let refusal = AccountRefusal { code: "account_on_hold".into(), message: "on hold".into(), link: None };
    m.mark_refused(&m.account(0).unwrap(), &refusal);
    assert_eq!(status_of(&m), AccountStatus::Error);
    assert_eq!(status_of(&restart(&m, &entry)), AccountStatus::Active);
}

// js: error-reason.test.js:148
#[tokio::test(flavor = "local")]
async fn a_dead_refresh_token_is_not_sent_after_a_restart_either() {
    let m = failing(|| rejected(400), &Rc::default());
    m.ensure_token_fresh(0, false).await;
    let after = restart(&m, &expiring(json!({})));
    assert_eq!((status_of(&after), reason_of(&after).unwrap().code), (AccountStatus::Error, "refresh_rejected".into()));
    let account = after.account(0).unwrap();
    assert_eq!(account.borrow().dead_refresh_token.as_deref(), Some("rt-secret-value"));
}

fn on_hold() -> Error {
    let mut err = Error::new("Token refresh failed (400)").with_status(400);
    err.extra.insert("appealUrl".into(), json!("https://claude.ai/restricted"));
    err
}

// js: refresh-account-on-hold.test.js:136
// js: refresh-account-on-hold.test.js:149
#[tokio::test(flavor = "local")]
async fn a_hold_found_on_refresh_keeps_its_own_reason() {
    let calls = Rc::default();
    let m = failing(on_hold, &calls);
    m.ensure_token_fresh(0, false).await;
    let is_held = || {
        let reason = reason_of(&m).unwrap();
        assert_eq!((status_of(&m), reason.code.as_str()), (AccountStatus::Error, "account_on_hold"));
        assert_eq!((reason.detail.as_str(), reason.remedy.as_str()), (HOLD_TEXT, "teamclaude login"));
    };
    is_held();
    m.ensure_token_fresh(0, true).await;
    is_held();
    let again = Tokens {
        access_token: Some("at-new".into()),
        refresh_token: Some("rt-secret-value".into()),
        expires_at: Some(now_ms() + HOUR),
        refresh_token_expires_at: None,
    };
    m.update_account_tokens(0, &again);
    m.ensure_token_fresh(0, true).await;
    is_held();
    assert_eq!(calls.get(), 1);
}

// js: refresh-account-on-hold.test.js:65
// js: refresh-account-on-hold.test.js:112
#[tokio::test(flavor = "local")]
async fn a_hold_the_token_endpoint_answers_is_read_in_every_shape() {
    let _home = TempHome::new();
    const HELD: &str = "account_on_hold";
    const DEFAULT: &str = "https://claude.ai/restricted";
    let own = |place: &str| format!("https://support.anthropic.com/{place}");
    let flat = |code: &str| json!({"error": code, "error_description": HELD, "error_uri": DEFAULT});
    for (code, body, link) in [
        (400, flat("invalid_grant"), DEFAULT.to_string()),
        (403, flat("access_denied"), DEFAULT.to_string()),
        (
            400,
            json!({"type": "error", "error": {"type": "invalid_grant", "error_description": HELD, "error_uri": own("appeal")}}),
            own("appeal"),
        ),
        (
            403,
            json!({"type": "error", "error": {"type": "access_denied"}, "error_description": HELD, "error_uri": own("beside")}),
            own("beside"),
        ),
        (
            401,
            json!({"type": "error", "error": {"type": "invalid_grant", "error_description": HELD}}),
            DEFAULT.to_string(),
        ),
        (
            400,
            json!({"type": "error", "error": {"type": "invalid_grant", "error_description": HELD, "error_uri": own("inside")},
                "error_description": "other", "error_uri": own("beside")}),
            own("inside"),
        ),
    ] {
        let answer = body.clone();
        let endpoint = FakeUpstream::start(move |_| Reply::json(code, &answer)).await;
        let url = endpoint.url();
        let refresh = real(move |token, options: crate::oauth::RefreshOptions| {
            let options = crate::oauth::RefreshOptions { endpoint: Some(url.clone()), ..options };
            async move { refresh_access_token(&token, options).await }
        });
        let options = ManagerOptions { refresh_fn: Some(refresh), ..Default::default() };
        let m = manager_with(json!([expiring(json!({}))]), json!(0.98), options);
        m.ensure_token_fresh(0, false).await;
        m.ensure_token_fresh(0, true).await;
        let reason = reason_of(&m).unwrap();
        assert_eq!((status_of(&m), reason.code.as_str()), (AccountStatus::Error, HELD), "{body}");
        assert_eq!((reason.link, endpoint.requests().len()), (Some(link), 1), "{body}");
        assert_eq!(m.account(0).unwrap().borrow().dead_refresh_token.as_deref(), Some("rt-secret-value"));
    }
}

/// A manager over these entries whose refreshed tokens go onto them, as the server wires it.
fn wired(mut entries: Value, refresh: Option<RefreshFn>) -> (Rc<AccountManager>, Rc<RefCell<Value>>) {
    ensure_account_ids(&mut entries);
    let options = ManagerOptions { refresh_fn: refresh, ..Default::default() };
    let m = manager_with(entries.clone(), json!(0.98), options);
    let config = Rc::new(RefCell::new(entries));
    let (rows, pool) = (config.clone(), Rc::downgrade(&m));
    m.on_token_refresh.set(Rc::new(move |index, tokens, _| {
        let pool = pool.upgrade().unwrap();
        sync_refreshed_tokens(&mut rows.borrow_mut(), &pool.list(), index, tokens);
    }));
    (m, config)
}

// js: refresh-token-expiry.test.js:223
// js: account-pairing.test.js:60
#[tokio::test(flavor = "local")]
async fn a_refresh_reaches_the_entry_of_its_account_with_the_date_kept() {
    let held = now_ms() + 6.0 * DAY;
    let refresh: RefreshFn = Rc::new(move |_, _| {
        Box::pin(async move {
            Ok(Tokens {
                access_token: Some("at-2".into()),
                refresh_token: Some("rt-2".into()),
                expires_at: Some(4e12),
                refresh_token_expires_at: Some(held + 30.0 * DAY),
            })
        })
    });
    let entries = json!([
        api_key("other", json!({})),
        expiring(json!({"name": "due", "refreshToken": "rt-1", "refreshTokenExpiresAt": held})),
    ]);
    let (m, config) = wired(entries, Some(refresh));
    m.ensure_token_fresh(1, false).await;
    let config = config.borrow();
    assert_eq!((&config[1]["refreshToken"], config[1]["refreshTokenExpiresAt"].as_f64()), (&json!("rt-2"), Some(held)));
    assert_eq!(config[0].get("refreshToken"), None);
    let mut disk = config.clone();
    disk[1]["refreshToken"] = json!("rt-1");
    disk[1]["refreshTokenExpiresAt"] = json!(held + 99.0 * DAY);
    let saved = merge_accounts_for_save(&config, &m.list(), &disk, &Default::default());
    assert_eq!((&saved[1]["refreshToken"], saved[1]["refreshTokenExpiresAt"].as_f64()), (&json!("rt-2"), Some(held)));
}

// js: refresh-token-expiry.test.js:243
// js: account-ends-at.test.js:363
#[test]
fn a_sign_in_is_saved_without_the_old_date_and_with_the_end_time_as_written() {
    let written = "2030-03-10T12:00:00Z";
    let (m, config) =
        wired(json!([oauth("a", json!({"refreshTokenExpiresAt": now_ms() + 2.0 * DAY, "endsAt": written}))]), None);
    let login = Tokens {
        access_token: Some("at-login".into()),
        refresh_token: Some("rt-login".into()),
        expires_at: Some(4e12),
        refresh_token_expires_at: None,
    };
    m.update_account_tokens(0, &login);
    let config = config.borrow();
    assert_eq!(config[0].get("refreshTokenExpiresAt"), None);
    let mut disk = config.clone();
    disk[0]["refreshTokenExpiresAt"] = json!(now_ms() + 2.0 * DAY);
    let saved = merge_accounts_for_save(&config, &m.list(), &disk, &Default::default());
    assert_eq!((&saved[0]["refreshToken"], saved[0].get("refreshTokenExpiresAt")), (&json!("rt-login"), None));
    assert_eq!(saved[0]["endsAt"], json!(written));
    assert_eq!(m.account(0).unwrap().borrow().ends_at, Some(js::date::parse(written)));
}
