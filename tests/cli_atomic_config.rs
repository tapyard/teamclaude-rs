//! The commands that change the config apply their change to a fresh read taken under the config lock: a refresh
//! token the running server rotated between the opening read and the write is kept (`cli-atomic-config.test.js`).
//! The config's port has nothing listening, so the reload notification is a no-op.
#![allow(clippy::unwrap_used, reason = "a failure here is a failed test")]

mod cli_common;
mod support;

use cli_common::{code, config_text, run, run_across_race, write_config};
use serde_json::{Value, json};
use support::{TempDir, closed_port};

fn base_config(port: u16) -> Value {
    let account = |letter: &str| {
        json!({
            "id": format!("{letter}-id"), "name": format!("{letter}@example.com"), "type": "oauth",
            "accountUuid": format!("u{letter}"), "orgUuid": format!("o{letter}"),
            "accessToken": format!("{letter}-at-old"), "refreshToken": format!("{letter}-rt-old"),
            "expiresAt": teamrouter::clock::now_ms() + 3_600_000.0,
        })
    };
    json!({
        "proxy": {"port": port, "apiKey": "tc-test"},
        "upstream": "https://api.anthropic.com",
        "upstreamProxy": false,
        "switchThreshold": 0.98,
        "accounts": [account("a"), account("b")],
        "routes": [{"name": "fable", "match": ["*fable*"], "accounts": ["a@example.com", "b@example.com"]}],
    })
}

/// The base config as the running server leaves it after refreshing both accounts.
fn rotated_config(port: u16) -> Value {
    let mut config = base_config(port);
    for account in config["accounts"].as_array_mut().unwrap() {
        for key in ["accessToken", "refreshToken"] {
            account[key] = account[key].as_str().unwrap().replace("old", "rotated").into();
        }
    }
    config
}

type Edit = fn(&mut Value);

fn none(_: &mut Value) {}

/// A config on disk, and the newer one the "server" saves while the command runs.
async fn stage(server_edit: impl Fn(&mut Value), disk_edit: impl Fn(&mut Value)) -> (TempDir, String) {
    let port = closed_port().await;
    let dir = TempDir::new();
    let mut disk = base_config(port);
    disk_edit(&mut disk);
    write_config(&dir, &disk);
    let mut rotated = rotated_config(port);
    server_edit(&mut rotated);
    (dir, teamrouter::js::stringify(&rotated))
}

fn saved(dir: &TempDir) -> Value {
    cli_common::read_config(dir)
}

/// Run a command across the race and return what it left on disk, having checked that the race ran and that no
/// account lost its rotated tokens.
async fn across(args: &[&str], server_edit: impl Fn(&mut Value), disk_edit: impl Fn(&mut Value)) -> (Value, String) {
    let (dir, server_save) = stage(server_edit, disk_edit).await;
    let (finished, raced) = run_across_race(&dir, &server_save, args).await;
    assert_eq!(code(&finished), 0, "{}", finished.stderr);
    assert!(raced, "the server's save landed between the read and the write");
    let config = saved(&dir);
    for account in config["accounts"].as_array().unwrap() {
        let id = &account["id"];
        assert!(account["refreshToken"].as_str().unwrap().ends_with("-rt-rotated"), "{args:?}: {id}");
        assert!(account["accessToken"].as_str().unwrap().ends_with("-at-rotated"), "{args:?}: {id}");
    }
    assert!(!dir.join("config.json.lock").exists(), "the config lock is released");
    (config, finished.stdout)
}

fn by_id<'a>(config: &'a Value, id: &str) -> &'a Value {
    config["accounts"].as_array().unwrap().iter().find(|a| a["id"] == id).unwrap()
}

fn has(value: &Value, key: &str) -> bool {
    value.get(key).is_some()
}

