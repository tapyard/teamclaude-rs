//! The token part of a graceful stop. Tokio's paused clock is the sample's fake one: it moves to the next timer only when
//! nothing else can happen.

use std::cell::{Cell, RefCell};

use futures_util::FutureExt;
use futures_util::future::LocalBoxFuture;

use super::*;
use crate::account_pairing::TokenPersistence;
use crate::clock::{monotonic_ms, sleep};
use crate::config::live;
use crate::console::LineFn;
use crate::error::Error;
use crate::oauth::RefreshOptions;
use crate::server::{ProxyContext, create_proxy_server};
use crate::support::{FakeUpstream, Gate, RawClient, Reply, TempHome, within};

fn entry() -> Value {
    json!({"id": "a-id", "name": "a", "type": "oauth", "accessToken": "at-old", "refreshToken": "rt-old", "expiresAt": 1000})
}

/// An account whose grant takes this long; `None` never answers.
fn granting(ms: Option<f64>) -> (Rc<AccountManager>, Rc<Cell<u32>>) {
    let grants = Rc::new(Cell::new(0));
    let count = grants.clone();
    let refresh: RefreshFn = Rc::new(move |_, _| {
        count.set(count.get() + 1);
        Box::pin(async move {
            match ms {
                Some(ms) if ms > 0.0 => sleep(ms).await,
                Some(_) => {}
                None => std::future::pending().await,
            }
            Ok(Tokens {
                access_token: Some("at-new".into()),
                refresh_token: Some("rt-new".into()),
                expires_at: Some(1e15),
                refresh_token_expires_at: None,
            })
        })
    });
    let options = ManagerOptions { refresh_fn: Some(refresh), ..Default::default() };
    (manager_with(json!([entry()]), json!(0.98), options), grants)
}

/// A writer that never gets rid of these keys, and notes when it was asked.
#[derive(Default)]
struct Writer {
    stuck: Vec<&'static str>,
    flushed_at: RefCell<Vec<f64>>,
}

impl TokenFlusher<&'static str> for Writer {
    fn flush(&self, _cap_ms: f64) -> LocalBoxFuture<'_, Vec<&'static str>> {
        self.flushed_at.borrow_mut().push(monotonic_ms().round());
        std::future::ready(self.stuck.clone()).boxed_local()
    }
    fn pending_keys(&self) -> Vec<&'static str> {
        self.stuck.clone()
    }
}

fn collect() -> (Rc<RefCell<Vec<String>>>, LineFn) {
    let lines: Rc<RefCell<Vec<String>>> = Rc::default();
    let sink = lines.clone();
    (lines, Rc::new(move |line| sink.borrow_mut().push(line.to_string())))
}

const REPORT: &str = "[TeamRouter] ERROR: the token renewal for \"a\" (its grant or its save) was still in progress when the shutdown budget ran out; its rotation may be lost. If the account cannot renew after the restart, run: teamrouter login";

fn refresh_token(m: &AccountManager) -> Option<String> {
    m.account(0).unwrap().borrow().refresh_token.clone()
}

/// Whole milliseconds since `started`; each timer of tokio may add one.
fn since(started: f64) -> f64 {
    (monotonic_ms() - started).round()
}

// js: shutdown-token-barrier.test.js:66
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_grant_that_never_answers_ends_at_the_budget() {
    let started = monotonic_ms();
    let (m, _) = granting(None);
    drop(m.ensure_token_fresh(0, false));
    let (log, sink) = collect();
    let writer = Writer::default();
    let settling = TokenSettling { log: sink, ..TokenSettling::new(&*m, &writer, started + 30_000.0) };
    let settled = settle_tokens_for_shutdown(settling).await;
    assert!((30_000.0..=30_001.0).contains(&since(started)), "{}", since(started));
    assert_eq!((settled.idle, settled.granting), (None, vec![m.account(0).unwrap()]));
    assert_eq!(*log.borrow(), [REPORT]);
}

// js: shutdown-token-barrier.test.js:78
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_write_that_keeps_failing_gets_one_attempt_per_pause() {
    let started = monotonic_ms();
    let (m, _) = granting(Some(0.0));
    let writer = Writer { stuck: vec!["a"], ..Writer::default() };
    let settled = settle_tokens_for_shutdown(TokenSettling::new(&*m, &writer, started + 30_000.0)).await;
    assert_eq!(settled.unsaved, ["a"]);
    let at = writer.flushed_at.borrow();
    assert_eq!(at.len(), 30);
    assert!(at.windows(2).all(|pair| (1_000.0..=1_001.0).contains(&(pair[1] - pair[0]))), "{at:?}");
}

