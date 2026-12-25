use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

use serde_json::json;

use super::launcher_tests::result;
use super::layout::Layout;
use super::process::{Run, RunOptions, RunResult, join};
use super::service::*;
use crate::support::TempDir;

/// A layout below `home`, not the platform's: nothing here may touch a real unit.
pub(super) fn layout(home: &str, platform: &str) -> Layout {
    let root = join(home, "deploy");
    let linux = platform == "linux";
    Layout {
        platform: platform.into(),
        home: home.into(),
        kind: if linux { "systemd" } else { "launchd" }.into(),
        repo: join(&root, "repo"),
        releases: join(&root, "releases"),
        current: join(&root, "current"),
        previous: join(&root, "previous"),
        bin_dir: join(&root, "bin"),
        backups: join(&root, "backups"),
        metadata_file: join(&root, "deployment.json"),
        config_path: join(home, ".config/teamclaude.json"),
        service_file: if linux {
            join(home, "teamclaude.service")
        } else {
            join(home, "Library/LaunchAgents/com.karpeleslab.teamclaude.plist")
        },
        log_file: (!linux).then(|| join(home, "Library/Logs/teamclaude.log")),
        default_launcher: None,
        root,
    }
}

type Calls = Rc<RefCell<Vec<(String, RunOptions)>>>;
/// Every command run, with its arguments kept apart.
type Ran = Rc<RefCell<Vec<(String, Vec<String>, RunOptions)>>>;

/// Records every command and answers with the first canned result whose key the command line contains.
fn recorder(responses: Vec<(&'static str, RunResult)>) -> (Calls, Run) {
    let calls = Calls::default();
    let seen = calls.clone();
    let run: Run = Rc::new(move |command, argv, options| {
        let call = format!("{command} {}", argv.join(" "));
        seen.borrow_mut().push((call.clone(), options.clone()));
        Ok(responses.iter().find(|(key, _)| call.contains(key)).map_or_else(|| result(0, "", ""), |(_, r)| r.clone()))
    });
    (calls, run)
}

fn lines(calls: &Calls) -> Vec<String> {
    calls.borrow().iter().map(|(call, _)| call.clone()).collect()
}

fn adapter(layout: Layout, run: Run) -> ServiceAdapter {
    ServiceAdapter { run, sleep: Rc::new(|_| Box::pin(async {})), ..ServiceAdapter::new(layout) }
}

fn text(home: &TempDir) -> String {
    home.path().to_string_lossy().into_owned()
}

// js: deploy-service.test.js:44
#[test]
fn systemd_definition_is_boot_persistent_and_deployment_owned() {
    let l = layout("/root", "linux");
    let unit = render_systemd_service(&l, "/absolute/node");
    assert!(unit.contains(&format!("TeamClaude-Owner: {DEPLOYMENT_OWNER}")));
    assert!(unit.contains("WorkingDirectory=/root/deploy/current\n"));
    // The sample's command is the arguments of the script that picks the release's runtime (docs/differences.md).
    assert!(unit.contains(
        "ExecStart=/root/deploy/bin/teamclaude-run /absolute/node /root/deploy/current/src/index.js server --headless\n"
    ));
    assert!(unit.contains("Restart=always\n"));
    assert!(unit.contains("TimeoutStopSec=75\n"));
    assert!(unit.contains("Environment=TEAMCLAUDE_DISABLE_AUTOUPDATE=1\n"));
    assert!(unit.contains("WantedBy=multi-user.target\n"));
    assert!(is_deployment_owned_definition(&unit));
}

// js: deploy-service.test.js:57
#[test]
fn launch_agent_is_owner_marked_escaped_and_starts_at_login() {
    let l = layout("/Users/a&b", "darwin");
    let plist = render_launch_agent(&l, "/opt/homebrew/bin/node");
    let squeezed: String = plist.lines().map(str::trim).collect();
    assert!(squeezed.contains(&format!("<key>TeamClaudeOwner</key><string>{DEPLOYMENT_OWNER}</string>")));
    assert!(squeezed.contains("<key>RunAtLoad</key><true/>"));
    assert!(squeezed.contains("<key>KeepAlive</key><true/>"));
    assert!(plist.contains("/opt/homebrew/bin/node"));
    assert!(plist.contains("current/src/index.js"));
    assert!(plist.contains("a&amp;b"));
    assert!(plist.contains("TEAMCLAUDE_DISABLE_AUTOUPDATE"));
    assert!(is_deployment_owned_definition(&plist));
}

// js: deploy-service.test.js:70
#[test]
fn definition_validation_delegates_to_platform_validators() {
    let home = TempDir::new();
    let root = text(&home);
    let _env = crate::env::scoped(&[("TMPDIR", Some(&root))]);
    for (platform, command) in [("linux", "systemd-analyze verify "), ("darwin", "plutil -lint ")] {
        let l = layout(&root, platform);
        let definition =
            if platform == "linux" { render_systemd_service(&l, "/node") } else { render_launch_agent(&l, "/node") };
        let (calls, run) = recorder(vec![]);
        adapter(l, run).validate_definition(&definition).unwrap();
        assert!(lines(&calls)[0].starts_with(command), "{:?}", lines(&calls));
    }
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0, "the file that was validated is removed");
}