// js: cli-atomic-config.test.js:125
#[tokio::test(flavor = "local")]
async fn priority_sets_the_number_on_a_fresh_read() {
    let (config, out) = across(&["priority", "a@example.com", "7"], none, none).await;
    assert_eq!(by_id(&config, "a-id")["priority"], 7);
    assert!(out.contains("Set priority of \"a@example.com\" to 7 (lower = preferred)"), "{out}");
}

// js: cli-atomic-config.test.js:131
#[tokio::test(flavor = "local")]
async fn priority_first_is_placed_against_the_priorities_on_disk() {
    let lower: Edit = |c| c["accounts"][1]["priority"] = json!(-5);
    let (config, out) = across(&["priority", "a@example.com", "--first"], lower, none).await;
    assert_eq!(by_id(&config, "b-id")["priority"], -5);
    assert_eq!(by_id(&config, "a-id")["priority"], -6);
    assert!(out.contains("Set priority of \"a@example.com\" to -6 "), "{out}");
}

// js: cli-atomic-config.test.js:141
#[tokio::test(flavor = "local")]
async fn disable_and_enable_keep_a_rotated_token() {
    let (config, out) = across(&["disable", "a@example.com"], none, none).await;
    assert_eq!(by_id(&config, "a-id")["disabled"], true);
    assert!(out.contains("Disabled account \"a@example.com\""), "{out}");

    let disabled: Edit = |c| c["accounts"][0]["disabled"] = json!(true);
    let (config, out) = across(&["enable", "a@example.com"], disabled, none).await;
    assert!(!has(by_id(&config, "a-id"), "disabled"));
    assert!(out.contains("Enabled account \"a@example.com\""), "{out}");
}

// js: cli-atomic-config.test.js:153
#[tokio::test(flavor = "local")]
async fn cordon_keeps_a_rotated_token() {
    let (config, out) = across(&["cordon", "a@example.com"], none, none).await;
    assert_eq!(by_id(&config, "a-id")["cordoned"], true);
    assert!(out.contains("Cordoned account \"a@example.com\""), "{out}");
}

// js: cli-atomic-config.test.js:159
#[tokio::test(flavor = "local")]
async fn rename_renames_the_row_and_its_routes() {
    let (config, out) = across(&["rename", "a@example.com", "A1"], none, none).await;
    assert_eq!(by_id(&config, "a-id")["name"], "A1");
    assert_eq!(config["routes"][0]["accounts"], json!(["A1", "b@example.com"]));
    assert!(out.contains("Renamed \"a@example.com\" to \"A1\" (updated route: fable)"), "{out}");
}

// js: cli-atomic-config.test.js:166
#[tokio::test(flavor = "local")]
async fn remove_takes_out_one_row() {
    let (config, out) = across(&["remove", "a@example.com"], none, none).await;
    let ids: Vec<&Value> = config["accounts"].as_array().unwrap().iter().map(|a| &a["id"]).collect();
    assert_eq!(ids, ["b-id"]);
    assert!(out.contains("Removed account \"a@example.com\""), "{out}");
}

// js: cli-atomic-config.test.js:172
#[tokio::test(flavor = "local")]
async fn threshold_keeps_a_rotated_token_and_drops_a_table_set_meanwhile() {
    let (config, out) = across(&["threshold", "90"], none, none).await;
    assert_eq!(config["switchThreshold"], 0.9);
    assert!(out.contains("Switch threshold set to 90%"), "{out}");

    let (config, _) = across(&["threshold", "unified7d=80"], none, none).await;
    assert_eq!(config["switchThreshold"], json!({"default": 0.98, "unified7d": 0.8}));

    let table: Edit = |c| c["switchThreshold"] = json!({"default": 0.95, "unified7d": 0.8});
    let (config, out) = across(&["threshold", "90"], table, none).await;
    assert_eq!(config["switchThreshold"], 0.9);
    assert!(out.contains("Dropped the per-bucket thresholds (unified7d)"), "{out}");
}

