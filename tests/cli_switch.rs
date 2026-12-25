//! `teamclaude switch`, `statusline` and `stop-hook` against a real proxy server rather than a stubbed one
//! (`cli-switch.test.js`): the server is built in this process, and the program is run against it.
#![allow(clippy::unwrap_used, reason = "a failure here is a failed test")]

mod cli_common;
mod support;

use std::os::unix::fs::PermissionsExt;
use std::rc::Rc;

use cli_common::{Input, api_key, code, config_dir, run_with, write_config};
use serde_json::{Value, json};
use support::spawn::{self, Finished};
use support::{FakeUpstream, Reply, TempDir, closed_port, get, send};
use teamclaude::account_manager::{AccountManager, ManagerOptions};
use teamclaude::claude_code_surface::render_status_line;
use teamclaude::clock::now_ms;
use teamclaude::config::live;
use teamclaude::provider::Provider;
use teamclaude::server::{ProxyContext, create_proxy_server};
use teamclaude::transport::Server;
use teamclaude::upstream_proxy::{ResolvedProxy, set_upstream_proxy};

const ALICE: &str = "alice@example.com";
const BOB: &str = "bob@example.com (Acme)";
const SID: &str = "3f2a1b9c-0000-4000-8000-000000000001";

fn accounts() -> Vec<Value> {
    vec![api_key(ALICE, "k1"), api_key(BOB, "k2")]
}

/// The CLI's config for a server on `port`.
fn cli_config(port: u16, accounts: &[Value]) -> Value {
    json!({
        "proxy": {"port": port, "apiKey": "tc-test"},
        "upstream": "https://api.anthropic.com",
        "upstreamProxy": false,
        "switchThreshold": 0.98,
        "accounts": accounts,
    })
}

struct Proxy {
    am: Rc<AccountManager>,
    dir: TempDir,
    port: u16,
    server: Server,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.server.close();
    }
}

struct Setup {
    accounts: Vec<Value>,
    session_advice: Value,
    upstream: String,
}

impl Default for Setup {
    fn default() -> Self {
        Self { accounts: accounts(), session_advice: Value::Null, upstream: "https://api.anthropic.com".into() }
    }
}

async fn proxy_with(setup: Setup) -> Proxy {
    // Whatever this machine's environment says, the fake upstream is reached directly.
    set_upstream_proxy(ResolvedProxy::default());
    let options = ManagerOptions { session_advice: setup.session_advice, ..ManagerOptions::default() };
    let am = AccountManager::new(&setup.accounts, json!(0.98), options);
    let config = json!({"proxy": {"apiKey": "tc-test"}, "upstream": setup.upstream});
    let server = create_proxy_server(ProxyContext::new(am.clone(), live(config)));
    let port = server.listen(0, "127.0.0.1").await.unwrap().port();
    let dir = config_dir(&cli_config(port, &accounts()));
    Proxy { am, dir, port, server }
}

async fn proxy() -> Proxy {
    proxy_with(Setup::default()).await
}

impl Proxy {
    /// Run the program with `$CLAUDE_CODE_SESSION_ID` and a stdin. The surfaces give the server a second; here the
    /// server lives in this process, so the budget is lifted and what they print is asserted on an answer.
    async fn cli_with(&self, args: &[&str], session: &str, env: &[(&str, &str)], input: Input<'_>) -> Finished {
        let mut all = vec![("TEAMCLAUDE_SURFACE_TIMEOUT_MS", "60000"), ("CLAUDE_CODE_SESSION_ID", session)];
        all.extend_from_slice(env);
        run_with(&self.dir, args, &all, input).await
    }

    async fn cli(&self, args: &[&str], session: &str) -> Finished {
        self.cli_with(args, session, &[], Input::None).await
    }

    fn pin(&self, session: &str) -> Option<String> {
        self.am.session_pins.borrow().peek(Some(session), now_ms())
    }

    fn pins(&self) -> usize {
        self.am.session_pins.borrow_mut().list(false, now_ms()).len()
    }

    fn current(&self) -> i64 {
        self.am.current_index.get()
    }
}

fn ok(finished: &Finished) -> &str {
    assert_eq!(code(finished), 0, "{}", finished.stderr);
    &finished.stdout
}

fn line_with<'a>(text: &'a str, wanted: &str) -> &'a str {
    text.lines().find(|l| l.contains(wanted)).unwrap_or_else(|| panic!("no line with {wanted} in {text}"))
}

