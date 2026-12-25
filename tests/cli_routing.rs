//! `teamclaude routing`, and `api` through an account's own routing (`cli-routing.test.js`). The port in the config
//! has nothing listening, so the reload notification is a no-op.
#![allow(clippy::unwrap_used, reason = "a failure here is a failed test")]

mod cli_common;
mod support;

use cli_common::{Socks5, api_key, code, config_dir, read_config, run};
use serde_json::{Value, json};
use support::{FakeUpstream, Reply, TempDir, closed_port};

fn dir_with(accounts: Value, upstream: &str) -> TempDir {
    config_dir(&json!({
        "proxy": {"port": 3, "apiKey": "tc-test"},
        "upstream": upstream,
        "upstreamProxy": false,
        "accounts": accounts,
    }))
}

fn dir(accounts: Value) -> TempDir {
    dir_with(accounts, "https://api.anthropic.com")
}

fn one() -> Value {
    json!([api_key("a@example.com", "k1")])
}

fn first_account(dir: &TempDir) -> Value {
    read_config(dir)["accounts"][0].clone()
}

async fn origin() -> FakeUpstream {
    FakeUpstream::start(|_| Reply::json(200, &json!({"ok": true}))).await
}

// js: cli-routing.test.js:61
#[tokio::test(flavor = "local")]
async fn routing_with_no_account_prints_usage() {
    let finished = run(&dir(one()), &["routing"]).await;
    assert_eq!(code(&finished), 1);
    assert!(finished.stderr.contains("Usage: teamclaude routing"), "{}", finished.stderr);
}

// js: cli-routing.test.js:68
#[tokio::test(flavor = "local")]
async fn routing_shows_the_fleet_path_of_an_account_without_one() {
    let finished = run(&dir(one()), &["routing", "a@example.com"]).await;
    assert_eq!(code(&finished), 0, "{}", finished.stderr);
    let wanted = "a@example.com: no routing — the account uses the fleet egress";
    assert!(finished.stdout.contains(wanted), "{}", finished.stdout);
}

// js: cli-routing.test.js:75
#[tokio::test(flavor = "local")]
async fn routing_stores_the_canonical_url_and_shows_it_masked() {
    let dir = dir(one());
    let url = "socks5h://alice:s3cret@proxy.example.com:1080";
    let set = run(&dir, &["routing", "a@example.com", url, "--no-check"]).await;
    assert_eq!(code(&set), 0, "{}", set.stderr);
    let masked = "socks5h://alice:***@proxy.example.com:1080";
    assert!(set.stdout.contains(&format!("Routing \"a@example.com\" via {masked}")), "{}", set.stdout);
    assert!(!set.stdout.contains("s3cret"), "the password never reaches the screen");
    assert_eq!(first_account(&dir)["routing"], url, "stored canonical, credentials intact");

    let show = run(&dir, &["routing", "a@example.com"]).await;
    assert_eq!(code(&show), 0, "{}", show.stderr);
    assert!(show.stdout.contains(&format!("a@example.com: {masked}")), "{}", show.stdout);
    assert!(!show.stdout.contains("s3cret"));
}

// js: cli-routing.test.js:92
#[tokio::test(flavor = "local")]
async fn routing_none_clears_the_field() {
    let mut account = api_key("a@example.com", "k1");
    account["routing"] = json!("socks5://proxy.example.com:1080");
    let dir = dir(json!([account]));
    let finished = run(&dir, &["routing", "a@example.com", "none"]).await;
    assert_eq!(code(&finished), 0, "{}", finished.stderr);
    assert!(finished.stdout.contains("Cleared routing for \"a@example.com\""), "{}", finished.stdout);
    assert!(first_account(&dir).get("routing").is_none(), "the key is gone, not null");
}

