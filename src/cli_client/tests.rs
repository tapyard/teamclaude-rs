//! The sample runs `teamrouter client …` as a process; here `client_command` runs in this one, with a reload that
//! does nothing. The cases that are about the reload itself need the command line and are not here.

use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt;
use std::rc::Rc;

use regex_lite::Regex;
use serde_json::{Value, json};

use super::*;
use crate::console::{Console, LineFn};
use crate::support::{FakeUpstream, Reply, TempHome};

/// A finished command: what the process would have printed and exited with.
struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

async fn run_with(argv: &[&str], notify: &NotifyFn) -> Run {
    let collect = || {
        let text = Rc::new(RefCell::new(String::new()));
        let sink = text.clone();
        let add: LineFn = Rc::new(move |line| {
            sink.borrow_mut().push_str(line);
            sink.borrow_mut().push('\n');
        });
        (text, add)
    };
    let (stdout, log) = collect();
    let (stderr, error) = collect();
    let previous = crate::console::replace(Console { log, error: error.clone(), warn: error });
    let argv: Vec<String> = argv.iter().map(|a| (*a).to_string()).collect();
    let result = client_command(&argv, notify).await;
    crate::console::replace(previous);
    let code = match result {
        Ok(()) => 0,
        Err(err) => err.exit_code.expect("a command ends with an exit code"),
    };
    Run { code, stdout: stdout.take(), stderr: stderr.take() }
}

async fn run(argv: &[&str]) -> Run {
    let quiet: NotifyFn = Rc::new(|_, _| Box::pin(async { Ok(()) }));
    run_with(argv, &quiet).await
}

fn config(proxy: Value) -> TempHome {
    let home = TempHome::new();
    home.write_config(&json!({
        "proxy": proxy, "upstream": "https://api.anthropic.com", "upstreamProxy": false, "accounts": [],
    }));
    home
}

fn write_config(client_keys: Value) -> TempHome {
    config(json!({"port": 3, "apiKey": "shared-secret", "clientKeys": client_keys}))
}

fn raw(home: &TempHome) -> String {
    home.dir.read("config.json")
}

fn keys(home: &TempHome) -> Value {
    home.read_config()["proxy"]["clientKeys"].clone()
}

#[track_caller]
fn matches(text: &str, pattern: &str) {
    assert!(Regex::new(pattern).unwrap().is_match(text), "no /{pattern}/ in:\n{text}");
}

fn printed_key(stdout: &str) -> String {
    let pattern = Regex::new(r"Key \(shown once\): (tc-[A-Za-z0-9_-]{43})\b").unwrap();
    pattern.captures(stdout).map(|c| c[1].to_string()).unwrap_or_else(|| panic!("no key in:\n{stdout}"))
}