// js: cli-atomic-config.test.js:188
#[tokio::test(flavor = "local")]
async fn route_add_and_rm_keep_a_rotated_token() {
    let add = ["route", "add", "opus", "--match", "*opus*", "--accounts", "b@example.com"];
    let (config, out) = across(&add, none, none).await;
    let names: Vec<&Value> = config["routes"].as_array().unwrap().iter().map(|r| &r["name"]).collect();
    assert_eq!(names, ["fable", "opus"]);
    assert!(out.contains("Added route \"opus\""), "{out}");

    let (config, out) = across(&["route", "rm", "fable"], none, none).await;
    assert_eq!(config["routes"], json!([]));
    assert!(out.contains("Removed route \"fable\""), "{out}");
}

// js: cli-atomic-config.test.js:198
#[tokio::test(flavor = "local")]
async fn probe_warmup_and_distribute_keep_a_rotated_token() {
    let (config, _) = across(&["probe", "300"], none, none).await;
    assert_eq!(config["quotaProbeSeconds"], 300);
    let (config, _) = across(&["warmup", "600"], none, none).await;
    assert_eq!(config["warmupSeconds"], 600);
    let (config, _) = across(&["distribute", "on"], none, none).await;
    assert_eq!(config["distributeSessions"], true);
}

// js: cli-atomic-config.test.js:212
#[tokio::test(flavor = "local")]
async fn routing_url_is_set_on_a_fresh_read() {
    let args = ["routing", "a@example.com", "socks5://127.0.0.1:9", "--no-check"];
    let (config, out) = across(&args, none, none).await;
    assert_eq!(by_id(&config, "a-id")["routing"], "socks5://127.0.0.1:9");
    assert!(!has(by_id(&config, "b-id"), "routing"));
    assert!(out.contains("Routing \"a@example.com\" via "), "{out}");
}

// js: cli-atomic-config.test.js:219
#[tokio::test(flavor = "local")]
async fn warmup_reset_and_rolling_keep_a_rotated_token() {
    let (config, _) = across(&["warmup", "reset", "05:00", "--timezone", "UTC"], none, none).await;
    assert_eq!(config["warmupSchedule"], json!({"resetTime": "05:00", "timezone": "UTC"}));
    let (config, _) = across(&["warmup", "rolling", "05:00", "--timezone", "UTC"], none, none).await;
    assert_eq!(config["warmupSchedule"]["mode"], "rolling");
    assert_eq!(config["warmupSchedule"]["resetTime"], "05:00");
}

// js: cli-atomic-config.test.js:228
#[tokio::test(flavor = "local")]
async fn uncordon_keeps_a_rotated_token() {
    let cordoned: Edit = |c| c["accounts"][0]["cordoned"] = json!(true);
    let (config, out) = across(&["uncordon", "a@example.com"], cordoned, none).await;
    assert!(!has(by_id(&config, "a-id"), "cordoned"));
    assert!(out.contains("Uncordoned account \"a@example.com\""), "{out}");
}

/// Every account through a proxy of its own at a closed local port, so that `accounts` reaches no network.
fn route_nowhere(port: u16) -> impl Fn(&mut Value) {
    move |config| {
        for account in config["accounts"].as_array_mut().unwrap() {
            account["routing"] = format!("http://127.0.0.1:{port}").into();
        }
    }
}

fn without_ids(config: &mut Value) {
    for account in config["accounts"].as_array_mut().unwrap() {
        account.as_object_mut().unwrap().shift_remove("id");
    }
}