// js: deploy-service.test.js:84
#[test]
fn systemd_install_separates_enable_from_start_and_reports_state() {
    let home = TempDir::new();
    let l = layout(&text(&home), "linux");
    let (calls, run) =
        recorder(vec![("is-enabled", result(0, "enabled\n", "")), ("is-active", result(0, "active\n", ""))]);
    let service = adapter(l.clone(), run);
    let unit = render_systemd_service(&l, "/node");
    service.install(&unit).unwrap();
    service.start().unwrap();
    assert_eq!(
        lines(&calls),
        ["systemctl daemon-reload", "systemctl enable teamclaude.service", "systemctl start teamclaude.service",]
    );
    assert_eq!(std::fs::read_to_string(&l.service_file).unwrap(), unit);
    assert_eq!(
        service.status().unwrap(),
        json!({ "kind": "systemd", "installed": true, "enabled": true, "running": true, "detail": "active" })
    );
}

// js: deploy-service.test.js:107
#[tokio::test(flavor = "local")]
async fn systemd_stop_and_restart_allow_for_timeout_stop_sec_before_the_cli_gives_up() {
    let home = TempDir::new();
    let (calls, run) = recorder(vec![]);
    let service = adapter(layout(&text(&home), "linux"), run);
    service.stop().await.unwrap();
    service.restart().await.unwrap();
    assert_eq!(lines(&calls), ["systemctl stop teamclaude.service", "systemctl restart teamclaude.service"]);
    for (_, options) in calls.borrow().iter() {
        assert_eq!(options.timeout_ms, Some(120_000.0));
    }
}

// js: deploy-service.test.js:122
#[test]
fn main_pid_reads_tell_no_process_unreadable_and_a_live_pid_apart() {
    let home = TempDir::new();
    let calls = Ran::default();
    let answer = Rc::new(RefCell::new(result(0, "0\n", "")));
    let (seen, current) = (calls.clone(), answer.clone());
    let run: Run = Rc::new(move |command, argv, options| {
        seen.borrow_mut().push((command.into(), argv.to_vec(), options.clone()));
        Ok(current.borrow().clone())
    });
    let service = adapter(layout(&text(&home), "linux"), run);
    assert_eq!(service.main_pid().unwrap(), MainPid::Pid(0));
    *answer.borrow_mut() = result(1, "", "D-Bus timeout");
    assert_eq!(service.main_pid().unwrap(), MainPid::Unreadable);
    *answer.borrow_mut() = result(0, "4321\n", "");
    assert_eq!(service.main_pid().unwrap(), MainPid::Pid(4321));
    assert_eq!(calls.borrow()[0].1, ["show", "-p", "MainPID", "--value", "teamclaude.service"]);
    assert_eq!(calls.borrow()[0].2.timeout_ms, Some(3_000.0));
}

const ACTIVATING: &str = "ActiveState=activating\nSubState=start\nJob=42 /org/freedesktop/systemd1/job/42\n";
const ACTIVE: &str = "ActiveState=active\nSubState=running\nJob=\n";
const FAILED: &str = "ActiveState=failed\nSubState=failed\nJob=\n";
const AUTO_RESTART: &str = "ActiveState=activating\nSubState=auto-restart\nJob=\n";

