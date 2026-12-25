use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, SystemTime};

use serde_json::json;

use super::*;
use crate::account_manager::AccountManager;
use crate::env;
use crate::js::stringify;
use crate::server::forward::tests::kit::{Proxy, RawResponse, api_key, eventually, merged, oauth, pool};
use crate::support::{FakeUpstream, Gate, RawClient, Reply, TempDir, within};

// ── What a log holds ─────────────────────────────────────────

/// A proxy that logs into a directory of its own, `config` over the rest.
struct Logged {
    dir: TempDir,
    upstream: FakeUpstream,
    proxy: Proxy,
}

impl Logged {
    async fn start(config: Value, reply: impl Fn() -> Reply + 'static) -> Self {
        Self::of(pool(json!([oauth("a", json!({}))])), config, reply).await
    }

    async fn of(pool: Rc<AccountManager>, config: Value, reply: impl Fn() -> Reply + 'static) -> Self {
        let dir = TempDir::new();
        let upstream = FakeUpstream::start(move |_| reply()).await;
        let config = merged(json!({"logDir": dir.path().to_str().unwrap()}), config);
        let path = dir.path().to_path_buf();
        let proxy = Proxy::with(&pool, &upstream.url(), config, |c| c.log_dir = Some(path)).await;
        Self { dir, upstream, proxy }
    }

    async fn post(&self, body: &Value) -> RawResponse {
        self.proxy.post("/v1/messages", &[("content-type", "application/json")], body).await
    }

    fn files(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.dir.path()).unwrap().map(|entry| entry.unwrap().path()).collect()
    }

    /// The one log, once it is whole.
    async fn log(&self) -> String {
        eventually("the log is written", || UNWRITTEN.get() == 0).await;
        let files = self.files();
        assert_eq!(files.len(), 1, "{files:?}");
        String::from_utf8(std::fs::read(&files[0]).unwrap()).unwrap()
    }
}

fn has(log: &str, parts: &[&str]) {
    for part in parts {
        assert!(log.contains(part), "no {part:?} in: {log:.2000}");
    }
}

fn lacks(log: &str, parts: &[&str]) {
    for part in parts {
        assert!(!log.contains(part), "{part:?} in: {log:.2000}");
    }
}

fn frame(event: &str, data: &str) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

