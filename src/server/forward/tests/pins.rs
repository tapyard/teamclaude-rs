//! Requests bound to an account, or to a list of them.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use serde_json::{Value, json};

use super::kit::*;
use crate::server::pins::{resolve_account_pin, resolve_pin_list};

fn identified(name: &str, account: &str, org: &str) -> Value {
    oauth(name, json!({"accountUuid": account, "orgUuid": org}))
}

// js: account-pin.test.js:19
#[test]
fn a_pin_names_an_account_by_id_organization_name_or_address() {
    let pool = pool(json!([
        identified("me@x.com (Acme)", "AAA", "O1"),
        identified("me@x.com (Beta)", "AAA", "O2"),
        identified("other@x.com", "BBB", "O3"),
    ]));
    for (token, index) in [("BBB", 2), ("O2", 1), ("me@x.com (Beta)", 1), ("other@x.com", 2), ("BbB", 2)] {
        assert_eq!(resolve_account_pin(&pool, token), Some(index), "{token}");
    }
}

// js: account-pin.test.js:34
#[test]
fn only_both_ids_tell_one_persons_organizations_apart() {
    let pool = pool(json!([identified("me@x.com (Acme)", "AAA", "O1"), identified("me@x.com (Beta)", "AAA", "O2")]));
    for (token, index) in [("AAA/O2", 1), ("AAA/O1", 0), ("AAA", 0), ("me@x.com", 0)] {
        assert_eq!(resolve_account_pin(&pool, token), Some(index), "{token}");
    }
}

// js: account-pin.test.js:47
// js: account-pin.test.js:53
// js: account-pin.test.js:60
#[test]
fn a_place_in_the_list_is_no_pin() {
    let of = pool(json!([oauth("alpha", json!({})), oauth("beta", json!({}))]));
    for token in ["0", "1", "nope", "", "9"] {
        assert_eq!(resolve_account_pin(&of, token), None, "{token}");
    }
    let of = pool(json!([oauth("x", json!({})), oauth("0", json!({}))]));
    assert_eq!(resolve_account_pin(&of, "0"), Some(1), "unless an account is called so");
}

fn body() -> Value {
    json!({"model": "x", "messages": []})
}

