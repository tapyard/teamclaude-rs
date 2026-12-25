use std::cell::Cell;

use futures_util::future::join_all;
use serde_json::json;

use super::*;
use crate::abort::AbortController;
use crate::env;
use crate::support::{FakeUpstream, Gate, Reply, eventually, pass_time, within};

fn patient() -> UpstreamOptions {
    UpstreamOptions { headers_timeout_ms: Some(60_000.0), ..UpstreamOptions::default() }
}

fn client(vars: &[(&str, Option<&str>)]) -> Rc<UpstreamClient> {
    let _env = env::scoped(vars);
    UpstreamClient::from_env()
}

async fn text(url: &str, options: UpstreamOptions) -> String {
    upstream_fetch(url, options, None, false).await.unwrap().text().await.unwrap()
}

// js: upstream-pool.test.js:19
#[tokio::test(flavor = "local")]
async fn concurrent_requests_each_open_a_connection_and_run_in_parallel() {
    const N: usize = 8;
    // Nobody is answered until all have arrived; requests queued behind one connection never would.
    let all_here = Gate::new();
    let (arrived, gate) = (Rc::new(Cell::new(0)), all_here.clone());
    let upstream = FakeUpstream::start(move |_| {
        arrived.set(arrived.get() + 1);
        if arrived.get() == N {
            gate.open();
        }
        Reply::default().wait(&gate).then_raw("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
    })
    .await;
    let url = upstream.url();
    let bodies = within("all requests at once", join_all((0..N).map(|_| text(&url, patient())))).await;
    assert_eq!(bodies, vec!["ok"; N]);
    assert_eq!(upstream.connections(), N);
}

// js: upstream-pool.test.js:52
#[tokio::test(flavor = "local")]
async fn twelve_streams_get_their_heads_without_waiting_for_one_another() {
    let upstream = FakeUpstream::start(|_| Reply::sse().chunk("event: ping\n\n").stall()).await;
    let url = upstream.url();
    let streams = within("twelve heads", join_all((0..12).map(|_| upstream_fetch(&url, patient(), None, false)))).await;
    assert!(streams.iter().all(Result::is_ok));
    assert_eq!(upstream_pool_status().active, 12);
    drop(streams);
    assert_eq!((upstream_pool_status().active, upstream_pool_status().origins), (0, 0));
}

// js: upstream-pool.test.js:72
#[tokio::test(flavor = "local")]
async fn the_queue_is_bounded_cancellable_timed_and_recovers() {
    let limited =
        client(&[("TEAMCLAUDE_UPSTREAM_MAX_SOCKETS", Some("1")), ("TEAMCLAUDE_UPSTREAM_MAX_QUEUE", Some("1"))]);
    let upstream = FakeUpstream::start(|req| match req.path.as_str() {
        "/hold" => Reply::chunked(200, &[]).chunk("held").stall(),
        _ => Reply::full(200, &[], "ok"),
    })
    .await;
    let base = upstream.url();
    let get = |path: &str, options: UpstreamOptions| {
        let (limited, url) = (limited.clone(), format!("{base}{path}"));
        tokio::task::spawn_local(async move { limited.fetch(&url, options, None, false).await })
    };
    let hold = get("/hold", patient()).await.unwrap().unwrap();
    let controller = AbortController::new();
    let cancel = get("/cancel", UpstreamOptions { signal: Some(controller.signal()), ..patient() });
    tokio::task::yield_now().await;
    let overflow = get("/overflow", patient()).await.unwrap().unwrap_err();
    assert!(overflow.is(UPSTREAM_OVERLOADED));
    assert_eq!(overflow.message, format!("upstream admission queue for {base} is full or its wait deadline passed"));
    controller.abort();
    assert_eq!(cancel.await.unwrap().unwrap_err().name, "AbortError");
    let expired = get("/expired", UpstreamOptions { queue_timeout_ms: Some(25.0), ..patient() });
    assert!(expired.await.unwrap().unwrap_err().is(UPSTREAM_OVERLOADED));
    // Longer in the queue than the head deadline: that one starts at admission.
    let options = UpstreamOptions {
        queue_timeout_ms: Some(60_000.0),
        headers_timeout_ms: Some(2_000.0),
        ..UpstreamOptions::default()
    };
    let next = get("/next", options);
    pass_time(2_500.0).await;
    drop(hold);
    assert_eq!(next.await.unwrap().unwrap().text().await.unwrap(), "ok");
    let reached: Vec<String> = upstream.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(reached, ["/hold", "/next"]);
}

// js: upstream-pool.test.js:107
#[tokio::test(flavor = "local")]
async fn a_lowered_width_bounds_the_fan_out_and_the_queue_drains() {
    assert_eq!(DEFAULT_UPSTREAM_MAX_SOCKETS, 256);
    let bounded = client(&[("TEAMCLAUDE_UPSTREAM_MAX_SOCKETS", Some("8"))]);
    let release = Gate::new();
    let gate = release.clone();
    let upstream = FakeUpstream::start(move |_| {
        Reply::default().wait(&gate).then_raw("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
    })
    .await;
    let url = format!("{}/bounded", upstream.url());
    let requests: Vec<_> = (0..12)
        .map(|_| {
            let (bounded, url) = (bounded.clone(), url.clone());
            tokio::task::spawn_local(async move {
                bounded.fetch(&url, patient(), None, false).await.unwrap().text().await.unwrap()
            })
        })
        .collect();
    upstream.received(8).await;
    // Every request has asked for a permit by now, so four of them wait in the gate and not at the server.
    eventually("four to queue", || bounded.status().queued == 4).await;
    assert_eq!((bounded.status().active, upstream.connections()), (8, 8));
    release.open();
    for request in requests {
        assert_eq!(request.await.unwrap(), "ok");
    }
    assert_eq!(upstream.connections(), 8);
}

// js: upstream-pool.test.js:146
#[tokio::test(flavor = "local")]
async fn a_large_post_goes_through_and_the_answer_reads_like_fetch() {
    let upstream = FakeUpstream::start(|req| {
        Reply::json_with(200, &[("x-received", &req.body.len().to_string())], &json!({"ok": true}))
    })
    .await;
    let options = UpstreamOptions {
        method: "POST".into(),
        headers: [("content-type", "application/json")].into(),
        body: Some(vec![b'a'; 1_000_000].into()),
        ..patient()
    };
    let res = upstream_fetch(&format!("{}/v1/messages", upstream.url()), options, None, false).await.unwrap();
    assert_eq!((res.status, res.header("x-received")), (200, Some("1000000")));
    assert_eq!(res.header("content-type"), Some("application/json"));
    assert_eq!(res.json().await.unwrap(), json!({"ok": true}));
}

// js: upstream-pool.test.js:172
#[tokio::test(flavor = "local")]
async fn an_event_stream_arrives_piece_by_piece() {
    let gate = Gate::new();
    let second = gate.clone();
    let upstream =
        FakeUpstream::start(move |_| Reply::sse().chunk("event: a\n\n").wait(&second).chunk("event: b\n\n").end())
            .await;
    let mut res = upstream_fetch(&upstream.url(), patient(), None, false).await.unwrap();
    assert_eq!(res.body.next().await.unwrap().unwrap(), "event: a\n\n");
    gate.open();
    assert_eq!(res.text().await.unwrap(), "event: b\n\n");
}

// js: upstream-pool.test.js:204
#[tokio::test(flavor = "local")]
async fn a_reader_that_stops_stops_the_upstream() {
    const CHUNK: usize = 256 * 1024;
    const CHUNKS: usize = 100;
    let sent = Rc::new(Cell::new(0));
    let progress = sent.clone();
    let server = crate::transport::Server::from_fn(move |_req, res: crate::transport::Response| {
        let progress = progress.clone();
        async move {
            for _ in 0..CHUNKS {
                if !res.write(vec![b'x'; CHUNK]).await {
                    return;
                }
                progress.set(progress.get() + 1);
            }
            res.end();
        }
    });
    let port = server.listen(0, "127.0.0.1").await.unwrap().port();
    let stand_still = async || {
        let (mut last, mut still) = (0, 0);
        while still < 20 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            still = if sent.get() == last { still + 1 } else { 0 };
            last = sent.get();
        }
        last
    };
    let mut res = upstream_fetch(&format!("http://127.0.0.1:{port}/"), patient(), None, false).await.unwrap();
    let first = stand_still().await;
    assert!(first < CHUNKS, "all of it was taken in unread");
    // Reading lets it go on, and not reading stops it again.
    let mut read = 0;
    while sent.get() < first + 10 {
        read += res.body.next().await.unwrap().unwrap().len();
    }
    let second = stand_still().await;
    assert!(second < CHUNKS && read < CHUNKS * CHUNK);
    drop(res);
    eventually("the connection to be dropped", || server.connection_count() == 0).await;
}

// ── The head deadline (upstream-timeout.test.js) ─────────────

async fn never_answers() -> FakeUpstream {
    FakeUpstream::start(|_| Reply::hang()).await
}

fn assert_timed_out(result: Result<FetchResponse>, ms: u32) {
    let err = result.unwrap_err();
    assert!(err.is(HEADERS_TIMEOUT), "{err:?}");
    assert_eq!(err.message, format!("upstream response headers timed out after {ms}ms"));
}

// js: upstream-timeout.test.js:51
#[tokio::test(flavor = "local")]
async fn an_upstream_that_never_sends_a_head_fails_the_request() {
    let upstream = never_answers().await;
    let options = UpstreamOptions {
        method: "POST".into(),
        body: Some("{}".into()),
        headers_timeout_ms: Some(200.0),
        ..UpstreamOptions::default()
    };
    assert_timed_out(upstream_fetch(&upstream.url(), options, None, false).await, 200);
}

// js: upstream-timeout.test.js:69
#[tokio::test(flavor = "local")]
async fn a_dead_connection_is_dropped_and_the_next_request_opens_a_new_one() {
    let first = Cell::new(true);
    let upstream =
        FakeUpstream::start(move |_| if first.replace(false) { Reply::hang() } else { Reply::full(200, &[], "ok") })
            .await;
    let options = UpstreamOptions { headers_timeout_ms: Some(150.0), ..UpstreamOptions::default() };
    assert_timed_out(upstream_fetch(&upstream.url(), options, None, false).await, 150);
    assert_eq!(text(&upstream.url(), patient()).await, "ok");
    assert_eq!(upstream.connections(), 2);
}

// js: upstream-timeout.test.js:98
#[tokio::test(flavor = "local")]
async fn a_slow_body_is_not_cut_once_the_head_is_here() {
    let gate = Gate::new();
    let rest = gate.clone();
    let upstream =
        FakeUpstream::start(move |_| Reply::sse().chunk("event: ping\n\n").wait(&rest).chunk("event: done\n\n").end())
            .await;
    let options = UpstreamOptions { headers_timeout_ms: Some(5_000.0), ..UpstreamOptions::default() };
    let mut res = upstream_fetch(&upstream.url(), options, None, false).await.unwrap();
    assert_eq!(res.body.next().await.unwrap().unwrap(), "event: ping\n\n");
    pass_time(60_000.0).await;
    gate.open();
    assert!(res.text().await.unwrap().contains("done"));
}

// js: upstream-timeout.test.js:180
#[test]
fn the_fleet_default_is_two_minutes() {
    assert_eq!(DEFAULT_HEADERS_TIMEOUT_MS, 120_000.0);
    assert_eq!(resolve_headers_timeout(None, None), 120_000.0);
}

// js: upstream-timeout.test.js:184
#[tokio::test(flavor = "local")]
async fn a_caller_default_bounds_the_wait_when_nothing_overrides_it() {
    let upstream = never_answers().await;
    let options = UpstreamOptions { default_headers_timeout_ms: Some(200.0), ..UpstreamOptions::default() };
    assert_timed_out(upstream_fetch(&upstream.url(), options, None, false).await, 200);
}

// js: upstream-timeout.test.js:195
#[tokio::test(flavor = "local")]
async fn a_per_call_timeout_wins_over_the_caller_default() {
    let upstream =
        FakeUpstream::start(|_| Reply::default().sleep(200).then_raw("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok"))
            .await;
    let options = UpstreamOptions {
        headers_timeout_ms: Some(5000.0),
        default_headers_timeout_ms: Some(20.0),
        ..UpstreamOptions::default()
    };
    assert_eq!(text(&upstream.url(), options).await, "ok");
}

// js: upstream-timeout.test.js:210
#[tokio::test(flavor = "local")]
async fn the_environment_beats_the_caller_default() {
    let _env = env::scoped(&[("TEAMCLAUDE_UPSTREAM_HEADERS_TIMEOUT_MS", Some("200"))]);
    let upstream = never_answers().await;
    let options = UpstreamOptions { default_headers_timeout_ms: Some(60_000.0), ..UpstreamOptions::default() };
    assert_timed_out(upstream_fetch(&upstream.url(), options, None, false).await, 200);
}

// js: upstream-timeout.test.js:232
#[test]
fn a_setting_past_the_timer_range_is_the_longest_timer() {
    for setting in ["99999999999", "Infinity", "2147483648", "2147483647"] {
        let _env = env::scoped(&[("TEAMCLAUDE_UPSTREAM_HEADERS_TIMEOUT_MS", Some(setting))]);
        assert_eq!(resolve_headers_timeout(None, None), 2_147_483_647.0, "{setting}");
        assert_eq!(resolve_headers_timeout(None, Some(300_000.0)), 2_147_483_647.0, "{setting}");
    }
}

#[tokio::test(flavor = "local")]
async fn an_abort_ends_the_wait_and_the_body() {
    let upstream = FakeUpstream::start(|req| match req.path.as_str() {
        "/hang" => Reply::hang(),
        _ => Reply::sse().chunk("a").stall(),
    })
    .await;
    let controller = AbortController::new();
    let options = || UpstreamOptions { signal: Some(controller.signal()), ..patient() };
    let hang = format!("{}/hang", upstream.url());
    let mut res = upstream_fetch(&upstream.url(), options(), None, false).await.unwrap();
    assert_eq!(res.body.next().await.unwrap().unwrap(), "a");
    let (waiting, ()) = tokio::join!(upstream_fetch(&hang, options(), None, false), async {
        upstream.received(2).await;
        controller.abort_with(Error::coded("GONE", "left"));
    });
    assert!(waiting.unwrap_err().is("GONE"));
    assert_eq!(res.body.next().await.unwrap().unwrap_err().message, "aborted");
    upstream.all_closed().await;
    assert_eq!(upstream_pool_status().active, 0);
}

#[tokio::test(flavor = "local")]
async fn the_global_fetch_switch_keeps_the_head_deadline() {
    let global = client(&[("TEAMCLAUDE_UPSTREAM_GLOBAL_FETCH", Some("on"))]);
    let upstream = never_answers().await;
    let options = UpstreamOptions { headers_timeout_ms: Some(50.0), ..UpstreamOptions::default() };
    assert_timed_out(global.fetch(&upstream.url(), options, None, false).await, 50);
    assert_eq!(upstream.requests()[0].header("sec-fetch-mode"), Some("cors"));
}

#[test]
fn the_queue_wait_comes_from_the_environment() {
    let wait = |value| client(&[("TEAMCLAUDE_UPSTREAM_QUEUE_TIMEOUT_MS", value)]).status().queue_timeout_ms;
    assert_eq!(wait(None), DEFAULT_UPSTREAM_QUEUE_TIMEOUT_MS);
    assert_eq!(wait(Some("250")), 250.0);
    // Only a whole number above zero counts.
    for unusable in ["", "0", "-1", "1.5", "soon"] {
        assert_eq!(wait(Some(unusable)), DEFAULT_UPSTREAM_QUEUE_TIMEOUT_MS, "{unusable}");
    }
    let new_name =
        [("TEAMROUTER_UPSTREAM_QUEUE_TIMEOUT_MS", Some("9")), ("TEAMCLAUDE_UPSTREAM_QUEUE_TIMEOUT_MS", Some("250"))];
    assert_eq!(client(&new_name).status().queue_timeout_ms, 9.0);
}
