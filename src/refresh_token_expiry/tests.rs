use super::*;
use crate::account_manager::{AccountManager, ManagerOptions};
use crate::clock;
use crate::codex_auth::credentials_from_token_response;
use crate::oauth::token_pair_from_response;

const NOW: f64 = 1_700_000_000_000.0;
const H: f64 = 3_600_000.0;
const DAY: f64 = 24.0 * H;

fn stated(body: Value) -> Option<f64> {
    refresh_token_expiry_from_response(&body, NOW)
}

fn pair(body: Value) -> Tokens {
    token_pair_from_response(&body, None, NOW).unwrap()
}

fn tokens(access: &str, refresh: &str, expires_at: f64) -> Tokens {
    Tokens {
        access_token: Some(access.into()),
        refresh_token: Some(refresh.into()),
        expires_at: Some(expires_at),
        refresh_token_expires_at: None,
    }
}

fn dated(tokens: &Tokens, at: Option<f64>) -> Tokens {
    Tokens { refresh_token_expires_at: at, ..tokens.clone() }
}

// js: refresh-token-expiry.test.js:30
// js: refresh-token-expiry.test.js:35
// js: refresh-token-expiry.test.js:43
#[test]
fn a_stated_lifetime_is_read_in_either_spelling() {
    assert_eq!(stated(json!({"refresh_token_expires_in": 30 * 86400})), Some(NOW + 30.0 * DAY));
    assert_eq!(stated(json!({"refresh_token_expires_in": "86400"})), Some(NOW + DAY));
    let at = NOW + 12.0 * DAY;
    for value in [json!(at / 1000.0), json!(at), json!(js::to_string(at / 1000.0)), json!(date::iso_string(at))] {
        assert_eq!(stated(json!({"refresh_token_expires_at": value})), Some(at), "{value}");
    }
    let both = json!({"refresh_token_expires_in": 10 * 86400, "refresh_token_expires_at": (NOW + 3.0 * DAY) / 1000.0});
    assert_eq!(stated(both), Some(NOW + 3.0 * DAY));
}

// js: refresh-token-expiry.test.js:48
#[test]
fn a_sign_in_that_states_no_lifetime_is_dated_30_days_out() {
    assert_eq!(ASSUMED_SIGN_IN_LIFETIME_MS, 30.0 * DAY);
    let silent = pair(json!({"access_token": "a", "refresh_token": "r", "expires_in": 28800}));
    assert_eq!(silent.refresh_token_expires_at, None);
    assert_eq!(sign_in_refresh_token_expiry(silent.clone(), NOW), dated(&silent, Some(NOW + 30.0 * DAY)));
    let stated = pair(json!({"access_token": "a", "refresh_token": "r", "refresh_token_expires_in": 7 * 86400}));
    assert_eq!(sign_in_refresh_token_expiry(stated, NOW).refresh_token_expires_at, Some(NOW + 7.0 * DAY));
    // No refresh token, nothing to lapse.
    let bare = Tokens { access_token: Some("a".into()), expires_at: Some(NOW + H), ..Tokens::default() };
    assert_eq!(sign_in_refresh_token_expiry(bare.clone(), NOW), bare);
}

// js: refresh-token-expiry.test.js:63
// js: refresh-token-expiry.test.js:516
#[test]
fn a_refresh_that_succeeds_after_the_held_date_drops_it() {
    let signed_in = sign_in_refresh_token_expiry(tokens("a", "r", NOW + H), NOW);
    let refreshed = tokens("b", "r2", NOW + 31.0 * DAY + H);
    let after = |days: f64| {
        with_family_expiry(signed_in.refresh_token_expires_at, refreshed.clone(), NOW + days * DAY)
            .refresh_token_expires_at
    };
    assert_eq!(after(29.0), Some(NOW + 30.0 * DAY));
    assert_eq!(after(31.0), None);

    let now = date::parse("2026-11-16T00:00:00Z");
    let fresh = tokens("a", "r2", now + H);
    let late = dated(&fresh, Some(now + 30.0 * DAY));
    for (held, answered, expected) in [
        (now - DAY, &fresh, None),
        (now - DAY, &late, Some(now + 30.0 * DAY)),
        // A date still ahead is kept against a later one.
        (now + DAY, &late, Some(now + DAY)),
    ] {
        assert_eq!(with_family_expiry(Some(held), answered.clone(), now).refresh_token_expires_at, expected);
    }
}

