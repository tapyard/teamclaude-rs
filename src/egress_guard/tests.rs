use serde_json::json;

use super::*;
use crate::error::{Error, Result};
use crate::transport::fetch::FetchResponse;

/// A probe answering from a list, the last entry for ever, that counts its runs.
fn fake_probe(ips: &[Option<&str>]) -> (FetchFn, Rc<Cell<usize>>) {
    let calls = Rc::new(Cell::new(0));
    let count = calls.clone();
    let ips: Vec<Option<String>> = ips.iter().map(|ip| ip.map(str::to_string)).collect();
    let fetch: FetchFn = Rc::new(move |_, _| {
        let ip = ips[count.get().min(ips.len() - 1)].clone();
        count.set(count.get() + 1);
        async move {
            let answer: Result<FetchResponse> = match ip {
                Some(ip) => Ok(FetchResponse::new(200, [("content-type", "text/plain")], format!("{ip}\n"))),
                None => Err(Error::new("getaddrinfo ENOTFOUND")),
            };
            answer
        }
        .boxed_local()
    });
    (fetch, calls)
}

fn pinned(pin: &[&str]) -> Option<Pin> {
    Some(Pin::List(pin.iter().map(|s| s.to_string()).collect()))
}

fn guard(pin: Option<Pin>, fetch: FetchFn, options: EgressOptions) -> EgressGuard {
    EgressGuard::new(EgressOptions { pin, fetch: Some(fetch), ..options })
}

fn state(ok: bool, ip: &str, expected: &[&str]) -> EgressState {
    EgressState { ok, ip: Some(ip.into()), expected: expected.iter().map(|s| s.to_string()).collect() }
}

// js: egress-guard.test.js:17
#[test]
fn with_no_pin_configured_the_guard_is_not_built() {
    let build = |config| create_egress_guard(&config, Rc::new(|_| {}));
    assert!(build(json!({})).is_none());
    assert!(build(json!({"egress": {}})).is_none());
    assert!(build(json!({"egress": {"pin": "auto"}})).unwrap().enabled());
}

// js: egress-guard.test.js:23
#[tokio::test(flavor = "local")]
async fn an_explicit_pin_allows_only_that_address() {
    let (fetch, _) = fake_probe(&[Some("203.0.113.7")]);
    let same = guard(pinned(&["203.0.113.7"]), fetch.clone(), EgressOptions::default());
    assert_eq!(same.check(false).await, state(true, "203.0.113.7", &["203.0.113.7"]));
    let other = guard(pinned(&["198.51.100.9"]), fetch, EgressOptions::default());
    let got = other.check(false).await;
    assert!(!got.ok);
    assert_eq!(got.ip.as_deref(), Some("203.0.113.7"));
}

// js: egress-guard.test.js:34
#[tokio::test(flavor = "local")]
async fn several_pinned_addresses_are_all_accepted() {
    let (fetch, _) = fake_probe(&[Some("198.51.100.9")]);
    let g = guard(pinned(&["203.0.113.7", "198.51.100.9"]), fetch, EgressOptions::default());
    assert!(g.check(false).await.ok);
}

// js: egress-guard.test.js:42
#[tokio::test(flavor = "local")]
async fn auto_latches_onto_the_first_address_it_sees() {
    let (fetch, _) = fake_probe(&[Some("203.0.113.7"), Some("192.0.2.55")]);
    let g = guard(Some(Pin::Auto), fetch, EgressOptions { ttl_ms: 0.0, ..EgressOptions::default() });
    assert!(g.check(false).await.ok);
    assert_eq!(g.check(true).await, state(false, "192.0.2.55", &["203.0.113.7"]));
}

// js: egress-guard.test.js:55
#[tokio::test(flavor = "local")]
async fn a_failed_probe_is_unknown_not_wrong() {
    let (fetch, _) = fake_probe(&[None]);
    let got = guard(pinned(&["203.0.113.7"]), fetch, EgressOptions::default()).check(false).await;
    assert_eq!(got.ip, None);
    assert!(got.ok);
}

