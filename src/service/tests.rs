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
    assert_eq!(systemd_unit_path("/home/x", None), "/home/x/.config/systemd/user/teamrouter.service");
    assert_eq!(systemd_unit_path("/home/x", Some("/cfg")), "/cfg/systemd/user/teamrouter.service");
    assert_eq!(log_path("/Users/x", "darwin"), "/Users/x/Library/Logs/teamrouter.log");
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
    assert!(plist.contains("<key>Label</key><string>com.karpeleslab.teamrouter</string>"));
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
    assert!(plist.contains("TEAMROUTER_CONFIG</key><string>/cfg/teamclaude.json"));
    let unit = render_systemd_unit(&exec, "/p", config).unwrap();
    assert!(unit.contains("Environment=\"TEAMROUTER_CONFIG=/cfg/teamclaude.json\""));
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
    assert!(has("Environment=\"TEAMROUTER_CONFIG=/home/o\\\"brien/cfg.json\""), "{unit}");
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
    assert!(std::fs::read_to_string(launch_agent_path(&text(&home))).unwrap().contains("teamrouter"));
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
    assert!(error.contains("teamrouter service install"));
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
            "systemctl --user enable teamrouter.service",
            "systemctl --user restart teamrouter.service",
        ]
    );
}

// js: service.test.js:358
#[tokio::test(flavor = "local")]
async fn a_failed_systemd_restart_is_reported_as_a_failure_not_a_silent_success() {
    let home = TempDir::new();
    let (_, run) = recorder(vec![("restart", vec![result(1, "", "Job for teamrouter.service failed.")])]);
    let outcome = systemd_install(&home, run, None).await;
    assert!(!outcome.ok);
    assert!(outcome.error.unwrap().contains("Job for teamrouter.service failed"));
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
    assert_eq!(file, format!("{xdg}/systemd/user/teamrouter.service"));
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
            error: Some("This service is managed by teamrouter deploy. Use: teamrouter deploy status".into()),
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

// ── A service of the old name ────────────────────────────────

/// The unit 0.1.0 and the sample write, with an explicit config.
fn old_unit(home: &TempDir, config: &str) -> String {
    let file = format!("{}/.config/systemd/user/teamclaude.service", text(home));
    let unit = render_systemd_unit(&exec("/usr/bin/node", "/usr/bin/teamclaude"), "/usr/bin", Some(config)).unwrap();
    let unit = unit
        .replace("TeamRouter multi", "TeamClaude multi")
        .replace("tapyard/teamrouter-rs", "KarpelesLab/teamclaude")
        .replace("TEAMROUTER_CONFIG", "TEAMCLAUDE_CONFIG");
    write_unit(&file, &unit).unwrap();
    file
}

#[tokio::test(flavor = "local")]
async fn installing_takes_the_place_of_the_service_of_the_old_name_with_its_config_and_drop_ins() {
    let home = TempDir::new();
    let old = old_unit(&home, "/srv/o\"b/tc.json");
    home.write(".config/systemd/user/teamclaude.service.d/override.conf", "[Service]\nMemoryMax=400M\n");
    let before = std::fs::read_to_string(&old).unwrap();
    let (calls, run) = recorder(vec![]);
    assert!(systemd_install(&home, run, None).await.ok);
    // The old one is disabled before the new one is enabled: a computer that goes down in between starts no two.
    assert_eq!(
        *calls.borrow(),
        [
            "systemctl --user is-enabled teamclaude.service",
            "systemctl --user is-active teamclaude.service",
            "systemctl --user daemon-reload",
            "systemctl --user disable --now teamclaude.service",
            "systemctl --user daemon-reload",
            "systemctl --user enable teamrouter.service",
            "systemctl --user restart teamrouter.service",
        ]
    );
    let new = systemd_unit_path(&text(&home), None);
    let unit = std::fs::read_to_string(&new).unwrap();
    assert!(unit.contains("Environment=\"TEAMROUTER_CONFIG=/srv/o\\\"b/tc.json\"\n"), "{unit}");
    assert_eq!(std::fs::read_to_string(format!("{new}.d/override.conf")).unwrap(), "[Service]\nMemoryMax=400M\n");
    assert!(!Path::new(&old).exists());
    assert_eq!(std::fs::read_to_string(format!("{old}.old")).unwrap(), before);
}

/// A config that a drop-in sets is not overruled by the one in the definition, and one given now outranks the old one.
#[tokio::test(flavor = "local")]
async fn the_config_of_the_old_service_yields_to_a_drop_in_and_to_a_variable() {
    let home = TempDir::new();
    old_unit(&home, "/srv/tc.json");
    let (_, run) = recorder(vec![]);
    let mut given = options("systemd", &text(&home), run, &FakeClock::default(), exec("/n", "/e"));
    assert!(render_service(&given).unwrap().unwrap().contains("TEAMROUTER_CONFIG=/srv/tc.json"));
    given.config_path = Some("/new.json".into());
    assert!(render_service(&given).unwrap().unwrap().contains("TEAMROUTER_CONFIG=/new.json"));
    given.config_path = None;
    home.write(
        ".config/systemd/user/teamclaude.service.d/override.conf",
        "[Service]\nEnvironment=TEAMCLAUDE_CONFIG=/other.json\n",
    );
    let unit = render_service(&given).unwrap().unwrap();
    assert!(unit.contains("TEAMCLAUDE_CONFIG=/srv/tc.json") && !unit.contains("TEAMROUTER_CONFIG="), "{unit}");
}

/// Running and enabled, stopped, disabled, or both: whatever it was, it is again.
#[tokio::test(flavor = "local")]
async fn a_failure_leaves_the_old_service_as_it_was() {
    let states = [
        ("enabled", "active", Some("enable --now teamclaude.service")),
        ("enabled", "inactive", Some("enable teamclaude.service")),
        ("disabled", "activating", Some("start teamclaude.service")),
        ("disabled", "failed", None),
        ("", "", Some("enable --now teamclaude.service")),
    ];
    for step in ["disable --now teamclaude", "enable teamrouter", "restart"] {
        for (enabled, active, restored) in states {
            let home = TempDir::new();
            let old = old_unit(&home, "/srv/tc.json");
            home.write(".config/systemd/user/teamclaude.service.d/a.conf", "[Service]\nMemoryMax=400M\n");
            let before = std::fs::read_to_string(&old).unwrap();
            let (calls, run) = recorder(vec![
                ("is-enabled", vec![result(1, enabled, "")]),
                ("is-active", vec![result(3, active, "")]),
                (step, vec![result(1, "", "no")]),
            ]);
            let outcome = systemd_install(&home, run, None).await;
            assert_eq!(outcome.error.as_deref(), Some("no (the service teamclaude.service is as it was)"), "{step}");
            assert_eq!(std::fs::read_to_string(&old).unwrap(), before, "{step}");
            let new = systemd_unit_path(&text(&home), None);
            assert!(!Path::new(&new).exists() && !Path::new(&format!("{new}.d")).exists(), "{step}");
            let calls = calls.borrow();
            let last = calls.last().unwrap().strip_prefix("systemctl --user ").unwrap();
            assert_eq!(last, restored.unwrap_or("daemon-reload"), "{step}, {enabled}, {active}");
        }
    }
}

#[tokio::test(flavor = "local")]
async fn a_service_that_cannot_be_brought_back_is_said_so() {
    let home = TempDir::new();
    old_unit(&home, "/srv/tc.json");
    let (_, run) =
        recorder(vec![("restart", vec![result(1, "", "no")]), ("enable --now", vec![result(1, "", "nor that")])]);
    let error = systemd_install(&home, run, None).await.error.unwrap();
    assert_eq!(error, "no (and the service teamclaude.service could not be brought back: nor that)");
}

/// Both are there, as after an installation that was killed: a failure takes neither definition away.
#[tokio::test(flavor = "local")]
async fn a_failure_beside_an_installed_service_keeps_both_definitions() {
    let home = TempDir::new();
    old_unit(&home, "/srv/tc.json");
    let new = systemd_unit_path(&text(&home), None);
    write_unit(&new, "[Service]\nExecStart=/usr/bin/teamrouter server --headless\n").unwrap();
    let (calls, run) = recorder(vec![
        ("is-enabled teamrouter", vec![result(1, "disabled", "")]),
        ("is-active teamrouter", vec![result(3, "inactive", "")]),
        ("restart", vec![result(1, "", "no")]),
    ]);
    assert!(!systemd_install(&home, run, None).await.ok);
    assert_eq!(std::fs::read_to_string(&new).unwrap(), "[Service]\nExecStart=/usr/bin/teamrouter server --headless\n");
    assert_eq!(calls.borrow().last().unwrap(), "systemctl --user enable --now teamclaude.service");
}

/// systemd removes a link to a unit kept elsewhere when the unit is disabled.
#[tokio::test(flavor = "local")]
async fn a_linked_unit_is_set_aside_and_put_back_as_a_link() {
    for (fails, name) in [(false, "teamclaude.service.old"), (true, "teamclaude.service")] {
        let home = TempDir::new();
        let old = old_unit(&home, "/srv/tc.json");
        let real = home.join("dotfiles.service");
        std::fs::rename(&old, &real).unwrap();
        std::os::unix::fs::symlink(&real, &old).unwrap();
        let (_, inner) = recorder(vec![("restart", vec![result(i32::from(fails), "", "no")])]);
        let link = old.clone();
        let run: Run = Rc::new(move |command, argv, options| {
            if argv.contains(&"disable".to_string()) && argv.contains(&LEGACY_UNIT_NAME.to_string()) {
                std::fs::remove_file(&link).unwrap();
            }
            inner(command, argv, options)
        });
        assert_eq!(systemd_install(&home, run, None).await.ok, !fails);
        assert_eq!(std::fs::read_link(home.join(".config/systemd/user").join(name)).unwrap(), real);
    }
}

/// `install_service` with its lines, over a unit that lies there already.
async fn install_over(home: &TempDir, unit: &str, text_of_unit: &str, config: Option<&str>) -> (String, String) {
    write_unit(&format!("{}/.config/systemd/user/{unit}", text(home)), text_of_unit).unwrap();
    let (_, run) = recorder(vec![]);
    let exec = Exec { node: "/bin/sh".into(), entry: None };
    let mut options = options("systemd", &text(home), run, &FakeClock::default(), exec);
    options.config_path = config.map(str::to_string);
    let lines = Rc::new(RefCell::new(String::new()));
    let sink = lines.clone();
    options.log = Rc::new(move |line| sink.borrow_mut().push_str(&format!("{line}\n")));
    let outcome = install_service(&options).await.unwrap();
    assert!(outcome.ok, "{outcome:?}");
    let said = lines.borrow().clone();
    (std::fs::read_to_string(systemd_unit_path(&text(home), None)).unwrap(), said)
}

/// The first installation was given a config; an update restarts the service by installing it again, from any shell.
#[tokio::test(flavor = "local")]
async fn installing_again_keeps_the_config_and_what_was_added() {
    let home = TempDir::new();
    let first = render_systemd_unit(&exec("/usr/bin/node", "/x"), "/usr/bin", Some("/srv/o\"b.json")).unwrap();
    let first = first.replace("RestartSec=5\n", "RestartSec=30\nMemoryMax=300M\n");
    let (second, said) = install_over(&home, UNIT_NAME, &first, None).await;
    assert!(second.contains("Environment=\"TEAMROUTER_CONFIG=/srv/o\\\"b.json\"\n"), "{second}");
    assert!(second.contains("RestartSec=30\nMemoryMax=300M\n") && !second.contains("RestartSec=5\n"), "{second}");
    assert!(second.contains("ExecStart=\"/bin/sh\" server --headless\n"), "{second}");
    assert!(said.contains("[TeamRouter] Config: /srv/o\"b.json\n"), "{said}");
    // Nothing piles up.
    let (third, _) = install_over(&home, UNIT_NAME, &second, None).await;
    assert_eq!(third, second);
    // One named now wins.
    let (fourth, said) = install_over(&home, UNIT_NAME, &third, Some("/new.json")).await;
    assert_eq!(fourth.matches("_CONFIG=").count(), 1, "{fourth}");
    assert!(fourth.contains("TEAMROUTER_CONFIG=/new.json") && said.contains("Config: /new.json\n"), "{fourth}{said}");
    // Without one there is nothing to say.
    let (_, said) = install_over(&TempDir::new(), UNIT_NAME, &first.replace("TEAMROUTER_CONFIG", "X"), None).await;
    assert!(!said.contains("Config:"), "{said}");
}

/// As systemd reads them: several assignments on a line, either quotes, a line that goes on.
#[tokio::test(flavor = "local")]
async fn what_was_added_to_the_old_unit_by_hand_goes_over() {
    let home = TempDir::new();
    let unit = r#"# mine
[Unit]
Description=TeamClaude multi-account Claude proxy
After=network-online.target
After=postgresql.service

[Service]
ExecStart=/usr/bin/node /home/x/teamclaude/src/index.js server --headless --log-to "/home/x/my logs"
Restart=always
RestartSec=5
Environment=PATH=/usr/bin:/etc:/nonexistent
Environment=TEAMCLAUDE_HOST=0.0.0.0 TEAMCLAUDE_CONFIG=/x/my.json 'TZ=Europe/X Y'     "KEY=a b"
MemoryMax=300M
[Install]
WantedBy=default.target
"#;
    let (new, said) = install_over(&home, LEGACY_UNIT_NAME, unit, None).await;
    let expected = r#"
After=network-online.target
After=postgresql.service

[Service]
ExecStart="/bin/sh" server --headless --log-to "/home/x/my logs"
Restart=always
RestartSec=5
Environment="PATH=/bin:/usr/local/bin:/usr/bin:/usr/sbin:/sbin:/etc"
MemoryMax=300M
Environment=TEAMCLAUDE_HOST=0.0.0.0
Environment=TEAMROUTER_CONFIG=/x/my.json
Environment='TZ=Europe/X Y'
Environment="KEY=a b"

[Install]
WantedBy=default.target
"#;
    assert!(new.contains("Description=TeamRouter") && !new.contains("Description=TeamClaude"), "{new}");
    assert!(new.ends_with(expected), "{new}");
    assert!(said.contains("[TeamRouter] Config: /x/my.json\n"), "{said}");
    // The names alone: a value may be a secret.
    let kept = r#"somebody added it: --log-to, "/home/x/my logs", TEAMCLAUDE_HOST, TZ, KEY, After, MemoryMax"#;
    assert!(said.contains(kept) && !said.contains("a b"), "{said}");
    assert!(!said.contains("Not carried over"), "{said}");

    let single = unit.replace("TEAMCLAUDE_CONFIG=/x/my.json", "'TEAMCLAUDE_CONFIG=/x/my own.json'");
    let (new, said) = install_over(&TempDir::new(), LEGACY_UNIT_NAME, &single, None).await;
    assert!(new.contains("Environment='TEAMROUTER_CONFIG=/x/my own.json'\n"), "{new}");
    assert!(said.contains("Config: /x/my own.json\n"), "{said}");
}

/// systemd lets a file outrank the lines of the unit; under its new name the unit's variable would outrank the file.
#[tokio::test(flavor = "local")]
async fn a_config_from_an_environment_file_still_counts() {
    let home = TempDir::new();
    let env = home.write("env", "# mine\nA=1\nTEAMCLAUDE_CONFIG='/from/the file.json'\n");
    old_unit(&home, "/x/a.json");
    let file = format!("{}/.config/systemd/user/teamclaude.service", text(&home));
    let unit = std::fs::read_to_string(&file).unwrap();
    home.write(
        ".config/systemd/user/teamclaude.service.d/o.conf",
        format!("[Service]\nEnvironmentFile={}\n", env.display()),
    );
    let (new, said) = install_over(&home, LEGACY_UNIT_NAME, &unit, None).await;
    assert!(new.contains("TEAMCLAUDE_CONFIG=/x/a.json") && !new.contains("TEAMROUTER_CONFIG"), "{new}");
    assert!(said.contains("Config: /from/the file.json\n"), "{said}");
    // One that is not there now cannot be asked, unless the unit does without it too.
    for (dash, expected) in [("", "Config: what /none/env says"), ("-", "Config: /x/a.json")] {
        let more = unit.replace("RestartSec=5", &format!("RestartSec=5\nEnvironmentFile={dash}/none/env"));
        let (new, said) = install_over(&TempDir::new(), LEGACY_UNIT_NAME, &more, None).await;
        assert!(new.contains(&format!("EnvironmentFile={dash}/none/env\n")), "{new}");
        assert!(said.contains(expected), "{said}");
    }
}

/// A drop-in that starts the old program would do so under the new name too.
#[tokio::test(flavor = "local")]
async fn a_command_in_a_drop_in_gives_way_and_its_arguments_stay() {
    let home = TempDir::new();
    let command = "[Service]\nExecStart=\nExecStart=/old/teamclaude server --headless \\\n  --log-to /logs\nNice=5\n";
    home.write(".config/systemd/user/teamclaude.service.d/a.conf", command);
    home.write(".config/systemd/user/teamclaude.service.d/b.conf", "[Service]\nMemoryMax=1G\n");
    home.write(".config/systemd/user/teamrouter.service.d/b.conf", "[Service]\nMemoryMax=2G\n");
    let unit = "[Service]\nExecStart=/old/teamclaude server --headless\n";
    let (new, said) = install_over(&home, LEGACY_UNIT_NAME, unit, None).await;
    assert!(new.contains("ExecStart=\"/bin/sh\" server --headless --log-to /logs\n"), "{new}");
    let copied = |name: &str| home.read(&format!(".config/systemd/user/teamrouter.service.d/{name}"));
    assert_eq!(
        (copied("a.conf").as_str(), copied("b.conf").as_str()),
        ("[Service]\nNice=5\n", "[Service]\nMemoryMax=2G\n")
    );
    assert!(
        said.contains("Not carried over") && said.contains("teamclaude.service.d/b.conf (there is another"),
        "{said}"
    );
}

#[tokio::test(flavor = "local")]
async fn what_does_not_go_over_is_named() {
    let described = "[Unit]\nDescription=TeamClaude multi-account Claude proxy\n";
    for (command, named) in [
        (
            "/usr/bin/nice -n 5 /x/teamclaude server --headless",
            "`/usr/bin/nice -n 5 /x/teamclaude` in front of `server`",
        ),
        ("-/x/teamclaude server --headless", "`-/x/teamclaude` in front of `server`"),
        ("/home/x/start.sh", "the command `/home/x/start.sh`"),
    ] {
        let unit = format!("{described}[Service]\nExecStart={command}\n[X-Mine]\nA=1\n");
        let (new, said) = install_over(&TempDir::new(), LEGACY_UNIT_NAME, &unit, None).await;
        assert!(new.contains("ExecStart=\"/bin/sh\" server --headless\n"), "{new}");
        let line = said.lines().find(|line| line.contains("Not carried over")).unwrap_or_else(|| panic!("{said}"));
        assert!(line.contains(named) && line.contains("[X-Mine] A"), "{line}");
    }
    // Over a service of the new name there would be no copy of it.
    let home = TempDir::new();
    let unit = "[Service]\nExecStart=/home/x/start.sh\n";
    install_over(&home, UNIT_NAME, unit, None).await;
    assert_eq!(home.read(".config/systemd/user/teamrouter.service.old"), unit);
}

#[tokio::test(flavor = "local")]
async fn a_unit_of_that_name_that_is_somebody_elses_is_not_touched() {
    let home = TempDir::new();
    let file = ".config/systemd/user/teamclaude.service";
    home.write(file, "[Service]\nExecStart=/opt/mine\n");
    let (calls, run) = recorder(vec![]);
    let outcome = systemd_install(&home, run.clone(), None).await;
    assert!(outcome.error.unwrap().contains("was not written by `service install`"));
    let options = options("systemd", &text(&home), run, &FakeClock::default(), exec("/n", "/e"));
    assert!(!uninstall_service(&options).unwrap().ok);
    assert!(calls.borrow().is_empty());
    assert_eq!(home.read(file), "[Service]\nExecStart=/opt/mine\n");
    assert!(!Path::new(&systemd_unit_path(&text(&home), None)).exists());
}

#[tokio::test(flavor = "local")]
async fn on_launchd_the_old_agent_is_gone_before_the_new_one_is_loaded() {
    let home = TempDir::new();
    let old = format!("{}/Library/LaunchAgents/com.karpeleslab.teamclaude.plist", text(&home));
    let plist = render_launch_agent(&exec("/n", "/e"), "/l", "/p", Some("/a&b.json"))
        .replace(LABEL, LEGACY_LABEL)
        .replace("TEAMROUTER_CONFIG", "TEAMCLAUDE_CONFIG");
    write_unit(&old, &plist).unwrap();
    let (calls, run) = recorder(vec![("print", vec![loaded(), not_loaded()])]);
    let options = options("launchd", &text(&home), run, &FakeClock::default(), exec("/n", "/e"));
    assert!(install_service(&options).await.unwrap().ok);
    let new = launch_agent_path(&text(&home));
    assert_eq!(
        *calls.borrow(),
        [
            format!("launchctl print gui/501/{LEGACY_LABEL}"),
            format!("launchctl bootout gui/501/{LEGACY_LABEL}"),
            format!("launchctl print gui/501/{LEGACY_LABEL}"),
            format!("launchctl bootout gui/501/{LABEL}"),
            format!("launchctl print gui/501/{LABEL}"),
            format!("launchctl bootstrap gui/501 {new}"),
        ]
    );
    let text = squeezed(&std::fs::read_to_string(new).unwrap());
    assert!(text.contains("<key>TEAMROUTER_CONFIG</key><string>/a&amp;b.json</string>"), "{text}");
    assert!(!Path::new(&old).exists() && Path::new(&format!("{old}.old")).exists());

    // launchd refuses the new one: the old one is loaded again, if it was before.
    let new = launch_agent_path(&home.path().to_string_lossy());
    for (was, last) in
        [(loaded(), format!("bootstrap gui/501 {old}")), (not_loaded(), format!("bootstrap gui/501 {new}"))]
    {
        std::fs::rename(format!("{old}.old"), &old).unwrap();
        std::fs::remove_file(&new).ok();
        let refused = vec![("print", vec![was, not_loaded()]), (LABEL, vec![result(2, "", "no")])];
        let (calls, run) = recorder(refused);
        let refused = install_service(&ServiceOptions { run, ..options.clone() }).await.unwrap();
        assert_eq!(refused.error.unwrap(), format!("no (the service {LEGACY_LABEL} is as it was)"));
        assert_eq!(calls.borrow().last().unwrap(), &format!("launchctl {last}"));
        assert_eq!(std::fs::read_to_string(&old).unwrap(), plist);
        assert!(!Path::new(&new).exists());
        std::fs::rename(&old, format!("{old}.old")).unwrap();
    }
}

#[tokio::test(flavor = "local")]
async fn what_was_added_to_a_launch_agent_goes_over() {
    let home = TempDir::new();
    let plist = render_launch_agent(&exec("/usr/bin/node", "/e"), "/my.log", "/usr/bin:/etc", Some("/a&b.json"))
        .replace(LABEL, LEGACY_LABEL)
        .replace("TEAMROUTER_CONFIG", "TEAMCLAUDE_CONFIG")
        .replace("<string>Standard<", "<string>Background<")
        .replace("    <string>--headless</string>\n", "    <string>--headless</string>\n    <string>--log-to</string>\n    <string>/l&amp;l</string>\n")
        .replace("    <key>PATH</key>", "    <!-- mine -->\n    <key>TEAMCLAUDE_HOST</key>\n    <string>::</string>\n    <key>PATH</key>")
        .replace("  <key>RunAtLoad</key>\n  <true/>", "  <key>RunAtLoad</key>\n  <false/>\n  <key>SoftResourceLimits</key>\n  <dict>\n    <key>NumberOfFiles</key>\n    <integer>9</integer>\n  </dict>");
    write_unit(&format!("{}/Library/LaunchAgents/{LEGACY_LABEL}.plist", text(&home)), &plist).unwrap();
    let (_, run) = recorder(vec![("print", vec![not_loaded()])]);
    let lines = Rc::new(RefCell::new(String::new()));
    let sink = lines.clone();
    let mut options =
        options("launchd", &text(&home), run, &FakeClock::default(), Exec { node: "/bin/sh".into(), entry: None });
    options.log = Rc::new(move |line| sink.borrow_mut().push_str(&format!("{line}\n")));
    assert!(install_service(&options).await.unwrap().ok);
    let written = std::fs::read_to_string(launch_agent_path(&text(&home))).unwrap();
    let new = squeezed(&written);
    for expected in [
        "<string>/bin/sh</string><string>server</string><string>--headless</string><string>--log-to</string><string>/l&amp;l</string></array>",
        "<key>RunAtLoad</key><false/><key>KeepAlive</key><true/><key>ProcessType</key><string>Standard</string>",
        "<key>StandardOutPath</key><string>/my.log</string><key>StandardErrorPath</key><string>/my.log</string>",
        "<key>TEAMCLAUDE_HOST</key><string>::</string><key>TEAMROUTER_CONFIG</key><string>/a&amp;b.json</string></dict>",
        "<key>SoftResourceLimits</key><dict><key>NumberOfFiles</key><integer>9</integer></dict></dict></plist>",
        ":/sbin:/etc</string>",
    ] {
        assert!(new.contains(expected), "{expected}\n{written}");
    }
    let said = lines.borrow().clone();
    assert!(said.contains("Config: /a&b.json\n") && said.contains("Logs: /my.log\n"), "{said}");
    // And again, over what is installed now.
    assert!(install_service(&options).await.unwrap().ok);
    assert_eq!(std::fs::read_to_string(launch_agent_path(&text(&home))).unwrap(), written);
}

/// `uninstall` and `status` take the service that is there, whichever name it has.
#[test]
fn a_service_of_the_old_name_is_reported_and_removed() {
    let home = TempDir::new();
    let old = old_unit(&home, "/srv/tc.json");
    let (calls, run) = recorder(vec![("is-active", vec![result(0, "active\n", "")])]);
    let options = options("systemd", &text(&home), run, &FakeClock::default(), exec("/n", "/e"));
    let status = service_status(&options).unwrap();
    assert!(status.installed && status.running && status.legacy);
    assert_eq!(status.file.as_deref(), Some(old.as_str()));
    assert!(read_installed(&options).unwrap().contains("TeamClaude"));
    assert_eq!(uninstall_service(&options).unwrap().file.as_deref(), Some(old.as_str()));
    assert!(!Path::new(&old).exists());
    let expected = ["is-active teamclaude.service", "disable --now teamclaude.service", "daemon-reload"];
    assert_eq!(*calls.borrow(), expected.map(|call| format!("systemctl --user {call}")));

    // Both, as somebody may have started them by hand: both go.
    let new = systemd_unit_path(&text(&home), None);
    write_unit(&new, "[Service]\n").unwrap();
    old_unit(&home, "/srv/tc.json");
    assert!(!service_status(&options).unwrap().legacy);
    assert!(uninstall_service(&options).unwrap().ok);
    assert!(!Path::new(&old).exists() && !Path::new(&new).exists());
    let status = service_status(&options).unwrap();
    assert!(!status.installed && !status.legacy);
}