// js: refresh-token-expiry.test.js:72
#[test]
fn an_answer_that_states_nothing_believable_yields_no_date() {
    for body in [
        json!(null),
        json!("text"),
        json!({}),
        json!({"expires_in": 28800}),
        json!({"refresh_token_expires_in": 0}),
        json!({"refresh_token_expires_in": -5}),
        json!({"refresh_token_expires_in": "Infinity"}),
        json!({"refresh_token_expires_in": "soon"}),
        json!({"refresh_token_expires_in": ""}),
        json!({"refresh_token_expires_in": true}),
        json!({"refresh_token_expires_in": {}}),
        json!({"refresh_token_expires_in": 11_i64 * 365 * 86400}),
        json!({"refresh_token_expires_at": 0}),
        json!({"refresh_token_expires_at": -1}),
        json!({"refresh_token_expires_at": "not a date"}),
        json!({"refresh_token_expires_at": null}),
        json!({"refresh_token_expires_at": []}),
        json!({"refresh_token_expires_at": (NOW - 2.0 * DAY) / 1000.0}),
        json!({"refresh_token_expires_at": NOW + 11.0 * 365.0 * DAY}),
        json!({"refresh_token_expires_at": date::iso_string(NOW - 40.0 * DAY)}),
    ] {
        assert_eq!(stated(body.clone()), None, "{body}");
    }
    // A clock a few minutes off must not erase a date.
    assert_eq!(stated(json!({"refresh_token_expires_at": NOW - H})), Some(NOW - H));
}

// js: refresh-token-expiry.test.js:101
// js: refresh-token-expiry.test.js:110
#[test]
fn a_token_answer_carries_the_date_only_when_it_states_one() {
    assert_eq!(
        pair(json!({"access_token": "at", "refresh_token": "rt", "expires_in": 600})),
        tokens("at", "rt", NOW + 600_000.0)
    );
    let answer =
        json!({"access_token": "at", "refresh_token": "rt", "expires_in": 600, "refresh_token_expires_in": 86400});
    assert_eq!(pair(answer.clone()).refresh_token_expires_at, Some(NOW + DAY));
    assert_eq!(pair(json!({"access_token": "at", "refresh_token_expires_at": "never"})).refresh_token_expires_at, None);

    let silent = credentials_from_token_response(&json!({"access_token": "at", "refresh_token": "rt"})).unwrap();
    assert_eq!(silent.get("refreshTokenExpiresAt"), None);
    assert!(credentials_from_token_response(&answer).unwrap()["refreshTokenExpiresAt"].is_number());
}

// js: refresh-token-expiry.test.js:118
#[test]
fn a_refresh_keeps_the_earlier_date() {
    let earlier = |a, b| earlier_refresh_token_expiry(a, b, NOW);
    let (soon, late) = (Some(NOW + 5.0 * DAY), Some(NOW + 30.0 * DAY));
    assert_eq!((earlier(soon, late), earlier(late, soon)), (soon, soon));
    assert_eq!((earlier(soon, None), earlier(None, soon), earlier(None, None)), (soon, soon, None));
    let answered = tokens("at", "rt-2", NOW + H);
    assert_eq!(with_family_expiry(soon, answered.clone(), NOW), dated(&answered, soon));
    assert_eq!(with_family_expiry(None, answered.clone(), NOW), answered);
}

// js: refresh-token-expiry.test.js:131
#[test]
fn another_refresh_token_brings_its_own_date() {
    let held = dated(&tokens("a", "rt-old", 0.0), Some(NOW + 5.0 * DAY));
    let next = |refresh: Option<&str>, at| {
        expiry_after_replacement(
            &held,
            &Tokens { refresh_token: refresh.map(str::to_string), refresh_token_expires_at: at, ..Tokens::default() },
        )
    };
    let late = Some(NOW + 30.0 * DAY);
    assert_eq!(next(Some("rt-new"), late), late);
    assert_eq!(next(Some("rt-new"), None), None);
    assert_eq!(next(Some("rt-old"), late), Some(NOW + 5.0 * DAY));
    assert_eq!(next(None, None), Some(NOW + 5.0 * DAY));
}