struct TimedOut {
    calls: Rc<RefCell<Vec<String>>>,
    sleeps: Rc<Cell<u32>>,
    shown: Rc<RefCell<VecDeque<RunResult>>>,
    service: ServiceAdapter,
    _home: TempDir,
}

/// A restart that outlives its deadline, then `systemctl show` answering each of `states` in turn.
fn timed_out(states: Vec<RunResult>) -> TimedOut {
    let home = TempDir::new();
    let calls: Rc<RefCell<Vec<String>>> = Rc::default();
    let sleeps = Rc::new(Cell::new(0));
    let shown = Rc::new(RefCell::new(VecDeque::from(states)));
    let (seen, states, slept) = (calls.clone(), shown.clone(), sleeps.clone());
    let run: Run = Rc::new(move |command, argv, _| {
        seen.borrow_mut().push(format!("{command} {}", argv.join(" ")));
        Ok(match argv[0].as_str() {
            "restart" => RunResult { timed_out: true, ..result(1, "", "timed out") },
            "show" => states.borrow_mut().pop_front().unwrap(),
            _ => result(0, "", ""),
        })
    });
    let mut service = adapter(layout(&text(&home), "linux"), run);
    service.sleep = Rc::new(move |_| {
        slept.set(slept.get() + 1);
        Box::pin(async {})
    });
    TimedOut { calls, sleeps, shown, service, _home: home }
}

fn show(state: &str) -> RunResult {
    result(0, state, "")
}

// js: deploy-service.test.js:141
#[tokio::test(flavor = "local")]
async fn a_timed_out_restart_is_followed_until_the_unit_is_active() {
    let f = timed_out(vec![show(ACTIVATING), show(ACTIVE)]);
    f.service.restart().await.unwrap();
    assert_eq!(
        *f.calls.borrow(),
        [
            "systemctl restart teamclaude.service",
            "systemctl show -p ActiveState,SubState,Job teamclaude.service",
            "systemctl show -p ActiveState,SubState,Job teamclaude.service",
        ]
    );
    assert_eq!(f.sleeps.get(), 1);
}

// js: deploy-service.test.js:174
#[tokio::test(flavor = "local")]
async fn a_timed_out_restart_that_settles_failed_reports_the_final_state() {
    let f = timed_out(vec![show(FAILED)]);
    let error = f.service.restart().await.unwrap_err();
    assert!(error.message.contains("final state failed/failed"), "{}", error.message);
}

// js: deploy-service.test.js:188
#[tokio::test(flavor = "local")]
async fn an_auto_restart_sample_is_not_treated_as_a_final_state() {
    let f = timed_out(vec![show(AUTO_RESTART), show(ACTIVE)]);
    f.service.restart().await.unwrap();
    assert!(f.shown.borrow().is_empty());
    assert_eq!(f.sleeps.get(), 1);
}

// js: deploy-service.test.js:209
#[tokio::test(flavor = "local")]
async fn an_auto_restart_sample_that_ends_failed_is_a_known_failure() {
    let f = timed_out(vec![show(AUTO_RESTART), show(FAILED)]);
    let error = f.service.restart().await.unwrap_err();
    assert!(!error.is(SERVICE_STATE_UNKNOWN));
    assert!(error.message.contains("final state failed/failed"), "{}", error.message);
}

// js: deploy-service.test.js:229
#[tokio::test(flavor = "local")]
async fn a_restart_whose_state_never_settles_reports_state_unknown() {
    let home = TempDir::new();
    let run: Run = Rc::new(|_, argv, _| {
        Ok(match argv[0].as_str() {
            "restart" => RunResult { timed_out: true, ..result(1, "", "timed out") },
            "show" => result(1, "", "D-Bus timeout"),
            _ => result(0, "", ""),
        })
    });
    let error = adapter(layout(&text(&home), "linux"), run).restart().await.unwrap_err();
    assert_eq!(error.name, "ServiceStateUnknownError");
    assert!(error.is("SERVICE_STATE_UNKNOWN"));
}