// js: cli-client.test.js:81
#[tokio::test(flavor = "local")]
async fn add_writes_the_exact_entry_and_prints_the_key_once() {
    let home = write_config(json!([]));
    let res = run(&["add", "mbp"]).await;
    assert_eq!(res.code, 0, "{}", res.stderr);
    let printed = printed_key(&res.stdout);
    let entries = keys(&home);
    assert_eq!(entries.as_array().unwrap().len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.as_object().unwrap().keys().collect::<Vec<_>>(), ["name", "key", "scope", "createdAt"]);
    assert_eq!(entry["name"], "mbp");
    assert_eq!(entry["key"], printed.as_str());
    assert_eq!(entry["scope"], "inference");
    let created = entry["createdAt"].as_str().unwrap();
    assert_eq!(date::iso_string(date::parse(created)), created);
    assert_eq!(home.read_config()["proxy"]["apiKey"], "shared-secret");
    assert!(!format!("{}{}", res.stdout, res.stderr).contains("Key: "));
    let mode = std::fs::metadata(home.dir.join("config.json")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

// js: cli-client.test.js:102
#[tokio::test(flavor = "local")]
async fn add_stores_scope_limit_and_note() {
    let home = write_config(json!([]));
    let res = run(&["add", " ops ", "--scope", "full", "--weekly-usd", "25.50", "--note", "build box"]).await;
    assert_eq!(res.code, 0, "{}", res.stderr);
    let entry = keys(&home)[0].clone();
    assert_eq!(entry["name"], "ops");
    assert_eq!(entry["scope"], "full");
    assert_eq!(entry["weeklyUsd"].as_f64(), Some(25.5));
    assert_eq!(entry["note"], "build box");
}

// js: cli-client.test.js:115
#[tokio::test(flavor = "local")]
async fn add_refuses_a_duplicate_name_without_rewriting() {
    let home = write_config(json!([{"name": "mbp", "key": "existing-client-secret"}]));
    let before = raw(&home);
    let res = run(&["add", " mbp "]).await;
    assert_eq!(res.code, 2);
    matches(&res.stderr, "(?i)already exists");
    assert!(!format!("{}{}", res.stdout, res.stderr).contains("existing-client-secret"));
    assert_eq!(raw(&home), before);
}

// js: cli-client.test.js:126
#[tokio::test(flavor = "local")]
async fn add_refuses_invalid_input_with_exit_2() {
    let home = write_config(json!([]));
    let before = raw(&home);
    let long = "x".repeat(121);
    let cases: [(&[&str], &str); 12] = [
        (&["add", "   "], "(?i)valid client name"),
        (&["add", "bad\nname"], "(?i)valid client name"),
        (&["add", "a", "--scope", "bogus"], "--scope takes full or inference"),
        (&["add", "a", "--weekly-usd", "0"], "--weekly-usd"),
        (&["add", "a", "--weekly-usd", "0.001"], "--weekly-usd"),
        (&["add", "a", "--weekly-usd", "9000000000.01"], "--weekly-usd"),
        (&["add", "a", "--weekly-usd", "abc"], "--weekly-usd"),
        (&["add", "a", "--weekly-usd", "1e3"], "--weekly-usd"),
        (&["add", "a", "--note", &long], "--note"),
        (&["add", "a", "--note", "bell\u{7}"], "--note"),
        (&["add", "a", "--bogus"], "Unknown option --bogus"),
        (&["add", "a", "extra"], "Usage: teamrouter client"),
    ];
    for (argv, pattern) in cases {
        let res = run(argv).await;
        assert_eq!(res.code, 2, "{argv:?}: {}", res.stderr);
        matches(&res.stderr, pattern);
    }
    assert_eq!(raw(&home), before);
}

// js: cli-client.test.js:151
#[tokio::test(flavor = "local")]
async fn list_prints_the_columns_and_masks_keys() {
    let secret = "tc-0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdef";
    let _home = write_config(json!([
        {"name": "shared_api_key", "key": "shared-secret"},
        {"name": "mbp", "key": secret, "scope": "full", "weeklyUsd": 5, "createdAt": "2026-01-02T03:04:05.000Z"},
    ]));
    let listed = run(&["list"]).await;
    assert_eq!(listed.code, 0, "{}", listed.stderr);
    matches(&listed.stdout, r"NAME\s+KEY\s+SCOPE\s+WEEKLY_USD\s+SPENT_THIS_WEEK\s+LAST_USED\s+CREATED");
    matches(&listed.stdout, "shared_api_key");
    assert_eq!(listed.stdout.matches("(shared apiKey)").count(), 1);
    matches(&listed.stdout, "full");
    matches(&listed.stdout, "mbp");
    matches(&listed.stdout, "tc-01…cdef");
    assert!(!listed.stdout.contains(secret));
    matches(&listed.stdout, r"\$5\.00");
    matches(&listed.stdout, r"2026-01-02T03:04:05\.000Z");
    matches(&listed.stdout, r"Spend resets at server restart unless proxy\.usageHistory is on\.");
}

// js: cli-client.test.js:173
#[tokio::test(flavor = "local")]
async fn show_keys_is_gone_and_says_how_to_rotate() {
    let _home = write_config(json!([{"name": "mbp", "key": "tc-long-enough-secret"}]));
    let res = run(&["list", "--show-keys"]).await;
    assert_eq!(res.code, 2);
    matches(&res.stderr, "Keys are shown once; use: teamrouter client rotate <name>");
    assert!(!format!("{}{}", res.stdout, res.stderr).contains("tc-long-enough-secret"));
}

// js: cli-client.test.js:182
#[tokio::test(flavor = "local")]
async fn a_control_character_name_is_shown_safely_and_removable() {
    let name = "legacy\nname";
    let home = write_config(json!([{"name": name, "key": "legacy-secret"}]));
    let listed = run(&["list"]).await;
    assert_eq!(listed.code, 0, "{}", listed.stderr);
    matches(&listed.stdout, "legacy name");
    assert!(!listed.stdout.contains(name));
    let removed = run(&["remove", name]).await;
    assert_eq!(removed.code, 0, "{}", removed.stderr);
    assert_eq!(keys(&home), json!([]));
    assert!(!format!("{}{}", removed.stdout, removed.stderr).contains(name));
}

async fn status_server(body: Value) -> FakeUpstream {
    FakeUpstream::start(move |_| Reply::json(200, &body)).await
}

fn use_port(home: &TempHome, server: &FakeUpstream) {
    let mut config = home.read_config();
    let port: u16 = server.url().rsplit(':').next().unwrap().trim_end_matches('/').parse().unwrap();
    config["proxy"]["port"] = json!(port);
    home.write_config(&config);
}

// js: cli-client.test.js:197
#[tokio::test(flavor = "local")]
async fn list_json_reports_spend_and_last_use() {
    let home = write_config(json!([
        {"name": "agent", "key": "tc-agent-key-long-enough", "scope": "inference", "weeklyUsd": 5, "note": "nightly"},
        {"name": "plain", "key": "tc-plain-key-long-enough"},
    ]));
    let server = status_server(json!({
        "clientLimits": [{"name": "agent", "weeklyUsd": 5, "spentUsd": 1.23, "remainingUsd": 3.77,
            "resetsAt": "2026-12-14T00:00:00.000Z"}],
        "clients": {"agent": {"lastUsed": "2026-12-12T09:00:00.000Z"}},
    }))
    .await;
    use_port(&home, &server);
    let res = run(&["list", "--json"]).await;
    assert_eq!(res.code, 0, "{}", res.stderr);
    let rows = js::parse(&res.stdout).unwrap();
    let expected = json!([
        {"name": "agent", "keyMasked": "tc-ag…ough", "scope": "inference", "weeklyUsd": 5, "spentUsd": 1.23,
            "lastUsed": "2026-12-12T09:00:00.000Z", "createdAt": null, "note": "nightly", "sharedApiKey": false,
            "limitRefused": false},
        {"name": "plain", "keyMasked": "tc-pl…ough", "scope": "full", "weeklyUsd": null, "spentUsd": null,
            "lastUsed": null, "createdAt": null, "note": null, "sharedApiKey": false, "limitRefused": false},
    ]);
    assert!(js::value::deep_equal(&rows, &expected), "{rows}");
}

// js: cli-client.test.js:240
#[tokio::test(flavor = "local")]
async fn list_without_a_server_shows_unknowns() {
    let _home = write_config(json!([
        {"name": "agent", "key": "tc-agent-key-long-enough", "scope": "inference", "weeklyUsd": 5},
        {"name": "plain", "key": "tc-plain-key-long-enough"},
    ]));
    let table = run(&["list"]).await;
    assert_eq!(table.code, 0, "{}", table.stderr);
    matches(&table.stdout, r"agent\s+tc-ag…ough\s+inference\s+\$5\.00\s+\?\s+\?");
    matches(&table.stdout, r"plain\s+tc-pl…ough\s+full\s+—\s+—\s+\?");
    let res = run(&["list", "--json"]).await;
    assert_eq!(res.code, 0, "{}", res.stderr);
    let rows = js::parse(&res.stdout).unwrap();
    assert_eq!(
        (&rows[0]["spentUsd"], &rows[0]["lastUsed"], &rows[1]["spentUsd"]),
        (&Value::Null, &Value::Null, &Value::Null)
    );
}

// js: cli-client.test.js:281
#[tokio::test(flavor = "local")]
async fn list_shows_a_refused_limit_and_a_shared_key() {
    let home = write_config(json!([
        {"name": "shared_api_key", "key": "shared-secret", "weeklyUsd": 0.001},
        {"name": "bad", "key": "tc-bad-key-long-enough", "weeklyUsd": 0.001},
    ]));
    let server = status_server(json!({
        "clientLimits": [{"name": "shared_api_key", "invalid": true}, {"name": "bad", "invalid": true}],
        "clients": {},
    }))
    .await;
    use_port(&home, &server);
    let table = run(&["list"]).await;
    assert_eq!(table.code, 0, "{}", table.stderr);
    assert_eq!(table.stdout.matches("refused").count(), 2);
    assert_eq!(table.stdout.matches("(shared apiKey)").count(), 1);
    let res = run(&["list", "--json"]).await;
    assert_eq!(res.code, 0, "{}", res.stderr);
    let rows = js::parse(&res.stdout).unwrap();
    let summary: Vec<Value> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| json!([r["name"], r["weeklyUsd"], r["spentUsd"], r["limitRefused"], r["sharedApiKey"]]))
        .collect();
    assert_eq!(json!(summary), json!([["shared_api_key", null, null, true, true], ["bad", null, null, true, false]]));
}

// js: cli-client.test.js:358
#[tokio::test(flavor = "local")]
async fn rotate_and_set_need_exactly_one_entry() {
    let home = write_config(
        json!([{"name": "dup", "key": "dup-1"}, {"name": " dup ", "key": "dup-2"}, {"name": "only", "key": "only-key"}]),
    );
    let before = raw(&home);
    let cases: [&[&str]; 4] = [
        &["rotate", "missing"],
        &["rotate", "dup"],
        &["set", "missing", "--scope", "full"],
        &["set", "dup", "--scope", "full"],
    ];
    for argv in cases {
        let res = run(argv).await;
        assert_eq!(res.code, 2, "{argv:?}: {}", res.stderr);
        matches(&res.stderr, "Unknown client|ambiguous");
    }
    assert_eq!(raw(&home), before);
}

// js: cli-client.test.js:378
#[tokio::test(flavor = "local")]
async fn rotate_refuses_a_shared_key() {
    for entries in [
        json!([{"name": "shared", "key": "shared-secret"}, {"name": "other", "key": "other-key"}]),
        json!([{"name": "laptop", "key": "same-key"}, {"name": "desktop", "key": "same-key"}]),
    ] {
        let home = write_config(entries.clone());
        let before = raw(&home);
        let res = run(&["rotate", entries[0]["name"].as_str().unwrap()]).await;
        assert_eq!(res.code, 2, "{}", res.stderr);
        matches(&res.stderr, "would (?:remain valid|leave that shared key valid)");
        assert_eq!(raw(&home), before);
    }
}

// js: cli-client.test.js:392
#[tokio::test(flavor = "local")]
async fn set_removes_limit_and_note_in_place() {
    let home = write_config(json!([{"name": "agent", "key": "agent-key", "scope": "full", "weeklyUsd": 5,
        "note": "old", "createdAt": "2026-01-01T00:00:00.000Z"}]));
    let res = run(&["set", "agent", "--no-limit", "--no-note", "--scope", "inference"]).await;
    assert_eq!(res.code, 0, "{}", res.stderr);
    assert_eq!(
        keys(&home)[0],
        json!({"name": "agent", "key": "agent-key", "scope": "inference", "createdAt": "2026-01-01T00:00:00.000Z"})
    );
}

// js: cli-client.test.js:408
#[tokio::test(flavor = "local")]
async fn set_replaces_limit_and_note_and_rejects_conflicts() {
    let home = write_config(json!([{"name": "agent", "key": "agent-key", "weeklyUsd": 5, "note": "old"}]));
    let res = run(&["set", "agent", "--weekly-usd", "12.75", "--note", "new"]).await;
    assert_eq!(res.code, 0, "{}", res.stderr);
    let entry = keys(&home)[0].clone();
    assert_eq!((entry["weeklyUsd"].as_f64(), &entry["note"]), (Some(12.75), &json!("new")));
    let before = raw(&home);
    let cases: [&[&str]; 3] = [
        &["set", "agent"],
        &["set", "agent", "--weekly-usd", "1", "--no-limit"],
        &["set", "agent", "--note", "x", "--no-note"],
    ];
    for argv in cases {
        let res = run(argv).await;
        assert_eq!(res.code, 2, "{argv:?}: {}", res.stderr);
    }
    assert_eq!(raw(&home), before);
}

// js: cli-client.test.js:430
#[tokio::test(flavor = "local")]
async fn remove_revokes_every_key_of_the_name() {
    let home = write_config(
        json!([{"name": "mbp", "key": "mbp-1"}, {"name": "other", "key": "other-key"}, {"name": " mbp ", "key": "mbp-2"}]),
    );
    let res = run(&["remove", "mbp"]).await;
    assert_eq!(res.code, 0, "{}", res.stderr);
    matches(&res.stdout, r#"Removed 2 keys? for client "mbp""#);
    assert_eq!(keys(&home), json!([{"name": "other", "key": "other-key"}]));
}

// js: cli-client.test.js:443
#[tokio::test(flavor = "local")]
async fn remove_refuses_a_key_accepted_as_the_shared_one() {
    let home =
        write_config(json!([{"name": "shared_api_key", "key": "shared-secret"}, {"name": "mbp", "key": "mbp-key"}]));
    let before = raw(&home);
    let res = run(&["remove", "shared_api_key"]).await;
    assert_eq!(res.code, 2);
    matches(&res.stderr, r"proxy\.apiKey");
    matches(&res.stderr, "(?i)would remain valid");
    assert_eq!(raw(&home), before);
}

// js: cli-client.test.js:461
#[tokio::test(flavor = "local")]
async fn remove_refuses_a_key_another_client_holds() {
    let home = write_config(json!([{"name": "laptop", "key": "shared-between-two"},
        {"name": "desktop", "key": "shared-between-two"}, {"name": "other", "key": "its-own-key"}]));
    let before = raw(&home);
    let res = run(&["remove", "laptop"]).await;
    assert_eq!(res.code, 2);
    matches(&res.stderr, r#"shares its key with "desktop""#);
    matches(&res.stderr, "(?i)would remain valid");
    assert_eq!(raw(&home), before);
}

// js: cli-client.test.js:478
#[tokio::test(flavor = "local")]
async fn remove_refuses_to_leave_the_proxy_open() {
    let home = config(json!({"port": 3, "apiKey": null, "clientKeys": [{"name": "only", "key": "only-key"}]}));
    let before = raw(&home);
    let res = run(&["remove", "only"]).await;
    assert_eq!(res.code, 2);
    matches(&res.stderr, r"proxy\.apiKey is unset");
    matches(&res.stderr, "accept every caller without a key");
    matches(&res.stderr, r"Set proxy\.apiKey first, or add another client key");
    assert_eq!(raw(&home), before);

    // A malformed survivor is no usable key, so it does not keep the gate closed.
    let malformed = config(json!({"port": 3, "apiKey": null,
        "clientKeys": [{"name": "only", "key": "only-key"}, {"name": "broken", "key": ""}]}));
    let before = raw(&malformed);
    let refused = run(&["remove", "only"]).await;
    assert_eq!(refused.code, 2, "{}", refused.stderr);
    assert_eq!(raw(&malformed), before);
}

// js: cli-client.test.js:500
#[tokio::test(flavor = "local")]
async fn remove_allows_the_last_key_while_another_credential_remains() {
    let shared = write_config(json!([{"name": "only", "key": "only-key"}]));
    let res = run(&["remove", "only"]).await;
    assert_eq!(res.code, 0, "{}", res.stderr);
    assert_eq!(keys(&shared), json!([]));

    let peer = config(json!({"port": 3, "apiKey": null,
        "clientKeys": [{"name": "a", "key": "a-key"}, {"name": "b", "key": "b-key"}]}));
    let res = run(&["remove", "a"]).await;
    assert_eq!(res.code, 0, "{}", res.stderr);
    assert_eq!(keys(&peer), json!([{"name": "b", "key": "b-key"}]));
}

// js: cli-client.test.js:515
#[tokio::test(flavor = "local")]
async fn remove_revokes_a_key_nobody_else_holds() {
    let home =
        write_config(json!([{"name": "laptop", "key": "laptop-only"}, {"name": "desktop", "key": "desktop-only"}]));
    let res = run(&["remove", "laptop"]).await;
    assert_eq!(res.code, 0, "{}", res.stderr);
    assert_eq!(keys(&home), json!([{"name": "desktop", "key": "desktop-only"}]));
}

// js: cli-client.test.js:528
#[tokio::test(flavor = "local")]
async fn add_and_remove_keep_the_other_entries_whole() {
    let scoped =
        json!({"name": "agent", "key": "agent-key", "scope": "inference", "weeklyUsd": 25, "note": "kept verbatim"});
    let capped = json!({"name": "ci", "key": "ci-key", "weeklyUsd": 5, "note": "kept verbatim"});
    let old = json!({"name": "old", "key": "old-key"});
    let home = write_config(json!([scoped, capped, old]));
    let added = run(&["add", "mbp"]).await;
    assert_eq!(added.code, 0, "{}", added.stderr);
    let after = keys(&home);
    assert_eq!(after.as_array().unwrap()[..3], [scoped.clone(), capped.clone(), old]);
    assert_eq!(after[3]["name"], "mbp");
    let removed = run(&["remove", "old"]).await;
    assert_eq!(removed.code, 0, "{}", removed.stderr);
    assert_eq!(keys(&home), json!([scoped, capped, after[3]]));
}

// js: cli-client.test.js:735
#[tokio::test(flavor = "local")]
async fn unknown_forms_print_the_usage() {
    let _home = write_config(json!([]));
    let cases: [&[&str]; 4] = [&[], &["bogus"], &["list", "--bogus"], &["remove"]];
    for argv in cases {
        let res = run(argv).await;
        assert_eq!(res.code, 2, "{argv:?}: {}", res.stderr);
        matches(&res.stderr, "Usage: teamrouter client");
    }
}

// js: cli-client.test.js:760
#[tokio::test(flavor = "local")]
async fn list_tells_no_entries_from_no_usable_ones() {
    let _empty = write_config(json!([]));
    let res = run(&["list"]).await;
    assert_eq!(res.code, 0, "{}", res.stderr);
    matches(&res.stdout, r"No client keys configured\.");
    let res = run(&["list", "--json"]).await;
    assert_eq!(res.code, 0, "{}", res.stderr);
    assert_eq!(js::parse(&res.stdout).unwrap(), json!([]));

    let _malformed = write_config(json!([{"name": "alice", "key": ""}, {"name": "   ", "key": "orphaned-key"}]));
    let res = run(&["list"]).await;
    assert_eq!(res.code, 0, "{}", res.stderr);
    matches(&res.stdout, r"No usable client keys configured \(2 malformed entries ignored\)\.");
}

#[tokio::test(flavor = "local")]
async fn the_reload_is_asked_with_a_full_scope_key_and_a_refusal_is_explained() {
    let asked = Rc::new(RefCell::new(Vec::new()));
    let sink = asked.clone();
    let refusing: NotifyFn = Rc::new(move |_, options| {
        sink.borrow_mut().push(options);
        Box::pin(async { Err(Error::new("Invalid proxy API key").with_status(401)) })
    });

    let _full = config(json!({"port": 3, "clientKeys": [
        {"name": "agent", "key": "agent-key", "scope": "inference"},
        {"name": "typo", "key": "typo-key", "scope": "ful"},
        {"name": "ops", "key": "full-key", "scope": "full"}]}));
    let res = run_with(&["add", "new-client"], &refusing).await;
    assert_eq!(res.code, 1);
    assert_eq!(asked.borrow().last(), Some(&NotifyOptions { strict: true, api_key: "full-key".into() }));
    matches(&res.stderr, "saved, but the running server was not reloaded: Invalid proxy API key\n");

    let _none = config(json!({"port": 3, "apiKey": "dup-key",
        "clientKeys": [{"name": "agent", "key": "dup-key", "scope": "inference"}]}));
    let res = run_with(&["rotate", "agent"], &refusing).await;
    assert_eq!(res.code, 2, "a client on the shared key is not rotated");
    let res = run_with(&["add", "new-client"], &refusing).await;
    assert_eq!(res.code, 1);
    assert_eq!(asked.borrow().last(), Some(&NotifyOptions { strict: true, api_key: String::new() }));
    matches(&res.stderr, r"the server refused a keyless reload \(Invalid proxy API key\): no configured key may reach");

    let _old = write_config(json!([{"name": "agent", "key": "old-key"}]));
    let res = run_with(&["rotate", "agent"], &refusing).await;
    assert_eq!(res.code, 1);
    matches(&res.stderr, "old keys and settings until a reload or restart succeeds; the old key stays accepted");
}
