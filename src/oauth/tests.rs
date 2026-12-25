use std::cell::Cell;

use super::*;
use crate::clock::MAX_TIMER_MS;
use crate::codex_auth::{credentials_from_token_response, refresh_codex_token};
use crate::identity::{can_upsert_oauth_account, is_token_rejection};
use crate::support::{FakeUpstream, Gate, Received, Reply, TempDir, closed_port, within};
use crate::transport::fetch::{FetchGuard, FetchOptions, override_fetch};

const NOW: f64 = 1_700_000_000_000.0;
const H: f64 = 3_600_000.0;
const DAY: f64 = 24.0 * H;

// ── Token answers ────────────────────────────────────────────

fn pair(body: Value, previous: Option<&str>) -> Result<Tokens> {
    token_pair_from_response(&body, previous, NOW)
}

// js: token-response.test.js:16
#[test]
fn an_answer_without_an_access_token_is_an_error() {
    for body in [
        json!({}),
        json!({"access_token": ""}),
        json!({"access_token": 42}),
        json!({"access_token": null}),
        json!(null),
    ] {
        assert_eq!(pair(body.clone(), None).unwrap_err().message, "Token response carried no access_token", "{body}");
    }
}

// js: token-response.test.js:22
#[test]
fn a_refresh_token_is_a_text_or_the_previous_one() {
    let refresh =
        |rt: Value| pair(json!({"access_token": "at", "refresh_token": rt}), Some("old-rt")).unwrap().refresh_token;
    assert_eq!(refresh(json!("new-rt")).as_deref(), Some("new-rt"));
    for rt in [json!(""), json!(7), json!(null)] {
        assert_eq!(refresh(rt).as_deref(), Some("old-rt"));
    }
    assert_eq!(pair(json!({"access_token": "at"}), None).unwrap().refresh_token, None);
}

// js: token-response.test.js:32
#[test]
fn an_expiry_is_always_a_time() {
    let at = |mut body: Value| {
        body["access_token"] = json!("at");
        pair(body, None).unwrap().expires_at.unwrap()
    };
    for (body, expected) in [
        (json!({"expires_at": 1_700_003_600}), 1_700_003_600_000.0),
        (json!({"expires_at": 1_700_003_600_000_i64}), 1_700_003_600_000.0),
        (json!({"expires_at": "1700003600"}), 1_700_003_600_000.0),
        (json!({"expires_in": 600}), NOW + 600_000.0),
        (json!({"expires_in": "600"}), NOW + 600_000.0),
        // Nothing usable: an hour, so that the next refresh is merely early.
        (json!({}), NOW + H),
        (json!({"expires_at": "soon"}), NOW + H),
        (json!({"expires_at": "soon", "expires_in": "later"}), NOW + H),
        (json!({"expires_in": -5}), NOW + H),
        (json!({"expires_at": {}, "expires_in": null}), NOW + H),
    ] {
        assert_eq!(at(body.clone()), expected, "{body}");
    }
}

// js: token-response.test.js:50
// js: token-response.test.js:59
// js: token-response.test.js:74
#[test]
fn an_unusable_expiry_is_reached_and_a_missing_one_unknown() {
    for value in [json!("soon"), json!(null), json!(-1)] {
        assert_eq!(normalize_expires_at(&value), None, "{value}");
    }
    assert_eq!(normalize_expires_at(&json!(1_700_000_000)), Some(1.7e12));
    assert_eq!(normalize_expires_at(&json!("1700000000000")), Some(1.7e12));

    let _clock = clock::freeze(NOW);
    let both = |at: &Value| (is_token_expired(at), is_token_expiring_soon(at));
    for unusable in [json!("soon"), json!("0"), json!(-1)] {
        assert_eq!(both(&unusable), (true, true), "{unusable}");
    }
    assert!(is_token_expired(f64::INFINITY) && is_token_expiring_soon(f64::INFINITY));
    for unknown in [json!(null), json!(0), json!("")] {
        assert_eq!(both(&unknown), (false, false), "{unknown}");
    }
    assert!(!is_token_expired(None) && !is_token_expired(0.0));
    assert_eq!(both(&json!(NOW + 60_000.0)), (false, true));
    assert_eq!(both(&json!(NOW - 60_000.0)), (true, true));
    assert_eq!(both(&json!(js::to_string(NOW + H))), (false, false));
}

// js: token-response.test.js:88
#[test]
fn a_codex_answer_is_checked_the_same_way() {
    assert!(credentials_from_token_response(&json!({"refresh_token": "rt"})).is_err());
    let creds =
        credentials_from_token_response(&json!({"access_token": "at", "refresh_token": "rt", "expires_in": "bogus"}))
            .unwrap();
    assert_eq!(creds["accessToken"], json!("at"));
    assert!(creds["expiresAt"].as_f64().unwrap() > now_ms());
}

// ── Refreshing ───────────────────────────────────────────────

