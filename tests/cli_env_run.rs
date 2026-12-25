//! `teamrouter env` and `teamrouter run` as the program runs them. `run` launches a stand-in `claude` on `PATH`.

#![allow(clippy::expect_used, clippy::unwrap_used, reason = "a failure here is a failed test")]

mod support;

use std::os::unix::fs::PermissionsExt;

use serde_json::{Value, json};
use support::spawn::{Finished, command};
use support::{TempDir, closed_port, within};
use tokio::net::TcpListener;

fn config_with(port: u16, extra: Value) -> Value {
    let mut config = json!({
        "proxy": {"port": port, "apiKey": "test"},
        "upstream": "https://api.anthropic.com",
        "accounts": [{"name": "a", "type": "apikey", "apiKey": "secret"}],
    });
    for (key, value) in extra.as_object().into_iter().flatten() {
        config[key] = value.clone();
    }
    config
}

async fn invoke(dir: &TempDir, args: &[&str], env: &[(&str, &str)]) -> Finished {
    let mut command = command(dir);
    command.args(args).envs(env.iter().copied());
    let output = within("the command to exit", command.output()).await.expect("run the program");
    Finished {
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

async fn run_env(args: &[&str], extra: Value, env: &[(&str, &str)]) -> Finished {
    let dir = TempDir::new();
    dir.write("config.json", teamrouter::js::stringify(&config_with(3456, extra)));
    let mut all = vec!["env"];
    all.extend_from_slice(args);
    invoke(&dir, &all, env).await
}

fn has_line(text: &str, line: &str) -> bool {
    text.lines().any(|l| l == line)
}

// js: cli-env.test.js:45
#[tokio::test(flavor = "local")]
async fn env_defaults_to_mitm_and_exports_the_forward_proxy() {
    let result = run_env(&[], json!({}), &[]).await;
    assert_eq!(result.status.code(), Some(0), "{}", result.stderr);
    assert!(has_line(&result.stdout, "export HTTPS_PROXY=http://127.0.0.1:3456"), "{}", result.stdout);
    assert!(result.stderr.contains("default mode is MITM"), "{}", result.stderr);
}

// js: cli-env.test.js:52
#[tokio::test(flavor = "local")]
async fn a_base_url_default_makes_env_emit_the_base_url_only() {
    let result = run_env(&[], json!({"defaultClientMode": "base-url"}), &[]).await;
    assert_eq!(result.status.code(), Some(0), "{}", result.stderr);
    assert!(has_line(&result.stdout, "export ANTHROPIC_BASE_URL=http://localhost:3456"), "{}", result.stdout);
    for never in ["export HTTP_PROXY", "export HTTPS_PROXY", "export ALL_PROXY", "NODE_EXTRA_CA_CERTS"] {
        assert!(!result.stdout.contains(never), "{}", result.stdout);
    }
    assert!(result.stderr.contains("default mode is base-URL"), "{}", result.stderr);
}

// js: cli-env.test.js:60
#[tokio::test(flavor = "local")]
async fn base_url_mode_unsets_a_stale_export_of_this_proxy_and_keeps_a_foreign_one() {
    let env = [
        ("HTTPS_PROXY", "http://127.0.0.1:3456"),
        ("https_proxy", "http://127.0.0.1:3456"),
        ("HTTP_PROXY", "http://proxy.corp.example:8080"),
    ];
    let result = run_env(&[], json!({"defaultClientMode": "base-url"}), &env).await;
    assert_eq!(result.status.code(), Some(0), "{}", result.stderr);
    assert!(has_line(&result.stdout, "unset HTTPS_PROXY"), "{}", result.stdout);
    assert!(has_line(&result.stdout, "unset https_proxy"), "{}", result.stdout);
    assert!(!result.stdout.contains("unset HTTP_PROXY"), "{}", result.stdout);
}

// js: cli-env.test.js:71
#[tokio::test(flavor = "local")]
async fn mitm_overrides_a_base_url_default_and_the_hint_names_the_flag() {
    let result = run_env(&["--mitm"], json!({"defaultClientMode": "base-url"}), &[]).await;
    assert_eq!(result.status.code(), Some(0), "{}", result.stderr);
    assert!(has_line(&result.stdout, "export HTTPS_PROXY=http://127.0.0.1:3456"), "{}", result.stdout);
    assert!(result.stderr.contains("teamrouter env --mitm"), "{}", result.stderr);
}

// js: cli-env.test.js:78
#[tokio::test(flavor = "local")]
async fn env_rejects_contradictory_mode_flags_without_writing_to_stdout() {
    let result = run_env(&["--mitm", "--no-mitm"], json!({}), &[]).await;
    assert_eq!(result.status.code(), Some(1));
    assert_eq!(result.stdout, "");
    assert!(result.stderr.contains("either --mitm or --no-mitm"), "{}", result.stderr);
}

#[tokio::test(flavor = "local")]
async fn env_without_a_config_writes_nothing() {
    let dir = TempDir::new();
    let result = invoke(&dir, &["env"], &[]).await;
    assert_eq!(result.status.code(), Some(1));
    assert_eq!(result.stdout, "");
    assert!(result.stderr.starts_with("No config found at "), "{}", result.stderr);
    assert!(!dir.join("config.json").exists());
}

#[tokio::test(flavor = "local")]
async fn env_warns_about_a_pin_to_a_cordoned_or_unknown_account() {
    let accounts = json!({"accounts": [{"name": "work", "type": "apikey", "apiKey": "k", "cordoned": true}]});
    let result = run_env(&["--no-mitm"], accounts.clone(), &[("TC_ACCT", "work")]).await;
    assert!(result.stderr.contains("# warning: account \"work\" is cordoned"), "{}", result.stderr);
    assert!(has_line(&result.stdout, "export ANTHROPIC_BASE_URL=http://localhost:3456/tc-acct/work"));
    assert!(has_line(&result.stdout, "unset TC_ACCT"), "{}", result.stdout);
    let result = run_env(&["--no-mitm"], accounts, &[("TC_ACCT", "nobody")]).await;
    assert!(result.stderr.contains("# warning: no account named \"nobody\""), "{}", result.stderr);
}

// ── run ──────────────────────────────────────────────────────

/// A directory with a `claude` that prints its arguments and environment, then runs `end`.
fn stand_in(dir: &TempDir, end: &str) -> String {
    let script = format!(
        "#!/bin/sh\nfor a in \"$@\"; do echo \"arg=$a\"; done\nfor v in HTTPS_PROXY https_proxy NO_PROXY ANTHROPIC_BASE_URL NODE_EXTRA_CA_CERTS TC_ACCT API_TIMEOUT_MS; do\n  eval \"set=\\${{$v+x}}; value=\\${{$v}}\"\n  [ -n \"$set\" ] && echo \"env $v=$value\"\ndone\n{end}\n"
    );
    let path = dir.write("bin/claude", script);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("make it executable");
    support::runnable(&path);
    format!("{}:/usr/bin:/bin", dir.join("bin").display())
}

/// A port something listens on.
async fn proxy_stand_in() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind a loopback port");
    let port = listener.local_addr().expect("its address").port();
    (listener, port)
}

#[tokio::test(flavor = "local")]
async fn run_passes_the_arguments_and_the_proxy_environment_and_the_exit_code() {
    let (_listener, port) = proxy_stand_in().await;
    let dir = TempDir::new();
    dir.write("config.json", teamrouter::js::stringify(&config_with(port, json!({"holdSeconds": 900}))));
    let path = stand_in(&dir, "exit 7");
    let env = [("PATH", path.as_str()), ("NO_PROXY", "corp.example"), ("ANTHROPIC_API_KEY", "x")];
    let result = invoke(&dir, &["run", "--auto-fallback", "-p", "hi"], &env).await;
    assert_eq!(result.status.code(), Some(7), "{}", result.stderr);
    let lines: Vec<&str> = result.stdout.lines().collect();
    assert_eq!(&lines[..2], ["arg=-p", "arg=hi"], "{}", result.stdout);
    let proxy = format!("env HTTPS_PROXY=http://127.0.0.1:{port}");
    assert!(lines.contains(&proxy.as_str()), "{}", result.stdout);
    assert!(lines.contains(&"env NO_PROXY=localhost,127.0.0.1,::1,corp.example"), "{}", result.stdout);
    assert!(lines.contains(&"env API_TIMEOUT_MS=960000"), "{}", result.stdout);
    assert!(result.stdout.contains("teamclaude-ca.pem"), "{}", result.stdout);
    assert!(!result.stdout.contains("ANTHROPIC_BASE_URL"), "{}", result.stdout);
}

#[tokio::test(flavor = "local")]
async fn run_in_base_url_mode_pins_and_keeps_the_pin_from_the_child() {
    let (_listener, port) = proxy_stand_in().await;
    let dir = TempDir::new();
    dir.write("config.json", teamrouter::js::stringify(&config_with(port, json!({}))));
    let path = stand_in(&dir, "exit 0");
    let env = [("PATH", path.as_str()), ("TC_ACCT", "a b")];
    let result = invoke(&dir, &["run", "--no-mitm", "--", "--mitm"], &env).await;
    assert_eq!(result.status.code(), Some(0), "{}", result.stderr);
    assert!(has_line(&result.stdout, "arg=--mitm"), "what follows -- is claude's: {}", result.stdout);
    let base = format!("env ANTHROPIC_BASE_URL=http://localhost:{port}/tc-acct/a%20b");
    assert!(has_line(&result.stdout, &base), "{}", result.stdout);
    assert!(!result.stdout.contains("env TC_ACCT"), "{}", result.stdout);
    assert!(result.stderr.contains("[TeamRouter] Pinned to account \"a b\" (TC_ACCT)"), "{}", result.stderr);
}

#[tokio::test(flavor = "local")]
async fn run_refuses_a_pin_to_a_cordoned_account_in_any_spelling() {
    let accounts = json!({"accounts": [{"name": "work", "type": "apikey", "apiKey": "k", "cordoned": true}]});
    let dir = TempDir::new();
    dir.write("config.json", teamrouter::js::stringify(&config_with(1, accounts)));
    for pin in ["work", "WORK"] {
        let result = invoke(&dir, &["run"], &[("TC_ACCT", pin)]).await;
        assert_eq!(result.status.code(), Some(1));
        assert!(result.stderr.contains("is cordoned: it takes no new conversations"), "{}", result.stderr);
    }
}

#[tokio::test(flavor = "local")]
async fn run_without_a_proxy_refuses_unless_told_to_launch_directly() {
    let dir = TempDir::new();
    let port = closed_port().await;
    dir.write("config.json", teamrouter::js::stringify(&config_with(port, json!({}))));
    let path = stand_in(&dir, "kill -TERM $$");
    let env = [("PATH", path.as_str())];
    let result = invoke(&dir, &["run"], &env).await;
    assert_eq!(result.status.code(), Some(1));
    assert_eq!(result.stdout, "");
    assert!(result.stderr.contains(&format!("[TeamRouter] Proxy not running on port {port}.")), "{}", result.stderr);

    // A child ended by a signal gives no status: exit 1.
    let result = invoke(&dir, &["run", "--auto-fallback"], &env).await;
    assert_eq!(result.status.code(), Some(1), "{}", result.stderr);
    assert!(result.stderr.contains("launching claude directly (--auto-fallback"), "{}", result.stderr);
    assert!(!result.stdout.contains("HTTPS_PROXY"), "{}", result.stdout);
}

#[tokio::test(flavor = "local")]
async fn run_names_claude_codes_own_login_when_it_fails_at_once() {
    let dir = TempDir::new();
    dir.write("config.json", teamrouter::js::stringify(&config_with(closed_port().await, json!({}))));
    let path = stand_in(&dir, "exit 1");
    let result = invoke(&dir, &["run", "--auto-fallback"], &[("PATH", path.as_str())]).await;
    assert_eq!(result.status.code(), Some(1));
    assert!(result.stderr.contains("[TeamRouter] Claude Code has no login of its own"), "{}", result.stderr);
}

#[tokio::test(flavor = "local")]
async fn run_says_when_claude_is_not_installed() {
    let dir = TempDir::new();
    dir.write("config.json", teamrouter::js::stringify(&config_with(closed_port().await, json!({}))));
    let empty = dir.join("nothing").display().to_string();
    let result = invoke(&dir, &["run", "--auto-fallback"], &[("PATH", empty.as_str())]).await;
    assert_eq!(result.status.code(), Some(1));
    assert!(result.stderr.contains("Claude Code not found in PATH. Install it first."), "{}", result.stderr);
}

#[tokio::test(flavor = "local")]
async fn run_says_nothing_about_the_login_when_the_client_brings_a_credential() {
    let dir = TempDir::new();
    dir.write("config.json", teamrouter::js::stringify(&config_with(closed_port().await, json!({}))));
    let path = stand_in(&dir, "exit 1");
    for name in ["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"] {
        let env = [("PATH", path.as_str()), (name, "given")];
        let result = invoke(&dir, &["run", "--auto-fallback"], &env).await;
        assert_eq!(result.status.code(), Some(1), "{name}");
        assert!(!result.stderr.contains("Claude Code has no login of its own"), "{name}: {}", result.stderr);
    }
}
