use serde_json::{Value, json};

use super::*;
use crate::clock::now_ms;
use crate::support::TempDir;

const SID: &str = "7fc09547-5aee-43e7-ac7d-a48246fb367a";
const SLUG: &str = "-Volumes-Code-District-district";

/// A projects directory the way Claude Code lays one out, one level inside the temporary directory.
struct Projects {
    root: TempDir,
}

impl Projects {
    fn new() -> Self {
        let root = TempDir::new();
        std::fs::create_dir_all(root.join("projects").join(SLUG)).unwrap();
        Self { root }
    }

    fn dir(&self) -> PathBuf {
        self.root.join("projects")
    }

    fn transcript(self, content: &str) -> Self {
        self.root.write(&format!("projects/{SLUG}/{SID}.jsonl"), content);
        self
    }

    fn sidecar_of(self, sid: &str, content: &str) -> Self {
        self.root.write(&format!("projects/{SLUG}/{sid}/custom-title.json"), content);
        self
    }

    fn sidecar(self, content: &str) -> Self {
        self.sidecar_of(SID, content)
    }

    fn titled(self, title: &str) -> Self {
        self.sidecar(&js::stringify(&json!({"customTitle": title})))
    }

    fn titles(&self) -> SessionTitles {
        self.titles_with(json!({}))
    }

    fn titles_with(&self, extra: Value) -> SessionTitles {
        let mut cfg = json!({"enabled": true, "projectsDir": self.dir()});
        for (name, value) in extra.as_object().unwrap() {
            cfg[name.as_str()] = value.clone();
        }
        SessionTitles::new(&cfg)
    }
}

fn record(kind: &str, key: &str, value: &str) -> String {
    format!("{}\n", js::stringify(&json!({"type": kind, key: value, "sessionId": SID})))
}

fn custom_title(value: &str) -> String {
    record("custom-title", "customTitle", value)
}

fn ai_title(value: &str) -> String {
    record("ai-title", "aiTitle", value)
}

fn noise(n: usize) -> String {
    format!("{}\n", js::stringify(&json!({"type": "user", "message": {"content": "x".repeat(n)}})))
}

async fn resolved(projects: &Projects) -> Option<String> {
    projects.titles().resolve(SID, now_ms()).await
}

fn title(t: &str) -> Option<String> {
    Some(t.to_string())
}

// js: session-titles.test.js:31
#[tokio::test(flavor = "local")]
async fn reads_the_rename_sidecar() {
    assert_eq!(resolved(&Projects::new().titled("adv-review-rewrite")).await, title("adv-review-rewrite"));
}

// js: session-titles.test.js:37
#[tokio::test(flavor = "local")]
async fn the_sidecar_wins_over_the_transcript() {
    let projects = Projects::new().titled("renamed").transcript(&(custom_title("older") + &ai_title("generated")));
    assert_eq!(resolved(&projects).await, title("renamed"));
}

// js: session-titles.test.js:46
#[tokio::test(flavor = "local")]
async fn falls_back_to_a_custom_title_record() {
    let projects = Projects::new().transcript(&(ai_title("generated") + &custom_title("typed by hand")));
    assert_eq!(resolved(&projects).await, title("typed by hand"));
}

// js: session-titles.test.js:52
#[tokio::test(flavor = "local")]
async fn a_custom_title_wins_over_a_later_ai_title() {
    let projects = Projects::new().transcript(&(custom_title("typed by hand") + &ai_title("generated")));
    assert_eq!(resolved(&projects).await, title("typed by hand"));
}

// js: session-titles.test.js:58
#[tokio::test(flavor = "local")]
async fn falls_back_to_the_generated_title() {
    let projects = Projects::new().transcript(&(noise(50) + &ai_title("Adversarial review system refactor")));
    assert_eq!(resolved(&projects).await, title("Adversarial review system refactor"));
}

// js: session-titles.test.js:64
#[tokio::test(flavor = "local")]
async fn takes_the_last_record() {
    let text = ai_title("first guess") + &noise(100) + &ai_title("second guess");
    assert_eq!(resolved(&Projects::new().transcript(&text)).await, title("second guess"));
}

