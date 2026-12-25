use std::process::Command;

use serde_json::{Value, json};

use super::*;
use crate::clock;

fn lines(options: ClaudeEnv<'_>) -> Vec<String> {
    build_claude_env_lines(options).unwrap()
}

fn port() -> &'static Value {
    static PORT: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| json!(3456));
    &PORT
}

fn mitm() -> ClaudeEnv<'static> {
    ClaudeEnv { port: Some(port()), ca_path: Some("/x"), ..ClaudeEnv::default() }
}

fn base_url(port: &Value) -> ClaudeEnv<'_> {
    ClaudeEnv { port: Some(port), use_mitm: false, ..ClaudeEnv::default() }
}

fn has(lines: &[String], line: &str) -> bool {
    lines.iter().any(|l| l == line)
}

/// Evaluate the lines in a shell and print one variable.
fn evaluated(lines: &[String], variable: &str) -> String {
    let script = format!("{}\nprintf %s \"${variable}\"", lines.join("\n"));
    let out = Command::new("/bin/sh").args(["-c", &script]).env_clear().output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

// js: claude-env.test.js:6
#[test]
fn mitm_mode_emits_proxy_vars_and_the_ca_and_clears_the_base_url() {
    let got = lines(ClaudeEnv { ca_path: Some("/home/u/.config/teamclaude-ca.pem"), ..mitm() });
    assert_eq!(
        got,
        [
            "export HTTPS_PROXY=http://127.0.0.1:3456",
            "export HTTP_PROXY=http://127.0.0.1:3456",
            "export https_proxy=http://127.0.0.1:3456",
            "export http_proxy=http://127.0.0.1:3456",
            "export NO_PROXY='localhost,127.0.0.1,::1'",
            "export no_proxy='localhost,127.0.0.1,::1'",
            "export NODE_EXTRA_CA_CERTS='/home/u/.config/teamclaude-ca.pem'",
            "unset ANTHROPIC_BASE_URL",
        ]
    );
}

// js: claude-env.test.js:22
#[test]
fn the_ca_path_survives_eval() {
    for ca in ["/home/first last/.config/teamclaude-ca.pem", "/home/o'brien/.config/tc-ca.pem", "/h/a b'c\"d$e/ca.pem"]
    {
        let got = lines(ClaudeEnv { ca_path: Some(ca), ..mitm() });
        assert_eq!(evaluated(&got, "NODE_EXTRA_CA_CERTS"), ca);
    }
}

// js: claude-env.test.js:33
#[test]
fn a_port_that_is_not_an_integer_in_range_is_refused() {
    let bad = [
        Some(json!("3456; touch /tmp/x")),
        Some(json!("abc")),
        Some(json!("")),
        Some(json!(null)),
        None,
        Some(json!(0)),
        Some(json!(65536)),
        Some(json!(-1)),
        Some(json!(3456.5)),
        Some(json!("0x1000")),
        Some(json!(" 3456 ; x")),
    ];
    for port in &bad {
        for use_mitm in [true, false] {
            let err = build_claude_env_lines(ClaudeEnv { port: port.as_ref(), use_mitm, ..mitm() }).unwrap_err();
            assert!(err.message.starts_with("proxy.port must be an integer between 1 and 65535"), "{port:?}");
        }
    }
}

// js: claude-env.test.js:40
#[test]
fn a_numeric_string_port_is_accepted() {
    assert_eq!(lines(base_url(&json!("8080"))), ["export ANTHROPIC_BASE_URL=http://localhost:8080"]);
    assert_eq!(lines(base_url(&json!(65535))), ["export ANTHROPIC_BASE_URL=http://localhost:65535"]);
}

// js: claude-env.test.js:45
#[test]
fn mitm_mode_without_a_ca_path_omits_the_variable() {
    let got = lines(ClaudeEnv { ca_path: None, ..mitm() });
    assert!(!got.iter().any(|l| l.starts_with("export NODE_EXTRA_CA_CERTS")));
    assert!(has(&got, "export HTTPS_PROXY=http://127.0.0.1:3456"));
}

// js: claude-env.test.js:51
#[test]
fn base_url_mode_emits_only_the_base_url() {
    assert_eq!(lines(base_url(&json!(8080))), ["export ANTHROPIC_BASE_URL=http://localhost:8080"]);
}

// js: claude-env.test.js:56
#[test]
fn no_api_key_is_ever_emitted() {
    for line in lines(mitm()).iter().chain(&lines(base_url(port()))) {
        assert!(!line.contains("ANTHROPIC_API_KEY"), "{line}");
    }
}

// js: claude-env.test.js:62
#[test]
fn hold_seconds_adds_the_client_timeout_in_both_modes() {
    assert!(has(&lines(ClaudeEnv { hold_seconds: 3600.0, ..mitm() }), "export API_TIMEOUT_MS=3660000"));
    let base = lines(ClaudeEnv { hold_seconds: 120.0, ..base_url(port()) });
    assert!(has(&base, "export API_TIMEOUT_MS=180000"));
}

// js: claude-env.test.js:69
#[test]
fn no_hold_adds_no_timeout() {
    assert!(!lines(base_url(port())).iter().any(|l| l.starts_with("export API_TIMEOUT_MS")));
}

// js: claude-env.test.js:76
#[test]
fn a_pin_rides_in_the_proxy_userinfo_under_mitm() {
    let got = lines(ClaudeEnv { ca_path: None, account: Some("work (Acme)"), proxy_api_key: "secret", ..mitm() });
    let url = "http://work%20%28Acme%29:secret@127.0.0.1:3456";
    assert!(has(&got, &format!("export HTTPS_PROXY={url}")), "{got:?}");
    assert!(has(&got, &format!("export http_proxy={url}")));
    assert!(has(&got, "unset TC_ACCT"));
}

// js: claude-env.test.js:84
#[test]
fn a_pin_becomes_a_tc_acct_prefix_in_base_url_mode() {
    let got = lines(ClaudeEnv { account: Some("work (Acme)"), ..base_url(&json!(8080)) });
    assert_eq!(got, ["export ANTHROPIC_BASE_URL=http://localhost:8080/tc-acct/work%20%28Acme%29", "unset TC_ACCT"]);
}

// js: claude-env.test.js:95
#[test]
fn an_email_style_name_is_encoded_in_the_proxy_url() {
    let got = lines(ClaudeEnv { ca_path: None, account: Some("me@example.com"), ..mitm() });
    assert!(has(&got, "export HTTPS_PROXY=http://me%40example.com:@127.0.0.1:3456"), "{got:?}");
}

// js: claude-env.test.js:100
#[test]
fn no_pin_leaves_the_environment_as_before() {
    assert_eq!(lines(base_url(&json!(8080))), ["export ANTHROPIC_BASE_URL=http://localhost:8080"]);
    let got = lines(mitm());
    assert!(has(&got, "export HTTPS_PROXY=http://127.0.0.1:3456"));
    assert!(!got.iter().any(|l| l.contains("TC_ACCT")));
}

// js: claude-env.test.js:112
#[test]
fn a_pinned_line_is_shell_safe() {
    for name in ["work (Acme)", "o'brien", "a!b", "x*y"] {
        for use_mitm in [true, false] {
            for line in lines(ClaudeEnv { use_mitm, account: Some(name), ..mitm() }) {
                let quoted = ["export NODE_EXTRA_CA_CERTS=", "export NO_PROXY=", "export no_proxy="];
                if !quoted.iter().any(|q| line.starts_with(q)) {
                    assert!(!line.contains(['(', ')', '\'', '!', '*']), "{line} (from {name})");
                }
            }
        }
    }
}

// js: claude-env.test.js:131
#[test]
fn an_inherited_no_proxy_is_kept_with_ours_in_front() {
    let got = lines(ClaudeEnv { inherited_no_proxy: Some(".test,dev.internal:8080"), ..mitm() });
    let value = "'localhost,127.0.0.1,::1,.test,dev.internal:8080'";
    assert!(has(&got, &format!("export NO_PROXY={value}")), "{got:?}");
    assert!(has(&got, &format!("export no_proxy={value}")), "{got:?}");
}

// js: claude-env.test.js:137
#[test]
fn merge_no_proxy_emits_the_loopback_trio_trims_and_dedupes() {
    assert_eq!(merge_no_proxy(&[None]), "localhost,127.0.0.1,::1");
    assert_eq!(merge_no_proxy(&[Some("")]), "localhost,127.0.0.1,::1");
    assert_eq!(merge_no_proxy(&[Some("  .test ,, 127.0.0.1 ")]), "localhost,127.0.0.1,::1,.test");
    assert_eq!(merge_no_proxy(&[Some("LOCALHOST,Dev.Test,dev.test")]), "localhost,127.0.0.1,::1,Dev.Test");
    assert_eq!(merge_no_proxy(&[Some(".test"), Some(".test,.example")]), "localhost,127.0.0.1,::1,.test,.example");
}

// js: claude-env.test.js:148
#[test]
fn merge_no_proxy_drops_the_star() {
    assert_eq!(merge_no_proxy(&[Some("*")]), "localhost,127.0.0.1,::1");
    assert_eq!(merge_no_proxy(&[Some(" * , .test")]), "localhost,127.0.0.1,::1,.test");
    assert!(bypasses_all_hosts(Some(".test, *")));
    assert!(!bypasses_all_hosts(Some(".test,*.example")));
    assert!(!bypasses_all_hosts(None));
}

// js: claude-env.test.js:158
#[test]
fn an_inherited_no_proxy_survives_eval() {
    for inherited in [".test,a b", ".test,o'brien", ".test,$(exit 7)", ".test;exit 7"] {
        let got = lines(ClaudeEnv { inherited_no_proxy: Some(inherited), ..mitm() });
        assert_eq!(evaluated(&got, "NO_PROXY"), merge_no_proxy(&[Some(inherited)]), "{inherited}");
    }
}

// js: claude-env.test.js:167
#[test]
fn base_url_mode_emits_no_no_proxy() {
    let got = lines(ClaudeEnv { inherited_no_proxy: Some(".test"), ..base_url(port()) });
    assert_eq!(got, ["export ANTHROPIC_BASE_URL=http://localhost:3456"]);
}

// js: claude-env.test.js:177
#[test]
fn flags_win_then_the_config_default_then_mitm() {
    let mode = |config: Value, flags: &[&str]| resolve_client_mode(&config, flags).unwrap();
    assert_eq!(mode(json!({}), &[]), ClientMode::Mitm);
    assert_eq!(mode(Value::Null, &[]), ClientMode::Mitm);
    assert_eq!(mode(json!({"defaultClientMode": "base-url"}), &[]), ClientMode::BaseUrl);
    assert_eq!(mode(json!({"defaultClientMode": "base-url"}), &["--mitm"]), ClientMode::Mitm);
    assert_eq!(mode(json!({"defaultClientMode": "mitm"}), &["--no-mitm"]), ClientMode::BaseUrl);
    assert_eq!(mode(json!({"defaultClientMode": "nonsense"}), &[]), ClientMode::Mitm);
    let err = resolve_client_mode(&json!({}), &["--mitm", "--no-mitm"]).unwrap_err();
    assert!(err.message.contains("either --mitm or --no-mitm"));
}

// js: claude-env.test.js:187
#[test]
fn only_proxy_variables_naming_this_proxy_are_unset() {
    let env = |name: &str| {
        let value = match name {
            "HTTPS_PROXY" => "http://127.0.0.1:3456",
            "https_proxy" => "http://localhost:3456",
            "HTTP_PROXY" => "http://proxy.corp.example:8080",
            "ALL_PROXY" => "http://127.0.0.1:9999",
            _ => return None,
        };
        Some(value.to_string())
    };
    let mut got = clear_self_proxy_env_lines(Some(&json!(3456)), env).unwrap();
    got.sort();
    assert_eq!(got, ["unset HTTPS_PROXY", "unset https_proxy"]);
    assert!(clear_self_proxy_env_lines(Some(&json!(3456)), |_| None).unwrap().is_empty());
    let err = clear_self_proxy_env_lines(Some(&json!("3456; rm -rf /")), env).unwrap_err();
    assert!(err.message.contains("proxy.port"));
}

// js: claude-env.test.js:204
#[tokio::test(flavor = "local")]
async fn the_local_login_hint_fires_for_a_missing_or_stale_login() {
    let expired = |at: &Value| at.as_f64().is_some_and(|at| at < clock::now_ms());
    let hint = |creds: Result<Value>| local_login_hint(move |_| async move { creds }, expired);
    let missing = hint(Err(Error::new("ENOENT"))).await.unwrap();
    assert!(missing.contains("no login of its own") && missing.contains("claude auth login"));
    assert!(hint(Ok(json!({}))).await.unwrap().contains("no login of its own"));
    let stale = json!({"accessToken": "a", "refreshToken": "r", "expiresAt": clock::now_ms() - 1.0});
    let stale = hint(Ok(stale)).await.unwrap();
    assert!(stale.contains("Claude Code's own login") && stale.contains("claude auth login"));
    let live = json!({"accessToken": "a", "refreshToken": "r", "expiresAt": clock::now_ms() + 3_600_000.0});
    assert_eq!(hint(Ok(live)).await, None);
    assert_eq!(hint(Ok(json!({"accessToken": "a", "refreshToken": "r"}))).await, None);
}