// js: cli-atomic-config.test.js:247
#[tokio::test(flavor = "local")]
async fn accounts_on_a_file_without_ids_keeps_what_another_writer_saved() {
    let nowhere = closed_port().await;
    let added = |config: &mut Value| {
        config["accounts"].as_array_mut().unwrap().push(json!({
            "id": "c-id", "name": "c@example.com", "type": "oauth", "accountUuid": "uc", "orgUuid": "oc",
            "accessToken": "c-at-rotated", "refreshToken": "c-rt-rotated",
            "expiresAt": teamrouter::clock::now_ms() + 3_600_000.0,
        }));
        route_nowhere(nowhere)(config);
    };
    let idless = |config: &mut Value| {
        route_nowhere(nowhere)(config);
        without_ids(config);
    };
    let (config, out) = across(&["accounts"], added, idless).await;
    let ids: Vec<&Value> = config["accounts"].as_array().unwrap().iter().map(|a| &a["id"]).collect();
    assert_eq!(ids, ["a-id", "b-id", "c-id"], "the ids on disk are the ones the server wrote");
    assert!(out.lines().any(|l| l.starts_with("  [3] c@example.com ")), "{out}");
}

// js: cli-atomic-config.test.js:267
#[tokio::test(flavor = "local")]
async fn accounts_writes_the_ids_a_file_lacks_once() {
    let nowhere = closed_port().await;
    let (dir, _) = stage(none, |config| {
        route_nowhere(nowhere)(config);
        without_ids(config);
    })
    .await;
    let first = run(&dir, &["accounts"]).await;
    assert_eq!(code(&first), 0, "{}", first.stderr);
    let written = config_text(&dir);
    let config = saved(&dir);
    let ids: Vec<&str> = config["accounts"].as_array().unwrap().iter().filter_map(|a| a["id"].as_str()).collect();
    assert_eq!(ids.len(), 2, "every row has an id");
    assert!(ids.iter().all(|id| !id.is_empty()) && ids[0] != ids[1]);
    let second = run(&dir, &["accounts"]).await;
    assert_eq!(code(&second), 0, "{}", second.stderr);
    assert_eq!(config_text(&dir), written, "a file that carries every id is not rewritten");
}

// js: cli-atomic-config.test.js:286
#[tokio::test(flavor = "local")]
async fn accounts_on_a_first_run_creates_the_config() {
    let dir = TempDir::new();
    let finished = run(&dir, &["accounts"]).await;
    assert_eq!(code(&finished), 0, "{}", finished.stderr);
    assert!(finished.stdout.lines().any(|l| l.starts_with("Created config at ")), "{}", finished.stdout);
    assert_eq!(saved(&dir)["accounts"], json!([]));
}

// js: cli-atomic-config.test.js:299
#[tokio::test(flavor = "local")]
async fn accounts_on_a_file_with_every_id_takes_no_config_lock() {
    let nowhere = closed_port().await;
    let (dir, server_save) = stage(route_nowhere(nowhere), route_nowhere(nowhere)).await;
    let before = config_text(&dir);
    let (finished, raced) = run_across_race(&dir, &server_save, &["accounts"]).await;
    assert_eq!(code(&finished), 0, "{}", finished.stderr);
    assert!(finished.stdout.contains("a@example.com"), "it listed the accounts");
    assert!(!raced, "the command attempted to take the config lock");
    assert_eq!(config_text(&dir), before);
}

// js: cli-atomic-config.test.js:310
#[tokio::test(flavor = "local")]
async fn routing_none_clears_on_a_fresh_read() {
    let routed: Edit = |c| c["accounts"][0]["routing"] = json!("http://127.0.0.1:9");
    let (config, out) = across(&["routing", "a@example.com", "none"], routed, none).await;
    assert!(!has(by_id(&config, "a-id"), "routing"));
    assert!(out.contains("Cleared routing for \"a@example.com\""), "{out}");
}

/// A refused change leaves the file exactly as it found it: the server's save when the command got as far as the
/// lock, the first file when it refused before that.
async fn refused(args: &[&str], message: fn(&str) -> bool) {
    let (dir, server_save) = stage(none, none).await;
    let before = config_text(&dir);
    let (finished, raced) = run_across_race(&dir, &server_save, args).await;
    assert_eq!(code(&finished), 1, "{args:?}: {}", finished.stdout);
    assert!(message(&finished.stderr), "{args:?}: {}", finished.stderr);
    assert_eq!(config_text(&dir), if raced { server_save } else { before }, "{args:?}");
    assert!(!dir.join("config.json.lock").exists(), "the config lock is released");
}