// js: shutdown-token-barrier.test.js:93
// js: shutdown-token-barrier.test.js:114
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_grant_started_in_the_drain_is_joined_and_none_after_it() {
    let started = monotonic_ms();
    let (m, grants) = granting(Some(7_000.0));
    let published = Rc::new(Cell::new(0.0));
    let at = published.clone();
    m.on_token_refresh.set(Rc::new(move |_, _, _| at.set(since(started))));
    let served = m.clone();
    // A request in flight renews the token at 5 s and ends at 6 s.
    let wait_for_idle: WaitForIdle = Rc::new(move |_| {
        let m = served.clone();
        Box::pin(async move {
            sleep(5_000.0).await;
            drop(m.ensure_token_fresh(0, false));
            sleep(1_000.0).await;
            true
        })
    });
    let writer = Writer::default();
    let settling = TokenSettling {
        drain: Some((20_000.0, wait_for_idle)),
        ..TokenSettling::new(&*m, &writer, started + 50_000.0)
    };
    let settled = settle_tokens_for_shutdown(settling).await;
    assert_eq!((settled.idle, settled.granting), (Some(true), vec![]));
    assert!((12_000.0..=12_003.0).contains(&published.get()), "{}", published.get());
    assert_eq!(refresh_token(&m).as_deref(), Some("rt-new"));
    m.account(0).unwrap().update(|a| a.last_refresh_at = None);
    m.ensure_token_fresh(0, true).await;
    assert_eq!(grants.get(), 1);
}

// js: shutdown-token-barrier.test.js:126
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_grant_from_before_the_signal_has_the_drain_and_the_barrier() {
    for (grant_ms, finishes) in [(40_000.0, true), (70_000.0, false)] {
        let started = monotonic_ms();
        let (m, _) = granting(Some(grant_ms));
        drop(m.ensure_token_fresh(0, false));
        let (log, sink) = collect();
        let writer = Writer::default();
        let wait_for_idle: WaitForIdle = Rc::new(|ms| {
            Box::pin(async move {
                sleep(ms).await;
                false
            })
        });
        let settling = TokenSettling {
            drain: Some((20_000.0, wait_for_idle)),
            log: sink,
            ..TokenSettling::new(&*m, &writer, started + 50_000.0)
        };
        let settled = settle_tokens_for_shutdown(settling).await;
        assert_eq!((settled.idle, settled.granting.len()), (Some(false), usize::from(!finishes)));
        assert_eq!(log.borrow().len(), usize::from(!finishes));
        assert_eq!(refresh_token(&m).as_deref(), Some(if finishes { "rt-new" } else { "rt-old" }));
        let end = if finishes { 40_000.0 } else { 50_000.0 };
        assert!((end..=end + 3.0).contains(&since(started)), "{}", since(started));
    }
}

/// Everything a stop calls, in the order it was called.
fn hooks(
    order: &Rc<RefCell<Vec<String>>>,
    quota: impl Fn(usize) -> LocalBoxFuture<'static, ()> + 'static,
) -> ShutdownHooks {
    let note = |what: &'static str| {
        let order = order.clone();
        move || order.borrow_mut().push(what.into())
    };
    let step = |what: &'static str| {
        let note = note(what);
        move || {
            note();
            std::future::ready(()).boxed_local()
        }
    };
    let (saves, saved) = (Cell::new(0), order.clone());
    ShutdownHooks {
        close_admissions: Rc::new(note("close admissions")),
        cut_connections: Rc::new(note("cut connections")),
        persist_quota: Rc::new(move || {
            saves.set(saves.get() + 1);
            saved.borrow_mut().push(format!("quota save {}", saves.get()));
            quota(saves.get())
        }),
        stop_services: Rc::new(step("stop services")),
        close_stores: Rc::new(note("close stores")),
        wait_for_idle: Rc::new(|_| std::future::ready(true).boxed_local()),
        in_flight: Rc::new(|| 0),
    }
}

// js: shutdown-token-barrier.test.js:468
#[tokio::test(flavor = "local", start_paused = true)]
async fn admissions_close_first_and_a_hung_save_costs_five_seconds() {
    for hangs in [false, true] {
        let started = monotonic_ms();
        let (m, _) = granting(Some(0.0));
        let writer = Writer::default();
        let order: Rc<RefCell<Vec<String>>> = Rc::default();
        let release = Gate::new();
        let held = release.clone();
        let hooks = hooks(&order, move |save| {
            let held = held.clone();
            async move {
                if save == 1 {
                    held.opened().await
                }
            }
            .boxed_local()
        });
        let mut stopping = Box::pin(graceful_stop(GracefulStop::new(None, hooks, &*m, &writer)));
        assert!(stopping.as_mut().now_or_never().is_none());
        assert_eq!(*order.borrow(), ["close admissions", "quota save 1"]);
        if !hangs {
            release.open();
        }
        stopping.await;
        assert_eq!(
            *order.borrow(),
            ["close admissions", "quota save 1", "cut connections", "quota save 2", "stop services", "close stores"]
        );
        let took = since(started);
        assert!(if hangs { (5_000.0..=5_001.0).contains(&took) } else { took < 1.0 }, "{took}");
    }
}

