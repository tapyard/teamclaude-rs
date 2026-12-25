//! `teamclaude ends <account> <time>` / `--clear` writes `accounts[].endsAt`, on a fresh read like its sibling
//! commands (`cli-ends.test.js`).
#![allow(clippy::unwrap_used, reason = "a failure here is a failed test")]

mod cli_common;
mod support;

use cli_common::{code, config_text, read_config, run_across_race, write_config};
use serde_json::{Value, json};
use support::spawn::Finished;
use support::{TempDir, closed_port};
use teamclaude::clock::now_ms;
use teamclaude::js::date;

const DAY: f64 = 86_400_000.0;

fn config(port: u16, tokens: &str, edit: fn(&mut Value)) -> Value {
    let account = |letter: &str| {
        json!({
            "id": format!("{letter}-id"), "name": format!("{letter}@example.com"), "type": "oauth",
            "accountUuid": format!("u{letter}"), "orgUuid": format!("o{letter}"),
            "accessToken": format!("{letter}-at-{tokens}"), "refreshToken": format!("{letter}-rt-{tokens}"),
            "expiresAt": now_ms() + 3_600_000.0,
        })
    };
    let mut config = json!({
        "proxy": {"port": port, "apiKey": "tc-test"},
        "upstream": "https://api.anthropic.com",
        "upstreamProxy": false,
        "accounts": [account("a"), account("b")],
    });
    edit(&mut config);
    config
}

/// A config on disk and, beside it, the newer one the "server" saves mid-command.
async fn stage(edit: fn(&mut Value)) -> (TempDir, String) {
    let port = closed_port().await;
    let dir = TempDir::new();
    write_config(&dir, &config(port, "old", edit));
    (dir, teamclaude::js::stringify(&config(port, "rotated", edit)))
}

fn none(_: &mut Value) {}

/// Run a command that writes, and return what it left on disk.
async fn write(args: &[&str], edit: fn(&mut Value)) -> (Value, String) {
    let (dir, server_save) = stage(edit).await;
    let (finished, raced) = run_across_race(&dir, &server_save, args).await;
    assert_eq!(code(&finished), 0, "{}", finished.stderr);
    assert!(raced, "the server's save landed between the read and the write");
    let saved = read_config(&dir);
    for account in saved["accounts"].as_array().unwrap() {
        assert!(account["refreshToken"].as_str().unwrap().ends_with("-rt-rotated"), "{}", account["id"]);
    }
    assert!(!dir.join("config.json.lock").exists(), "the config lock is released");
    (saved, finished.stdout)
}

/// Run a command that must be refused, and check it wrote nothing.
async fn refused(args: &[&str]) -> Finished {
    let (dir, server_save) = stage(none).await;
    let before = config_text(&dir);
    let (finished, raced) = run_across_race(&dir, &server_save, args).await;
    assert_eq!(code(&finished), 1, "{args:?}: {}", finished.stdout);
    for account in read_config(&dir)["accounts"].as_array().unwrap() {
        assert!(account.get("endsAt").is_none(), "nothing was written");
    }
    assert_eq!(config_text(&dir), if raced { server_save } else { before });
    assert!(!dir.join("config.json.lock").exists(), "the config lock is released");
    finished
}

fn account<'a>(saved: &'a Value, id: &str) -> &'a Value {
    saved["accounts"].as_array().unwrap().iter().find(|a| a["id"] == id).unwrap()
}

/// The local `YYYY-MM-DD` of a moment.
fn local_day(ms: f64) -> String {
    teamclaude::refresh_token_expiry::local_date(ms)
}

// js: cli-ends.test.js:105
#[tokio::test(flavor = "local")]
async fn ends_sets_an_exact_time_as_the_utc_instant() {
    let at = date::iso_string(((now_ms() + 30.0 * DAY) / 1000.0).floor() * 1000.0);
    let (saved, out) = write(&["ends", "a@example.com", &at], none).await;
    assert_eq!(account(&saved, "a-id")["endsAt"], at.as_str());
    assert!(account(&saved, "b-id").get("endsAt").is_none());
    assert!(out.contains("Account \"a@example.com\" ends "), "{out}");
    assert!(out.contains("(in 29 days)") || out.contains("(in 30 days)"), "{out}");
}