// js: session-titles.test.js:70
#[tokio::test(flavor = "local")]
async fn a_session_with_no_title_records_has_none() {
    assert_eq!(resolved(&Projects::new().transcript(&noise(200))).await, None);
}

// js: session-titles.test.js:76
#[tokio::test(flavor = "local")]
async fn an_unknown_session_id_has_no_title() {
    let titles = Projects::new().transcript(&ai_title("somebody else"));
    let unknown = "00000000-0000-0000-0000-000000000000";
    assert_eq!(titles.titles().resolve(unknown, now_ms()).await, None);
}

// js: session-titles.test.js:82
#[tokio::test(flavor = "local")]
async fn an_empty_session_id_has_no_title() {
    assert_eq!(Projects::new().titles().resolve("", now_ms()).await, None);
}

// js: session-titles.test.js:88
#[tokio::test(flavor = "local")]
async fn only_the_tail_is_read() {
    let projects = Projects::new().transcript(&(ai_title("long ago") + &noise(4000)));
    assert_eq!(projects.titles_with(json!({"tailBytes": 1024})).resolve(SID, now_ms()).await, None);
}

// js: session-titles.test.js:97
#[tokio::test(flavor = "local")]
async fn a_line_cut_by_the_tail_window_does_not_break_the_scan() {
    let projects = Projects::new().transcript(&(noise(4000) + &ai_title("after the cut")));
    let titles = projects.titles_with(json!({"tailBytes": 1024}));
    assert_eq!(titles.resolve(SID, now_ms()).await, title("after the cut"));
}

// js: session-titles.test.js:103
#[tokio::test(flavor = "local")]
async fn a_corrupt_sidecar_falls_through() {
    let projects = Projects::new().sidecar("{not json").transcript(&ai_title("generated"));
    assert_eq!(resolved(&projects).await, title("generated"));
}

// js: session-titles.test.js:109
#[tokio::test(flavor = "local")]
async fn an_empty_title_is_no_title() {
    let projects = Projects::new().titled("   ").transcript(&ai_title("generated"));
    assert_eq!(resolved(&projects).await, title("generated"));
}

// js: session-titles.test.js:115
#[tokio::test(flavor = "local")]
async fn get_reports_nothing_until_the_read_it_schedules_completes() {
    let projects = Projects::new().titled("renamed");
    let titles = projects.titles();
    assert_eq!(titles.get(SID, now_ms()), None);
    titles.idle().await;
    assert_eq!(titles.get(SID, now_ms()), title("renamed"));
}

// js: session-titles.test.js:123
#[tokio::test(flavor = "local")]
async fn a_fresh_title_is_served_from_the_cache() {
    let projects = Projects::new().titled("renamed");
    let titles = projects.titles_with(json!({"ttlMs": 60_000}));
    titles.resolve(SID, now_ms()).await;
    let _projects = projects.titled("renamed again");
    assert_eq!(titles.get(SID, now_ms()), title("renamed"));
    titles.idle().await;
    assert_eq!(titles.get(SID, now_ms()), title("renamed"));
}

// js: session-titles.test.js:133
#[tokio::test(flavor = "local")]
async fn a_stale_entry_refreshes_and_serves_the_old_title_meanwhile() {
    let projects = Projects::new().titled("renamed");
    let titles = projects.titles_with(json!({"ttlMs": 1000}));
    titles.resolve(SID, 0.0).await;
    let _projects = projects.titled("renamed again");
    assert_eq!(titles.get(SID, 5000.0), title("renamed"));
    titles.idle().await;
    assert_eq!(titles.get(SID, 5000.0), title("renamed again"));
}

