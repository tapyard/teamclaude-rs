use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

use super::*;
use crate::deploy::process::RunResult;
use crate::support::TempDir;

fn result(code: i32, stdout: &str, stderr: &str) -> RunResult {
    RunResult { code, stdout: stdout.into(), stderr: stderr.into(), timed_out: false }
}

type Calls = Rc<RefCell<Vec<String>>>;

/// Records every command a call would run and answers each with a canned result: a list answers successive
/// matching calls in turn, then repeats its last entry.
fn recorder(answers: Vec<(&'static str, Vec<RunResult>)>) -> (Calls, Run) {
    let calls = Calls::default();
    let seen = calls.clone();
    let answers: RefCell<Vec<(&str, VecDeque<RunResult>)>> =
        RefCell::new(answers.into_iter().map(|(k, v)| (k, v.into())).collect());
    let run: Run = Rc::new(move |command, argv, _| {
        let call = format!("{command} {}", argv.join(" "));
        seen.borrow_mut().push(call.clone());
        let mut answers = answers.borrow_mut();
        Ok(answers.iter_mut().find(|(k, _)| call.contains(*k)).map_or_else(
            || result(0, "", ""),
            |(_, list)| if list.len() > 1 { list.pop_front().unwrap() } else { list[0].clone() },
        ))
    });
    (calls, run)
}

/// What `launchctl print` answers once launchd has no such label, and while it still has one.
fn not_loaded() -> RunResult {
    let stderr = format!("Bad request.\nCould not find service \"{LABEL}\" in domain for user gui: 501");
    result(113, "", &stderr)
}

fn loaded() -> RunResult {
    result(0, &format!("gui/501/{LABEL} = {{\n\tstate = running\n\tpid = 4242\n}}\n"), "")
}

/// `launchctl bootstrap` racing an agent launchd has not finished removing.
fn eio() -> RunResult {
    result(5, "", "Bootstrap failed: 5: Input/output error\nTry re-running the command as root for richer errors.")
}

/// A clock that moves only when the code under test sleeps, so a wait is asserted by what was slept.
#[derive(Clone, Default)]
struct FakeClock {
    time: Rc<Cell<f64>>,
    slept: Rc<RefCell<Vec<f64>>>,
}

fn exec(node: &str, entry: &str) -> Exec {
    Exec { node: node.into(), entry: Some(entry.into()) }
}

/// Options that touch nothing but `home`: no real service manager, no ambient XDG_CONFIG_HOME.
fn options(kind: &'static str, home: &str, run: Run, clock: &FakeClock, exec: Exec) -> ServiceOptions {
    let (time, slept, now) = (clock.time.clone(), clock.slept.clone(), clock.time.clone());
    ServiceOptions {
        kind: Some(kind),
        home: home.into(),
        platform: if kind == "launchd" { "darwin" } else { "linux" }.into(),
        exec,
        run,
        config_path: None,
        log: Rc::new(|_| {}),
        xdg_config: None,
        uid: 501,
        sleep: Rc::new(move |ms| {
            slept.borrow_mut().push(ms);
            time.set(time.get() + ms);
            assert!(time.get() <= 10.0 * LAUNCHD_UNLOAD_WAIT_MS, "the wait has no cap");
            Box::pin(async {})
        }),
        now: Rc::new(move || now.get()),
    }
}

fn text(home: &TempDir) -> String {
    home.path().to_string_lossy().into_owned()
}

// js: service.test.js:48
#[test]
fn service_kind_follows_the_platform() {
    assert_eq!(service_kind("darwin"), Some("launchd"));
    assert_eq!(service_kind("linux"), Some("systemd"));
    assert_eq!(service_kind("win32"), None);
}

// js: service.test.js:54
#[test]
fn unit_files_land_in_the_per_user_locations() {
    assert_eq!(launch_agent_path("/Users/x"), format!("/Users/x/Library/LaunchAgents/{LABEL}.plist"));
    assert_eq!(systemd_unit_path("/home/x", None), "/home/x/.config/systemd/user/teamclaude.service");
    assert_eq!(systemd_unit_path("/home/x", Some("/cfg")), "/cfg/systemd/user/teamclaude.service");
    assert_eq!(log_path("/Users/x", "darwin"), "/Users/x/Library/Logs/teamclaude.log");
}

// js: service.test.js:64
#[test]
fn resolve_exec_prefers_a_path_symlink_over_the_versioned_real_path() {
    let resolved = resolve_exec(ResolveExec {
        exec_path: "/opt/homebrew/Cellar/node/26.5.0_1/bin/node",
        argv1: Some("/opt/homebrew/bin/teamclaude"),
        path_env: "/usr/bin:/opt/homebrew/bin",
        exists: &|p| p == "/opt/homebrew/bin/node",
        is_launcher: &|_, _| false,
        realpath: &|p| {
            Some(if p == "/opt/homebrew/bin/node" {
                "/opt/homebrew/Cellar/node/26.5.0_1/bin/node".into()
            } else {
                p.into()
            })
        },
    });
    assert_eq!(resolved, exec("/opt/homebrew/bin/node", "/opt/homebrew/bin/teamclaude"));
}

// js: service.test.js:76
#[test]
fn resolve_exec_keeps_the_real_path_when_no_path_entry_matches_it() {
    let resolved = resolve_exec(ResolveExec {
        exec_path: "/usr/local/n/versions/node/24/bin/node",
        argv1: Some("/usr/local/bin/teamclaude"),
        path_env: "/usr/bin",
        exists: &|_| false,
        is_launcher: &|_, _| false,
        realpath: &|p| Some(p.into()),
    });
    assert_eq!(resolved.node, "/usr/local/n/versions/node/24/bin/node");
}

// js: service.test.js:88
#[test]
fn resolve_exec_ignores_a_path_node_that_is_a_different_binary() {
    let resolved = resolve_exec(ResolveExec {
        exec_path: "/opt/homebrew/Cellar/node/26.5.0_1/bin/node",
        argv1: Some("/x/teamclaude"),
        path_env: "/usr/bin",
        exists: &|_| true,
        is_launcher: &|_, _| false,
        realpath: &|p| Some(if p == "/usr/bin/node" { "/usr/bin/node-18".into() } else { p.into() }),
    });
    assert_eq!(resolved.node, "/opt/homebrew/Cellar/node/26.5.0_1/bin/node");
}

// js: service.test.js:101
#[test]
fn the_service_path_covers_both_binaries_and_the_system_directories() {
    let path = service_path(&exec("/opt/homebrew/bin/node", "/opt/homebrew/bin/teamclaude"), "/Users/x", |_| false);
    assert!(path.starts_with("/opt/homebrew/bin:"));
    assert!(path.contains("/usr/bin"));
    assert_eq!(path.split(':').filter(|d| *d == "/opt/homebrew/bin").count(), 1);
    assert!(!path.contains(".local"));
}

// js: service.test.js:115
#[test]
fn the_service_path_includes_local_bin_when_that_directory_exists() {
    let exec = exec("/opt/homebrew/bin/node", "/opt/homebrew/bin/teamclaude");
    let path = service_path(&exec, "/Users/x", |d| d == "/Users/x/.local/bin");
    let dirs: Vec<&str> = path.split(':').collect();
    assert_eq!(dirs.last(), Some(&"/Users/x/.local/bin"));
    assert_eq!(dirs.iter().filter(|d| **d == "/Users/x/.local/bin").count(), 1);
}

// js: service.test.js:125
#[test]
fn the_service_path_omits_local_bin_when_that_directory_is_absent() {
    let path = service_path(&exec("/usr/bin/node", "/usr/bin/teamclaude"), "/home/x", |_| false);
    assert!(!path.contains(".local"));
}

fn squeezed(text: &str) -> String {
    text.lines().map(str::trim).collect()
}

// js: service.test.js:133
#[test]
fn the_launch_agent_asks_for_restart_on_exit_and_headless_mode() {
    let exec = exec("/opt/homebrew/bin/node", "/opt/homebrew/bin/teamclaude");
    let plist = squeezed(&render_launch_agent(
        &exec,
        "/Users/x/Library/Logs/teamclaude.log",
        "/opt/homebrew/bin:/usr/bin",
        None,
    ));
    assert!(plist.contains("<key>Label</key><string>com.karpeleslab.teamclaude</string>"));
    assert!(plist.contains("<string>server</string><string>--headless</string>"));
    assert!(plist.contains("<key>KeepAlive</key><true/>"));
    assert!(plist.contains("<key>RunAtLoad</key><true/>"));
    assert!(plist.contains("<key>ProcessType</key><string>Standard</string>"));
    assert!(plist.contains("<key>PATH</key><string>/opt/homebrew/bin:/usr/bin</string>"));
}

// js: service.test.js:149
#[test]
fn paths_with_xml_metacharacters_are_escaped_not_injected() {
    let plist = render_launch_agent(&exec("/n", "/opt/a&b/<teamclaude>"), "/l", "/p", None);
    assert!(plist.contains("&amp;b/&lt;teamclaude&gt;"));
    assert!(!plist.contains("/opt/a&b/<teamclaude>"));
}

// js: service.test.js:157
#[test]
fn the_systemd_unit_restarts_and_starts_at_login() {
    let unit = render_systemd_unit(&exec("/usr/bin/node", "/usr/bin/teamclaude"), "/usr/bin", None).unwrap();
    assert!(unit.contains("ExecStart=\"/usr/bin/node\" \"/usr/bin/teamclaude\" server --headless"));
    assert!(unit.contains("Restart=always"));
    assert!(unit.contains("WantedBy=default.target"));
    assert!(unit.contains("Environment=\"PATH=/usr/bin\""));
}

// js: service.test.js:167
#[test]
fn an_optional_config_path_is_carried_into_both_unit_formats() {
    let exec = exec("/n", "/e");
    let config = Some("/cfg/teamclaude.json");
    let plist = squeezed(&render_launch_agent(&exec, "/l", "/p", config));
    assert!(plist.contains("TEAMCLAUDE_CONFIG</key><string>/cfg/teamclaude.json"));
    let unit = render_systemd_unit(&exec, "/p", config).unwrap();
    assert!(unit.contains("Environment=\"TEAMCLAUDE_CONFIG=/cfg/teamclaude.json\""));
}

// js: service.test.js:176
#[test]
fn systemd_unit_values_are_quoted_systemd_style() {
    assert_eq!(systemd_quote("/opt/my tools/node").unwrap(), "\"/opt/my tools/node\"");
    assert_eq!(systemd_quote("/o\"p\\t").unwrap(), "\"/o\\\"p\\\\t\"");
    let exec = exec("/opt/my tools/node", "/home/o\"brien/tc");
    let unit = render_systemd_unit(&exec, "/opt/my tools:/usr/bin", Some("/home/o\"brien/cfg.json")).unwrap();
    let has = |line: &str| unit.lines().any(|l| l == line);
    assert!(has("ExecStart=\"/opt/my tools/node\" \"/home/o\\\"brien/tc\" server --headless"), "{unit}");
    assert!(has("Environment=\"PATH=/opt/my tools:/usr/bin\""), "{unit}");
    assert!(has("Environment=\"TEAMCLAUDE_CONFIG=/home/o\\\"brien/cfg.json\""), "{unit}");
}

// js: service.test.js:188
#[test]
fn a_control_character_in_any_unit_path_is_refused_not_written() {
    let base = exec("/n", "/e");
    let injected = Some("/cfg.json\nExecStartPre=/bin/evil");
    for unit in [
        render_systemd_unit(&base, "/p", injected),
        render_systemd_unit(&exec("/n", "/e\r"), "/p", None),
        render_systemd_unit(&exec("/n\tx", "/e"), "/p", None),
        render_systemd_unit(&base, "/p\n[Service]\nUser=root", None),
    ] {
        let error = unit.unwrap_err();
        assert!(error.message.contains("control character"), "{}", error.message);
    }
}

// js: service.test.js:200
#[tokio::test(flavor = "local")]
async fn installing_on_launchd_writes_the_plist_and_loads_it() {
    let home = TempDir::new();
    let (calls, run) = recorder(vec![("print", vec![not_loaded()])]);
    let clock = FakeClock::default();
    let exec = exec("/opt/homebrew/bin/node", "/opt/homebrew/bin/teamclaude");
    let outcome = install_service(&options("launchd", &text(&home), run, &clock, exec)).await.unwrap();
    assert!(outcome.ok);
    assert!(std::fs::read_to_string(launch_agent_path(&text(&home))).unwrap().contains("teamclaude"));
    // bootout before bootstrap: bootstrap fails outright if the label is loaded.
    let calls = calls.borrow();
    assert_eq!(calls[0], format!("launchctl bootout gui/501/{LABEL}"));
    assert_eq!(calls[1], format!("launchctl print gui/501/{LABEL}"));
    assert!(calls[2].starts_with("launchctl bootstrap gui/501 "));
    assert_eq!(calls.len(), 3);
    assert!(clock.slept.borrow().is_empty());
}

fn verbs(calls: &Calls) -> Vec<String> {
    calls.borrow().iter().map(|c| c.split(' ').take(2).collect::<Vec<_>>().join(" ")).collect()
}

fn bootstraps(calls: &Calls) -> usize {
    calls.borrow().iter().filter(|c| c.starts_with("launchctl bootstrap")).count()
}

/// A launchd install in a temporary HOME with these canned answers.
async fn launchd_install(answers: Vec<(&'static str, Vec<RunResult>)>) -> (ServiceResult, Calls, FakeClock) {
    let home = TempDir::new();
    let (calls, run) = recorder(answers);
    let clock = FakeClock::default();
    let outcome = install_service(&options("launchd", &text(&home), run, &clock, exec("/n", "/e"))).await.unwrap();
    (outcome, calls, clock)
}

// js: service.test.js:226
#[tokio::test(flavor = "local")]
async fn a_reinstall_waits_for_launchd_to_let_go_of_the_old_agent_before_loading_the_new_one() {
    let (outcome, calls, clock) = launchd_install(vec![("print", vec![loaded(), loaded(), not_loaded()])]).await;
    assert!(outcome.ok);
    assert_eq!(
        verbs(&calls),
        ["launchctl bootout", "launchctl print", "launchctl print", "launchctl print", "launchctl bootstrap",]
    );
    assert_eq!(clock.slept.borrow().len(), 2);
}

// js: service.test.js:246
#[tokio::test(flavor = "local")]
async fn a_bootstrap_that_answers_eio_is_retried_after_a_pause() {
    let answers = vec![("print", vec![not_loaded()]), ("bootstrap", vec![eio(), result(0, "", "")])];
    let (outcome, calls, clock) = launchd_install(answers).await;
    assert!(outcome.ok);
    assert_eq!(bootstraps(&calls), 2);
    assert_eq!(clock.slept.borrow().len(), 1);
}

// js: service.test.js:265
#[tokio::test(flavor = "local")]
async fn the_wait_for_the_old_agent_is_bounded_and_eio_on_every_attempt_fails_loudly() {
    let home = TempDir::new();
    let (calls, inner) = recorder(vec![("print", vec![loaded()]), ("bootstrap", vec![eio()])]);
    let clock = FakeClock::default();
    let waited: Rc<Cell<Option<f64>>> = Rc::default();
    let (at, time) = (waited.clone(), clock.time.clone());
    let run: Run = Rc::new(move |command, argv, options| {
        if argv[0] == "bootstrap" && at.get().is_none() {
            at.set(Some(time.get()));
        }
        inner(command, argv, options)
    });
    let outcome = install_service(&options("launchd", &text(&home), run, &clock, exec("/n", "/e"))).await.unwrap();
    assert!(!outcome.ok);
    let waited = waited.get().unwrap();
    assert!(waited >= LAUNCHD_UNLOAD_WAIT_MS, "bootstrapped after {waited} ms");
    assert!(waited < LAUNCHD_UNLOAD_WAIT_MS + 1000.0, "bootstrapped after {waited} ms");
    assert_eq!(bootstraps(&calls), 3);
    let error = outcome.error.unwrap();
    assert!(error.starts_with("Bootstrap failed: 5: Input/output error (tried 3 times)"), "{error}");
    assert!(!error.contains("as root"));
    assert!(error.contains("teamclaude service install"));
}

// js: service.test.js:293
#[tokio::test(flavor = "local")]
async fn a_bootstrap_failure_other_than_eio_is_reported_at_once_without_a_retry() {
    let failure = result(2, "", "Bootstrap failed: 2: No such file or directory");
    let answers = vec![("print", vec![not_loaded()]), ("bootstrap", vec![failure])];
    let (outcome, calls, clock) = launchd_install(answers).await;
    assert!(!outcome.ok);
    assert_eq!(outcome.error.as_deref(), Some("Bootstrap failed: 2: No such file or directory"));
    assert_eq!(bootstraps(&calls), 1);
    assert!(clock.slept.borrow().is_empty());
}

// js: service.test.js:313
#[tokio::test(flavor = "local")]
async fn a_failed_load_is_reported_as_a_failure_not_a_silent_success() {
    let failure = result(5, "", "Load failed: 5: Input/output error");
    let answers = vec![("print", vec![not_loaded()]), ("bootstrap", vec![failure])];
    let (outcome, _, _) = launchd_install(answers).await;
    assert!(!outcome.ok);
    assert!(outcome.error.unwrap().contains("Load failed"));
}

async fn systemd_install(home: &TempDir, run: Run, xdg: Option<String>) -> ServiceResult {
    let exec = exec("/usr/bin/node", "/usr/bin/teamclaude");
    let mut options = options("systemd", &text(home), run, &FakeClock::default(), exec);
    options.xdg_config = xdg;
    install_service(&options).await.unwrap()
}

// js: service.test.js:334
#[tokio::test(flavor = "local")]
async fn installing_on_systemd_reloads_the_daemon_enables_the_unit_and_restarts_it() {
    let home = TempDir::new();
    let (calls, run) = recorder(vec![]);
    assert!(systemd_install(&home, run, None).await.ok);
    let unit = std::fs::read_to_string(systemd_unit_path(&text(&home), None)).unwrap();
    assert!(unit.contains("ExecStart="));
    assert_eq!(
        *calls.borrow(),
        [
            "systemctl --user daemon-reload",
            "systemctl --user enable teamclaude.service",
            "systemctl --user restart teamclaude.service",
        ]
    );
}

// js: service.test.js:358
#[tokio::test(flavor = "local")]
async fn a_failed_systemd_restart_is_reported_as_a_failure_not_a_silent_success() {
    let home = TempDir::new();
    let (_, run) = recorder(vec![("restart", vec![result(1, "", "Job for teamclaude.service failed.")])]);
    let outcome = systemd_install(&home, run, None).await;
    assert!(!outcome.ok);
    assert!(outcome.error.unwrap().contains("Job for teamclaude.service failed"));
}

// js: service.test.js:376
#[tokio::test(flavor = "local")]
async fn the_systemd_unit_follows_xdg_config_home_when_one_is_set() {
    let home = TempDir::new();
    let xdg = text(&home) + "/xdg";
    let (_, run) = recorder(vec![]);
    let outcome = systemd_install(&home, run, Some(xdg.clone())).await;
    assert!(outcome.ok);
    let file = outcome.file.unwrap();
    assert_eq!(file, format!("{xdg}/systemd/user/teamclaude.service"));
    assert!(std::fs::read_to_string(file).unwrap().contains("ExecStart="));
}

// js: service.test.js:393
#[tokio::test(flavor = "local")]
async fn uninstall_unloads_before_deleting_the_unit_file() {
    let home = TempDir::new();
    let (calls, run) = recorder(vec![("print", vec![not_loaded()])]);
    let options = options("launchd", &text(&home), run, &FakeClock::default(), exec("/n", "/e"));
    install_service(&options).await.unwrap();
    calls.borrow_mut().clear();
    assert!(uninstall_service(&options).unwrap().ok);
    assert!(calls.borrow()[0].contains("launchctl bootout"));
    assert!(!std::path::Path::new(&launch_agent_path(&text(&home))).exists());
}

// js: service.test.js:411
#[tokio::test(flavor = "local")]
async fn simple_service_install_and_uninstall_preserve_deployment_owned_definitions() {
    for kind in ["launchd", "systemd"] {
        let home = TempDir::new();
        let file =
            if kind == "launchd" { launch_agent_path(&text(&home)) } else { systemd_unit_path(&text(&home), None) };
        let definition = if kind == "launchd" {
            "<key>TeamClaudeOwner</key>\n<string>teamclaude-git-deploy-v1</string>\n"
        } else {
            "# TeamClaude-Owner: teamclaude-git-deploy-v1\n[Service]\n"
        };
        std::fs::create_dir_all(std::path::Path::new(&file).parent().unwrap()).unwrap();
        std::fs::write(&file, definition).unwrap();
        let (calls, run) = recorder(vec![]);
        let options = options(kind, &text(&home), run, &FakeClock::default(), exec("/node", "/teamclaude"));
        let refusal = ServiceResult {
            error: Some("This service is managed by teamclaude deploy. Use: teamclaude deploy status".into()),
            deployment_owned: true,
            ..ServiceResult::default()
        };
        assert_eq!(install_service(&options).await.unwrap(), refusal);
        assert_eq!(uninstall_service(&options).unwrap(), refusal);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), definition);
        assert!(calls.borrow().is_empty());
    }
}