/// A refused command line and what its stderr has to say.
type Case<'a> = (&'a [&'a str], fn(&str) -> bool);

fn line(text: &str, wanted: &str) -> bool {
    text.lines().any(|l| l == wanted)
}

// js: cli-atomic-config.test.js:345
#[tokio::test(flavor = "local")]
async fn refused_changes_leave_the_config_alone() {
    let unknown: fn(&str) -> bool = |e| line(e, "Account \"nobody@example.com\" not found");
    let number: fn(&str) -> bool = |e| line(e, "Provide an integer priority, or --first / --last.");
    let cases: [Case; 12] = [
        (&["priority", "nobody@example.com", "3"], unknown),
        (&["priority", "a@example.com"], number),
        (&["priority", "a@example.com", "99999999999999999999"], number),
        (&["priority", "a@example.com", "-99999999999999999999"], number),
        (&["priority", "a@example.com", "9007199254740993"], number),
        (&["disable", "nobody@example.com"], unknown),
        (&["cordon", "nobody@example.com"], unknown),
        (&["remove", "nobody@example.com"], unknown),
        (&["rename", "a@example.com", "b@example.com"], |e| e.contains("already names another account")),
        (&["route", "rm", "nope"], |e| line(e, "Route \"nope\" not found")),
        (&["threshold", "nosuchbucket=50"], |e| e.contains("Unknown quota bucket \"nosuchbucket\"")),
        (&["probe", "5"], |e| e.contains("Minimum probe interval is 30s")),
    ];
    for (args, message) in cases {
        refused(args, message).await;
    }
}

// js: cli-atomic-config.test.js:356
#[tokio::test(flavor = "local")]
async fn an_ambiguous_account_is_refused_with_the_candidates() {
    let two_orgs: Edit = |config| {
        for (at, org) in [(0, "Org A"), (1, "Org B")] {
            config["accounts"][at]["name"] = format!("x@example.com ({org})").into();
            config["accounts"][at]["orgName"] = org.into();
        }
    };
    let (dir, server_save) = stage(two_orgs, two_orgs).await;
    let before = config_text(&dir);
    let (finished, raced) = run_across_race(&dir, &server_save, &["disable", "x@example.com"]).await;
    assert_eq!(code(&finished), 1, "{}", finished.stdout);
    let errors = &finished.stderr;
    assert!(line(errors, "\"x@example.com\" matches 2 accounts — disambiguate with --org <name|uuid>:"), "{errors}");
    assert!(line(errors, "  - x@example.com (Org A)  (org: Org A)"), "{errors}");
    assert!(line(errors, "  - x@example.com (Org B)  (org: Org B)"), "{errors}");
    assert_eq!(config_text(&dir), if raced { server_save } else { before });
    assert!(!dir.join("config.json.lock").exists());
}

#[tokio::test(flavor = "local")]
async fn fields_the_program_does_not_know_survive_an_edit_in_their_place() {
    let dir = TempDir::new();
    let mut config = base_config(closed_port().await);
    config["someday"] = json!({"z": 1, "a": [null, "x"]});
    config["proxy"]["someday"] = json!(false);
    config["accounts"][0]["someday"] = json!("kept");
    write_config(&dir, &config);
    let done = run(&dir, &["disable", "a@example.com"]).await;
    assert_eq!(code(&done), 0, "{}", done.stderr);
    config["accounts"][0]["disabled"] = json!(true);
    // Compared as text: the order of keys is part of what is kept.
    let written = teamrouter::js::parse(&config_text(&dir)).unwrap();
    assert_eq!(teamrouter::js::stringify(&written), teamrouter::js::stringify(&config));
}