// js: deploy-service.test.js:245
#[tokio::test(flavor = "local")]
async fn launch_agent_stop_start_restart_status_and_logs_use_the_user_domain() {
    let home = TempDir::new();
    let l = layout(&text(&home), "darwin");
    let (calls, run) = recorder(vec![("launchctl print", result(0, "state = running\n\tpid = 4242\n", ""))]);
    let mut service = adapter(l.clone(), run);
    service.uid = 501;
    std::fs::create_dir_all(home.join("Library/LaunchAgents")).unwrap();
    std::fs::write(&l.service_file, render_launch_agent(&l, "/node")).unwrap();
    service.stop().await.unwrap();
    service.start().unwrap();
    service.restart().await.unwrap();
    let status = service.status().unwrap();
    service.logs(25.0, false).unwrap();
    assert_eq!(
        status,
        json!({
            "kind": "launchd", "installed": true, "enabled": true, "running": true, "pid": "4242",
            "detail": "loaded",
        })
    );
    assert_eq!(
        lines(&calls),
        [
            "launchctl bootout gui/501/com.karpeleslab.teamclaude".to_string(),
            format!("launchctl bootstrap gui/501 {}", l.service_file),
            "launchctl kickstart -k gui/501/com.karpeleslab.teamclaude".to_string(),
            "launchctl print gui/501/com.karpeleslab.teamclaude".to_string(),
            format!("tail -n 25 {}", l.log_file.unwrap()),
        ]
    );
}

