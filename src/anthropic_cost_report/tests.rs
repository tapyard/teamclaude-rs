use std::cell::RefCell;

use serde_json::{Value, json};

use super::*;
use crate::error::Error;

const KEY: &str = "sk-ant-admin01-report-test-secret-0123456789abcdef";
const DAY: f64 = 86_400_000.0;

fn start() -> f64 {
    js::date::parse("2026-11-02T00:00:00Z")
}

type Calls = Rc<RefCell<Vec<(url::Url, Headers)>>>;

/// Answers from `pages` in order and records each call.
fn stub(pages: Vec<(u16, Value)>) -> (ReportFetch, Calls) {
    let calls: Calls = Calls::default();
    let seen = calls.clone();
    let fetch: ReportFetch = Rc::new(move |url, options| {
        seen.borrow_mut().push((url::Url::parse(&url).unwrap(), options.headers));
        let (status, body) = pages[(seen.borrow().len() - 1).min(pages.len() - 1)].clone();
        async move { Ok(FetchResponse::json_body(status, &body)) }.boxed_local()
    });
    (fetch, calls)
}

async fn spend(fetch: ReportFetch, end_ms: Option<f64>) -> SpendResult {
    let request = SpendRequest { admin_key: KEY.into(), start_ms: start(), end_ms, ..SpendRequest::default() };
    fetch_org_spend(SpendRequest { fetch: Some(fetch), ..request }).await
}

fn bucket(i: i32, amounts: &[&str]) -> Value {
    let results: Vec<_> =
        amounts.iter().map(|a| json!({"amount": a, "currency": "USD", "cost_type": "tokens"})).collect();
    json!({
        "starting_at": js::date::iso_string(start() + f64::from(i) * DAY),
        "ending_at": js::date::iso_string(start() + f64::from(i + 1) * DAY),
        "results": results,
    })
}

fn page(data: Vec<Value>, next: Option<&str>) -> (u16, Value) {
    (200, json!({"data": data, "has_more": next.is_some(), "next_page": next}))
}

fn param(url: &url::Url, name: &str) -> Option<String> {
    url.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned())
}

// js: api-credit-cost-report.test.js:37
#[tokio::test(flavor = "local")]
async fn one_page_is_summed_in_cents_with_the_documented_query_and_headers() {
    let (fetch, calls) =
        stub(vec![page(vec![bucket(0, &["123.45", "0.55"]), bucket(1, &[]), bucket(2, &["1000"])], None)]);
    assert_eq!(spend(fetch, None).await, Ok(SpendReading { spent_minor: 1124.0, buckets: 3, pages: 1 }));
    assert_eq!(calls.borrow().len(), 1);
    let (url, headers) = calls.borrow()[0].clone();
    assert_eq!(&url[..url::Position::AfterPath], "https://api.anthropic.com/v1/organizations/cost_report");
    assert_eq!(param(&url, "starting_at").as_deref(), Some("2026-11-02T00:00:00.000Z"));
    assert_eq!(param(&url, "bucket_width").as_deref(), Some("1d"));
    assert_eq!(param(&url, "limit").as_deref(), Some("31"));
    assert_eq!(param(&url, "page"), None);
    assert_eq!(headers.get("x-api-key"), Some(KEY));
    assert_eq!(headers.get("anthropic-version"), Some(ADMIN_API_VERSION));
}

// js: api-credit-cost-report.test.js:52
#[tokio::test(flavor = "local")]
async fn next_page_is_sent_back_until_has_more_is_false() {
    let (fetch, calls) = stub(vec![
        page(vec![bucket(0, &["100.25"])], Some("page_two")),
        page(vec![bucket(1, &["50.5"])], Some("page_three")),
        page(vec![bucket(2, &["0.25"])], None),
    ]);
    let got = spend(fetch, None).await.unwrap();
    assert_eq!((got.spent_minor, got.pages), (151.0, 3));
    let calls = calls.borrow();
    let pages: Vec<_> = calls.iter().map(|(url, _)| param(url, "page")).collect();
    assert_eq!(pages, [None, Some("page_two".to_string()), Some("page_three".to_string())]);
    assert!(calls.iter().all(|(url, _)| param(url, "starting_at").as_deref() == Some("2026-11-02T00:00:00.000Z")));
}

