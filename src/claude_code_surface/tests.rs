use std::os::unix::fs::{PermissionsExt, symlink};

use regex_lite::Regex;
use serde_json::{Value, json};

use super::*;
use crate::advice_notice_state::stop_hook_turn;
use crate::support::TempDir;

#[track_caller]
fn matches(text: &str, pattern: &str) {
    assert!(Regex::new(pattern).unwrap().is_match(text), "no /{pattern}/ in {text:?}");
}

/// A session-advice reply; `over` replaces the defaults of `account`, `via`, `to`, `ask` and `enabled`.
fn adv(reason: &str, over: Value) -> Value {
    let field = |key: &str, fallback: Value| over.get(key).cloned().unwrap_or(fallback);
    let to = field("to", Value::Null);
    let recommendation = if to.is_null() { Value::Null } else { json!({"to": to, "reread": 4200}) };
    json!({
        "account": field("account", json!("A")), "via": field("via", json!("affinity")), "context": 4200,
        "advice": {"enabled": field("enabled", json!(true)), "ask": field("ask", json!(false))},
        "recommendation": recommendation, "reason": reason,
    })
}

fn quota() -> Value {
    json!({
        "accounts": [
            {"name": "A", "buckets": {"weeklyShared": {"utilization": 0.9}}},
            {"name": "B", "buckets": {"weeklyShared": {"utilization": 0.25}}},
            {"name": "C", "buckets": {"weeklyShared": null}},
        ],
        "aggregate": {"weeklyShared": {"utilization": 0.4}},
    })
}

// js: claude-code-surface.test.js:35
#[test]
fn the_status_line_shows_account_usage_and_an_advised_move() {
    let line = |advice: Value| render_status_line(&advice, &quota());
    assert_eq!(line(adv("in-band", json!({}))), "on A | A 90% · B 25% · C -");
    assert_eq!(line(adv("out-of-band", json!({"to": "B"}))), "on A | A 90% · B 25% · C - | move to B");
    assert_eq!(line(adv("disabled", json!({"enabled": false}))), "on A | A 90% · B 25% · C -");
    assert_eq!(
        line(adv("pinned-unavailable", json!({"via": "manual", "to": "B"}))),
        "on A (pinned) | A 90% · B 25% · C - | pinned account unavailable, move to B"
    );
    assert_eq!(
        line(adv("pinned-unavailable", json!({"via": "manual"}))),
        "on A (pinned) | A 90% · B 25% · C - | pinned account unavailable"
    );
}

// js: claude-code-surface.test.js:46
#[test]
fn without_the_sessions_account_the_line_shows_the_fleet() {
    let unknown = "session unknown | fleet 40% | A 90% · B 25% · C -";
    assert_eq!(render_status_line(&Value::Null, &quota()), unknown);
    assert_eq!(render_status_line(&adv("unknown-session", json!({"account": null})), &quota()), unknown);
    assert_eq!(render_status_line(&adv("in-band", json!({})), &Value::Null), "on A");
    assert_eq!(render_status_line(&Value::Null, &Value::Null), "teamrouter offline");
}

// js: claude-code-surface.test.js:54
#[test]
fn the_stop_hook_notices_each_transition_once() {
    let out = |to: &str| adv("out-of-band", json!({"to": to}));
    let dead =
        |account: &str, to: &str| adv("pinned-unavailable", json!({"account": account, "via": "manual", "to": to}));
    let cooldown = |account: &str| adv("cooldown", json!({"account": account, "via": "manual"}));
    let steps = [
        (out("B"), true),
        (out("B"), false),
        (out("C"), false),
        (adv("in-band", json!({})), false),
        (out("B"), true),
        (dead("B", "C"), true),
        (cooldown("B"), false),
        (dead("B", "C"), false),
        (dead("C", "D"), true),
        (cooldown("C"), false),
        (cooldown("D"), false),
        (cooldown("C"), false),
        (dead("C", "D"), true),
    ];
    let mut state = None;
    for (i, (advice, noticed)) in steps.iter().enumerate() {
        let (output, next) = stop_hook_output(advice, state.as_ref());
        assert_eq!(output.is_some(), *noticed, "step {}", i + 1);
        state = Some(next);
    }
    assert_eq!(state, Some(NoticeState { out_of_band: false, pinned_announced: Some("C".into()) }));
}

fn message(output: Option<Value>) -> String {
    output.unwrap()["systemMessage"].as_str().unwrap().to_string()
}