/// A token endpoint and the options that lead to it.
async fn endpoint(script: impl Fn(&Received) -> Reply + 'static) -> (FakeUpstream, RefreshOptions) {
    let server = FakeUpstream::start(script).await;
    let options = RefreshOptions { endpoint: Some(format!("{}/token", server.url())), ..RefreshOptions::default() };
    (server, options)
}

async fn refresh_error(status: u16, headers: Vec<(&'static str, String)>, body: String) -> (Error, usize) {
    let (server, options) = endpoint(move |_| {
        let headers: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
        Reply::full(status, &headers, body.clone())
    })
    .await;
    let err = within("the refresh", refresh_access_token("r", options)).await.unwrap_err();
    (err, server.requests().len())
}

fn extra<'a>(err: &'a Error, key: &str) -> Option<&'a str> {
    err.extra.get(key).and_then(Value::as_str)
}

// js: token-response.test.js:107
// js: token-response.test.js:116
// js: token-response.test.js:128
#[tokio::test(flavor = "local")]
async fn a_refresh_checks_its_answer() {
    let (server, options) = endpoint(|req| {
        let bare = req.json()["refresh_token"] == "bare";
        Reply::json(
            200,
            &if bare { json!({"token_type": "Bearer"}) } else { json!({"access_token": "AT", "expires_in": "120"}) },
        )
    })
    .await;
    assert!(refresh_access_token("bare", options.clone()).await.unwrap_err().message.contains("no access_token"));
    assert!(refresh_codex_token("bare", options.clone()).await.unwrap_err().message.contains("no access_token"));
    let tokens = refresh_access_token("r", options).await.unwrap();
    assert_eq!((tokens.access_token.as_deref(), tokens.refresh_token.as_deref()), (Some("AT"), Some("r")));
    assert!(tokens.expires_at.unwrap() > now_ms());
    let sent = &server.requests()[2];
    assert_eq!(
        sent.json(),
        json!({"grant_type": "refresh_token", "refresh_token": "r", "client_id": DEFAULT_CLIENT_ID})
    );
    for (name, value) in [
        ("content-type", "application/json"),
        ("accept", "application/json, text/plain, */*"),
        ("user-agent", "axios/1.13.6"),
    ] {
        assert_eq!(sent.header(name), Some(value));
    }
}

// js: refresh-429.test.js:37
// js: refresh-429.test.js:110
#[test]
fn a_retry_after_is_seconds_or_a_date_and_at_most_an_hour() {
    let now = date::parse("2026-10-13T00:00:00Z");
    let read = |value: &str| parse_retry_after_ms(Some(value), now);
    for (value, expected) in [
        ("120", 120_000.0),
        (" 7 ", 7_000.0),
        ("Tue, 13 Oct 2026 00:01:00 GMT", 60_000.0),
        ("Mon, 12 Oct 2026 23:00:00 GMT", 0.0),
        ("3599", 3_599_000.0),
        ("3600", H),
        ("3601", H),
        ("99999999999", H),
        (&"9".repeat(400), H),
        ("Tue, 13 Oct 2026 01:00:01 GMT", H),
        ("Fri, 31 Dec 9999 23:59:59 GMT", H),
    ] {
        assert_eq!(read(value), Some(expected), "{value}");
    }
    assert_eq!(parse_retry_after_ms(None, now), None);
    for value in ["", "  ", "soon"] {
        assert_eq!(read(value), None, "{value}");
    }
}

// js: refresh-429.test.js:46
#[tokio::test(flavor = "local")]
async fn a_429_is_reported_with_its_wait_and_not_retried() {
    let in_an_hour = date::utc_string(now_ms() + H);
    for (header, low, high) in [
        (Some("120".to_string()), 120_000.0, 120_000.0),
        (Some(in_an_hour), 1.0, H),
        (None, -1.0, -1.0),
        (Some("soon".into()), -1.0, -1.0),
    ] {
        let headers = header.iter().map(|h| ("retry-after", h.clone())).collect();
        let (err, sent) = refresh_error(429, headers, "{\"error\":{\"type\":\"rate_limit_error\"}}".into()).await;
        assert_eq!((err.status, sent), (Some(429), 1));
        let wait = err.extra.get("retryAfterMs").and_then(Value::as_f64).unwrap_or(-1.0);
        assert!((low..=high).contains(&wait), "{header:?} -> {wait}");
        assert!(!is_refresh_rejection(&err));
    }
}

fn hold(changes: Value) -> Value {
    let mut body = json!({"error": "invalid_grant", "error_description": "account_on_hold", "error_uri": "https://claude.ai/restricted"});
    for (key, value) in changes.as_object().unwrap() {
        body[key] = value.clone();
    }
    body
}

async fn refused(status: u16, body: Value) -> Error {
    refresh_error(status, vec![("content-type", "application/json".into())], js::stringify(&body)).await.0
}