// js: service.test.js:442
#[test]
fn status_reports_loaded_but_not_running_distinctly_from_running() {
    let home = TempDir::new();
    let status = |answer: RunResult| {
        let (_, run) = recorder(vec![("print", vec![answer])]);
        service_status(&options("launchd", &text(&home), run, &FakeClock::default(), exec("/n", "/e"))).unwrap()
    };
    let running = status(result(0, "state = running\n\tpid = 4242\n", ""));
    assert!(running.running);
    assert_eq!(running.pid.as_deref(), Some("4242"));
    assert!(!status(result(0, "state = not running\n", "")).running);
    let gone = status(result(113, "", "Could not find service"));
    assert!(!gone.running);
    assert_eq!(gone.detail, "not loaded");
}

// js: service.test.js:462
#[tokio::test(flavor = "local")]
async fn an_unsupported_platform_refuses_instead_of_writing_anything() {
    let (calls, run) = recorder(vec![]);
    let mut options = options("systemd", "/nonexistent", run, &FakeClock::default(), exec("/n", "/e"));
    options.kind = None;
    options.platform = "win32".into();
    let outcome = install_service(&options).await.unwrap();
    assert!(!outcome.ok);
    assert!(outcome.error.unwrap().contains("win32"));
    assert!(calls.borrow().is_empty());
}