// js: refresh-token-expiry.test.js:139
#[test]
fn a_record_carries_a_date_or_no_key() {
    let set = |mut record: Value, value| {
        set_refresh_token_expiry(&mut record, value);
        js::stringify(&record)
    };
    assert_eq!(set(json!({"a": 1}), Some(NOW)), "{\"a\":1,\"refreshTokenExpiresAt\":1700000000000}");
    for value in [None, Some(f64::NAN), Some(0.0), Some(-1.0)] {
        assert_eq!(set(json!({"refreshTokenExpiresAt": NOW, "a": 1, "b": 2}), value), "{\"a\":1,\"b\":2}");
    }
}

#[test]
fn tokens_replace_all_of_a_rows_own() {
    let mut row = json!({"id": "a", "accessToken": "1", "refreshToken": "2", "expiresAt": 3, "refreshTokenExpiresAt": NOW, "name": "n"});
    let taken = Tokens::of(&row);
    assert_eq!(taken, dated(&tokens("1", "2", 3.0), Some(NOW)));
    Tokens { access_token: Some("x".into()), ..Tokens::default() }.write_to(&mut row);
    assert_eq!(js::stringify(&row), "{\"id\":\"a\",\"accessToken\":\"x\",\"name\":\"n\"}");
    assert_eq!(
        js::stringify(&taken.to_value()),
        "{\"accessToken\":\"1\",\"refreshToken\":\"2\",\"expiresAt\":3,\"refreshTokenExpiresAt\":1700000000000}"
    );
}

fn view(at: f64) -> RefreshTokenExpiryView {
    refresh_token_expiry_view(Some(at), NOW, "refresh token", REFRESH_TOKEN_WARN_DAYS).unwrap()
}

// js: refresh-token-expiry.test.js:321
#[test]
fn whole_days_are_counted_down_and_a_date_past_is_expired() {
    assert_eq!(refresh_token_expiry_view(None, NOW, "refresh token", REFRESH_TOKEN_WARN_DAYS), None);
    let far = view(NOW + 6.0 * DAY + H);
    assert_eq!((far.warn, far.expired, far.phrase.as_str()), (false, false, "expires in 6 days"));
    assert_eq!(far.text, format!("refresh token expires in 6 days ({})", local_date(NOW + 6.0 * DAY + H)));
    let edge = view(NOW + REFRESH_TOKEN_WARN_DAYS * DAY);
    assert_eq!((edge.warn, edge.phrase.as_str()), (true, "expires in 5 days"));
    assert!(!view(NOW + REFRESH_TOKEN_WARN_DAYS * DAY + 1.0).warn);
    assert_eq!(view(NOW + DAY + H).phrase, "expires in 1 day");
    assert_eq!(view(NOW + H).phrase, "expires in less than a day");
    let past = view(NOW - 3.0 * DAY);
    assert!(past.expired && past.warn);
    assert_eq!(past.text, format!("refresh token expired ({})", local_date(NOW - 3.0 * DAY)));
}

#[test]
fn the_date_is_the_local_day() {
    let _tz = crate::env::scoped(&[("TZ", Some("Pacific/Auckland"))]);
    assert_eq!(local_date(date::parse("2026-12-31T12:00:00Z")), "2027-01-01");
}

#[test]
fn an_account_in_error_keeps_to_its_own_line() {
    let account = json!({"status": "error", "refreshTokenExpiresAt": NOW - DAY});
    assert_eq!(account_refresh_token_expiry(&account, NOW), None);
}

#[test]
fn the_warning_line_names_the_command_of_the_provider() {
    let warning = |account: Value| refresh_token_expiry_warning(&account, NOW);
    assert_eq!(warning(json!({"refreshTokenExpiresAt": NOW + 20.0 * DAY})), None);
    assert_eq!(warning(json!({})), None);
    assert_eq!(
        warning(json!({"provider": "codex", "refreshTokenExpiresAt": NOW + 2.0 * DAY + H})),
        Some(format!(
            "refresh token expires in 2 days ({}) \u{2014} run: teamrouter login --codex",
            local_date(NOW + 2.0 * DAY + H)
        ))
    );
}