// js: shutdown-token-barrier.test.js:502
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_slow_save_is_spent_from_the_drain() {
    let started = monotonic_ms();
    let (m, _) = granting(Some(0.0));
    let writer = Writer::default();
    let order = Rc::default();
    let mut hooks = hooks(&order, |save| {
        async move {
            if save == 1 {
                sleep(3_000.0).await
            }
        }
        .boxed_local()
    });
    let (in_flight, asked): (Rc<Cell<usize>>, Rc<Cell<f64>>) = (Rc::new(Cell::new(2)), Rc::default());
    let (left, wait) = (in_flight.clone(), asked.clone());
    hooks.in_flight = Rc::new(move || left.get());
    // The requests in flight end only after the drain.
    hooks.stop_services = Rc::new(move || {
        in_flight.set(0);
        std::future::ready(()).boxed_local()
    });
    hooks.wait_for_idle = Rc::new(move |ms| {
        wait.set(ms.round());
        async move {
            sleep(ms).await;
            false
        }
        .boxed_local()
    });
    let said: Rc<RefCell<Vec<(f64, String)>>> = Rc::default();
    let sink = said.clone();
    let stop = GracefulStop {
        info: Rc::new(move |line| sink.borrow_mut().push((since(started), line.to_string()))),
        ..GracefulStop::new(Some(20.0), hooks, &*m, &writer)
    };
    let settled = graceful_stop(stop).await;
    assert_eq!(settled.idle, Some(false));
    assert!((16_998.0..=17_000.0).contains(&asked.get()), "{}", asked.get());
    let said = said.borrow();
    assert_eq!(said.len(), 1);
    assert!((20_000.0..=20_002.0).contains(&said[0].0), "{}", said[0].0);
    assert_eq!(
        said[0].1,
        "[TeamRouter] Drain deadline reached with 2 request(s) still in flight; going on with the shutdown"
    );
}

// ── A sent grant is waited for ───────────────────────────────

/// A real grant against an endpoint that rotates the token the moment it answers, once the gate opens; a token it has
/// retired is refused. The pair is saved to a config file.
struct Granted {
    home: TempHome,
    m: Rc<AccountManager>,
    persistence: Rc<TokenPersistence>,
    endpoint: FakeUpstream,
    release: Gate,
}

async fn granted() -> Granted {
    let home = TempHome::new();
    home.write_config(&json!({"proxy": {"port": 1, "apiKey": "k"}, "upstreamProxy": false, "accounts": [entry()]}));
    let release = Gate::new();
    let (held, retired) = (release.clone(), Cell::new(false));
    let endpoint = FakeUpstream::start(move |req| {
        assert_eq!(req.json()["refresh_token"], "rt-old");
        if retired.replace(true) {
            return Reply::json(400, &json!({"error": "invalid_grant", "error_description": "refresh token reused"}));
        }
        let pair = json!({"access_token": "at-granted", "refresh_token": "rt-granted", "expires_in": 3600}).to_string();
        let head =
            format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n", pair.len());
        Reply::raw("").wait(&held).then_raw(head + &pair)
    })
    .await;
    let url = endpoint.url();
    let refresh = real(move |token, options: RefreshOptions| {
        let options = RefreshOptions { endpoint: Some(url.clone()), ..options };
        async move { refresh_access_token(&token, options).await }
    });
    let options =
        ManagerOptions { refresh_fn: Some(refresh), token_publish_wait_ms: Some(600_000.0), ..Default::default() };
    let m = manager_with(json!([entry()]), json!(0.98), options);
    let config = live(home.read_config());
    let reload: crate::account_pairing::ReloadFn = Rc::new(|| Box::pin(async { Err(Error::new("no reload here")) }));
    let persistence = TokenPersistence::new(m.clone(), config, reload, Some(Rc::new(|_| {})), |_| {});
    let save = persistence.clone();
    m.token_persister
        .set(Rc::new(move |account: &AccountRef, tokens: &Tokens, sent: &str| save.persist(account, tokens, sent)));
    Granted { home, m, persistence, endpoint, release }
}

