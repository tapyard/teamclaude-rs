//! `accounts`, `api`, the parts of the help text the sample checks, and the `/switch` skill that goes with the
//! command line (`cli-accounts-providers.test.js`, `accounts-no-renew.test.js`).
#![allow(clippy::unwrap_used, reason = "a failure here is a failed test")]

mod cli_common;
mod support;

use std::cell::RefCell;
use std::rc::Rc;

use cli_common::{code, config_dir, run};
use serde_json::{Value, json};
use support::{ConnectProxy, TempDir, TempHome};
use teamclaude::clock::now_ms;
use teamclaude::transport::fetch::{FetchResponse, override_fetch};

// ── which account's credential goes where ────────────────────

fn claude() -> Value {
    json!({
        "id": "c-id", "name": "claude@example.com", "type": "oauth", "accountUuid": "uc", "orgUuid": "oc",
        "accessToken": "claude-at", "refreshToken": "claude-rt", "expiresAt": now_ms() + 3_600_000.0,
    })
}

/// Inside the five-minute renewal window, so a renewal would be attempted.
fn expiring() -> f64 {
    now_ms() + 60_000.0
}

fn codex() -> Value {
    json!({
        "id": "x-id", "name": "codex@example.com", "type": "oauth", "provider": "codex", "accountId": "ws-1",
        "userId": "u-1", "accessToken": "codex-at", "refreshToken": "codex-rt", "expiresAt": expiring(),
    })
}

fn backend() -> Value {
    json!({
        "id": "b-id", "name": "backend", "type": "oauth", "upstream": "https://backend.example.com/anthropic",
        "priority": 100, "accessToken": "backend-key", "refreshToken": "backend-rt", "expiresAt": expiring(),
    })
}

fn long_lived() -> Value {
    json!({
        "id": "l-id", "name": "longlived@example.com", "type": "oauth", "longLived": true, "accessToken": "ll-at",
        "expiresAt": expiring(),
    })
}

/// A CONNECT proxy which notes what it is asked for and refuses it, so nothing leaves the machine.
async fn refusing_proxy() -> ConnectProxy {
    ConnectProxy::with_auth(Some("nobody:knows")).await
}

fn proxy_url(proxy: &ConnectProxy) -> String {
    format!("http://127.0.0.1:{}", proxy.port())
}

struct Ran {
    code: i32,
    stdout: String,
    stderr: String,
    targets: Vec<String>,
}

async fn across_proxy(accounts: &[Value], args: &[&str]) -> Ran {
    let proxy = refusing_proxy().await;
    let dir = config_dir(&json!({"upstreamProxy": proxy_url(&proxy), "accounts": accounts}));
    let finished = run(&dir, args).await;
    let mut targets = proxy.targets();
    targets.sort();
    Ran { code: code(&finished), stdout: finished.stdout, stderr: finished.stderr, targets }
}

fn routed(mut account: Value, proxy: &ConnectProxy) -> Value {
    account["routing"] = proxy_url(proxy).into();
    account
}

// js: cli-accounts-providers.test.js:74
#[tokio::test(flavor = "local")]
async fn accounts_sends_only_claude_logins_to_anthropic() {
    let baseline = across_proxy(&[claude()], &["accounts"]).await;
    assert_eq!(baseline.code, 0, "{}", baseline.stderr);
    // The observation works: the Claude row's profile read is seen.
    assert!(baseline.targets.contains(&"api.anthropic.com:443".to_string()), "{:?}", baseline.targets);

    let mixed = across_proxy(&[claude(), codex(), backend(), long_lived()], &["accounts"]).await;
    assert_eq!(mixed.code, 0, "{}", mixed.stderr);
    assert_eq!(mixed.targets, baseline.targets);
    for wanted in [
        "codex@example.com (Codex)",
        "backend (third-party backend)",
        "longlived@example.com (long-lived token, inference only)",
    ] {
        assert!(mixed.stdout.contains(wanted), "{wanted}: {}", mixed.stdout);
    }
}

// js: cli-accounts-providers.test.js:88
#[tokio::test(flavor = "local")]
async fn api_sends_a_credential_to_its_own_host() {
    // With no --account, the first Claude login is used, wherever it sits.
    let own = refusing_proxy().await;
    let by_default = across_proxy(&[codex(), backend(), routed(claude(), &own)], &["api", "/v1/models"]).await;
    assert_eq!(own.targets(), ["api.anthropic.com:443"], "{}", by_default.stderr);
    assert!(by_default.targets.is_empty());

    // An absolute URL on chatgpt.com, with no --account, takes the Codex login, not the Claude one.
    let claude_proxy = refusing_proxy().await;
    let usage = "https://chatgpt.com/backend-api/wham/usage";
    let on_chatgpt = across_proxy(&[routed(claude(), &claude_proxy), codex()], &["api", usage]).await;
    assert_eq!(on_chatgpt.targets, ["chatgpt.com:443"], "{}", on_chatgpt.stderr);
    assert!(claude_proxy.targets().is_empty());

    // With no login of the host's provider there is none to take.
    let no_codex = across_proxy(&[claude()], &["api", usage]).await;
    assert_eq!(no_codex.code, 1, "{}", no_codex.stdout);
    assert!(no_codex.targets.is_empty());
    assert!(no_codex.stderr.contains("No codex login to use on chatgpt.com"), "{}", no_codex.stderr);
    let no_claude = across_proxy(&[codex()], &["api", "https://api.anthropic.com/v1/models"]).await;
    assert_eq!(no_claude.code, 1, "{}", no_claude.stdout);
    assert!(no_claude.targets.is_empty());

    let args = ["api", "/backend-api/wham/usage", "--account", "codex@example.com"];
    let as_codex = across_proxy(&[claude(), codex()], &args).await;
    assert_eq!(as_codex.targets, ["chatgpt.com:443"], "{}", as_codex.stderr);
    let as_backend = across_proxy(&[claude(), backend()], &["api", "/v1/models", "--account", "backend"]).await;
    assert_eq!(as_backend.targets, ["backend.example.com:443"], "{}", as_backend.stderr);
}