// js: egress-guard.test.js:63
#[tokio::test(flavor = "local")]
async fn the_observed_address_is_cached_for_its_ttl() {
    let _clock = clock::freeze(1_000_000.0);
    let (fetch, calls) = fake_probe(&[Some("203.0.113.7")]);
    let g = guard(pinned(&["203.0.113.7"]), fetch, EgressOptions { ttl_ms: 60_000.0, ..EgressOptions::default() });
    for _ in 0..3 {
        g.check(false).await;
    }
    assert_eq!(calls.get(), 1);
    g.check(true).await;
    assert_eq!(calls.get(), 2);
}

// js: egress-guard.test.js:74
#[tokio::test(flavor = "local")]
async fn concurrent_checks_share_one_probe() {
    let (fetch, calls) = fake_probe(&[Some("203.0.113.7")]);
    let g = guard(pinned(&["203.0.113.7"]), fetch, EgressOptions { ttl_ms: 0.0, ..EgressOptions::default() });
    futures_util::future::join3(g.check(false), g.check(false), g.check(false)).await;
    assert_eq!(calls.get(), 1);
}

fn waiting(hold_ms: f64, fetch: FetchFn) -> EgressGuard {
    let options = EgressOptions { ttl_ms: 0.0, hold_ms, poll_ms: 5.0, ..EgressOptions::default() };
    guard(pinned(&["203.0.113.7"]), fetch, options)
}

// js: egress-guard.test.js:83
#[tokio::test(flavor = "local", start_paused = true)]
async fn waiting_returns_as_soon_as_the_pinned_address_is_back() {
    let _clock = clock::follow_tokio(1_000_000.0);
    let (fetch, _) = fake_probe(&[Some("192.0.2.55"), Some("192.0.2.55"), Some("203.0.113.7")]);
    let got = waiting(5_000.0, fetch).wait_until_pinned(|| false).await;
    assert!(got.ok);
    assert_eq!(got.ip.as_deref(), Some("203.0.113.7"));
}

// js: egress-guard.test.js:91
#[tokio::test(flavor = "local", start_paused = true)]
async fn waiting_gives_up_when_the_hold_budget_runs_out() {
    let _clock = clock::follow_tokio(1_000_000.0);
    let (fetch, _) = fake_probe(&[Some("192.0.2.55")]);
    let got = waiting(30.0, fetch).wait_until_pinned(|| false).await;
    assert!(!got.ok);
    assert_eq!(got.ip.as_deref(), Some("192.0.2.55"));
}

// js: egress-guard.test.js:99
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_client_that_hangs_up_stops_the_wait() {
    let _clock = clock::follow_tokio(1_000_000.0);
    let (fetch, _) = fake_probe(&[Some("192.0.2.55")]);
    let started = clock::now_ms();
    let got = waiting(60_000.0, fetch).wait_until_pinned(|| clock::now_ms() - started >= 20.0).await;
    assert!(!got.ok);
    assert!(got.waited_ms < 5_000.0);
}

#[test]
fn the_config_sets_what_is_asked_and_for_how_long() {
    let built = |egress: Value| {
        let guard = create_egress_guard(&json!({ "egress": egress }), Rc::new(|_| {})).expect("a pin");
        let options = &guard.0.options;
        (options.check_url.clone(), options.ttl_ms, options.hold_ms)
    };
    assert_eq!(built(json!({"pin": "auto"})), (DEFAULT_CHECK_URL.into(), DEFAULT_TTL_MS, DEFAULT_HOLD_MS));
    let set = json!({"pin": "auto", "checkUrl": "https://ip.example", "ttlSeconds": 5, "holdSeconds": 0});
    assert_eq!(built(set), ("https://ip.example".into(), 5000.0, 0.0));
    let nulls = json!({"pin": "auto", "ttlSeconds": null, "holdSeconds": null});
    assert_eq!(built(nulls), (DEFAULT_CHECK_URL.into(), DEFAULT_TTL_MS, DEFAULT_HOLD_MS));
}