// js: long-lived-account.test.js:140
#[test]
fn a_long_lived_account_counts_down_to_the_token_itself() {
    let account = |left: f64| json!({"name": "year", "type": "oauth", "status": "active", "longLived": true, "expiresAt": NOW + left});
    let far = account_refresh_token_expiry(&account(200.0 * DAY + H), NOW).unwrap();
    assert_eq!(far.text, format!("long-lived token expires in 200 days ({})", local_date(NOW + 200.0 * DAY + H)));
    assert!(!far.warn);
    assert_eq!(refresh_token_expiry_warning(&account(200.0 * DAY + H), NOW), None);
    let warns = |left| account_refresh_token_expiry(&account(left), NOW).unwrap().warn;
    assert!(!warns(LONG_LIVED_WARN_DAYS * DAY + 1.0) && warns(LONG_LIVED_WARN_DAYS * DAY));
    assert_eq!(
        refresh_token_expiry_warning(&account(9.0 * DAY + H), NOW).unwrap(),
        format!(
            "long-lived token expires in 9 days ({}) \u{2014} run: teamrouter login --long-lived",
            local_date(NOW + 9.0 * DAY + H)
        )
    );
    assert!(refresh_token_expiry_warning(&account(-DAY), NOW).unwrap().starts_with("long-lived token expired ("));
    // A refresh-token date on such a row is not what counts.
    let with = |key: &str, value: Value, left: f64| {
        let mut row = account(left);
        row[key] = value;
        account_refresh_token_expiry(&row, NOW)
    };
    assert!(!with("refreshTokenExpiresAt", json!(NOW + DAY), 200.0 * DAY).unwrap().warn);
    assert_eq!(with("status", json!("error"), DAY), None);
    assert_eq!(with("expiresAt", json!(null), 0.0), None);
    assert_eq!(login_command_for(&account(DAY)), "teamrouter login --long-lived");
    let mut plain = account(DAY);
    plain["longLived"] = json!(false);
    assert_eq!(login_command_for(&plain), "teamrouter login");
}

/// A warner and the lines it logged.
fn warner() -> (RefreshTokenExpiryWarner, Rc<RefCell<Vec<String>>>) {
    let logged = Rc::new(RefCell::new(Vec::new()));
    let sink = logged.clone();
    (RefreshTokenExpiryWarner::new(Rc::new(move |line| sink.borrow_mut().push(line.to_string()))), logged)
}

fn rows(accounts: &Value) -> &[Value] {
    accounts.as_array().unwrap()
}

// js: refresh-token-expiry.test.js:446
#[test]
fn one_line_per_account_per_day() {
    let time = clock::freeze(NOW);
    let (warner, logged) = warner();
    let accounts = json!([
        {"id": "a", "name": "soon@x.com", "type": "oauth", "status": "active", "refreshTokenExpiresAt": NOW + 3.0 * DAY + H},
        {"id": "b", "name": "later@x.com", "type": "oauth", "status": "active", "refreshTokenExpiresAt": NOW + 20.0 * DAY},
        {"id": "c", "name": "unknown@x.com", "type": "oauth", "status": "active"},
        {"id": "d", "name": "codex@x.com", "type": "oauth", "provider": "codex", "status": "active", "refreshTokenExpiresAt": NOW + DAY + H},
        {"id": "e", "name": "off@x.com", "type": "oauth", "status": "active", "disabled": true, "refreshTokenExpiresAt": NOW + DAY},
        {"id": "f", "name": "dead@x.com", "type": "oauth", "status": "error", "refreshTokenExpiresAt": NOW + DAY},
        {"id": "g", "name": "key", "type": "apikey", "status": "active", "refreshTokenExpiresAt": NOW + DAY},
    ]);
    let expect = |soon: &str, codex: &str| {
        [
            format!("[TeamRouter] Account \"soon@x.com\": its refresh token {soon} \u{2014} run: teamrouter login"),
            format!(
                "[TeamRouter] Account \"codex@x.com\": its refresh token {codex} \u{2014} run: teamrouter login --codex"
            ),
        ]
    };
    assert_eq!(warner.check(rows(&accounts)), expect("expires in 3 days", "expires in 1 day"));
    for _ in 0..60 {
        time.advance(60_000.0);
        warner.check(rows(&accounts));
    }
    time.set(NOW + DAY - 1.0);
    warner.check(rows(&accounts));
    assert_eq!(logged.borrow().len(), 2);
    time.set(NOW + DAY);
    assert_eq!(warner.check(rows(&accounts)), expect("expires in 2 days", "expires in less than a day"));
    time.set(NOW + 4.0 * DAY);
    assert_eq!(warner.check(rows(&accounts)), expect("expired", "expired"));
}