// ── accounts never renews a token unless asked ───────────────

struct Listed {
    code: i32,
    output: String,
    renewals: usize,
    before: String,
    after: String,
}

/// The command in this process, with the token endpoint answered by a stub that counts the renewals.
async fn run_accounts(flags: &[&str]) -> Listed {
    let home = TempHome::new();
    // Nothing listens on port 1: the reload notice goes to the stub, which has no network.
    home.write_config(&json!({
        "proxy": {"port": 1, "apiKey": "tc-test"},
        "upstreamProxy": false,
        "accounts": [{
            "id": "a-id", "name": "a@example.com", "type": "oauth", "accessToken": "at-old",
            "refreshToken": "rt-old", "expiresAt": 1,
        }],
    }));
    let before = home.dir.read("config.json");
    let renewals = Rc::new(RefCell::new(0));
    let counted = renewals.clone();
    let _stub = override_fetch(move |url, _| {
        let counted = counted.clone();
        async move {
            if url == "https://platform.claude.com/v1/oauth/token" {
                *counted.borrow_mut() += 1;
                let pair = json!({"access_token": "at-new", "refresh_token": "rt-new", "expires_in": 3600});
                return Ok(FetchResponse::json_body(200, &pair));
            }
            Err(teamclaude::error::Error::type_error("fetch failed"))
        }
    });
    let printed = teamclaude::console::capture();
    let args = ["accounts"].iter().chain(flags).map(|a| a.to_string());
    let code = teamclaude::cli::main(teamclaude::cli::Args::new(args)).await;
    let renewals = *renewals.borrow();
    Listed { code, output: printed.text(), renewals, before, after: home.dir.read("config.json") }
}

// js: accounts-no-renew.test.js:50
#[tokio::test(flavor = "local")]
async fn accounts_lists_an_expired_token_without_renewing_it() {
    let listed = run_accounts(&[]).await;
    assert_eq!(listed.code, 0, "{}", listed.output);
    assert_eq!(listed.renewals, 0, "no renewal was spent");
    let wanted = "a@example.com (token expired — the server renews it on next use)";
    assert!(listed.output.contains(wanted), "{}", listed.output);
    assert_eq!(listed.after, listed.before, "the file is as it was");
}

// js: accounts-no-renew.test.js:58
#[tokio::test(flavor = "local")]
async fn accounts_refresh_renews_it_and_saves_the_new_pair() {
    let listed = run_accounts(&["--refresh"]).await;
    assert_eq!(listed.code, 0, "{}", listed.output);
    assert_eq!(listed.renewals, 1);
    let row = teamclaude::js::parse(&listed.after).unwrap()["accounts"][0].clone();
    assert_eq!((&row["refreshToken"], &row["accessToken"]), (&json!("rt-new"), &json!("at-new")));
}

// ── help, and the skill ──────────────────────────────────────

async fn help() -> String {
    let dir = TempDir::new();
    let finished = run(&dir, &["help"]).await;
    assert_eq!(code(&finished), 0);
    finished.stdout.split_whitespace().collect::<Vec<_>>().join(" ")
}

// js: accounts-no-renew.test.js:67
#[tokio::test(flavor = "local")]
async fn the_help_text_calls_refresh_offline_maintenance() {
    let text = help().await;
    let wanted = "--refresh renews ones about to expire and saves them: offline maintenance, stop the server first; \
                  running it beside a live server can race its renewals";
    assert!(text.contains(wanted), "{text}");
}

// js: cli-client.test.js:749
#[tokio::test(flavor = "local")]
async fn the_top_level_help_documents_client_keys() {
    let text = help().await;
    assert!(text.contains("client <sub> Manage per-client proxy keys: add | list | rotate | set | remove"), "{text}");
}

// js: claude-code-surface.test.js:189
#[test]
fn the_switch_skill_carries_its_command_argument_and_choices() {
    let skill = include_str!("../claude-code/skills/switch/SKILL.md");
    let line = |wanted: &str| skill.lines().any(|l| l == wanted);
    assert!(line("!`teamclaude switch --session`"), "inline command that injects the session state");
    for wanted in ["$ARGUMENTS", "AskUserQuestion", "teamclaude switch --session --stay", "verbatim"] {
        assert!(skill.contains(wanted), "{wanted}");
    }
    assert!(line("allowed-tools: Bash(teamclaude switch --session *)"), "one prefix rule, no mid-rule wildcard");
    assert!(skill.contains("`teamclaude switch --session --to '$ARGUMENTS'`"), "the arguments as one quoted word");
    // The recommended move runs the server-quoted command.
    let (_, after) = skill.split_once("`move command:`").unwrap();
    assert!(after.contains("exactly as printed, character for character. Never rebuild it from the account name"));
    let commands: Vec<&str> = skill.split('`').skip(1).step_by(2).filter(|c| c.starts_with("teamclaude ")).collect();
    assert!(commands.len() >= 4, "{commands:?}");
    for command in commands {
        let rest = command.strip_prefix("teamclaude switch --session");
        assert!(rest.is_some_and(|r| r.is_empty() || r.starts_with(' ')), "{command}");
    }
}