// js: cli-routing.test.js:103
#[tokio::test(flavor = "local")]
async fn a_bad_url_fails_and_changes_nothing() {
    let dir = dir(one());
    let finished = run(&dir, &["routing", "a@example.com", "https://proxy.example.com:3128"]).await;
    assert_eq!(code(&finished), 1);
    assert!(finished.stderr.contains("unsupported routing protocol \"https\""), "{}", finished.stderr);
    assert!(first_account(&dir).get("routing").is_none());
}

// js: cli-routing.test.js:112
#[tokio::test(flavor = "local")]
async fn a_bare_host_and_port_is_http() {
    let dir = dir(one());
    let finished = run(&dir, &["routing", "a@example.com", "proxy.example.com:3128", "--no-check"]).await;
    assert_eq!(code(&finished), 0, "{}", finished.stderr);
    assert_eq!(first_account(&dir)["routing"], "http://proxy.example.com:3128");
}

// js: cli-routing.test.js:120
#[tokio::test(flavor = "local")]
async fn routing_for_an_unknown_account_fails() {
    let finished = run(&dir(one()), &["routing", "nobody@example.com", "proxy.example.com:3128"]).await;
    assert_eq!(code(&finished), 1);
    assert!(finished.stderr.contains("Account \"nobody@example.com\" not found"), "{}", finished.stderr);
}