// js: cli-switch.test.js:85
#[tokio::test(flavor = "local")]
async fn switch_retargets_the_running_server() {
    let proxy = proxy().await;
    let finished = proxy.cli(&["switch", BOB], "").await;
    assert!(ok(&finished).contains(BOB));
    assert_eq!(proxy.current(), 1);
}

// js: cli-switch.test.js:94
#[tokio::test(flavor = "local")]
async fn switch_with_no_name_lists_and_marks_the_current() {
    let proxy = proxy().await;
    proxy.am.current_index.set(1);
    let finished = proxy.cli(&["switch"], "").await;
    let out = ok(&finished);
    assert!(line_with(out, "bob@example.com").starts_with('*'), "{out}");
    assert!(!line_with(out, ALICE).starts_with('*'), "{out}");
}

// js: cli-switch.test.js:108
#[tokio::test(flavor = "local")]
async fn an_unknown_name_prints_the_valid_ones() {
    let proxy = proxy().await;
    let finished = proxy.cli(&["switch", "nobody@example.com"], "").await;
    assert_eq!(code(&finished), 1);
    for wanted in ["nobody@example.com", ALICE, BOB] {
        assert!(finished.stderr.contains(wanted), "{wanted}: {}", finished.stderr);
    }
    assert_eq!(proxy.current(), 0, "a refused switch must not move the current account");
}

async fn with_disabled() -> Proxy {
    let mut off = api_key("off@example.com", "k2");
    off["disabled"] = json!(true);
    let list = vec![api_key(ALICE, "k1"), off];
    let proxy = proxy_with(Setup { accounts: list.clone(), ..Setup::default() }).await;
    write_config(&proxy.dir, &cli_config(proxy.port, &list));
    proxy
}

// js: cli-switch.test.js:142
#[tokio::test(flavor = "local")]
async fn switching_to_a_disabled_account_warns() {
    let proxy = with_disabled().await;
    let finished = proxy.cli(&["switch", "off@example.com"], "").await;
    assert_eq!(code(&finished), 0, "the switch is still recorded, so this is not a failure");
    let all = format!("{}{}", finished.stdout, finished.stderr);
    assert!(all.contains("off@example.com") && all.contains("disabled"), "{all}");
    assert!(all.contains("will not route") && all.contains("until"), "{all}");
}

// js: cli-switch.test.js:153
#[tokio::test(flavor = "local")]
async fn the_listing_marks_a_disabled_account() {
    let proxy = with_disabled().await;
    let finished = proxy.cli(&["switch"], "").await;
    let out = ok(&finished);
    assert!(line_with(out, "off@example.com").contains("disabled"), "{out}");
    assert!(!line_with(out, ALICE).contains("disabled"), "{out}");
}

// js: cli-switch.test.js:166
#[tokio::test(flavor = "local")]
async fn an_unexpected_reply_is_not_a_down_server() {
    let impostor =
        FakeUpstream::start(|_| Reply::full(200, &[("content-type", "text/html")], "<html>not teamclaude</html>"))
            .await;
    let dir = config_dir(&cli_config(impostor.port, &accounts()));
    let finished = run_with(&dir, &["switch"], &[], Input::None).await;
    assert_eq!(code(&finished), 1);
    assert!(!finished.stderr.contains("Is the server running?"), "something answered");
    assert!(!finished.stdout.contains("No accounts configured"), "an unparseable reply is not an empty fleet");
    assert!(finished.stderr.contains("Unexpected reply"), "{}", finished.stderr);
}

// js: cli-switch.test.js:192
#[tokio::test(flavor = "local")]
async fn an_error_object_is_not_printed_raw() {
    let old = FakeUpstream::start(|request| {
        if request.path == "/teamclaude/status" {
            let status = json!({"currentAccount": ALICE, "accounts": [{"name": ALICE}]});
            return Reply::json(200, &status);
        }
        let error = json!({"type": "error", "error": {"type": "invalid_request_error", "message": "nope"}});
        Reply::json(400, &error)
    })
    .await;
    let dir = config_dir(&cli_config(old.port, &accounts()));
    let finished = run_with(&dir, &["switch", ALICE], &[], Input::None).await;
    assert_eq!(code(&finished), 1);
    assert!(!finished.stderr.contains("[object Object]"), "{}", finished.stderr);
    assert!(finished.stderr.contains("Switch failed: unexpected reply"), "{}", finished.stderr);
}