// js: cli-ends.test.js:114
#[tokio::test(flavor = "local")]
async fn ends_takes_a_bare_date_as_the_start_of_that_day() {
    // A day a month out, so the fixture never names a date that has passed.
    let text = local_day(now_ms() + 30.0 * DAY);
    let midnight = date::parse(&format!("{text}T00:00:00"));
    let (saved, out) = write(&["ends", "b@example.com", &text], none).await;
    assert_eq!(date::parse(account(&saved, "b-id")["endsAt"].as_str().unwrap()), midnight);
    assert!(out.contains(&format!("Account \"b@example.com\" ends {text} (in ")), "{out}");
}

// js: cli-ends.test.js:124
#[tokio::test(flavor = "local")]
async fn ends_takes_epoch_milliseconds_and_the_time_may_follow_org() {
    let at = (now_ms() + 5.0 * DAY).floor();
    let text = teamclaude::js::to_string(at);
    let (saved, _) = write(&["ends", "a@example.com", "--org", "oa", &text], none).await;
    assert_eq!(account(&saved, "a-id")["endsAt"].as_f64(), Some(at));
}

// js: cli-ends.test.js:130
#[tokio::test(flavor = "local")]
async fn ends_accepts_a_time_that_has_passed_and_says_so() {
    let (saved, out) = write(&["ends", "a@example.com", "2020-01-01T00:00:00Z"], none).await;
    assert_eq!(account(&saved, "a-id")["endsAt"], "2020-01-01T00:00:00.000Z");
    assert!(out.contains("(ended)") && out.contains("already passed, so it has no effect"), "{out}");
}

// js: cli-ends.test.js:137
#[tokio::test(flavor = "local")]
async fn ends_clear_removes_the_key_of_one_account() {
    let both: fn(&mut Value) = |c| {
        c["accounts"][0]["endsAt"] = json!("2030-01-01T00:00:00.000Z");
        c["accounts"][1]["endsAt"] = json!(1_893_456_000_000_u64);
    };
    let (saved, out) = write(&["ends", "a@example.com", "--clear"], both).await;
    assert!(account(&saved, "a-id").get("endsAt").is_none());
    assert_eq!(account(&saved, "b-id")["endsAt"], 1_893_456_000_000_u64);
    assert!(out.contains("Cleared the end time of \"a@example.com\""), "{out}");
}

// js: cli-ends.test.js:147
#[tokio::test(flavor = "local")]
async fn ends_refuses_a_time_it_cannot_parse() {
    for bad in ["tomorrow", "2030-02-31", "12/01/2030"] {
        let finished = refused(&["ends", "a@example.com", bad]).await;
        let errors = finished.stderr;
        assert!(errors.contains(&format!("\"{bad}\" is not a time.")), "{errors}");
        assert!(errors.contains("Usage: teamclaude ends <account-name|email> <time>"), "{errors}");
        assert!(errors.contains("start of that day in local time"), "{errors}");
    }
}

// js: cli-ends.test.js:156
#[tokio::test(flavor = "local")]
async fn ends_refuses_missing_parts_and_clear_with_a_time() {
    for args in [
        &["ends"][..],
        &["ends", "a@example.com"],
        &["ends", "--clear"],
        &["ends", "a@example.com", "2030-01-01", "--clear"],
    ] {
        let finished = refused(args).await;
        assert!(finished.stderr.contains("Usage: teamclaude ends "), "{args:?}: {}", finished.stderr);
    }
}

// js: cli-ends.test.js:163
#[tokio::test(flavor = "local")]
async fn ends_refuses_an_unknown_account() {
    for args in [&["ends", "nobody@example.com", "2030-01-01"][..], &["ends", "nobody@example.com", "--clear"]] {
        let finished = refused(args).await;
        assert!(finished.stderr.contains("Account \"nobody@example.com\" not found"), "{}", finished.stderr);
    }
}