// js: session-titles.test.js:143
#[tokio::test(flavor = "local")]
async fn a_session_with_no_title_is_cached_too() {
    let projects = Projects::new().transcript(&noise(50));
    let titles = projects.titles_with(json!({"ttlMs": 60_000}));
    titles.resolve(SID, now_ms()).await;
    let _projects = projects.transcript(&(noise(50) + &ai_title("appeared later")));
    assert_eq!(titles.get(SID, now_ms()), None);
    titles.idle().await;
    assert_eq!(titles.get(SID, now_ms()), None);
}

// js: session-titles.test.js:153
#[tokio::test(flavor = "local")]
async fn concurrent_gets_run_one_read() {
    let projects = Projects::new().titled("renamed");
    let titles = projects.titles();
    for _ in 0..3 {
        titles.get(SID, now_ms());
    }
    assert_eq!(titles.pending(), 1);
    titles.idle().await;
    assert_eq!(titles.get(SID, now_ms()), title("renamed"));
}

// js: session-titles.test.js:164
#[tokio::test(flavor = "local")]
async fn disabled_titles_never_touch_the_disk() {
    let projects = Projects::new().titled("renamed");
    let titles = projects.titles_with(json!({"enabled": false}));
    assert_eq!(titles.get(SID, now_ms()), None);
    assert_eq!(titles.pending(), 0);
    assert_eq!(titles.resolve(SID, now_ms()).await, None);
}

// js: session-titles.test.js:176
#[tokio::test(flavor = "local")]
async fn a_session_id_that_is_not_a_uuid_never_reaches_the_filesystem() {
    let projects = Projects::new().titled("renamed");
    // Reachable from the projects directory only by traversal.
    projects.root.write("escaped/custom-title.json", js::stringify(&json!({"customTitle": "leaked"})));
    let titles = projects.titles();
    let doubled = SID.to_uppercase().repeat(2);
    let slashed = format!("{SID}/..");
    let nul = format!("{SID}\0");
    for bad in ["../../escaped", "..\\..\\escaped", slashed.as_str(), nul.as_str(), doubled.as_str(), ""] {
        assert_eq!(titles.get(bad, now_ms()), None, "get({bad:?})");
        assert_eq!(titles.pending(), 0, "pending after get({bad:?})");
        assert_eq!(titles.resolve(bad, now_ms()).await, None, "resolve({bad:?})");
    }
    assert_eq!(titles.cached_len(), 0);
    assert_eq!(titles.resolve(SID, now_ms()).await, title("renamed"));
}