// js: cli-switch.test.js:218
#[tokio::test(flavor = "local")]
async fn a_down_server_gets_the_hint_of_status() {
    let port = closed_port().await;
    let dir = config_dir(&cli_config(port, &accounts()));
    for args in [&["switch"][..], &["switch", ALICE]] {
        let finished = run_with(&dir, args, &[], Input::None).await;
        assert_eq!(code(&finished), 1, "{args:?}");
        let errors = &finished.stderr;
        assert!(errors.contains(&format!("Cannot connect to proxy at localhost:{port}")), "{errors}");
        assert!(errors.contains("Is the server running?"), "{errors}");
    }
}

// js: cli-switch.test.js:252
#[tokio::test(flavor = "local")]
async fn switch_session_pins_only_that_session() {
    let proxy = proxy().await;
    let finished = proxy.cli(&["switch", BOB, "--session"], SID).await;
    assert!(ok(&finished).contains("Session 3f2a1b9c pinned to \"bob@example.com (Acme)\""));
    assert_eq!(proxy.current(), 0, "the fleet did not move");
    assert_eq!(proxy.pin(SID).as_deref(), Some(BOB));
    // Nothing has carried this id yet, and the command says so.
    assert!(finished.stderr.contains("has not seen a request from session 3f2a1b9c"), "{}", finished.stderr);

    let cleared = proxy.cli(&["switch", "--session", SID, "--clear"], "").await;
    assert!(ok(&cleared).contains("Session 3f2a1b9c unpinned"));
    assert_eq!(proxy.pin(SID), None);
}

// js: cli-switch.test.js:269
#[tokio::test(flavor = "local")]
async fn switch_session_without_an_id_says_how_to_give_one() {
    let proxy = proxy().await;
    let finished = proxy.cli(&["switch", ALICE, "--session"], "").await;
    assert_eq!(code(&finished), 1);
    assert!(finished.stderr.contains("pass --session <id>"), "{}", finished.stderr);
}

// js: cli-switch.test.js:277
#[tokio::test(flavor = "local")]
async fn a_plain_switch_from_a_session_says_it_moved_every_session() {
    let proxy = proxy().await;
    let finished = proxy.cli(&["switch", BOB], SID).await;
    let out = ok(&finished);
    assert_eq!(proxy.current(), 1);
    assert!(out.contains("moved every session that is not pinned"), "{out}");
    let command = "teamclaude switch --session --to 'bob@example.com (Acme)'";
    assert!(out.lines().any(|l| l.ends_with(command)), "one single-quoted shell word: {out}");
    let outside = proxy.cli(&["switch", ALICE], "").await;
    assert!(!outside.stdout.contains("moved every session"));
}

// js: cli-switch.test.js:291
#[tokio::test(flavor = "local")]
async fn after_a_session_switch_the_next_request_goes_there_and_the_status_line_shows_it() {
    let upstream = FakeUpstream::start(|_| {
        let body =
            json!({"id": "msg", "type": "message", "content": [], "usage": {"input_tokens": 10, "output_tokens": 1}});
        Reply::json(200, &body)
    })
    .await;
    let proxy = proxy_with(Setup { upstream: upstream.url(), ..Setup::default() }).await;
    let message = async || {
        let body =
            json!({"model": "claude-opus-4-1", "max_tokens": 1, "messages": [{"role": "user", "content": "hi"}]});
        let headers =
            [("content-type", "application/json"), ("x-api-key", "tc-test"), ("x-claude-code-session-id", SID)];
        let response = send(proxy.port, "POST", "/v1/messages", &headers, body.to_string().as_bytes()).await;
        assert_eq!(response.unwrap().status, 200);
    };
    let served = || -> Vec<String> {
        upstream.requests().iter().map(|r| r.header("x-api-key").unwrap_or_default().to_string()).collect()
    };
    message().await;
    assert_eq!(served(), ["k1"]);

    ok(&proxy.cli(&["switch", BOB, "--session"], SID).await);
    message().await;
    assert_eq!(served(), ["k1", "k2"], "the next request went to the pinned account");

    let key = [("x-api-key", "tc-test")];
    let advice = get(proxy.port, &format!("/teamclaude/session-advice?session={SID}"), &key).await.json();
    assert_eq!(advice["account"], BOB);
    assert_eq!(advice["via"], "manual");
    let quota = get(proxy.port, "/teamclaude/quota", &key).await.json();
    let pinned = "on bob@example.com (Acme) (pinned) | ";
    assert!(render_status_line(&advice, &quota).starts_with(pinned));

    let stdin = json!({"session_id": SID}).to_string();
    let line = proxy.cli_with(&["statusline"], "", &[], Input::Text(&stdin)).await;
    assert!(ok(&line).starts_with(pinned), "{}", line.stdout);
    let unknown_id = json!({"session_id": "not-a-known-id"}).to_string();
    let fallback = proxy.cli_with(&["statusline"], SID, &[], Input::Text(&unknown_id)).await;
    assert!(fallback.stdout.starts_with("on bob@example.com"), "an unknown stdin id falls back: {}", fallback.stdout);
    let unknown = proxy.cli_with(&["statusline"], "", &[], Input::Text("{}")).await;
    assert!(unknown.stdout.starts_with("session unknown | fleet "), "{}", unknown.stdout);

    let report = proxy.cli(&["switch", "--session"], SID).await;
    assert!(ok(&report).starts_with("on bob@example.com (Acme) (pinned)"), "{}", report.stdout);
    assert!(report.stdout.contains("reason: disabled"), "{}", report.stdout);
}