// js: cli-routing.test.js:215
#[tokio::test(flavor = "local")]
async fn api_leaves_by_the_account_routing_and_only_by_it() {
    let answer = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 11\r\n\r\n{\"ok\":true}";
    let origin = FakeUpstream::start(move |_| Reply::raw(answer)).await;
    let socks = Socks5::start(false).await;
    let mut routed = api_key("routed", "sk-routed");
    routed["routing"] = json!(format!("socks5://alice:s3cret@127.0.0.1:{}", socks.port));
    let dir = dir(json!([routed, api_key("direct", "sk-direct")]));
    let url = format!("{}/v1/models", origin.url());
    let target = url.trim_start_matches("http://").trim_end_matches("/v1/models").to_string();

    let routed = run(&dir, &["api", &url, "--account", "routed"]).await;
    assert_eq!(code(&routed), 0, "{}", routed.stderr);
    assert_eq!(teamclaude::js::parse(&routed.stdout).unwrap(), json!({"ok": true}));
    assert_eq!(socks.connects(), [target.as_str()], "the call left through the account's proxy");
    let via = format!("(via socks5://alice:***@127.0.0.1:{})", socks.port);
    assert!(routed.stderr.lines().any(|l| l == via), "{}", routed.stderr);
    assert!(routed.stderr.lines().any(|l| l == "200 OK"), "{}", routed.stderr);

    let direct = run(&dir, &["api", &url, "--account", "direct"]).await;
    assert_eq!(code(&direct), 0, "{}", direct.stderr);
    assert_eq!(socks.connects().len(), 1, "an account without routing does not touch the proxy");
    assert!(!direct.stderr.contains("via socks5"));
    let seen: Vec<Option<String>> =
        origin.requests().iter().map(|r| r.header("x-api-key").map(str::to_string)).collect();
    assert_eq!(seen, [Some("sk-routed".to_string()), Some("sk-direct".to_string())]);
}

// js: cli-routing.test.js:250
#[tokio::test(flavor = "local")]
async fn a_new_routing_is_tested_first_and_saved_when_it_answers() {
    let origin = origin().await;
    let socks = Socks5::start(false).await;
    let dir = dir_with(one(), &origin.url());
    let routing = format!("socks5://127.0.0.1:{}", socks.port);
    let finished = run(&dir, &["routing", "a@example.com", &routing]).await;
    assert_eq!(code(&finished), 0, "{}", finished.stderr);
    let target = origin.url().trim_start_matches("http://").to_string();
    let wanted = format!("Routing proxy OK: reached {target} through {routing} in ");
    let ok = finished.stdout.lines().find(|l| l.starts_with(&wanted)).expect("the test's answer");
    assert!(ok.ends_with("ms"), "{ok}");
    assert_eq!(socks.connects(), [target.as_str()], "the test dialled the account's own upstream through the proxy");
    assert_eq!(first_account(&dir)["routing"], routing.as_str());
}

// js: cli-routing.test.js:268
#[tokio::test(flavor = "local")]
async fn a_proxy_that_does_not_answer_is_refused() {
    let dead = closed_port().await;
    let mut account = api_key("a@example.com", "k1");
    account["routing"] = json!("socks5://working.example.com:1080");
    let dir = dir(json!([account]));
    let routing = format!("socks5://alice:s3cret@127.0.0.1:{dead}");
    let finished = run(&dir, &["routing", "a@example.com", &routing]).await;
    assert_eq!(code(&finished), 1);
    let errors = &finished.stderr;
    let wanted = format!("Routing proxy check failed: account routing proxy socks5://alice:***@127.0.0.1:{dead}: ");
    assert!(errors.lines().any(|l| l.starts_with(&wanted) && l.contains("ECONNREFUSED")), "{errors}");
    assert!(errors.lines().any(|l| l.starts_with("Nothing was changed.") && l.contains("--no-check")), "{errors}");
    assert!(!format!("{errors}{}", finished.stdout).contains("s3cret"));
    assert_eq!(first_account(&dir)["routing"], "socks5://working.example.com:1080", "the old routing is kept");

    // The operator who knows the proxy is not up yet can say so.
    let forced = run(&dir, &["routing", "a@example.com", &routing, "--no-check"]).await;
    assert_eq!(code(&forced), 0, "{}", forced.stderr);
    assert_eq!(first_account(&dir)["routing"], routing.as_str());
}

// js: cli-routing.test.js:286
#[tokio::test(flavor = "local")]
async fn check_tests_the_stored_routing_on_request_only() {
    let origin = origin().await;
    let socks = Socks5::start(false).await;
    let dead = closed_port().await;
    let routed = |name: &str, key: &str, port: u16| {
        let mut account = api_key(name, key);
        account["routing"] = json!(format!("socks5://127.0.0.1:{port}"));
        account
    };
    let accounts = json!([routed("up@example.com", "k1", socks.port), routed("down@example.com", "k2", dead)]);
    let dir = dir_with(accounts, &origin.url());

    let shown = run(&dir, &["routing", "up@example.com"]).await;
    assert_eq!(code(&shown), 0, "{}", shown.stderr);
    assert!(socks.connects().is_empty(), "showing a setting does not touch the network");

    let up = run(&dir, &["routing", "up@example.com", "--check"]).await;
    assert_eq!(code(&up), 0, "{}", up.stderr);
    assert!(up.stdout.contains("Routing proxy OK: reached 127.0.0.1:"), "{}", up.stdout);
    assert_eq!(socks.connects().len(), 1);

    let down = run(&dir, &["routing", "down@example.com", "--check"]).await;
    assert_eq!(code(&down), 1);
    let errors = &down.stderr;
    assert!(errors.contains("Routing proxy check failed: ") && errors.contains("ECONNREFUSED"), "{errors}");
}

#[tokio::test(flavor = "local")]
async fn org_picks_which_of_two_accounts_of_one_address_gets_the_routing() {
    let account = |org: &str| {
        let mut account = api_key(&format!("a@example.com ({org})"), org);
        account["orgName"] = json!(org);
        account
    };
    let dir = dir(json!([account("First"), account("Second")]));
    let args = ["routing", "a@example.com", "proxy.example.com:3128", "--no-check", "--org", "Second"];
    let set = run(&dir, &args).await;
    assert_eq!(code(&set), 0, "{}", set.stderr);
    let accounts = &read_config(&dir)["accounts"];
    assert!(accounts[0].get("routing").is_none(), "{accounts}");
    assert_eq!(accounts[1]["routing"], "http://proxy.example.com:3128");
}