// js: account-pin.test.js:100
// js: account-pin.test.js:111
// js: account-pin.test.js:120
// js: account-pin.test.js:130
// js: account-pin.test.js:139
#[tokio::test(flavor = "local")]
async fn a_path_pin_goes_to_its_account_without_the_prefix() {
    let upstream = FakeUpstream::start(|_| ok()).await;
    let pool = pool(json!([oauth("alpha", json!({})), oauth("beta", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    pool.current_index.set(0);
    for (path, expected) in [
        ("/tc-acct/beta/v1/messages", "t-beta"),
        ("/tc-acct/alpha/v1/messages", "t-alpha"),
        ("/v1/messages", "t-alpha"),
    ] {
        assert_eq!(proxy.post(path, &[], &body()).await.status, 200, "{path}");
        let requests = upstream.requests();
        let last = requests.last().unwrap();
        assert_eq!((last.path.as_str(), token(last).as_str()), ("/v1/messages", expected));
    }
    let unknown = proxy.post("/tc-acct/ghost/v1/messages", &[], &body()).await;
    assert_eq!((unknown.status, &unknown.json()["error"]["type"]), (404, &json!("not_found_error")));
    assert_eq!(upstream.requests().len(), 3);
}

// js: account-pin.test.js:154
#[tokio::test(flavor = "local")]
async fn a_pinned_account_in_error_is_not_sent_the_request() {
    let upstream = FakeUpstream::start(|_| ok()).await;
    let pool = pool(json!([oauth("alpha", json!({"refreshToken": null})), oauth("beta", json!({}))]));
    account(&pool, 0).update(|a| a.status = AccountStatus::Error);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let response = proxy.post("/tc-acct/alpha/v1/messages", &[], &body()).await;
    assert_eq!(response.status, 429);
    let message = response.json()["error"]["message"].as_str().unwrap().to_string();
    assert!(message.starts_with("Pinned account is unavailable"), "{message}");
    assert!(upstream.requests().is_empty());
}

// js: account-pin.test.js:202
#[tokio::test(flavor = "local")]
async fn a_pin_with_a_malformed_escape_names_nobody() {
    let upstream = FakeUpstream::start(|_| ok()).await;
    let pool = pool(json!([oauth("alpha", json!({})), oauth("beta", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    for pin in ["%", "%zz", "%E0%A4", "%67%68"] {
        let path = format!("/tc-acct/{pin}/v1/messages");
        assert_eq!(within(pin, proxy.post(&path, &[], &body())).await.status, 404, "{pin}");
    }
    assert!(upstream.requests().is_empty());
}

// ── A pinned account that leaves ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq)]
enum Form {
    Path,
    Tunnel,
    Session,
    None,
}

/// What a pin to `beta` is answered once `beta` is gone.
const GONE: [(Form, &str); 3] = [
    (Form::Path, "Unknown account pin \"beta\""),
    (Form::Tunnel, "Unknown account pin \"beta\" (from TC_ACCT)"),
    (Form::Session, "Unknown account pin \"beta\" (session pin; clear it with: teamclaude switch --session --clear)"),
];

struct Fleet {
    pool: Rc<AccountManager>,
    upstream: FakeUpstream,
    proxy: Proxy,
    form: Form,
}

impl Fleet {
    /// `alpha`, `beta` and `gamma`. Tokens in `revoked` are answered 401; `on_refresh` runs in every renewal.
    async fn start(
        form: Form,
        beta_expires_at: f64,
        revoked: &'static [&str],
        on_refresh: fn(&AccountManager),
    ) -> Self {
        let upstream = FakeUpstream::start(move |req| {
            if revoked.contains(&token(req).as_str()) {
                Reply::json(401, &error("authentication_error", "OAuth access token has been revoked"))
            } else {
                ok()
            }
        })
        .await;
        let late: Rc<RefCell<Option<Rc<AccountManager>>>> = Rc::default();
        let manager = late.clone();
        let refresh_fn = refreshing(move |_| {
            on_refresh(manager.borrow().as_ref().unwrap());
            Ok(tokens("t-renewed", "r2"))
        });
        let accounts = json!([
            oauth("alpha", json!({})),
            oauth("beta", json!({"expiresAt": beta_expires_at})),
            oauth("gamma", json!({}))
        ]);
        let pool = pool_with(accounts, ManagerOptions { refresh_fn, ..ManagerOptions::default() });
        late.replace(Some(pool.clone()));
        if form == Form::Session {
            pool.session_pins.borrow_mut().set("sess-pin", Some("beta"), now_ms());
        }
        let proxy = if form == Form::Tunnel {
            Proxy::tunnel(&pool, &upstream.url(), json!({"proxy": {"apiKey": "k"}}), "beta").await
        } else {
            Proxy::start(&pool, &upstream.url(), json!({})).await
        };
        Self { pool, upstream, proxy, form }
    }

    async fn send(&self) -> RawResponse {
        let path = if self.form == Form::Path { "/tc-acct/beta/v1/messages" } else { "/v1/messages" };
        let session = [("x-claude-code-session-id", "sess-pin")];
        let headers = if self.form == Form::Session { &session[..] } else { &[] };
        self.proxy.post(path, headers, &body()).await
    }

    /// Send with `beta` paused for an hour, and remove it once the request waits for admission.
    async fn remove_in_admission(&self) -> RawResponse {
        self.pool.pause_account(1, 3600.0, None);
        let activity = self.proxy.activity();
        let removal = async {
            // It goes on to admission without a pause for breath.
            eventually("the request at admission", || !told(&activity, "routed").is_empty()).await;
            remove(&self.pool, "beta");
        };
        tokio::join!(self.send(), removal).0
    }
}

fn valid() -> f64 {
    now_ms() + HOUR
}

fn assert_gone(response: &RawResponse, form: Form, message: &str) {
    assert_eq!(response.status, 404, "{form:?}");
    assert_eq!(response.json()["error"], json!({"type": "not_found_error", "message": message}), "{form:?}");
}

// js: account-pin.test.js:278
#[tokio::test(flavor = "local")]
async fn a_pin_holds_its_account_though_the_list_is_renumbered_before_the_forward() {
    let fleet = Fleet::start(Form::Path, valid(), &[], |_| {}).await;
    let pool = fleet.pool.clone();
    fleet.proxy.hooks.on_request_start.set(Rc::new(move |_, _| remove(&pool, "alpha")));
    assert_eq!(fleet.send().await.status, 200);
    assert_eq!(seen(&fleet.upstream), ["t-beta"]);
}

// js: account-pin.test.js:287
#[tokio::test(flavor = "local")]
async fn and_while_the_request_is_in_flight() {
    let fleet = Fleet::start(Form::Path, valid(), &["t-beta"], |pool| remove(pool, "alpha")).await;
    assert_eq!(fleet.send().await.status, 200);
    assert_eq!(seen(&fleet.upstream), ["t-beta", "t-renewed"]);
}

// js: account-pin.test.js:305
#[tokio::test(flavor = "local")]
async fn a_pin_whose_account_leaves_in_flight_names_nobody() {
    for (form, message) in GONE {
        let fleet = Fleet::start(form, valid(), &["t-beta"], |pool| remove(pool, "beta")).await;
        assert_gone(&fleet.send().await, form, message);
        assert_eq!(seen(&fleet.upstream), ["t-beta"], "and no other account serves it");
    }
}

// js: account-pin.test.js:322
// js: account-pin.test.js:345
#[tokio::test(flavor = "local")]
async fn one_whose_account_leaves_during_the_renewal_is_not_sent() {
    for (form, message) in GONE {
        let fleet = Fleet::start(form, now_ms() - HOUR, &[], |pool| remove(pool, "beta")).await;
        assert_gone(&fleet.send().await, form, message);
        assert!(fleet.upstream.requests().is_empty());
    }
    // Also when the token was still good.
    let fleet = Fleet::start(Form::Path, now_ms() + 30_000.0, &[], |pool| remove(pool, "beta")).await;
    assert_eq!(fleet.send().await.status, 404);
    assert!(fleet.upstream.requests().is_empty());
}

// js: account-pin.test.js:332
// js: account-pin.test.js:390
#[tokio::test(flavor = "local")]
async fn one_whose_account_leaves_in_admission_is_answered_at_once() {
    for (form, message) in GONE {
        let fleet = Fleet::start(form, valid(), &[], |_| {}).await;
        let beta = account(&fleet.pool, 1);
        assert_gone(&fleet.remove_in_admission().await, form, message);
        assert!(fleet.upstream.requests().is_empty());
        assert_eq!(beta.borrow().in_flight, 0, "no slot was taken");
    }
}

// js: account-pin.test.js:356
#[tokio::test(flavor = "local")]
async fn without_a_pin_another_account_serves_after_a_renewal_that_lost_its_account() {
    let fleet = Fleet::start(Form::None, now_ms() - HOUR, &[], |pool| remove(pool, "beta")).await;
    fleet.pool.current_index.set(1);
    assert_eq!(fleet.send().await.status, 200);
    assert_eq!(seen(&fleet.upstream), ["t-gamma"]);
}

// js: account-pin.test.js:372
#[tokio::test(flavor = "local")]
async fn and_after_an_admission_that_did() {
    let fleet = Fleet::start(Form::None, valid(), &[], |_| {}).await;
    fleet.pool.current_index.set(1);
    assert_eq!(fleet.remove_in_admission().await.status, 200);
    let seen = seen(&fleet.upstream);
    assert!(seen.len() == 1 && seen[0] != "t-beta", "{seen:?}");
}

// js: account-pin.test.js:407
#[tokio::test(flavor = "local")]
async fn requests_on_the_ramp_of_a_removed_account_are_answered_and_take_no_slot() {
    let first_held = Gate::new();
    let gate = first_held.clone();
    let upstream = FakeUpstream::start(move |_| {
        let body = "{\"ok\":true}";
        Reply::raw("").wait(&gate).then_raw(format!("HTTP/1.1 200 OK\r\ncontent-length: 11\r\n\r\n{body}"))
    })
    .await;
    let ramp = json!({"enabled": true, "startConc": 1, "stepConc": 1, "stepMs": 3_600_000, "windowMs": 3_600_000,
        "pollMs": 20});
    let pool = pool_with(
        json!([oauth("alpha", json!({})), oauth("beta", json!({})), oauth("gamma", json!({}))]),
        ManagerOptions { ramp, ..ManagerOptions::default() },
    );
    let beta = account(&pool, 1);
    beta.update(|a| a.ramp_started_at = Some(now_ms()));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let activity = proxy.activity();
    let path = "/tc-acct/beta/v1/messages";
    let body = body();
    let send = || proxy.post(path, &[], &body);
    let removal = async {
        upstream.received(1).await;
        let later = async { tokio::join!(send(), send()) };
        let remove = async {
            eventually("both at admission", || told(&activity, "routed").len() == 3).await;
            remove(&pool, "beta");
        };
        let ((one, two), ()) = tokio::join!(later, remove);
        assert_eq!((one.status, two.status), (404, 404));
        assert_eq!(beta.borrow().in_flight, 1, "only the first request's");
        first_held.open();
    };
    let (first, ()) = tokio::join!(send(), removal);
    assert_eq!(first.status, 200);
    assert_eq!(seen(&upstream), ["t-beta"]);
}

// js: account-pin.test.js:451
#[tokio::test(flavor = "local")]
async fn a_pin_that_goes_with_its_client_counts_as_abandoned() {
    let upstream = FakeUpstream::start(|_| ok()).await;
    let client: Rc<RefCell<Option<RawClient>>> = Rc::default();
    let late: Rc<RefCell<Option<Rc<AccountManager>>>> = Rc::default();
    let gone = Gate::new();
    let (leaving, manager, left) = (client.clone(), late.clone(), gone.clone());
    let refresh_fn: RefreshFn = Rc::new(move |_, _| {
        let (leaving, manager, left) = (leaving.clone(), manager.clone(), left.clone());
        Box::pin(async move {
            remove(manager.borrow().as_ref().unwrap(), "beta");
            drop(leaving.take());
            left.opened().await;
            Ok(tokens("t-renewed", "r2"))
        })
    });
    let pool = pool_with(
        json!([
            oauth("alpha", json!({})),
            oauth("beta", json!({"expiresAt": now_ms() - HOUR})),
            oauth("gamma", json!({}))
        ]),
        ManagerOptions { refresh_fn: Some(refresh_fn), ..ManagerOptions::default() },
    );
    late.replace(Some(pool.clone()));
    // A session that got nothing the last time: an answer would clear that, a departure does not.
    starve(&pool, "sess-gone");
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let activity = proxy.activity();
    let mut connection = RawClient::connect(proxy.port).await;
    let headers = [("content-type", "application/json"), ("x-claude-code-session-id", "sess-gone")];
    connection.request("POST", "/tc-acct/beta/v1/messages", &headers, crate::js::stringify(&body()).as_bytes()).await;
    client.replace(Some(connection));
    eventually("the client to go", || client.borrow().is_none() && proxy.server.connection_count() == 0).await;
    gone.open();
    eventually("the end of the request", || !told(&activity, "end").is_empty()).await;
    assert_eq!(told(&activity, "end")[0].status, Some(499));
    assert_eq!(starved(&pool, "sess-gone"), 1, "neither served nor starved");
}

// js: account-pin.test.js:487
#[tokio::test(flavor = "local")]
async fn a_pin_that_goes_in_admission_leaves_the_slots_of_others_alone() {
    let held = Gate::new();
    let gate = held.clone();
    let upstream = FakeUpstream::start(move |_| {
        Reply::raw("").wait(&gate).then_raw("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}")
    })
    .await;
    let pool = pool(json!([oauth("alpha", json!({})), oauth("beta", json!({})), oauth("gamma", json!({}))]));
    let gamma = account(&pool, 2);
    pool.pause_account(1, 3600.0, None);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let activity = proxy.activity();
    let body = body();
    let beta = async {
        upstream.received(1).await;
        let removal = async {
            eventually("beta at admission", || told(&activity, "routed").len() == 2).await;
            // gamma takes beta's place in the list.
            remove(&pool, "beta");
        };
        let (response, ()) = tokio::join!(proxy.post("/tc-acct/beta/v1/messages", &[], &body), removal);
        assert_eq!(response.status, 404);
        assert_eq!(gamma.borrow().in_flight, 1);
        held.open();
    };
    let (response, ()) = tokio::join!(proxy.post("/tc-acct/gamma/v1/messages", &[], &body), beta);
    assert_eq!(response.status, 200);
    assert_eq!(gamma.borrow().in_flight, 0);
    assert_eq!(seen(&upstream), ["t-gamma"]);
}

// ── A list of API keys ───────────────────────────────────────

fn low_credit() -> Reply {
    Reply::json(
        400,
        &error(
            "invalid_request_error",
            "Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits.",
        ),
    )
}

/// A key held in reserve: `key-<name>`, switched off for rotation.
fn credit(name: &str, extra: Value) -> Value {
    api_key(name, merged(json!({"apiKey": format!("key-{name}"), "priority": 100, "disabled": true}), extra))
}

fn plan() -> Value {
    oauth("plan", json!({"accessToken": "plan-token", "refreshToken": null, "allowExtraUsage": true}))
}

fn served_by(token: &str) -> Reply {
    Reply::json(200, &json!({"ok": true, "key": token}))
}

type Spent = Rc<RefCell<HashSet<&'static str>>>;

/// Billing refuses these credentials.
async fn billing(depleted: &[&'static str]) -> (FakeUpstream, Spent) {
    let depleted: Spent = Rc::new(RefCell::new(depleted.iter().copied().collect()));
    let refused = depleted.clone();
    let upstream = FakeUpstream::start(move |req| {
        let token = token(req);
        if refused.borrow().contains(token.as_str()) { low_credit() } else { served_by(&token) }
    })
    .await;
    (upstream, depleted)
}

/// A listener whose requests all carry the pin.
async fn pinned(accounts: Value, pin: &str, upstream: &FakeUpstream) -> (Rc<AccountManager>, Proxy) {
    pinned_with(accounts, pin, upstream, ManagerOptions::default()).await
}

async fn pinned_with(
    accounts: Value,
    pin: &str,
    upstream: &FakeUpstream,
    options: ManagerOptions,
) -> (Rc<AccountManager>, Proxy) {
    let pool = pool_with(accounts, options);
    // The probe of a dry pool stays out of it.
    pool.next_probe_at.set(now_ms() + 60_000.0);
    let proxy = Proxy::tunnel(&pool, &upstream.url(), json!({}), pin).await;
    (pool, proxy)
}

/// Who served a request, or the status of the refusal.
async fn asked(proxy: &Proxy) -> Result<String, u16> {
    let response = proxy.ask("claude-opus-5").await;
    if response.status == 200 { Ok(response.json()["key"].as_str().unwrap().to_string()) } else { Err(response.status) }
}

const UNAVAILABLE: &str = "Pinned account is unavailable (rate-limited, errored, or already tried). Retry shortly.";

async fn assert_unavailable(proxy: &Proxy) {
    let response = proxy.ask("claude-opus-5").await;
    assert_eq!((response.status, response.json()), (429, error("rate_limit_error", UNAVAILABLE)));
}

fn three_credits() -> Value {
    json!([plan(), credit("a", json!({})), credit("b", json!({})), credit("c", json!({}))])
}

// js: pin-list.test.js:94
#[test]
fn a_pin_is_one_name_or_a_list_whose_every_name_matches() {
    let pool =
        pool(json!([credit("a", json!({})), credit("b", json!({})), credit("c (Acme, Inc.)", json!({})), plan()]));
    for (token, indices) in [
        ("b", Some(vec![1])),
        ("b,a", Some(vec![1, 0])),
        (" a , b ", Some(vec![0, 1])),
        ("a,b,a", Some(vec![0, 1])),
        ("c (Acme, Inc.)", Some(vec![2])),
        ("a,ghost", None),
        ("a,", None),
        ("ghost", None),
        ("", None),
    ] {
        assert_eq!(resolve_pin_list(&pool, token), indices, "{token:?}");
    }
}

// js: pin-list.test.js:109
// js: pin-list.test.js:118
#[tokio::test(flavor = "local")]
async fn a_key_refused_for_billing_hands_the_request_to_the_next_of_its_list() {
    let printed = console::capture();
    let (upstream, _) = billing(&["key-a"]).await;
    let (pool, proxy) = pinned(three_credits(), "a,b", &upstream).await;
    assert_eq!(asked(&proxy).await, Ok("key-b".into()));
    assert_eq!(seen(&upstream), ["key-a", "key-b"]);
    assert!(account(&pool, 1).borrow().billing_rejected_until.unwrap() > now_ms());
    let moves: Vec<String> =
        printed.lines().into_iter().filter(|l| l.contains("refused for billing; this request moves")).collect();
    assert_eq!(
        moves,
        [
            "[TeamClaude] Pinned account \"a\" refused for billing; this request moves to \"b\", the next account its pin names"
        ]
    );
}

// js: pin-list.test.js:128
#[tokio::test(flavor = "local")]
async fn later_requests_pass_over_a_cooling_key_and_try_it_again_afterwards() {
    let (upstream, depleted) = billing(&["key-a", "key-b"]).await;
    let (pool, proxy) = pinned(three_credits(), "a,b,c", &upstream).await;
    let cooled = || account(&pool, 1).update(|a| a.billing_rejected_until = Some(now_ms() - 1.0));
    assert_eq!(asked(&proxy).await, Ok("key-c".into()));
    assert_eq!(seen(&upstream), ["key-a", "key-b", "key-c"]);
    assert_eq!(asked(&proxy).await, Ok("key-c".into()));
    assert_eq!(seen(&upstream)[3..], ["key-c"]);
    cooled();
    assert_eq!(asked(&proxy).await, Ok("key-c".into()));
    assert_eq!(seen(&upstream)[4..], ["key-a", "key-c"]);
    cooled();
    depleted.borrow_mut().remove("key-a");
    assert_eq!(asked(&proxy).await, Ok("key-a".into()));
    assert_eq!(seen(&upstream)[6..], ["key-a"]);
}

// js: pin-list.test.js:150
#[tokio::test(flavor = "local")]
async fn a_list_refused_to_its_end_ends_as_a_pin_does() {
    let (upstream, _) = billing(&["key-a", "key-b"]).await;
    let (_pool, proxy) = pinned(three_credits(), "a,b", &upstream).await;
    assert_unavailable(&proxy).await;
    assert_eq!(seen(&upstream), ["key-a", "key-b"]);
}

// js: pin-list.test.js:168
#[tokio::test(flavor = "local")]
async fn a_list_never_moves_to_or_from_a_subscription_for_billing() {
    for (pin, sent) in [("a,plan", &["key-a"][..]), ("a,plan,b", &["key-a", "key-b"]), ("plan,a", &["plan-token"])] {
        let (upstream, _) = billing(&["key-a", "plan-token"]).await;
        let (_pool, proxy) = pinned(three_credits(), pin, &upstream).await;
        match pin {
            "a,plan" => assert_unavailable(&proxy).await,
            "a,plan,b" => assert_eq!(asked(&proxy).await, Ok("key-b".into())),
            _ => {
                let response = proxy.ask("claude-opus-5").await;
                let message = "Upstream billing refused every eligible account. Check billing or purchase credits; TeamClaude retries after the billing cooldown.";
                assert_eq!((response.status, response.json()), (402, error("billing_error", message)));
            }
        }
        assert_eq!(seen(&upstream), sent, "{pin}");
    }
}

// js: pin-list.test.js:182
#[tokio::test(flavor = "local")]
async fn a_key_at_its_cap_or_of_another_provider_is_passed_over() {
    for extra in [json!({"maxUsage": 0.5}), json!({"provider": "codex", "upstream": "http://127.0.0.1:9"})] {
        let (upstream, _) = billing(&["key-a"]).await;
        let accounts = json!([plan(), credit("a", json!({})), credit("b", extra), credit("c", json!({}))]);
        let (pool, proxy) = pinned(accounts, "a,b,c", &upstream).await;
        week(&pool, 2, 0.9);
        assert_eq!(asked(&proxy).await, Ok("key-c".into()));
        assert_eq!(seen(&upstream), ["key-a", "key-c"]);
    }
}

// js: pin-list.test.js:202
// js: pin-list.test.js:213
#[tokio::test(flavor = "local")]
async fn a_removal_during_the_refused_request_does_not_shift_the_list() {
    for pin in ["a,b", "a,x,b"] {
        let late: Rc<RefCell<Option<Rc<AccountManager>>>> = Rc::default();
        let manager = late.clone();
        let upstream = FakeUpstream::start(move |req| {
            if token(req) != "key-a" {
                return served_by(&token(req));
            }
            remove(manager.borrow().as_ref().unwrap(), "x");
            low_credit()
        })
        .await;
        let accounts = json!([
            plan(),
            credit("x", json!({})),
            credit("a", json!({})),
            credit("y", json!({})),
            credit("b", json!({}))
        ]);
        let (pool, proxy) = pinned(accounts, pin, &upstream).await;
        late.replace(Some(pool));
        assert_eq!(asked(&proxy).await, Ok("key-b".into()));
        assert_eq!(seen(&upstream), ["key-a", "key-b"], "{pin}");
    }
}

// js: pin-list.test.js:225
#[tokio::test(flavor = "local")]
async fn after_the_move_the_request_ends_where_it_went() {
    let upstream = FakeUpstream::start(|req| {
        if token(req) == "key-a" {
            low_credit()
        } else {
            Reply::json(403, &error("permission_error", "Request not allowed"))
        }
    })
    .await;
    let (_pool, proxy) = pinned(three_credits(), "a,b", &upstream).await;
    let response = proxy.ask("claude-opus-5").await;
    assert_eq!((response.status, &response.json()["error"]["type"]), (502, &json!("proxy_error")));
    assert_eq!(seen(&upstream), ["key-a", "key-b"]);
}

// js: pin-list.test.js:240
#[tokio::test(flavor = "local")]
async fn the_next_of_the_list_can_be_the_first_of_the_pool() {
    let (upstream, _) = billing(&["key-a"]).await;
    let accounts = json!([credit("b", json!({})), plan(), credit("a", json!({}))]);
    let (_pool, proxy) = pinned(accounts, "a,b", &upstream).await;
    assert_eq!(asked(&proxy).await, Ok("key-b".into()));
    assert_eq!(seen(&upstream), ["key-a", "key-b"]);
}

// js: pin-list.test.js:247
#[tokio::test(flavor = "local")]
async fn another_400_moves_nothing() {
    let invalid = error("invalid_request_error", "messages: field required");
    let answer = invalid.clone();
    let upstream = FakeUpstream::start(move |_| Reply::json(400, &answer)).await;
    let (_pool, proxy) = pinned(three_credits(), "a,b", &upstream).await;
    let response = proxy.ask("claude-opus-5").await;
    assert_eq!((response.status, response.json()), (400, invalid));
    assert_eq!(seen(&upstream), ["key-a"]);
}

// js: pin-list.test.js:258
#[tokio::test(flavor = "local")]
async fn nothing_moves_once_the_answer_has_begun() {
    let refuse = Gate::new();
    let refusing = refuse.clone();
    let upstream = FakeUpstream::start(move |req| match token(req).as_str() {
        "key-a" if refusing.is_open() => low_credit(),
        "key-a" => Reply::sse()
            .event(&json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant",
                "content": [], "model": "claude-opus-5", "usage": {"input_tokens": 1, "output_tokens": 0}}}))
            .wait(&refusing)
            .close(),
        other => served_by(other),
    })
    .await;
    let accounts = json!([credit("a", json!({})), credit("b", json!({}))]);
    let (_pool, proxy) = pinned(accounts, "a,b", &upstream).await;
    let mut client = RawClient::connect(proxy.port).await;
    client.request("POST", "/v1/messages", &[], br#"{"model":"claude-opus-5","stream":true}"#).await;
    client.read_until("message_start").await;
    refuse.open();
    let rest = client.read_to_end().await;
    assert!(!String::from_utf8_lossy(&rest).contains("key-b"));
    assert_eq!(seen(&upstream), ["key-a"]);
    assert_eq!(asked(&proxy).await, Ok("key-b".into()));
    assert_eq!(seen(&upstream), ["key-a", "key-a", "key-b"]);
}

// js: pin-list.test.js:295
// js: pin-list.test.js:303
#[tokio::test(flavor = "local")]
async fn a_pin_to_one_name_never_moves_and_may_hold_a_comma() {
    let (upstream, _) = billing(&["key-a"]).await;
    let (_pool, proxy) = pinned(three_credits(), "a", &upstream).await;
    assert_unavailable(&proxy).await;
    assert_unavailable(&proxy).await;
    assert_eq!(seen(&upstream), ["key-a", "key-a"]);

    let (upstream, _) = billing(&[]).await;
    let accounts = json!([credit("ops", json!({})), credit("ops (Acme, Inc.)", json!({"disabled": false}))]);
    let (_pool, proxy) = pinned(accounts, "ops (Acme, Inc.)", &upstream).await;
    assert_eq!(asked(&proxy).await, Ok("key-ops (Acme, Inc.)".into()));
    assert_eq!(seen(&upstream), ["key-ops (Acme, Inc.)"]);
}

// js: pin-list.test.js:310
#[tokio::test(flavor = "local")]
async fn a_list_with_an_unknown_name_is_refused_whole() {
    let (upstream, _) = billing(&[]).await;
    let accounts = json!([credit("a", json!({})), credit("b", json!({}))]);
    let (_pool, proxy) = pinned(accounts, "a,ghost", &upstream).await;
    let response = proxy.ask("claude-opus-5").await;
    assert_eq!((response.status, &response.json()["error"]["type"]), (404, &json!("not_found_error")));
    assert!(upstream.requests().is_empty());
}

// js: pin-list.test.js:321
#[tokio::test(flavor = "local")]
async fn a_list_in_the_path_moves_the_same_way() {
    let (upstream, _) = billing(&["key-a"]).await;
    let pool = pool(three_credits());
    pool.next_probe_at.set(now_ms() + 60_000.0);
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let body = json!({"model": "claude-opus-5", "max_tokens": 1, "messages": []});
    let response = proxy.post("/tc-acct/a,b/v1/messages", &[], &body).await;
    assert_eq!((response.status, response.json()), (200, json!({"ok": true, "key": "key-b"})));
    assert_eq!(seen(&upstream), ["key-a", "key-b"]);
}

// ── A list of subscriptions ──────────────────────────────────

/// A login without a refresh token; its token is `tok-<name>`.
fn sub(name: &str, extra: Value) -> Value {
    oauth(name, merged(json!({"accessToken": format!("tok-{name}"), "refreshToken": null}), extra))
}

fn abc() -> Value {
    json!([sub("a", json!({})), sub("b", json!({})), sub("c", json!({}))])
}

/// These tokens have spent their 5-hour window.
async fn quota(spent: &[&'static str]) -> (FakeUpstream, Spent) {
    let spent: Spent = Rc::new(RefCell::new(spent.iter().copied().collect()));
    let rejected = spent.clone();
    let upstream = FakeUpstream::start(move |req| {
        let token = token(req);
        if !rejected.borrow().contains(token.as_str()) {
            return served_by(&token);
        }
        Reply::json_with(
            429,
            &[
                ("retry-after", "3600"),
                ("anthropic-ratelimit-unified-status", "rejected"),
                ("anthropic-ratelimit-unified-5h-status", "rejected"),
                ("anthropic-ratelimit-unified-5h-utilization", "1.0"),
            ],
            &error("rate_limit_error", "rate limited"),
        )
    })
    .await;
    (upstream, spent)
}

fn week(pool: &AccountManager, index: i64, used: f64) {
    set_quota(&account(pool, index), json!({"unified7d": used, "unified7dReset": now_ms() + 24.0 * HOUR}));
}

// js: pin-list.test.js:365
#[tokio::test(flavor = "local")]
async fn a_list_of_subscriptions_is_walked_for_quota() {
    let (upstream, spent) = quota(&["tok-b"]).await;
    let (pool, proxy) = pinned(abc(), "b,c", &upstream).await;
    assert_eq!(asked(&proxy).await, Ok("tok-c".into()));
    assert_eq!(seen(&upstream), ["tok-b", "tok-c"]);
    assert_eq!(asked(&proxy).await, Ok("tok-c".into()));
    assert_eq!(seen(&upstream)[2..], ["tok-c"]);
    spent.borrow_mut().remove("tok-b");
    pool.clear_rate_limited(1);
    set_quota(&account(&pool, 1), json!({"unified5h": 0.1, "unifiedStatus": "allowed"}));
    assert_eq!(asked(&proxy).await, Ok("tok-b".into()));
}

// js: pin-list.test.js:381
// js: pin-list.test.js:392
// js: pin-list.test.js:451
#[tokio::test(flavor = "local")]
async fn the_first_under_its_threshold_serves_else_the_first_past_it() {
    let (upstream, _) = quota(&[]).await;
    let (pool, proxy) = pinned(abc(), "b,c", &upstream).await;
    week(&pool, 1, 0.99);
    assert_eq!(asked(&proxy).await, Ok("tok-c".into()));

    // A cap is harder than a threshold.
    let accounts =
        json!([sub("a", json!({})), sub("b", json!({"maxUsage": 0.9})), sub("c", json!({})), sub("d", json!({}))]);
    let (pool, proxy) = pinned(accounts, "b,c,d", &upstream).await;
    for (index, used) in [(1, 0.95), (2, 0.99), (3, 0.985)] {
        week(&pool, index, used);
    }
    assert_eq!(asked(&proxy).await, Ok("tok-c".into()));

    // And a window at its end is no threshold.
    let (pool, proxy) = pinned(abc(), "b,c", &upstream).await;
    set_quota(&account(&pool, 1), json!({"unified5h": 1, "unified5hReset": now_ms() + HOUR}));
    week(&pool, 2, 0.99);
    assert_eq!(asked(&proxy).await, Ok("tok-c".into()));
    assert_eq!(seen(&upstream), ["tok-c", "tok-c", "tok-c"]);
}

// js: pin-list.test.js:403
// js: pin-list.test.js:413
// js: pin-list.test.js:420
#[tokio::test(flavor = "local")]
async fn a_list_of_subscriptions_never_leaves_the_list() {
    let (upstream, _) = quota(&["tok-b", "tok-c"]).await;
    let (_pool, proxy) = pinned(abc(), "b,c", &upstream).await;
    assert_eq!(asked(&proxy).await, Err(429));
    assert_eq!(seen(&upstream), ["tok-b", "tok-c"]);

    // What rotation leaves alone, a pin does not.
    let (upstream, _) = quota(&["tok-b"]).await;
    let accounts =
        json!([sub("a", json!({})), sub("b", json!({"disabled": true})), sub("c", json!({"cordoned": true}))]);
    let (_pool, proxy) = pinned(accounts, "b,c", &upstream).await;
    assert_eq!(asked(&proxy).await, Ok("tok-c".into()));
    assert_eq!(seen(&upstream), ["tok-b", "tok-c"]);

    let (upstream, _) = quota(&["tok-b"]).await;
    let (_pool, proxy) = pinned(json!([sub("a", json!({})), sub("b", json!({}))]), "b", &upstream).await;
    assert_eq!(asked(&proxy).await, Err(429));
    assert_eq!(seen(&upstream), ["tok-b"]);
}

// js: pin-list.test.js:431
#[tokio::test(flavor = "local")]
async fn a_rate_limit_does_not_move_a_request_along_the_list() {
    let _clock = clock_of_timers();
    let printed = console::capture();
    let first = std::cell::Cell::new(true);
    let upstream = FakeUpstream::start(move |req| {
        let token = token(req);
        if token != "tok-b" || !first.replace(false) {
            return served_by(&token);
        }
        Reply::json_with(
            429,
            &[
                ("retry-after", "1"),
                ("anthropic-ratelimit-unified-5h-status", "allowed"),
                ("anthropic-ratelimit-unified-5h-utilization", "0.99"),
            ],
            &error("rate_limit_error", "rate limited"),
        )
    })
    .await;
    let (_pool, proxy) = pinned(abc(), "b,c", &upstream).await;
    driven(&printed, proxy.ask("claude-opus-5")).await;
    let seen = seen(&upstream);
    assert!(seen[0] == "tok-b" && !seen.contains(&"tok-c".into()), "{seen:?}");
}

// js: pin-list.test.js:460
// js: pin-list.test.js:468
#[tokio::test(flavor = "local")]
async fn a_token_that_is_not_renewed_or_an_account_that_goes_moves_the_request_on() {
    for goes in [false, true] {
        let (upstream, _) = quota(&[]).await;
        let late: Rc<RefCell<Option<Rc<AccountManager>>>> = Rc::default();
        let manager = late.clone();
        let refresh_fn = refreshing(move |_| {
            if !goes {
                return Err(Error::new("refresh 503").with_status(503));
            }
            remove(manager.borrow().as_ref().unwrap(), "b");
            Ok(tokens("tok-b2", "r2"))
        });
        let expired = json!({"refreshToken": "r", "expiresAt": now_ms() - 1000.0});
        let accounts = json!([sub("a", json!({})), sub("b", expired), sub("c", json!({}))]);
        let options = ManagerOptions { refresh_fn, ..ManagerOptions::default() };
        let (pool, proxy) = pinned_with(accounts, "b,c", &upstream, options).await;
        late.replace(Some(pool));
        assert_eq!(asked(&proxy).await, Ok("tok-c".into()), "{goes}");
        assert_eq!(seen(&upstream), ["tok-c"]);
        late.replace(None);
    }
}

// js: pin-list.test.js:487
#[tokio::test(flavor = "local")]
async fn an_advisor_that_bars_the_whole_list_is_set_aside_when_only_preferred() {
    let (upstream, _) = quota(&[]).await;
    let caps = json!({"maxUsage": {"unified7dFable": 0.7}});
    let accounts = json!([sub("a", json!({})), sub("b", caps.clone()), sub("c", caps)]);
    let options = ManagerOptions { advisor_eligibility: json!("prefer"), ..ManagerOptions::default() };
    let (pool, proxy) = pinned_with(accounts, "b,c", &upstream, options).await;
    for index in [1, 2] {
        let reset = now_ms() + 24.0 * HOUR;
        let fields =
            json!({"unified7d": 0.2, "unified7dReset": reset, "unified7dFable": 0.75, "unified7dFableReset": reset});
        set_quota(&account(&pool, index), fields);
    }
    set_quota(&account(&pool, 1), json!({"unified5h": 1, "unified5hReset": now_ms() + HOUR}));
    let body = json!({"model": "claude-opus-5", "max_tokens": 1, "messages": [],
        "tools": [{"type": "advisor_20260301", "name": "advisor", "model": "claude-fable-5-1"}]});
    let response = proxy.post("/v1/messages", &[], &body).await;
    assert_eq!((response.status, response.json()["key"].as_str()), (200, Some("tok-c")));
    assert_eq!(seen(&upstream), ["tok-c"]);
}

// ── Pins and providers ───────────────────────────────────────

// js: pinned-provider.test.js:35
// js: pinned-provider.test.js:49
#[tokio::test(flavor = "local")]
async fn a_subscription_is_not_pinned_to_another_providers_request() {
    let upstream = FakeUpstream::start(|_| ok()).await;
    let pool = pool(json!([oauth("claude-sub", json!({}))]));
    let proxy = Proxy::start(&pool, &upstream.url(), json!({})).await;
    let refused = proxy.post("/tc-acct/claude-sub/backend-api/codex/responses", &[], &body()).await;
    let message = "Pinned account \"claude-sub\" is a anthropic subscription and cannot serve a codex request.";
    assert_eq!((refused.status, refused.json()), (400, error("invalid_request_error", message)));
    assert!(upstream.requests().is_empty());
    assert_eq!(proxy.post("/tc-acct/claude-sub/v1/messages", &[], &body()).await.status, 200);
    assert_eq!(upstream.requests().len(), 1);
}

// js: pinned-provider.test.js:64
#[tokio::test(flavor = "local")]
async fn an_api_key_may_be_pinned_for_any_caller() {
    let upstream = FakeUpstream::start(|_| ok()).await;
    let proxy = Proxy::start(&pool(json!([api_key("shared", json!({}))])), &upstream.url(), json!({})).await;
    for path in ["/tc-acct/shared/v1/messages", "/tc-acct/shared/backend-api/codex/responses"] {
        assert_eq!(proxy.post(path, &[], &body()).await.status, 200, "{path}");
    }
    assert_eq!(upstream.requests().len(), 2);
}