// js: cli-switch.test.js:349
#[tokio::test(flavor = "local")]
async fn stay_records_a_decline_and_says_when_advice_is_off() {
    let enabled = proxy_with(Setup { session_advice: json!({"enabled": true}), ..Setup::default() }).await;
    let finished = enabled.cli(&["switch", "--session", "--stay"], SID).await;
    assert!(ok(&finished).contains("Session 3f2a1b9c stays where it is"));
    assert!(enabled.am.advice_cooldowns.borrow().contains_key(SID));
    assert_eq!(enabled.pin(SID), None, "a decline pins nothing");

    let off = proxy().await;
    let finished = off.cli(&["switch", "--session", SID, "--stay"], "").await;
    assert!(ok(&finished).contains("advice is off"));
    assert!(off.am.advice_cooldowns.borrow().is_empty());
}

/// Over its maxUsage cap: the one state here in which a pinned request is not forwarded.
fn cap(proxy: &Proxy) {
    let account = proxy.am.list()[1].clone();
    account.update(|bob| {
        bob.max_usage = json!(0.5);
        bob.quota.unified_7d = Some(0.9);
        bob.quota.unified_7d_reset = Some(now_ms() + 3_600_000.0);
    });
}

// js: cli-switch.test.js:365
#[tokio::test(flavor = "local")]
async fn the_stop_hook_announces_a_dead_pin_once() {
    let tmp = TempDir::new();
    let advice = json!({"enabled": true, "ask": true});
    let proxy = proxy_with(Setup { session_advice: advice, ..Setup::default() }).await;
    proxy.am.session_pins.borrow_mut().set(SID, Some(BOB), now_ms());
    cap(&proxy);
    let barred = proxy.am.pin_bars(&proxy.am.list()[1], None, None, Provider::Anthropic);
    assert_eq!(barred.as_deref(), Some("unified7d"));

    let tmpdir = tmp.path().to_string_lossy().into_owned();
    let env = [("TMPDIR", tmpdir.as_str())];
    let stdin = json!({"session_id": SID}).to_string();
    let first = proxy.cli_with(&["stop-hook"], "", &env, Input::Text(&stdin)).await;
    let out = teamclaude::js::parse(ok(&first)).unwrap();
    assert!(out.get("decision").is_none(), "a dead pin never blocks, even with ask on");
    let message = out["systemMessage"].as_str().unwrap();
    assert!(message.contains("pinned account \"bob@example.com (Acme)\" cannot serve"), "{message}");

    let state = tmp.join("teamclaude-advice");
    assert_eq!(std::fs::metadata(&state).unwrap().permissions().mode() & 0o777, 0o700);
    let files: Vec<String> =
        std::fs::read_dir(&state).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(files, [format!("{SID}.json")]);
    let second = proxy.cli_with(&["stop-hook"], "", &env, Input::Text(&stdin)).await;
    assert_eq!(ok(&second), "");
}