// js: claude-code-surface.test.js:80
#[test]
fn the_state_has_two_fields_and_the_notice_names_the_move() {
    let (first, state) = stop_hook_output(&adv("out-of-band", json!({"to": "B"})), None);
    assert_eq!(state, NoticeState { out_of_band: true, pinned_announced: None });
    assert_eq!(first.as_ref().unwrap().as_object().unwrap().keys().collect::<Vec<_>>(), ["systemMessage"]);
    matches(&message(first), r#"from "A" to "B".*4200 tokens.*teamrouter switch --session --to B,"#);
    let (pinned, _) = stop_hook_output(&adv("pinned-unavailable", json!({"via": "manual"})), None);
    matches(&message(pinned), r#"^teamrouter: the pinned account "A" cannot serve this session\..*--clear"#);
    let (quoted, _) = stop_hook_output(&adv("out-of-band", json!({"to": "bob (Acme)"})), None);
    matches(&message(quoted), r"teamrouter switch --session --to 'bob \(Acme\)',");
}

const EVIL: &str = "ev$(touch pwned)`touch pwned2`$HOME it's \"d\"\nnext";

/// A printed `teamrouter …` command as a POSIX shell parses it: its argv, with `teamrouter` stubbed.
fn shell_argv(command: &str, cwd: &std::path::Path) -> Vec<String> {
    let script = format!("teamrouter() {{ printf '%s\\0' \"$@\"; }}; {command}");
    let out = std::process::Command::new("sh").arg("-c").arg(script).current_dir(cwd).output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    text.split_terminator('\0').map(str::to_string).collect()
}

// js: claude-code-surface.test.js:98
#[test]
fn an_account_name_is_one_line_and_one_shell_word() {
    let clean = sanitize_text(EVIL);
    let dir = TempDir::new();
    let command = Regex::new(r"(teamrouter switch --session --to .+?)(?:, or keep|\. To keep)").unwrap();
    for ask in [false, true] {
        let advice = adv("out-of-band", json!({"account": EVIL, "to": EVIL, "ask": ask}));
        let out = stop_hook_output(&advice, None).0.unwrap();
        let text = out[if ask { "reason" } else { "systemMessage" }].as_str().unwrap();
        assert!(!text.contains('\n'), "{text:?}");
        let printed = &command.captures(text).unwrap()[1];
        assert_eq!(shell_argv(printed, dir.path()), ["switch", "--session", "--to", &clean]);
    }
    let sid = "3f2a1b9c-0000-4000-8000-000000000001";
    let report = move_command(&adv("out-of-band", json!({"to": EVIL})), Some(sid)).unwrap();
    assert_eq!(shell_argv(&report, dir.path()), ["switch", "--session", sid, "--to", &clean]);
    assert_eq!(move_command(&adv("in-band", json!({})), Some(sid)), None);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "no command substitution ran");
    let dead = adv("pinned-unavailable", json!({"account": EVIL, "via": "manual", "to": EVIL}));
    assert!(!message(stop_hook_output(&dead, None).0).contains('\n'));
    let both = adv("out-of-band", json!({"account": EVIL, "to": EVIL}));
    assert!(!render_status_line(&both, &quota()).contains('\n'));
}

// js: claude-code-surface.test.js:124
#[test]
fn router_moves_shows_no_move_and_clears_the_notice() {
    let moves = adv("router-moves", json!({}));
    assert_eq!(render_status_line(&moves, &quota()), "on A | A 90% · B 25% · C -");
    let held = NoticeState { out_of_band: true, pinned_announced: None };
    assert_eq!(stop_hook_output(&moves, Some(&held)), (None, NoticeState::default()));
}

// js: claude-code-surface.test.js:131
#[test]
fn with_advice_off_the_hook_is_silent_and_keeps_its_state() {
    let held = NoticeState { out_of_band: true, pinned_announced: Some("B".into()) };
    let off = adv("disabled", json!({"enabled": false}));
    assert_eq!(stop_hook_output(&off, Some(&held)), (None, held.clone()));
    assert_eq!(stop_hook_output(&Value::Null, None), (None, NoticeState::default()));
}

// js: claude-code-surface.test.js:139
#[test]
fn the_hook_blocks_only_for_an_out_of_band_move_with_ask() {
    let quiet = stop_hook_output(&adv("out-of-band", json!({"to": "B"})), None).0.unwrap();
    assert!(quiet.get("decision").is_none() && quiet.get("systemMessage").is_some());
    let asked = stop_hook_output(&adv("out-of-band", json!({"to": "B", "ask": true})), None).0.unwrap();
    assert_eq!(asked["decision"], "block");
    matches(
        asked["reason"].as_str().unwrap(),
        r"Ask the user whether to move it.*teamrouter switch --session --to B\..*teamrouter switch --session --stay",
    );
    assert!(asked.get("systemMessage").is_none());
    let dead = adv("pinned-unavailable", json!({"via": "manual", "to": "B", "ask": true}));
    let pinned = stop_hook_output(&dead, None).0.unwrap();
    assert!(pinned.get("decision").is_none());
    assert!(pinned["systemMessage"].is_string());
}

// js: claude-code-surface.test.js:151
#[test]
fn the_state_file_is_private_and_one_per_session() {
    let root = TempDir::new();
    let dir = root.join("teamclaude-advice");
    let id = "3f2a1b9c-0000-4000-8000-000000000001";
    let out = || adv("out-of-band", json!({"to": "B"}));
    let turn = |dir: &std::path::Path, id: &str, advice: Value| stop_hook_turn(dir, id, &advice).unwrap();
    assert!(turn(&dir, id, out()).is_some());
    assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
    let saved = std::fs::read(dir.join(format!("{id}.json"))).unwrap();
    assert_eq!(js::parse_bytes(&saved).unwrap(), json!({"outOfBand": true, "pinnedAnnounced": null}));
    assert_eq!(turn(&dir, id, out()), None, "the file remembers the notice");
    assert!(turn(&dir, "other-session", out()).is_some());

    assert_eq!(turn(&dir, "quiet-session", adv("in-band", json!({}))), None);
    assert!(!dir.join("quiet-session.json").exists());

    assert_eq!(turn(&dir, "../escape", out()), None);
    assert!(turn(&dir, "..", out()).is_some());
    assert!(dir.join("...json").is_file());

    let off = root.join("off");
    assert_eq!(turn(&off, id, adv("disabled", json!({"enabled": false}))), None);
    assert!(!off.exists());

    let open = root.join("open");
    std::fs::create_dir(&open).unwrap();
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
    symlink(root.join("victim"), open.join(format!("{id}.json"))).unwrap();
    std::fs::write(root.join("victim"), "keep").unwrap();
    assert_eq!(turn(&open, id, out()), None);
    assert_eq!(std::fs::read_to_string(root.join("victim")).unwrap(), "keep");
}