// js: api-credit-cost-report.test.js:67
#[tokio::test(flavor = "local")]
async fn a_has_more_that_never_advances_is_an_error() {
    let (fetch, calls) =
        stub(vec![page(vec![bucket(0, &["10"])], Some("same")), page(vec![bucket(1, &["10"])], Some("same"))]);
    assert_eq!(spend(fetch, None).await.unwrap_err().kind, FailureKind::Parse);
    assert_eq!(calls.borrow().len(), 2);
}

// js: api-credit-cost-report.test.js:78
#[tokio::test(flavor = "local")]
async fn a_bucket_outside_the_cycle_is_left_out() {
    let (fetch, _) = stub(vec![page(vec![bucket(-1, &["9999"]), bucket(0, &["5"]), bucket(31, &["8888"])], None)]);
    assert_eq!(spend(fetch, Some(start() + 31.0 * DAY)).await.unwrap().spent_minor, 5.0);
}

// js: api-credit-cost-report.test.js:87
#[tokio::test(flavor = "local")]
async fn a_401_or_403_is_a_credential_failure_that_does_not_repeat_the_key() {
    for status in [401, 403] {
        let error = json!({"type": "authentication_error", "message": format!("invalid x-api-key {KEY}")});
        let (fetch, _) = stub(vec![(status, json!({"type": "error", "error": error}))]);
        let got = spend(fetch, None).await.unwrap_err();
        assert_eq!((got.kind, got.status), (FailureKind::Credential, Some(status)));
        assert!(!got.message.contains(KEY), "{}", got.message);
        assert!(got.message.contains("[admin key]"), "{}", got.message);
    }
}

// js: api-credit-cost-report.test.js:99
#[tokio::test(flavor = "local")]
async fn other_failures_say_what_failed_and_carry_no_sum() {
    let at = js::date::iso_string(start());
    let row = |r: Value| (200, json!({"data": [{"starting_at": at, "results": [r]}], "has_more": false}));
    for (reply, kind, message) in [
        ((500, json!({"error": {"message": "overloaded"}})), FailureKind::Http, "HTTP 500: overloaded"),
        (row(json!({"amount": "n/a", "currency": "USD"})), FailureKind::Parse, "unreadable amount"),
        (row(json!({"amount": null, "currency": "USD"})), FailureKind::Parse, "unreadable amount"),
        (row(json!({"amount": "10", "currency": "EUR"})), FailureKind::Parse, "EUR, not USD"),
        ((200, json!({"nothing": true})), FailureKind::Parse, "no data list"),
        (
            (200, json!({"data": [{"starting_at": at}], "has_more": false})),
            FailureKind::Parse,
            "without a results list",
        ),
        (
            (200, json!({"data": [{"starting_at": at, "results": {"amount": "10"}}], "has_more": false})),
            FailureKind::Parse,
            "without a results list",
        ),
    ] {
        let (fetch, _) = stub(vec![reply.clone()]);
        let got = spend(fetch, None).await.unwrap_err();
        assert_eq!(got.kind, kind, "{reply:?}");
        assert!(got.message.contains(message), "{}", got.message);
    }
    let fetch: ReportFetch =
        Rc::new(|_, _| async { Err(Error::new(format!("connect ECONNREFUSED ({KEY})"))) }.boxed_local());
    let thrown = spend(fetch, None).await.unwrap_err();
    assert_eq!(thrown.kind, FailureKind::Network);
    assert!(!thrown.message.contains(KEY));
}

#[tokio::test(flavor = "local")]
async fn an_oversized_reply_is_refused() {
    let fetch: ReportFetch = Rc::new(|_, _| {
        async { Ok(FetchResponse::new(200, Headers::new(), vec![b' '; RESPONSE_LIMIT + 1])) }.boxed_local()
    });
    assert_eq!(spend(fetch, None).await.unwrap_err().message, "cost report reply too large");
}