// js: cli-switch.test.js:390
#[tokio::test(flavor = "local")]
async fn the_surfaces_exit_0_against_a_server_that_is_down() {
    let dir = config_dir(&cli_config(closed_port().await, &accounts()));
    let env = [("CLAUDE_CODE_SESSION_ID", SID)];
    let stdin = json!({"session_id": SID}).to_string();
    let line = run_with(&dir, &["statusline"], &env, Input::Text(&stdin)).await;
    assert_eq!((code(&line), line.stdout.as_str(), line.stderr.as_str()), (0, "teamclaude offline\n", ""));
    let hook = run_with(&dir, &["stop-hook"], &env, Input::Text(&stdin)).await;
    assert_eq!((code(&hook), hook.stdout.as_str(), hook.stderr.as_str()), (0, "", ""));
    let garbage = run_with(&dir, &["stop-hook"], &[("CLAUDE_CODE_SESSION_ID", "")], Input::Text("not json")).await;
    assert_eq!((code(&garbage), garbage.stdout.as_str()), (0, ""));
}

// js: cli-switch.test.js:400
#[tokio::test(flavor = "local")]
async fn the_surfaces_skip_a_bad_egress_proxy_setting() {
    let mut config = cli_config(closed_port().await, &accounts());
    config["upstreamProxy"] = json!("socks5://127.0.0.1:1");
    let dir = config_dir(&config);
    let env = [("CLAUDE_CODE_SESSION_ID", SID)];
    let stdin = json!({"session_id": SID}).to_string();
    let line = run_with(&dir, &["statusline"], &env, Input::Text(&stdin)).await;
    assert_eq!((code(&line), line.stdout.as_str(), line.stderr.as_str()), (0, "teamclaude offline\n", ""));
    let hook = run_with(&dir, &["stop-hook"], &env, Input::Text(&stdin)).await;
    assert_eq!((code(&hook), hook.stdout.as_str(), hook.stderr.as_str()), (0, "", ""));
    let other = run_with(&dir, &["switch"], &[], Input::None).await;
    assert_eq!(code(&other), 1, "other commands still refuse it");
    assert!(other.stderr.contains("Bad proxy setting"), "{}", other.stderr);
}

// js: cli-switch.test.js:411
#[tokio::test(flavor = "local")]
async fn the_surfaces_give_up_on_a_stdin_that_never_closes() {
    let dir = config_dir(&cli_config(closed_port().await, &accounts()));
    let line = run_with(&dir, &["statusline"], &[], Input::Open).await;
    assert_eq!((code(&line), line.stdout.as_str()), (0, "teamclaude offline\n"));
    let env = [("CLAUDE_CODE_SESSION_ID", SID)];
    let hook = run_with(&dir, &["stop-hook"], &env, Input::Open).await;
    assert_eq!((code(&hook), hook.stdout.as_str()), (0, ""));
    let huge = format!("{{\"session_id\": \"{}\"}}", "x".repeat(300 * 1024));
    let big = run_with(&dir, &["stop-hook"], &env, Input::Text(&huge)).await;
    assert_eq!((code(&big), big.stdout.as_str()), (0, ""));
}

// js: cli-switch.test.js:421
#[tokio::test(flavor = "local")]
async fn stay_with_an_account_or_clear_is_a_usage_error() {
    let proxy = proxy_with(Setup { session_advice: json!({"enabled": true}), ..Setup::default() }).await;
    for args in [&["switch", ALICE, "--session", "--stay"][..], &["switch", "--session", "--clear", "--stay"]] {
        let finished = proxy.cli(args, SID).await;
        assert_eq!(code(&finished), 1, "{args:?}");
        assert!(finished.stderr.starts_with("Usage: teamclaude switch --session"), "{}", finished.stderr);
        assert_eq!(proxy.pin(SID), None, "nothing was pinned");
        assert!(proxy.am.advice_cooldowns.borrow().is_empty(), "nothing was declined");
    }
}

// js: cli-switch.test.js:433
#[tokio::test(flavor = "local")]
async fn the_word_after_to_is_the_account_whatever_it_looks_like() {
    let mut list = accounts();
    list.extend([api_key("--clear", "k3"), api_key("-x@example.com", "k4")]);
    let proxy = proxy_with(Setup { accounts: list, ..Setup::default() }).await;
    let before = proxy.current();
    for name in ["--clear", "-x@example.com", BOB] {
        for args in [&["switch", "--session", "--to", name][..], &["switch", "--session", SID, "--to", name]] {
            let finished = proxy.cli(args, SID).await;
            assert_eq!(code(&finished), 0, "{args:?}: {}", finished.stderr);
            assert_eq!(proxy.pin(SID).as_deref(), Some(name), "{args:?}");
            assert_eq!(proxy.current(), before, "the fleet did not switch");
        }
    }
    let other = "9d0e4c11-0000-4000-8000-000000000002";
    ok(&proxy.cli(&["switch", "--session", other, "--to", ALICE], SID).await);
    assert_eq!(proxy.pin(other).as_deref(), Some(ALICE), "the id between --session and --to is the one pinned");
    assert_eq!(proxy.pin(SID).as_deref(), Some(BOB), "and only that one");
    let missing = proxy.cli(&["switch", "--session", "--to", "--nobody"], SID).await;
    assert_eq!(code(&missing), 1);
    assert!(missing.stderr.contains("--nobody"), "{}", missing.stderr);
    assert_eq!(proxy.pin(SID).as_deref(), Some(BOB), "a failed move leaves the pin alone");
}