// js: refresh-account-on-hold.test.js:51
// js: refresh-account-on-hold.test.js:57
// js: refresh-account-on-hold.test.js:83
// js: refresh-account-on-hold.test.js:95
#[tokio::test(flavor = "local")]
async fn a_hold_names_where_to_appeal() {
    const DEFAULT: &str = "https://claude.ai/restricted";
    let long = format!("https://claude.ai/{}", "a".repeat(2048));
    let nested = |inner: Value| json!({"type": "error", "error": inner});
    let on_hold = "account_on_hold";
    for (status, body, appeal) in [
        (400, hold(json!({})), Some(DEFAULT)),
        (403, hold(json!({"error": "access_denied"})), Some(DEFAULT)),
        (400, hold(json!({"error_uri": null})), Some(DEFAULT)),
        (400, hold(json!({"error_uri": "http://claude.ai/restricted"})), Some(DEFAULT)),
        (400, hold(json!({"error_uri": "https://claude.ai.example.com/x"})), Some(DEFAULT)),
        (400, hold(json!({"error_uri": "https://user@claude.ai/x"})), Some(DEFAULT)),
        (400, hold(json!({"error_uri": "https://claude.ai:8443/x"})), Some(DEFAULT)),
        (400, hold(json!({"error_uri": "https://claude.ai/x#y"})), Some(DEFAULT)),
        (400, hold(json!({"error_uri": long})), Some(DEFAULT)),
        (
            400,
            hold(json!({"error_uri": "https://support.anthropic.com/appeal"})),
            Some("https://support.anthropic.com/appeal"),
        ),
        // Nested, with the OAuth fields inside or beside.
        (401, nested(json!({"type": "invalid_grant", "error_description": on_hold})), Some(DEFAULT)),
        (
            403,
            json!({"error": {"type": "access_denied"}, "error_description": on_hold, "error_uri": "https://support.anthropic.com/beside"}),
            Some("https://support.anthropic.com/beside"),
        ),
        // Not holds.
        (400, json!({"error": "invalid_grant", "error_description": "Refresh token not found or invalid"}), None),
        (400, json!({"error": "invalid_request", "error_description": on_hold}), None),
        (400, nested(json!({"type": "invalid_grant", "message": on_hold})), None),
        (400, nested(json!({"type": "invalid_request", "error_description": on_hold})), None),
    ] {
        let err = refused(status, body.clone()).await;
        assert_eq!((err.status, extra(&err, "appealUrl")), (Some(status), appeal), "{body}");
        if appeal.is_some() {
            assert!(is_refresh_rejection(&err), "{body}");
        }
    }
}

/// Only the endpoint's own word takes a refresh token for dead: a page in front of it, or an error about the client,
/// does not.
#[tokio::test(flavor = "local")]
async fn only_the_endpoints_own_refusal_ends_a_refresh_token() {
    let page = |status, body: &str| refresh_error(status, vec![("content-type", "text/html".into())], body.into());
    for (status, body) in [(403, "<html>Access denied</html>"), (401, ""), (400, "Bad Request"), (403, "{\"error\":")] {
        let (err, sent) = page(status, body).await;
        assert_eq!(err.message, format!("Token refresh failed ({status}): {body}"));
        assert!(!is_refresh_rejection(&err) && sent == 1, "{status} {body}");
    }
    for body in [
        json!({"error": "invalid_client"}),
        json!({"error": {"type": "permission_error"}}),
        json!({"error": "access_denied"}),
    ] {
        assert!(!is_refresh_rejection(&refused(401, body.clone()).await), "{body}");
    }
    for status in [400, 401, 403] {
        for body in [json!({"error": "invalid_grant"}), json!({"error": {"type": "invalid_grant"}})] {
            assert!(is_refresh_rejection(&refused(status, body.clone()).await), "{status} {body}");
        }
    }
    // An error that does not say goes by its status: the Codex one.
    assert!(is_refresh_rejection(&Error::new("x").with_status(400)));
    assert!(!is_refresh_rejection(&Error::new("x").with_status(500)) && !is_refresh_rejection(&Error::new("x")));
}