// js: session-titles.test.js:191
#[tokio::test(flavor = "local")]
async fn an_upper_case_uuid_is_still_a_session_id() {
    let sid = SID.to_uppercase();
    let projects = Projects::new().sidecar_of(&sid, r#"{"customTitle":"renamed"}"#);
    assert_eq!(projects.titles().resolve(&sid, now_ms()).await, title("renamed"));
}

// js: session-titles.test.js:200
#[tokio::test(flavor = "local")]
async fn control_characters_become_spaces() {
    let projects = Projects::new().titled("adv\x1b[31m-review\r\nrewrite\0\x7f\u{9b}!");
    assert_eq!(resolved(&projects).await, title("adv -review rewrite !"));
}

// js: session-titles.test.js:208
#[tokio::test(flavor = "local")]
async fn a_title_of_control_characters_only_is_none() {
    let projects = Projects::new().transcript(&(custom_title("\x1b\x1b\n") + &ai_title("\tgenerated\t")));
    assert_eq!(resolved(&projects).await, title("generated"));
}

// js: session-titles.test.js:216
#[tokio::test(flavor = "local")]
async fn an_entry_not_refreshed_within_the_window_is_dropped() {
    let projects = Projects::new().titled("renamed");
    let other = "0b3f8e2a-1c4d-4e5f-8a9b-0c1d2e3f4a5b";
    let titles = projects.titles_with(json!({"ttlMs": 1000, "maxAgeMs": 5000}));
    titles.resolve(SID, 0.0).await;
    titles.resolve(other, 0.0).await;
    assert_eq!(titles.cached_len(), 2);
    titles.get(SID, 4000.0);
    titles.idle().await;
    titles.get(SID, 6000.0);
    titles.idle().await;
    assert!(titles.cached(SID).is_some());
    assert!(titles.cached(other).is_none());
}

// js: session-titles.test.js:233
#[tokio::test(flavor = "local")]
async fn the_sweep_runs_at_most_once_per_ttl() {
    let titles = SessionTitles::new(&json!({
        "enabled": true, "projectsDir": "/nonexistent", "ttlMs": 1000, "maxAgeMs": 5000,
    }));
    let stale = || CachedTitle { title: Some("x".into()), at: 0.0 };
    titles.insert_cached("stale", stale());
    titles.get(SID, 5000.0);
    assert!(titles.cached("stale").is_none());
    titles.insert_cached("stale", stale());
    titles.get(SID, 5500.0);
    assert!(titles.cached("stale").is_some(), "not swept again within the TTL");
    titles.get(SID, 6000.0);
    assert!(titles.cached("stale").is_none());
    titles.idle().await;
}

// js: session-titles.test.js:247
#[test]
fn settings_reports_what_is_in_force() {
    let _env = crate::env::scoped(&[("HOME", Some("/home/somebody"))]);
    let titles = SessionTitles::new(&json!({"enabled": true, "width": 20}));
    assert_eq!(
        titles.settings(),
        json!({"enabled": true, "width": 20, "projectsDir": "/home/somebody/.claude/projects"})
    );
}

// js: session-titles.test.js:252
#[tokio::test(flavor = "local")]
async fn configure_turns_lookups_off() {
    let projects = Projects::new().titled("renamed");
    let titles = projects.titles();
    titles.resolve(SID, now_ms()).await;
    titles.configure(&json!({"enabled": false}));
    assert_eq!(titles.get(SID, now_ms()), None);
    assert_eq!(titles.pending(), 0);
}

// js: session-titles.test.js:261
#[tokio::test(flavor = "local")]
async fn configure_turns_lookups_back_on() {
    let projects = Projects::new().titled("renamed");
    let titles = projects.titles_with(json!({"enabled": false}));
    titles.configure(&json!({"enabled": true, "projectsDir": projects.dir()}));
    assert_eq!(titles.resolve(SID, now_ms()).await, title("renamed"));
}

// js: session-titles.test.js:268
#[tokio::test(flavor = "local")]
async fn configure_moves_the_projects_directory_and_forgets_old_titles() {
    let before = Projects::new().titled("old");
    let after = Projects::new().titled("new");
    let titles = before.titles_with(json!({"ttlMs": 60_000}));
    assert_eq!(titles.resolve(SID, now_ms()).await, title("old"));
    titles.configure(&json!({"enabled": true, "projectsDir": after.dir()}));
    assert_eq!(titles.get(SID, now_ms()), None);
    assert_eq!(titles.resolve(SID, now_ms()).await, title("new"));
}

// js: session-titles.test.js:278
#[test]
fn configure_changes_the_label_width() {
    let titles = SessionTitles::new(&json!({"width": 16}));
    titles.configure(&json!({"width": 24}));
    assert_eq!(titles.width(), 24);
}

// js: session-titles.test.js:284
#[test]
fn configure_with_nothing_restores_the_defaults() {
    let _env = crate::env::scoped(&[("HOME", Some("/home/somebody"))]);
    let titles = SessionTitles::new(&json!({"enabled": true, "width": 30, "projectsDir": "/elsewhere"}));
    titles.configure(&Value::Null);
    assert!(!titles.enabled());
    assert_eq!(titles.width(), 18);
    assert_eq!(titles.projects_dir(), Some(PathBuf::from("/home/somebody/.claude/projects")));
}

// js: session-titles.test.js:292
#[test]
fn a_store_built_without_config_is_off() {
    assert!(!SessionTitles::new(&Value::Null).enabled());
}

// js: session-titles.test.js:297
#[test]
fn the_label_is_never_narrower_than_the_short_id() {
    assert_eq!(SessionTitles::new(&json!({"width": 2})).width(), 6);
}