// js: deploy-service.test.js:272
#[test]
fn backup_records_hash_running_state_and_whether_uninstall_may_restore_it() {
    let home = TempDir::new();
    let l = layout(&text(&home), "linux");
    let npm_unit = "[Service]\nExecStart=/node /usr/local/bin/teamclaude server --headless\n";
    std::fs::write(&l.service_file, npm_unit).unwrap();
    let (_, run) = recorder(vec![("is-active", result(0, "active\n", ""))]);
    let mut service = adapter(l.clone(), run);
    service.now = Rc::new(|| crate::js::date::utc(2026, 8, 27, 10, 30, 3, 0));
    let backup = service.backup_existing().unwrap().unwrap();
    assert_eq!(backup.contents.as_deref(), Some(npm_unit));
    assert!(backup.sha256.len() == 64 && backup.sha256.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(backup.was_running);
    assert!(backup.restore_on_uninstall);
    assert_eq!(service.validate_backup(&backup).unwrap().contents.as_deref(), Some(npm_unit));

    let git_unit = format!("[Service]\nExecStart=/node {}/src/index.js server --headless\n", l.current);
    std::fs::write(&l.service_file, git_unit).unwrap();
    assert!(!service.backup_existing().unwrap().unwrap().restore_on_uninstall);
}

// js: deploy-service.test.js:294
#[test]
fn owned_definition_removal_refuses_an_operator_owned_file() {
    let home = TempDir::new();
    let l = layout(&text(&home), "linux");
    let operator = "[Service]\nExecStart=/operator/teamclaude\n";
    std::fs::write(&l.service_file, operator).unwrap();
    let (calls, run) = recorder(vec![]);
    let error = adapter(l.clone(), run).remove_owned_definition().unwrap_err();
    assert!(error.message.contains("not deployment-owned"), "{}", error.message);
    assert_eq!(std::fs::read_to_string(&l.service_file).unwrap(), operator);
    assert!(calls.borrow().is_empty());
}

// js: deploy-service.test.js:306
#[test]
fn service_backup_and_removal_never_follow_a_service_definition_symlink() {
    let home = TempDir::new();
    let l = layout(&text(&home), "linux");
    let target = home.write("operator-owned-target", render_systemd_service(&l, "/node"));
    std::os::unix::fs::symlink(&target, &l.service_file).unwrap();
    let (calls, run) = recorder(vec![]);
    let service = adapter(l, run);
    for error in [service.backup_existing().unwrap_err(), service.remove_owned_definition().unwrap_err()] {
        assert!(error.message.contains("regular file"), "{}", error.message);
    }
    assert!(std::fs::read_to_string(&target).unwrap().contains("TeamClaude-Owner"));
    assert!(calls.borrow().is_empty());
}

// js: deploy-service.test.js:321
#[test]
fn systemd_logs_follow_by_default_and_use_no_pager_for_finite_output() {
    let home = TempDir::new();
    let (calls, run) = recorder(vec![]);
    let service = adapter(layout(&text(&home), "linux"), run);
    service.logs(100.0, true).unwrap();
    service.logs(20.0, false).unwrap();
    assert_eq!(
        lines(&calls),
        [
            "journalctl --unit teamclaude.service --lines 100 --follow",
            "journalctl --unit teamclaude.service --lines 20 --no-pager",
        ]
    );
    assert!(calls.borrow().iter().all(|(_, options)| options.inherit));
}

/// `WorkingDirectory=` takes the rest of the line as it is: quotes would be a part of the path (checked against systemd
/// 249 with `systemd-analyze verify`). `%` starts a specifier in every value, `$` a variable in the arguments.
#[test]
fn paths_are_written_the_way_each_directive_reads_them() {
    let mut l = layout("/srv/a b\"c%h$X", "linux");
    let unit = render_systemd_service(&l, "/opt/n$1/node");
    assert!(unit.contains("\nWorkingDirectory=/srv/a b\"c%%h$X/deploy/current\n"), "{unit}");
    let script = "\"/srv/a b\\\"c%%h$X/deploy/bin/teamclaude-run\"";
    let entry = "\"/srv/a b\\\"c%%h$$X/deploy/current/src/index.js\"";
    assert!(unit.contains(&format!("\nExecStart={script} /opt/n$$1/node {entry} server --headless\n")), "{unit}");
    let config = "\nEnvironment=\"TEAMCLAUDE_CONFIG=/srv/a b\\\"c%%h$X/.config/teamclaude.json\"\n";
    assert!(unit.contains(config), "{unit}");
    // Nothing to escape in the paths a deployment has.
    l = layout("/root", "linux");
    assert!(!render_systemd_service(&l, "/usr/bin/node").contains(['"', '%', '$', '\\']));
}

#[test]
fn a_restored_definition_starts_at_boot_only_if_it_did_before() {
    for (enabled, running) in [(true, true), (true, false), (false, true), (false, false)] {
        let home = TempDir::new();
        let l = layout(&text(&home), "linux");
        std::fs::write(&l.service_file, "[Service]\nExecStart=/before\n").unwrap();
        let (calls, run) = recorder(vec![
            ("is-enabled", if enabled { result(0, "enabled\n", "") } else { result(1, "disabled\n", "") }),
            ("is-active", if running { result(3, "activating\n", "") } else { result(3, "inactive\n", "") }),
        ]);
        let service = adapter(l.clone(), run);
        let backup = service.backup_existing().unwrap().unwrap();
        assert_eq!((backup.was_enabled, backup.was_running), (Some(enabled), running));
        // The Node version reads the metadata too, and refuses it for a field it knows of another type only.
        assert_eq!(backup.to_value()["wasEnabled"], enabled);
        assert_eq!(Backup::from_value(&backup.to_value()).unwrap().was_enabled, Some(enabled));
        service.install(&render_systemd_service(&l, "/node")).unwrap();
        calls.borrow_mut().clear();
        service.restore(Some(&backup)).unwrap();
        assert_eq!(std::fs::read_to_string(&l.service_file).unwrap(), "[Service]\nExecStart=/before\n");
        let started = ["systemctl reset-failed teamclaude.service", "systemctl start teamclaude.service"];
        let mut expected = vec!["systemctl daemon-reload"];
        expected.extend(started.iter().filter(|_| running));
        expected.push(if enabled {
            "systemctl enable teamclaude.service"
        } else {
            "systemctl disable teamclaude.service"
        });
        assert_eq!(lines(&calls), expected);
    }
    // None before: the boot link of the one that goes is taken away with it.
    let home = TempDir::new();
    let l = layout(&text(&home), "linux");
    std::fs::write(&l.service_file, render_systemd_service(&l, "/node")).unwrap();
    let (calls, run) = recorder(vec![]);
    adapter(l.clone(), run).restore(None).unwrap();
    assert_eq!(lines(&calls), ["systemctl disable teamclaude.service", "systemctl daemon-reload"]);
    assert!(!std::path::Path::new(&l.service_file).exists());
}