// js: error-reason.test.js:96
#[test]
fn the_endpoints_reason_is_kept_bounded() {
    const EXPIRED: Option<&str> = Some("invalid_grant: Refresh token expired");
    for (text, expected) in [
        (r#"{"error":"invalid_grant","error_description":"Refresh token expired"}"#, EXPIRED),
        (r#"{"error":"invalid_grant"}"#, Some("invalid_grant")),
        ("not json", None),
        (r#"{"error":"<script>"}"#, None),
        (r#"{"type":"error","error":{"type":"invalid_grant","message":"Refresh token expired"}}"#, EXPIRED),
        (
            r#"{"type":"error","error":{"type":"invalid_grant","error_description":"Refresh token expired","message":"other"}}"#,
            EXPIRED,
        ),
        (r#"{"type":"error","error":{"type":"invalid_grant"},"error_description":"Refresh token expired"}"#, EXPIRED),
        (
            r#"{"type":"error","error":{"type":"invalid_grant","error_description":"inside"},"error_description":"beside"}"#,
            Some("invalid_grant: inside"),
        ),
        (r#"{"type":"error","error":{"type":"invalid_grant"}}"#, Some("invalid_grant")),
        (r#"{"type":"error","error":{"type":"<script>"}}"#, None),
        (r#"{"type":"error","error":{"message":"no type"}}"#, None),
    ] {
        assert_eq!(oauth_error_summary(text).as_deref(), expected, "{text}");
    }
    let long = format!(r#"{{"type":"error","error":{{"type":"invalid_grant","message":"{}"}}}}"#, "x".repeat(500));
    assert!(oauth_error_summary(&long).unwrap().len() < 130);
}

// js: shutdown-token-barrier.test.js:388
#[tokio::test(flavor = "local")]
async fn a_redirect_is_a_failure_and_not_followed() {
    let elsewhere = format!("http://127.0.0.1:{}/v1/oauth/token", closed_port().await);
    let (err, sent) = refresh_error(307, vec![("location", elsewhere)], String::new()).await;
    assert_eq!((err.status, sent), (Some(307), 1));
}

/// A stubbed token endpoint: each call goes to `answer` with its number, and ends early only by its own signal.
fn stub(answer: impl Fn(usize) -> Option<Result<FetchResponse>> + 'static) -> (FetchGuard, Rc<Cell<usize>>) {
    let calls = Rc::new(Cell::new(0));
    let count = calls.clone();
    let guard = override_fetch(move |_, options: FetchOptions| {
        count.set(count.get() + 1);
        let answer = answer(count.get());
        async move {
            match answer {
                Some(answer) => answer,
                None => Err(options.signal.unwrap().wait().await),
            }
        }
    });
    (guard, calls)
}

fn status(status: u16) -> Option<Result<FetchResponse>> {
    Some(Ok(FetchResponse::json_body(status, &json!({}))))
}

fn within_total(ms: f64) -> RefreshOptions {
    RefreshOptions { grant_timeout_ms: Some(ms), ..RefreshOptions::default() }
}

// js: shutdown-token-barrier.test.js:404
// js: shutdown-token-barrier.test.js:531
// js: profile-token-rejection.test.js:266
#[tokio::test(flavor = "local", start_paused = true)]
async fn attempts_and_pauses_share_one_budget() {
    let started = monotonic_ms();
    {
        let (_fetch, calls) = stub(|n| if n <= 2 { status(504) } else { None });
        let err = refresh_access_token("rt-old", within_total(10_000.0)).await.unwrap_err();
        assert_eq!((err.name.as_ref(), calls.get()), ("TimeoutError", 3));
        let took = monotonic_ms() - started;
        assert!((9_990.0..10_010.0).contains(&took), "two pauses came out of the same budget: {took}");
    }
    // The 500 ms pause does not fit: the call ends at once and does not sleep first.
    let (_fetch, calls) = stub(|_| status(504));
    let started = monotonic_ms();
    let err = refresh_access_token("rt-old", within_total(400.0)).await.unwrap_err();
    assert_eq!((err.message.as_str(), calls.get()), ("Token refresh ran out of time", 1));
    let lock = |ms| RefreshOptions { budget_ms: Some(ms), ..RefreshOptions::default() };
    assert!(refresh_access_token("rt-x", lock(200.0)).await.is_err());
    assert_eq!(calls.get(), 2);
    let err = refresh_access_token("rt-x", lock(0.0)).await.unwrap_err();
    assert_eq!((err.message.as_str(), calls.get()), ("Token refresh ran out of time", 2));
    assert!(refresh_codex_token("rt-x", lock(0.0)).await.unwrap_err().message.contains("ran out of time"));
    assert_eq!((monotonic_ms(), calls.get()), (started, 2));
}

/// Three times one attempt's worth is the default, and an attempt that was sent is not repeated within it.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_grant_that_was_sent_is_waited_for_and_never_repeated() {
    let _env = crate::env::scoped(&[("TEAMCLAUDE_REFRESH_TIMEOUT_MS", Some("4321"))]);
    let started = monotonic_ms();
    let (_fetch, calls) = stub(|_| None);
    let err = refresh_access_token("rt-old", RefreshOptions::default()).await.unwrap_err();
    assert_eq!((err.name.as_ref(), calls.get()), ("TimeoutError", 1));
    let took = monotonic_ms() - started;
    assert!((12_950.0..12_980.0).contains(&took), "{took}");
    for err in [Error::coded("ECONNRESET", "socket hang up"), Error::coded("ETIMEDOUT", "read ETIMEDOUT")] {
        let cause = err.clone();
        let (_fetch, calls) = stub(move |_| Some(Err(Error::type_error("fetch failed").with_cause(cause.clone()))));
        assert_eq!(refresh_access_token("rt-old", within_total(MAX_TIMER_MS)).await.unwrap_err().cause, Some(err));
        assert_eq!(calls.get(), 1);
    }
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_grant_that_never_left_is_sent_again() {
    let granted = || Some(Ok(FetchResponse::json_body(200, &json!({"access_token": "at"}))));
    for err in [
        Error::type_error("fetch failed").with_cause(Error::coded("ECONNREFUSED", "connect")),
        Error::coded("ENOTFOUND", "getaddrinfo"),
        Error::coded(crate::account_routing::ROUTING_FAILED, "proxy")
            .with_cause(Error::coded("EHOSTUNREACH", "connect")),
    ] {
        let (_fetch, calls) = stub(move |n| if n <= 2 { Some(Err(err.clone())) } else { granted() });
        assert!(refresh_access_token("rt", RefreshOptions::default()).await.is_ok());
        assert_eq!(calls.get(), 3);
    }
    let (_fetch, calls) = stub(|_| status(503));
    let err = refresh_access_token("rt", RefreshOptions::default()).await.unwrap_err();
    assert_eq!((err.status, calls.get(), is_refresh_rejection(&err)), (Some(503), 3, false));
}

/// The answer may arrive when nobody waits for it any more.
#[tokio::test(flavor = "local")]
async fn a_refresh_in_a_task_of_its_own_outlives_whoever_waits() {
    let gate = Gate::new();
    let held = gate.clone();
    let (server, options) = endpoint(move |_| {
        Reply::default().wait(&held).then_raw("HTTP/1.1 200 OK\r\ncontent-length: 21\r\n\r\n{\"access_token\":\"at\"}")
    })
    .await;
    let got = Rc::new(RefCell::new(None));
    let kept = got.clone();
    let task = tokio::task::spawn_local(async move {
        kept.replace(Some(refresh_access_token("rt", options).await));
    });
    server.received(1).await;
    drop(task);
    gate.open();
    crate::support::eventually("the answer", || got.borrow().is_some()).await;
    assert_eq!(got.take().unwrap().unwrap().access_token.as_deref(), Some("at"));
}

// ── Profiles ─────────────────────────────────────────────────

// js: profile-tier.test.js:5
// js: profile-tier.test.js:9
#[test]
fn a_profile_keeps_the_fields_that_are_stored() {
    let answer = json!({
        "account": {"uuid": "account-1", "email": "team@example.com", "display_name": "Team User", "has_claude_max": true, "has_claude_pro": false},
        "organization": {"uuid": "org-1", "name": "Acme", "organization_type": "claude_team", "rate_limit_tier": "default_raven", "seat_tier": "team_standard"},
    });
    assert_eq!(
        normalize_profile(&answer),
        json!({
            "accountUuid": "account-1", "email": "team@example.com", "name": "Team User", "orgUuid": "org-1", "orgName": "Acme",
            "organizationType": "claude_team", "rateLimitTier": "default_raven", "seatTier": "team_standard",
            "hasClaudeMax": true, "hasClaudePro": false,
        })
    );
    assert_eq!(normalize_profile(&json!({})), json!({}));
}

/// The profile endpoint and the token endpoint: `profiles` answers per bearer, any other bearer gets a 401.
struct Upstream {
    _fetch: FetchGuard,
    bearers: Rc<RefCell<Vec<String>>>,
    refreshes: Rc<RefCell<Vec<Value>>>,
}

type Answer = Result<(u16, &'static str)>;

fn upstream(profiles: &'static [(&'static str, u16, &'static str)], refresh: Answer) -> Upstream {
    let bearers: Rc<RefCell<Vec<String>>> = Rc::default();
    let refreshes: Rc<RefCell<Vec<Value>>> = Rc::default();
    let (asked, spent) = (bearers.clone(), refreshes.clone());
    let fetch = override_fetch(move |url, options: FetchOptions| {
        let answer = if url == PROFILE_URL {
            let bearer = options.headers.get("authorization").unwrap().trim_start_matches("Bearer ").to_string();
            let known = profiles.iter().find(|(token, ..)| *token == bearer).map(|(_, status, body)| (*status, *body));
            asked.borrow_mut().push(bearer);
            Ok(known.unwrap_or((401, r#"{"error":{"message":"invalid bearer token"}}"#)))
        } else {
            assert_eq!(url, DEFAULT_TOKEN_ENDPOINT);
            spent.borrow_mut().push(js::parse_bytes(options.body.as_ref().unwrap()).unwrap());
            refresh.clone()
        };
        std::future::ready(answer.map(|(status, body)| FetchResponse::new(status, Headers::new(), body)))
    });
    Upstream { _fetch: fetch, bearers, refreshes }
}

const IDENTIFIED: &str =
    r#"{"account":{"uuid":"u-1","email":"a@example.com"},"organization":{"uuid":"o-1","name":"Acme"}}"#;
const INVALID_GRANT: Answer = Ok((400, r#"{"error":"invalid_grant"}"#));
const RENEWED: Answer = Ok((200, r#"{"access_token":"new-at","refresh_token":"new-rt","expires_in":3600}"#));
const NEW_IS_KNOWN: &[(&str, u16, &str)] = &[("new-at", 200, IDENTIFIED)];

fn creds(access: &str, refresh: Option<&str>, expires_in: f64) -> Value {
    let mut creds = json!({"accessToken": access, "expiresAt": now_ms() + expires_in});
    if let Some(refresh) = refresh {
        creds["refreshToken"] = json!(refresh);
    }
    creds
}

// js: profile-token-rejection.test.js:61
// js: profile-token-rejection.test.js:70
// js: profile-token-rejection.test.js:80
// js: profile-token-rejection.test.js:101
#[tokio::test(flavor = "local")]
async fn a_profile_read_reports_the_status() {
    let up = upstream(
        &[
            ("403", 403, r#"{"error":{"message":"Request not allowed"}}"#),
            ("500", 500, r#"{"error":{"message":"nope"}}"#),
            ("503", 503, "{}"),
            ("page", 502, "<html>"),
            ("ok", 200, IDENTIFIED),
        ],
        INVALID_GRANT,
    );
    let mut seen = Vec::new();
    for token in ["401", "403", "500", "503", "page"] {
        let profile = fetch_profile(token, None).await;
        assert_eq!(can_upsert_oauth_account(&profile, true), token != "401", "{profile}");
        assert!(!can_upsert_oauth_account(&profile, false));
        seen.push((js::string_of(&profile["error"]), profile["status"].as_u64().unwrap()));
    }
    let expected = [
        ("HTTP 401: invalid bearer token", 401),
        ("HTTP 403: Request not allowed", 403),
        ("HTTP 500: nope", 500),
        ("HTTP 503: {}", 503),
        ("HTTP 502", 502),
    ];
    assert_eq!(seen, expected.map(|(text, status)| (text.to_string(), status)));
    let profile = fetch_profile("ok", None).await;
    assert!(profile.get("error").is_none() && profile.get("status").is_none());
    assert!(can_upsert_oauth_account(&profile, false));
    drop(up);
    let _fetch = override_fetch(|_, _| std::future::ready(Err(Error::new("ECONNRESET"))));
    let profile = fetch_profile("tok", None).await;
    assert_eq!(profile, json!({"error": "ECONNRESET", "status": null}));
    assert!(!is_token_rejection(&profile) && can_upsert_oauth_account(&profile, true));
}

// js: profile-token-rejection.test.js:111
// js: profile-token-rejection.test.js:134
#[tokio::test(flavor = "local")]
async fn a_stale_token_is_renewed_and_the_new_pair_comes_back() {
    let up = upstream(NEW_IS_KNOWN, RENEWED);
    let mut stale = creds("old-at", Some("old-rt"), -60_000.0);
    stale["rateLimitTier"] = json!("default_claude_max_5x");
    let ProfiledCredentials { creds: saved, profile } = profile_for_credentials(&stale, None, None).await;
    assert_eq!(up.refreshes.borrow()[0]["refresh_token"], json!("old-rt"));
    assert_eq!(*up.bearers.borrow(), ["new-at"], "the token the clock wrote off went nowhere");
    assert_eq!(profile["email"], json!("a@example.com"));
    assert!(can_upsert_oauth_account(&profile, false));
    assert_eq!((&saved["accessToken"], &saved["refreshToken"]), (&json!("new-at"), &json!("new-rt")));
    assert!(saved["expiresAt"].as_f64().unwrap() > now_ms());
    assert_eq!(saved["rateLimitTier"], json!("default_claude_max_5x"));

    let up = upstream(NEW_IS_KNOWN, Ok((200, r#"{"access_token":"new-at","expires_in":3600}"#)));
    let found = profile_for_credentials(&creds("old-at", Some("old-rt"), H), None, None).await;
    assert_eq!(*up.bearers.borrow(), ["old-at", "new-at"]);
    assert_eq!(found.profile["email"], json!("a@example.com"));
    assert_eq!((&found.creds["accessToken"], &found.creds["refreshToken"]), (&json!("new-at"), &json!("old-rt")));
}

// js: profile-token-rejection.test.js:148
// js: profile-token-rejection.test.js:161
// js: profile-token-rejection.test.js:178
// js: profile-token-rejection.test.js:201
// js: profile-token-rejection.test.js:217
#[tokio::test(flavor = "local")]
async fn a_credential_is_refused_only_by_a_word_on_the_whole_of_it() {
    const GOOD: &[(&str, u16, &str)] = &[("good-at", 403, r#"{"error":{"message":"Request not allowed"}}"#)];
    const HEAD: &str = "HTTP 401: invalid bearer token; ";
    let cases: [(&[_], Answer, Value, usize, &str, Value); 6] = [
        (&[], INVALID_GRANT, creds("dead-at", None, H), 0, "no refresh token to renew it with", json!(401)),
        (
            &[],
            INVALID_GRANT,
            creds("dead-at", Some("dead-rt"), -60_000.0),
            1,
            "token refresh rejected: Token refresh failed (400): {\"error\":\"invalid_grant\"}",
            json!(401),
        ),
        (
            &[],
            Err(Error::new("ECONNRESET")),
            creds("stale-at", Some("maybe-good-rt"), H),
            1,
            "token refresh failed: ECONNRESET",
            json!(null),
        ),
        (
            &[],
            Ok((403, "<html>Access denied</html>")),
            creds("stale-at", Some("maybe-good-rt"), -60_000.0),
            1,
            "token refresh failed: Token refresh failed (403): <html>Access denied</html>",
            json!(403),
        ),
        // A 401 that is no verdict is given without its status, which would be read as one.
        (
            &[],
            Ok((401, "")),
            creds("stale-at", Some("maybe-good-rt"), -60_000.0),
            1,
            "token refresh failed: Token refresh failed (401): ",
            json!(null),
        ),
        (GOOD, INVALID_GRANT, creds("good-at", Some("good-rt"), H), 0, "", json!(403)),
    ];
    for (profiles, refresh, given, refreshed, why, status) in cases {
        let up = upstream(profiles, refresh);
        let found = profile_for_credentials(&given, None, None).await;
        assert_eq!(found.creds, given, "nothing was renewed, so nothing changes");
        let expected = if why.is_empty() { "HTTP 403: Request not allowed".into() } else { format!("{HEAD}{why}") };
        assert_eq!(found.profile, json!({"error": expected, "status": status}));
        assert_eq!((up.refreshes.borrow().len(), up.bearers.borrow().len()), (refreshed, 1), "{why}");
        let dead = status == 401;
        assert_eq!(is_token_rejection(&found.profile), dead);
        assert_eq!(can_upsert_oauth_account(&found.profile, true), !dead);
        assert!(!can_upsert_oauth_account(&found.profile, false));
    }
}

// js: profile-token-rejection.test.js:232
// js: profile-token-rejection.test.js:248
#[tokio::test(flavor = "local")]
async fn a_renewal_keeps_the_date_of_its_family_only() {
    let up = upstream(NEW_IS_KNOWN, RENEWED);
    let held = now_ms() + 6.0 * DAY;
    let mut given = creds("old-at", Some("old-rt"), -1000.0);
    given["refreshTokenExpiresAt"] = json!(held);
    let rotated = profile_for_credentials(&given, None, None).await.creds;
    assert_eq!((&rotated["refreshToken"], rotated["refreshTokenExpiresAt"].as_f64()), (&json!("new-rt"), Some(held)));

    // The caller's own renewal, which may bring a token of another family.
    let asked = Rc::new(RefCell::new(Vec::new()));
    let seen = asked.clone();
    let renew: RenewFn = Rc::new(move |creds| {
        seen.borrow_mut().push(js::string_of(&creds["refreshToken"]));
        let tokens = Tokens {
            access_token: Some("new-at".into()),
            refresh_token: Some("their-rt".into()),
            expires_at: Some(now_ms() + H),
            refresh_token_expires_at: None,
        };
        Box::pin(async { Ok(tokens) })
    });
    let theirs = profile_for_credentials(&given, None, Some(renew)).await;
    assert_eq!(*asked.borrow(), ["old-rt"]);
    assert_eq!(up.refreshes.borrow().len(), 1, "the token endpoint was not asked again");
    assert_eq!((&theirs.creds["refreshToken"], theirs.creds.get("refreshTokenExpiresAt")), (&json!("their-rt"), None));
    assert_eq!(theirs.profile.get("error"), None);
}

// ── Importing ────────────────────────────────────────────────

const DEFAULT_PATH: &str = "~/.claude/.credentials.json";

fn stored(access: &str) -> Value {
    json!({"accessToken": access, "refreshToken": "rt", "expiresAt": 1_754_500_000_000_i64})
}

struct Import {
    dir: TempDir,
    asked: Rc<Cell<u32>>,
}

impl Import {
    fn new() -> Self {
        Self { dir: TempDir::new(), asked: Rc::default() }
    }

    fn file(&self, path: &str, content: &Value) {
        self.dir.write(path, js::stringify(content));
    }

    async fn run(&self, path: &str, platform: &'static str, keychain: Result<Value>) -> Result<Value> {
        let asked = self.asked.clone();
        let read_keychain: KeychainFn = Rc::new(move || {
            asked.set(asked.get() + 1);
            Box::pin(std::future::ready(keychain.clone()))
        });
        import_credentials(path, &ImportOptions { home: self.dir.path().into(), platform, read_keychain }).await
    }
}

fn no_item() -> Result<Value> {
    Err(Error::new("item not found in keychain"))
}

// js: import-credentials.test.js:14
// js: import-credentials.test.js:26
// js: import-credentials.test.js:34
#[tokio::test(flavor = "local")]
async fn credentials_are_read_nested_or_flat() {
    let import = Import::new();
    import.file(".claude/.credentials.json", &json!({"claudeAiOauth": stored("at")}));
    assert_eq!(import.run(DEFAULT_PATH, "darwin", no_item()).await.unwrap(), stored("at"));
    let mut dated = stored("at");
    dated["refreshTokenExpiresAt"] = json!(1_760_000_000_000_i64);
    import.file("creds.json", &dated);
    let path = import.dir.join("creds.json").to_string_lossy().into_owned();
    assert_eq!(import.run(&path, "linux", no_item()).await.unwrap(), dated);
    dated["refreshTokenExpiresAt"] = json!(null);
    import.file("creds.json", &dated);
    assert_eq!(import.run("~/creds.json", "linux", no_item()).await.unwrap(), stored("at"));
}

// js: import-credentials.test.js:42
// js: import-credentials.test.js:56
// js: import-credentials.test.js:69
// js: import-credentials.test.js:79
// js: import-credentials.test.js:89
// js: import-credentials.test.js:97
// js: import-credentials.test.js:133
#[tokio::test(flavor = "local")]
async fn on_macos_the_keychain_comes_first() {
    let nested = |creds: Value| Ok(json!({"claudeAiOauth": creds}));
    let blank = || json!({"accessToken": "", "refreshToken": ""});
    let import = Import::new();
    let run = async |keychain| import.run(DEFAULT_PATH, "darwin", keychain).await;
    assert_eq!(run(nested(stored("live"))).await.unwrap(), stored("live"));
    assert_eq!(import.asked.get(), 1);
    assert_eq!(run(nested(blank())).await.unwrap(), blank());
    let message = run(no_item()).await.unwrap_err().message.clone();
    assert!(message.starts_with("ENOENT: no such file or directory, open '"), "{message}");
    assert!(
        message.ends_with(
            "'; macOS Keychain lookup for \"Claude Code-credentials\" also failed: item not found in keychain"
        ),
        "{message}"
    );
    import.file(".claude/.credentials.json", &json!({"claudeAiOauth": stored("from-file")}));
    assert_eq!(run(nested(stored("fresh"))).await.unwrap()["accessToken"], json!("fresh"));
    assert_eq!(run(nested(blank())).await.unwrap()["accessToken"], json!("from-file"));
    assert_eq!(run(no_item()).await.unwrap()["accessToken"], json!("from-file"));
    import.dir.write(".claude/.credentials.json", "{not json");
    assert_eq!(run(no_item()).await.unwrap_err().name, "SyntaxError");
}

// js: import-credentials.test.js:109
// js: import-credentials.test.js:121
#[tokio::test(flavor = "local")]
async fn the_keychain_is_asked_only_for_the_default_path_on_macos() {
    let import = Import::new();
    let other = import.dir.join("other.json").to_string_lossy().into_owned();
    for (path, platform) in [(DEFAULT_PATH, "linux"), (other.as_str(), "darwin")] {
        assert!(import.run(path, platform, Ok(stored("at"))).await.unwrap_err().is("ENOENT"));
    }
    assert_eq!(import.asked.get(), 0);
}

const SCOPED: [&str; 6] = ["find-generic-password", "-s", "Claude Code-credentials", "-a", "ada", "-w"];
const BY_SERVICE: [&str; 4] = ["find-generic-password", "-s", "Claude Code-credentials", "-w"];

/// Look the Keychain up where the user's own item and the service's first item answer so; what was asked, in order.
async fn look_up(
    scoped: Result<Value>,
    service: Result<Value>,
    username: Option<&str>,
) -> (Result<Value>, Vec<Vec<String>>) {
    let asked = Rc::new(RefCell::new(Vec::new()));
    let seen = asked.clone();
    let exec: SecurityFn = Rc::new(move |args| {
        let answer = if args.iter().any(|a| a == "-a") { scoped.clone() } else { service.clone() };
        seen.borrow_mut().push(args);
        Box::pin(std::future::ready(answer.map(|v| js::stringify(&v) + "\n")))
    });
    let found = read_keychain_credentials(&exec, username).await;
    (found, asked.take())
}

// js: import-credentials.test.js:146
// js: import-credentials.test.js:159
// js: import-credentials.test.js:168
// js: import-credentials.test.js:179
// js: import-credentials.test.js:193
// js: import-credentials.test.js:204
#[tokio::test(flavor = "local")]
async fn the_first_item_with_a_token_is_taken() {
    let good = json!({"claudeAiOauth": stored("at")});
    let blank = json!({"claudeAiOauth": {"accessToken": "", "refreshToken": ""}});
    let stray = json!({"mcpOAuth": {}});
    for (scoped, service, username, asked) in [
        (Ok(good.clone()), Ok(stray), Some("ada"), vec![SCOPED.to_vec()]),
        (Ok(blank), Ok(good.clone()), Some("ada"), vec![SCOPED.to_vec(), BY_SERVICE.to_vec()]),
        (no_item(), Ok(good.clone()), Some("ada"), vec![SCOPED.to_vec(), BY_SERVICE.to_vec()]),
        (no_item(), Ok(good.clone()), None, vec![BY_SERVICE.to_vec()]),
    ] {
        let (found, lookups) = look_up(scoped, service, username).await;
        assert_eq!(found.unwrap(), good);
        assert_eq!(lookups, asked);
    }
    assert_eq!(look_up(no_item(), no_item(), Some("ada")).await.0.unwrap_err().message, "item not found in keychain");
}