/// What `service install` writes for this program: its own path and no script.
#[test]
fn a_binary_is_started_on_its_own() {
    let exec = Exec { node: "/usr/local/bin/teamclaude".into(), entry: None };
    let unit = render_systemd_unit(&exec, "/usr/local/bin", None).unwrap();
    assert!(unit.contains("ExecStart=\"/usr/local/bin/teamclaude\" server --headless\n"), "{unit}");
    let plist = squeezed(&render_launch_agent(&exec, "/l", "/p", None));
    assert!(plist.contains("<array><string>/usr/local/bin/teamclaude</string><string>server</string>"), "{plist}");
}

/// `service install` typed through the launcher of a deployment names the launcher, not the release behind it, which a
/// later deploy deletes.
#[test]
fn a_release_is_started_through_its_deployments_launcher() {
    let dir = crate::support::TempDir::new();
    let root = dir.path().join("deploy");
    let (release, bin) = (root.join("releases/r1/bin"), dir.path().join("bin"));
    for d in [&release, &bin] {
        std::fs::create_dir_all(d).unwrap();
    }
    let (exec, launcher) = (release.join("teamclaude"), bin.join("teamclaude"));
    std::fs::write(&exec, "binary").unwrap();
    let current = root.join("current");
    let resolved = || {
        resolve_exec(ResolveExec {
            exec_path: exec.to_str().unwrap(),
            argv1: None,
            path_env: bin.to_str().unwrap(),
            realpath: &|p| Some(p.to_string()),
            exists: &|p| Path::new(p).exists(),
            is_launcher: &starts_release,
        })
        .node
    };
    let render = |current: &Path| {
        let path = |p: &str| current.join(p).to_string_lossy().into_owned();
        crate::deploy::launcher::render_launcher("/usr/bin/node", &path("src/index.js"), Some(&path("bin/teamclaude")))
    };
    std::fs::write(&launcher, render(&current)).unwrap();
    assert_eq!(resolved(), launcher.to_str().unwrap());
    // Another deployment's launcher, and a script of somebody else's.
    for text in [render(&dir.path().join("other/current")), "#!/bin/sh\n".into()] {
        std::fs::write(&launcher, text).unwrap();
        assert_eq!(resolved(), exec.to_str().unwrap());
    }
}