// js: refresh-token-expiry.test.js:489
#[test]
fn an_account_added_back_is_warned_about_at_once() {
    let time = clock::freeze(NOW);
    let (warner, logged) = warner();
    let account = json!([{"id": "a", "name": "soon@x.com", "type": "oauth", "status": "active", "refreshTokenExpiresAt": NOW + 3.0 * DAY}]);
    assert_eq!(warner.check(rows(&account)).len(), 1);
    time.advance(H);
    assert!(warner.check(rows(&json!([]))).is_empty());
    time.advance(H);
    assert_eq!(warner.check(rows(&account)).len(), 1);
    assert_eq!(logged.borrow().len(), 2);
}

// js: refresh-token-expiry.test.js:503
#[test]
fn a_new_sign_in_ends_the_warning_and_a_name_cannot_break_the_line() {
    let time = clock::freeze(NOW);
    let (warner, _) = warner();
    let account = |at: Value| json!([{"id": "a", "name": "evil\u{1b}[2J\nname", "type": "oauth", "status": "active", "refreshTokenExpiresAt": at}]);
    let lines = warner.check(rows(&account(json!(NOW + DAY))));
    assert!(lines.len() == 1 && !lines[0].contains(['\u{1b}', '\n']), "{lines:?}");
    time.advance(DAY);
    assert!(warner.check(rows(&account(json!(NOW + 30.0 * DAY)))).is_empty());
    assert!(warner.check(rows(&account(json!(null)))).is_empty());
}

// js: long-lived-account.test.js:165
#[test]
fn a_long_lived_tokens_end_is_logged_in_its_own_words() {
    let time = clock::freeze(NOW);
    let (warner, logged) = warner();
    let entries = json!([
        {"id": "a", "name": "year", "type": "oauth", "longLived": true, "expiresAt": NOW + 9.0 * DAY + H},
        {"id": "b", "name": "far", "type": "oauth", "longLived": true, "expiresAt": NOW + 200.0 * DAY},
        // An ordinary access token's end is not news: it is refreshed.
        {"id": "c", "name": "plain", "type": "oauth", "expiresAt": NOW + H},
    ]);
    // Through running accounts, as the server calls it.
    let manager = AccountManager::new(rows(&entries), json!(0.98), ManagerOptions::default());
    let accounts = manager.list();
    let check = || warner.check(accounts.iter().map(|a| a.borrow()));
    assert_eq!(
        check(),
        [
            "[TeamRouter] Account \"year\": its long-lived token expires in 9 days \u{2014} run: teamrouter login --long-lived"
        ]
    );
    time.advance(H);
    assert!(check().is_empty());
    assert_eq!(logged.borrow().len(), 1);
}

// js: refresh-token-expiry.test.js:526
// js: refresh-token-expiry.test.js:537
#[test]
fn a_stored_date_is_plausible_epoch_milliseconds() {
    let known = |at| known_refresh_token_expiry(Some(at), 1_790_000_000_000.0);
    for bad in [1_796_083_200.0, 1e300, 8.64e15 + 1.0, -1.0, f64::NAN] {
        assert_eq!(known(bad), None, "{bad}");
    }
    assert_eq!(known(1_796_083_200_000.0), Some(1_796_083_200_000.0));
    // Further out than any refresh token lives is no date of one; long past still is.
    let known = |at| known_refresh_token_expiry(Some(at), NOW);
    assert_eq!(known(NOW + 30.0 * DAY), Some(NOW + 30.0 * DAY));
    assert_eq!(known(NOW + 11.0 * 365.0 * DAY), None);
    assert_eq!(known(NOW - 40.0 * DAY), Some(NOW - 40.0 * DAY));
    let now = crate::clock::now_ms();
    for far in [8.64e15, now + 11.0 * 365.0 * DAY] {
        assert_eq!(known_refresh_token_expiry(Some(far), now), None);
    }
    assert!(refresh_token_expiry_view(Some(8.64e15), now, "refresh token", REFRESH_TOKEN_WARN_DAYS).is_none());
    let account = json!({"name": "a", "type": "oauth", "accountUuid": "u", "orgUuid": "o"});
    let mut blob = crate::credential_sync::encode_blob(&account, &tokens("at", "rt", now + 8.0 * H), now, "box");
    blob["refreshTokenExpiresAt"] = json!(8.64e15);
    let read = crate::credential_sync::decode_blob(&json!(js::stringify(&blob))).unwrap();
    assert_eq!(read.get("refreshTokenExpiresAt"), None);
    // A string is none either: `Tokens::of` and the views read numbers only.
    assert_eq!(Tokens::of(&json!({"refreshTokenExpiresAt": "1796083200000"})).refresh_token_expires_at, None);
}