// js: server-log.test.js:24
#[tokio::test(flavor = "local")]
async fn a_whole_answer_is_logged_indented_and_without_the_token() {
    let secret = pool(json!([oauth("a", json!({"accessToken": "sk-ant-oat-SECRETvalue-0123456789"}))])); // gitleaks:allow
    let answer = json!({"id": "msg_1", "usage": {"input_tokens": 3, "output_tokens": 5}});
    let logged = Logged::of(secret, json!({}), move || Reply::json(200, &answer)).await;
    logged.post(&json!({"model": "x", "messages": [{"role": "user", "content": "hi"}]})).await;
    let log = logged.log().await;
    has(
        &log,
        &[
            "=== REQUEST (account: a",
            "/v1/messages",
            "=== REQUEST BODY ===",
            "=== RESPONSE 200 ===",
            "=== RESPONSE BODY ===",
            "\"input_tokens\": 3",
            "authorization: Bearer sk-ant-oat-",
        ],
    );
    lacks(&log, &["SECRETvalue-0123456789"]);
    let mode = std::fs::metadata(&logged.files()[0]).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

// js: server-log.test.js:58
#[tokio::test(flavor = "local")]
async fn a_stream_is_logged_as_it_arrives() {
    let gate = Gate::new();
    let rest = gate.clone();
    let start = frame("message_start", "{\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}");
    let expected = start.clone();
    let logged = Logged::start(json!({}), move || {
        let delta = json!({"type": "message_delta", "usage": {"output_tokens": 11}});
        Reply::sse().chunk(start.clone()).wait(&rest).event(&delta).end()
    })
    .await;
    let mut client = RawClient::connect(logged.proxy.port).await;
    client.request("POST", "/v1/messages", &[], b"{\"stream\":true}").await;
    client.read_until("message_start").await;
    let so_far = || logged.files().first().and_then(|file| std::fs::read_to_string(file).ok()).unwrap_or_default();
    eventually("the first event in the log", || so_far().contains(expected.trim())).await;
    gate.open();
    client.read_until("message_delta").await;
    has(&logged.log().await, &["=== RESPONSE BODY (streamed) ===", &expected, "event: message_delta"]);
}

// js: server-log.test.js:114
#[tokio::test(flavor = "local")]
async fn the_body_logged_is_the_one_sent() {
    let mapped = pool(json!([api_key("a", json!({"modelMap": {"client-model": "backend-model"}}))]));
    let logged = Logged::of(mapped, json!({}), || Reply::json(200, &json!({"ok": true}))).await;
    logged.post(&json!({"model": "client-model", "messages": []})).await;
    let log = logged.log().await;
    assert_eq!(logged.upstream.requests()[0].json()["model"], "backend-model");
    has(&log, &["body rewritten by the proxy before sending", "\"model\": \"backend-model\""]);
    lacks(&log, &["\"client-model\""]);
}

// js: server-log.test.js:147
#[tokio::test(flavor = "local")]
async fn a_body_that_is_no_json_after_all_goes_through_and_into_the_log() {
    let bad = "{\"a\":1}}}]";
    let logged = Logged::start(json!({}), move || Reply::full(200, &[("content-type", "application/json")], bad)).await;
    let response = logged.post(&json!({"model": "x"})).await;
    assert_eq!((response.status, response.text().as_str()), (200, bad));
    has(&logged.log().await, &["=== RESPONSE BODY ==="]);
}

#[tokio::test(flavor = "local")]
async fn a_log_that_cannot_be_written_is_said_once_and_fails_nothing() {
    let printed = crate::console::capture();
    let logged = Logged::start(json!({}), || Reply::json(200, &json!({"ok": true}))).await;
    std::fs::set_permissions(logged.dir.path(), Permissions::from_mode(0o500)).unwrap();
    // Root writes anywhere.
    let writable = std::fs::write(logged.dir.path().join("probe"), "x").is_ok();
    assert_eq!(logged.post(&json!({"model": "x"})).await.status, 200);
    eventually("the log is given up", || UNWRITTEN.get() == 0).await;
    std::fs::set_permissions(logged.dir.path(), Permissions::from_mode(0o700)).unwrap();
    let said = printed.lines().iter().filter(|line| line.contains("abandoned: EACCES")).count();
    assert_eq!(said, usize::from(!writable), "{}", printed.text());
}

const ASKED: &str = "QQQREQUESTBODYQQQ";
const ANSWERED: &str = "ZZZRESPONSEBODYZZZ";

fn marked() -> Reply {
    Reply::json(200, &json!({"marker": ANSWERED}))
}

fn marked_stream() -> Reply {
    let start = frame("message_start", &stringify(&json!({"marker": ANSWERED})));
    Reply::sse().chunk(start).chunk(frame("message_stop", "{}")).end()
}

// js: request-log-bounds.test.js:35
// js: request-log-bounds.test.js:142
// js: request-log-bounds.test.js:173
// js: request-log-bounds.test.js:206
#[tokio::test(flavor = "local")]
async fn the_level_decides_what_is_logged() {
    let bodies = ["=== REQUEST BODY ===", "=== RESPONSE BODY ===", "=== RESPONSE BODY (streamed) ===", ASKED, ANSWERED];
    for reply in [marked, marked_stream] {
        let logged = Logged::start(json!({"logLevel": "headers"}), reply).await;
        assert!(logged.post(&json!({"marker": ASKED})).await.text().contains(ANSWERED));
        let log = logged.log().await;
        has(&log, &["=== REQUEST (account: a", "=== RESPONSE 200 ==="]);
        lacks(&log, &bodies);
    }
    let logged = Logged::start(json!({}), marked).await;
    logged.post(&json!({"marker": ASKED})).await;
    let log = logged.log().await;
    has(&log, &["=== REQUEST BODY ===", "=== RESPONSE BODY ===", ASKED, ANSWERED]);
    lacks(&log, &["truncated"]);

    let logged = Logged::start(json!({"logLevel": "off"}), marked).await;
    assert!(logged.post(&json!({})).await.text().contains(ANSWERED));
    assert_eq!((logged.files().len(), UNWRITTEN.get()), (0, 0));
}

// ── Its bounds ───────────────────────────────────────────────

const HEAD: &str = "HHHHEADHHH";
const MIDDLE: &str = "MMMMIDMMM";
const TAIL: &str = "TTTTAILTTT";

fn long() -> Value {
    let filler = "a".repeat(100_000);
    json!({"head": HEAD, "a": filler, "mid": MIDDLE, "b": filler, "tail": TAIL})
}

// js: request-log-bounds.test.js:70
// js: request-log-bounds.test.js:291
#[tokio::test(flavor = "local")]
async fn a_long_body_keeps_its_ends_in_the_log_and_all_of_it_on_its_way() {
    for long_request in [false, true] {
        let (request, answer) = if long_request { (long(), json!({"ok": true})) } else { (json!({}), long()) };
        let reply = answer.clone();
        let logged = Logged::start(json!({"logMaxBodyBytes": 4096}), move || Reply::json(200, &reply)).await;
        assert_eq!(logged.post(&request).await.text(), stringify(&answer));
        assert_eq!(logged.upstream.requests()[0].body, stringify(&request));
        let log = logged.log().await;
        has(&log, &["=== REQUEST BODY ===", HEAD, TAIL, "truncated"]);
        lacks(&log, &[MIDDLE]);
        assert!(log.len() < 40_000, "{}", log.len());
    }
}

// js: request-log-bounds.test.js:107
// js: request-log-bounds.test.js:259
#[tokio::test(flavor = "local")]
async fn a_long_stream_keeps_its_beginning_and_says_what_is_missing() {
    for dies in [false, true] {
        let reply = move || {
            let mut reply = Reply::sse().chunk(frame("message_start", "{\"type\":\"message_start\"}"));
            for _ in 0..20 {
                reply = reply.chunk(frame("chunk", &"x".repeat(1000)));
            }
            if dies { reply.close() } else { reply.chunk(frame("message_stop", TAIL)).end() }
        };
        let logged = Logged::start(json!({"logMaxBodyBytes": 2048}), reply).await;
        let response = logged.post(&json!({"stream": true})).await;
        assert_eq!((response.complete, response.text().contains(TAIL)), (!dies, !dies));
        let log = logged.log().await;
        has(&log, &["=== RESPONSE BODY (streamed) ===", "event: message_start", "truncated"]);
        lacks(&log, &[TAIL]);
        assert!(log.len() < 20_000, "{}", log.len());
    }
}

// js: request-log-bounds.test.js:196
#[test]
fn the_level_is_one_of_three() {
    let level = |config: Value| resolve_log_level(&config);
    assert_eq!(level(json!({"logLevel": "off"})), LogLevel::Off);
    assert_eq!(level(json!({"logLevel": "headers"})), LogLevel::Headers);
    for config in
        [json!({"logLevel": "body"}), json!({}), json!(null), json!({"logLevel": "verbose"}), json!({"logLevel": 2})]
    {
        assert_eq!(level(config), LogLevel::Body);
    }
}

// js: request-log-bounds.test.js:240
// js: request-log-sweep.test.js:77
#[test]
fn a_bound_is_a_number_or_one_in_quotes() {
    for (raw, bytes, hours) in [
        (json!(0), 0.0, 0.0),
        (json!("0"), 0.0, 0.0),
        (json!(""), 262_144.0, 72.0),
        (json!("   "), 262_144.0, 72.0),
        (json!(65_536), 65_536.0, 65_536.0),
        (json!("720"), 720.0, 720.0),
        (json!(-1), 262_144.0, 72.0),
        (json!("week"), 262_144.0, 72.0),
        (json!(null), 262_144.0, 72.0),
        (json!(true), 262_144.0, 72.0),
    ] {
        assert_eq!(resolve_log_max_body_bytes(&json!({"logMaxBodyBytes": raw})), bytes, "{raw}");
        assert_eq!(resolve_log_retention_hours(&json!({"logRetentionHours": raw})), hours, "{raw}");
    }
    for config in [json!({}), json!(null)] {
        assert_eq!(resolve_log_max_body_bytes(&config), 262_144.0);
        assert_eq!(resolve_log_retention_hours(&config), 72.0);
    }
}

// js: request-log-bounds.test.js:410
// js: request-log-bounds.test.js:424
#[tokio::test(flavor = "local")]
async fn a_relay_that_waits_for_the_disk_loses_nothing() {
    const CHUNK: usize = 64 * 1024;
    const CHUNKS: usize = 32;
    let _env = env::scoped(&[("TEAMCLAUDE_UPSTREAM_MAX_HELD_BYTES", Some("65536"))]);
    for kind in ["text/event-stream", "application/octet-stream"] {
        let first_byte = Gate::new();
        let gate = first_byte.clone();
        let logged = Logged::start(json!({}), move || {
            let mut reply = Reply::chunked(200, &[("content-type", kind)]);
            for _ in 1..CHUNKS {
                reply = reply.chunk("z".repeat(CHUNK));
            }
            // The rest only comes once the client has something: the answer is not held to its end.
            reply.wait(&gate).chunk("z".repeat(CHUNK)).end()
        })
        .await;
        let mut client = RawClient::connect(logged.proxy.port).await;
        client.request("POST", "/v1/messages", &[("connection", "close")], b"{\"model\":\"m\",\"stream\":true}").await;
        let head = client.read_head().await.unwrap();
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let first = client.read_until("zzzz").await;
        first_byte.open();
        let rest = within("the whole body", client.read_to_end()).await;
        let filler = |bytes: &[u8]| bytes.iter().filter(|b| **b == b'z').count();
        assert_eq!(filler(first.as_bytes()) + filler(&rest), CHUNK * CHUNKS);
    }
}

// ── The sweep ────────────────────────────────────────────────

const HOUR: f64 = 3_600_000.0;

fn name_of(ms: f64, sequence: u32) -> String {
    let _clock = crate::clock::freeze(ms);
    format!("{}_{sequence:05}.log", log_timestamp())
}

/// `name`, last written `age` hours ago.
fn write(dir: &TempDir, name: &str, age: f64) {
    let path = dir.write(name, "x");
    let at = SystemTime::now() - Duration::from_secs_f64(age * 3600.0);
    File::options().write(true).open(path).unwrap().set_modified(at).unwrap();
}

struct Swept {
    dir: TempDir,
    /// Expired by its name and its time.
    old: String,
    recent: String,
    /// Expired by its name only.
    skewed: String,
}

fn swept() -> Swept {
    let dir = TempDir::new();
    let ago = |hours: f64, sequence| name_of(now_ms() - hours * HOUR, sequence);
    let (old, recent, buried, skewed) = (ago(240.0, 1), ago(1.0, 2), ago(240.0, 3), ago(240.0, 4));
    write(&dir, &old, 240.0);
    write(&dir, &recent, 1.0);
    write(&dir, "notes.txt", 240.0);
    write(&dir, &format!("{old}.bak"), 240.0);
    write(&dir, &skewed, 0.0);
    write(&dir, &format!("sub/{buried}"), 240.0);
    Swept { dir, old, recent, skewed }
}

fn listed(dir: &TempDir) -> Vec<String> {
    let entries = std::fs::read_dir(dir.path()).unwrap();
    let mut names: Vec<String> = entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

// js: request-log-sweep.test.js:47
// js: request-log-sweep.test.js:131
#[tokio::test(flavor = "local")]
async fn the_sweep_removes_only_expired_logs_of_ours() {
    let s = swept();
    assert_eq!(sweep_request_logs(s.dir.path(), 72.0).await, 1);
    let mut left = vec![format!("{}.bak", s.old), "notes.txt".into(), s.recent, s.skewed, "sub".into()];
    left.sort();
    assert_eq!(listed(&s.dir), left);
    assert_eq!(std::fs::read_dir(s.dir.path().join("sub")).unwrap().count(), 1, "it does not go into directories");
}

// js: request-log-sweep.test.js:61
// js: request-log-sweep.test.js:124
#[tokio::test(flavor = "local")]
async fn a_retention_of_zero_keeps_everything_and_a_missing_directory_is_nothing() {
    let s = swept();
    let before = listed(&s.dir);
    assert_eq!(sweep_request_logs(s.dir.path(), 0.0).await, 0);
    assert_eq!(listed(&s.dir), before);
    assert_eq!(sweep_request_logs(&s.dir.path().join("absent"), 72.0).await, 0);
}