/// One attempt's worth of time (`TEAMCLAUDE_REFRESH_TIMEOUT_MS`), and the whole budget of a call.
const ATTEMPT_MS: f64 = 30_000.0;

// js: shutdown-token-barrier.test.js:312
#[tokio::test(flavor = "local")]
async fn a_grant_answered_late_is_waited_for_and_not_sent_again() {
    let g = granted().await;
    let renewal = g.m.ensure_token_fresh(0, false);
    within("the grant", g.endpoint.received(1)).await;
    crate::support::pass_time(ATTEMPT_MS + 1.0).await;
    g.release.open();
    within("the renewal", renewal).await;
    within("the save", g.persistence.writer.idle()).await;
    assert_eq!(g.endpoint.requests().len(), 1);
    assert_eq!(refresh_token(&g.m).as_deref(), Some("rt-granted"));
    assert_eq!(g.home.read_config()["accounts"][0]["refreshToken"], "rt-granted");
}

// js: shutdown-token-barrier.test.js:329
#[tokio::test(flavor = "local")]
async fn the_barrier_waits_for_a_grant_past_the_drain_and_saves_it() {
    let g = granted().await;
    drop(g.m.ensure_token_fresh(0, false));
    within("the grant", g.endpoint.received(1)).await;
    let (log, sink) = collect();
    let (m, writer) = (g.m.clone(), g.persistence.writer.clone());
    let settling = tokio::task::spawn_local(async move {
        let wait_for_idle: WaitForIdle = Rc::new(|_| std::future::ready(false).boxed_local());
        let settling = TokenSettling {
            drain: Some((20_000.0, wait_for_idle)),
            log: sink,
            ..TokenSettling::new(&*m, &*writer, monotonic_ms() + 80_000.0)
        };
        settle_tokens_for_shutdown(settling).await
    });
    crate::support::pass_time(ATTEMPT_MS + 1.0).await;
    g.release.open();
    let settled = within("the barrier", settling).await.unwrap();
    assert_eq!((settled.idle, settled.granting.len(), settled.unsaved.len()), (Some(false), 0, 0));
    assert_eq!((log.borrow().len(), g.endpoint.requests().len()), (0, 1));
    assert_eq!(g.home.read_config()["accounts"][0]["refreshToken"], "rt-granted");
}

// js: shutdown-token-barrier.test.js:355
#[tokio::test(flavor = "local")]
async fn a_client_that_leaves_does_not_cancel_the_grant() {
    let g = granted().await;
    let upstream = FakeUpstream::start(|_| Reply::json(200, &json!({}))).await;
    let config = json!({"proxy": {"apiKey": "k"}, "upstream": upstream.url()});
    let server = create_proxy_server(ProxyContext::new(g.m.clone(), live(config)));
    let port = server.listen(0, "127.0.0.1").await.unwrap().port();
    let mut client = RawClient::connect(port).await;
    client.request("POST", "/v1/messages", &[("x-api-key", "k")], b"{\"model\":\"claude-opus-5\"}").await;
    within("the grant", g.endpoint.received(1)).await;
    drop(client);
    crate::support::pass_time(ATTEMPT_MS + 1.0).await;
    g.release.open();
    crate::support::eventually("the renewal", || refresh_token(&g.m).as_deref() == Some("rt-granted")).await;
    within("the save", g.persistence.writer.idle()).await;
    assert_eq!(g.endpoint.requests().len(), 1);
    assert_eq!(g.home.read_config()["accounts"][0]["refreshToken"], "rt-granted");
    assert!(upstream.requests().is_empty(), "nobody waits for the answer any more");
    server.close();
}

// js: shutdown-token-barrier.test.js:439
#[tokio::test(flavor = "local")]
async fn after_a_timeout_the_next_renewal_sends_the_token_again() {
    let g = granted().await;
    let first = g.m.ensure_token_fresh(0, false);
    within("the grant", g.endpoint.received(1)).await;
    crate::support::pass_time(3.0 * ATTEMPT_MS + 1.0).await;
    within("the first renewal", first).await;
    let account = g.m.account(0).unwrap();
    assert_eq!((refresh_token(&g.m).as_deref(), account.borrow().status), (Some("rt-old"), AccountStatus::Active));
    // The endpoint had in fact rotated it, so the token is a reused one now.
    within("the next renewal", g.m.ensure_token_fresh(0, false)).await;
    assert_eq!((g.endpoint.requests().len(), account.borrow().status), (2, AccountStatus::Error));
    assert_eq!(account.borrow().error_reason.as_ref().unwrap().code, "refresh_rejected");
}