// js: cli-switch.test.js:460
#[tokio::test(flavor = "local")]
async fn to_is_a_usage_error_outside_its_exact_form() {
    let proxy = proxy().await;
    let before = proxy.current();
    for args in [
        &["switch", "--to", BOB][..],
        &["switch", "--session", "--to"],
        &["switch", ALICE, "--session", "--to", BOB],
        &["switch", "--session", "--to", BOB, "--stay"],
        &["switch", "--session", "--clear", "--to", BOB],
        &["switch", "--to", BOB, "--session", SID],
        &["switch", "--session", "--to", ALICE, "--session", SID],
    ] {
        let finished = proxy.cli(args, SID).await;
        assert_eq!(code(&finished), 1, "{args:?}");
        let errors = &finished.stderr;
        assert!(
            errors.starts_with("Usage: teamclaude switch --session [<id>] --to <account>")
                || errors.starts_with("Unexpected words after the account"),
            "{args:?}: {errors}"
        );
        assert_eq!(proxy.pin(SID), None);
        assert_eq!(proxy.current(), before);
    }
}

// js: cli-switch.test.js:481
#[tokio::test(flavor = "local")]
async fn a_stray_word_after_the_account_is_named() {
    let proxy = proxy().await;
    for (args, start) in [
        (&["switch", "--session", "--to", "bob@example.com", "(Acme)"][..], "\"bob@example.com\": (Acme)"),
        (&["switch", "--session", SID, "--to", "a", "b"], "\"a\": b"),
    ] {
        let finished = proxy.cli(args, SID).await;
        assert_eq!(code(&finished), 1, "{args:?}");
        let wanted =
            format!("Unexpected words after the account {start}. Quote an account name with spaces as one word.");
        assert!(finished.stderr.starts_with(&wanted), "{}", finished.stderr);
        assert_eq!(proxy.pins(), 0, "no session was pinned");
    }
}

// js: cli-switch.test.js:492
#[tokio::test(flavor = "local")]
async fn the_recommended_move_runs_as_printed() {
    let evil = "it's $(touch pwned) `touch pwned2` co";
    let mut list = accounts();
    list.push(api_key(evil, "k5"));
    let setup = Setup { accounts: list, session_advice: json!({"enabled": true}), ..Setup::default() };
    let proxy = proxy_with(setup).await;
    proxy.am.session_pins.borrow_mut().set(SID, Some(BOB), now_ms());
    cap(&proxy);
    proxy.am.list()[0].update(|a| a.disabled = true);

    let report = proxy.cli(&["switch", "--session"], SID).await;
    let line = line_with(ok(&report), "move command: ");
    let quoted = "'it'\\''s $(touch pwned) `touch pwned2` co'";
    assert_eq!(line, format!("move command: teamclaude switch --session {SID} --to {quoted}"));

    // Run by a shell exactly as printed, with `teamclaude` standing for the program.
    let cwd = TempDir::new();
    let command = line.strip_prefix("move command: ").unwrap();
    let status = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(format!("teamclaude() {{ \"$CLI\" \"$@\"; }}; {command}"))
        .current_dir(cwd.path())
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", proxy.dir.path())
        .env("CLI", spawn::program())
        .env("TEAMCLAUDE_CONFIG", proxy.dir.join("config.json"))
        .env("CLAUDE_CODE_SESSION_ID", "")
        .output()
        .await
        .unwrap()
        .status;
    assert_eq!(status.code(), Some(0));
    assert_eq!(proxy.pin(SID).as_deref(), Some(evil), "the session moved to exactly that account");
    assert_eq!(std::fs::read_dir(cwd.path()).unwrap().count(), 0, "no command substitution ran");
    let json = proxy.cli(&["switch", "--session", "--json"], SID).await;
    assert!(!json.stdout.contains("move command"), "--json stays the raw server answer");
}
