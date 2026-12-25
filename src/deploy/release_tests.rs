//! What the sample has no cases for: releases which hold a binary, beside releases which Node starts
//! (docs/differences.md). Real git and real scripts in a temporary directory; `systemctl` is faked.

use std::cell::{Cell, RefCell};
use std::os::unix::fs::PermissionsExt;
use std::rc::Rc;

use serde_json::{Value, json};

use super::git_releases_tests::git;
use super::launcher::{Bootstrap, render_launcher};
use super::launcher_tests::result;
use super::layout::{Layout, read_deployment, write_deployment};
use super::manager::*;
use super::process::{Run, RunResult, default_runner, join};
use super::running::{Process, Running};
use super::service::ServiceAdapter;
use super::service_tests::layout;
use crate::support::TempDir;

struct Machine {
    home: TempDir,
    layout: Layout,
    remote: String,
    source: String,
    node: String,
    binary: String,
    launcher: String,
    systemctl: Rc<RefCell<Vec<String>>>,
    unit: Rc<Unit>,
    env: Vec<(String, String)>,
    _scope: crate::env::Scope,
}

/// The service as systemd keeps it. What it runs is what the unit's `ExecStart` printed when it was started: a unit
/// file or a link that changes later does not change the process.
struct Unit {
    /// Of the deployment.
    root: String,
    file: String,
    process: RefCell<Option<String>>,
    enabled: Cell<bool>,
    pid: Cell<i64>,
    /// The next stop never ends, and nobody can say how it goes.
    stop_hangs: Cell<bool>,
    /// What `/proc` shows of the process.
    seen: RefCell<Process>,
    /// Starts of a program that dies which are left until the start limit; `reset-failed` gives them back.
    starts_left: Cell<Option<u32>>,
}

const START_LIMIT: u32 = 3;

impl Unit {
    fn drop_ins(&self) -> Vec<String> {
        let files = std::fs::read_dir(format!("{}.d", self.file)).into_iter().flatten();
        files.map(|file| file.unwrap().path().to_string_lossy().into_owned()).collect()
    }

    /// The line that counts: the last one, drop-ins after the unit.
    fn command_line(&self) -> Option<String> {
        // Without a unit its drop-ins are not read.
        let unit = std::fs::read_to_string(&self.file).ok()?;
        let drop_ins = self.drop_ins().into_iter().map(|file| std::fs::read_to_string(file).unwrap());
        let lines: String = std::iter::once(unit).chain(drop_ins).map(|text| text + "\n").collect();
        lines.lines().filter_map(|l| l.strip_prefix("ExecStart=")).rfind(|l| !l.is_empty()).map(str::to_string)
    }

    /// The run script and the launcher replace themselves by what they start.
    fn process_of(&self, line: &str) -> Process {
        let words: Vec<String> = line.split(' ').map(str::to_string).collect();
        let current = join(&self.root, "current");
        let real = std::fs::canonicalize(&current).unwrap().to_string_lossy().into_owned();
        let binary = "bin/teamclaude";
        let argv = match &words[0] {
            script if !script.ends_with("teamclaude-run") => words,
            _ if std::path::Path::new(&real).join(binary).exists() => {
                [vec![join(&current, binary)], words[3..].to_vec()].concat()
            }
            _ => words[1..].to_vec(),
        };
        let exe = std::fs::canonicalize(&argv[0]).ok().map(|path| path.to_string_lossy().into_owned());
        Process { exe, argv, cwd: Some(real) }
    }

    fn exec_start(&self) -> String {
        let line = self.command_line().unwrap();
        self.seen.replace(self.process_of(&line));
        let mut words = line.split(' ');
        match output_of(std::process::Command::new(words.next().unwrap()).args(words)) {
            Ok(output) => String::from_utf8_lossy(&output.stdout).trim().to_string(),
            Err(_) => String::new(),
        }
    }

    fn start(&self) {
        // Starting an active unit does nothing.
        if self.process.borrow().is_none() {
            self.pid.set(self.pid.get() + 1);
            self.process.replace(Some(self.exec_start()));
            if self.died()
                && let Some(left) = self.starts_left.get()
            {
                // `Restart=always` goes on until the limit.
                self.starts_left.set(Some(left.saturating_sub(START_LIMIT)));
            }
        }
    }

    fn running(&self) -> String {
        self.process.borrow().clone().unwrap_or_default()
    }

    /// One that exited at once is about to be started again.
    fn died(&self) -> bool {
        self.process.borrow().as_deref().is_some_and(str::is_empty)
    }

    /// The pid the proxy answers with; a program that hangs or is dead answers nothing.
    fn answers(&self) -> Option<i64> {
        let running = self.running();
        (!running.is_empty() && running != "hangs").then(|| self.pid.get())
    }

    fn systemctl(&self, argv: &[String]) -> RunResult {
        match argv[0].as_str() {
            "start" | "restart" if self.starts_left.get() == Some(0) => {
                self.process.take();
                return result(1, "", "Job for teamclaude.service failed: start request repeated too quickly");
            }
            "reset-failed" => self.starts_left.set(self.starts_left.get().map(|_| START_LIMIT)),
            "show" if argv[2] == "ExecStart,DropInPaths" => {
                let Some(line) = self.command_line() else { return result(0, "DropInPaths=\n", "") };
                let path = line.split(' ').next().unwrap();
                let drop_ins = self.drop_ins().join(" ");
                let start = format!("{{ path={path} ; argv[]={line} ; ignore_errors=no ; start_time=[n/a] ; pid=0 }}");
                return result(0, &format!("ExecStart={start}\nDropInPaths={drop_ins}\n"), "");
            }
            "start" => self.start(),
            "stop" if self.stop_hangs.get() => return RunResult { timed_out: true, ..result(1, "", "timed out") },
            "stop" => drop(self.process.take()),
            "restart" => {
                self.process.take();
                self.start();
            }
            "enable" | "disable" => self.enabled.set(argv[0] == "enable"),
            "is-enabled" if !self.enabled.get() => return result(1, "disabled\n", ""),
            "is-enabled" => return result(0, "enabled\n", ""),
            "is-active" if self.process.borrow().is_none() => return result(3, "inactive\n", ""),
            "is-active" if self.died() => return result(3, "activating\n", ""),
            "is-active" => return result(0, "active\n", ""),
            "show" if argv[2] == "MainPID" => {
                let up = self.process.borrow().is_some() && !self.died();
                return result(0, &format!("{}\n", if up { self.pid.get() } else { 0 }), "");
            }
            "show" => return result(1, "", "D-Bus timeout"),
            _ => {}
        }
        result(0, "", "")
    }
}

/// The output of a program which the deployment wrote a moment ago: a child that another test forked meanwhile may hold it open
/// for writing until its own exec.
fn output_of(command: &mut std::process::Command) -> std::io::Result<std::process::Output> {
    loop {
        match command.output() {
            Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy => std::thread::yield_now(),
            done => return done,
        }
    }
}

fn script(path: &str, body: &str) {
    std::fs::create_dir_all(std::path::Path::new(path).parent().unwrap()).unwrap();
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    crate::support::runnable(path);
}

fn commit(source: &str, message: &str) -> String {
    git(source, &["add", "-A"]);
    git(source, &["commit", "-m", message]);
    git(source, &["rev-parse", "HEAD"])
}

/// A repository whose `master` is a Node tree and whose `rust` branch is a tree of this program.
fn machine() -> Machine {
    let home = TempDir::new();
    let root = home.path().to_string_lossy().into_owned();
    let scope = crate::env::scoped(&[("HOME", Some(&root)), ("GIT_CONFIG_NOSYSTEM", Some("1"))]);
    let source = join(&root, "source");
    std::fs::create_dir_all(join(&source, "src")).unwrap();
    git(&source, &["init", "-b", "master"]);
    git(&source, &["config", "user.email", "test@example.com"]);
    git(&source, &["config", "user.name", "TeamClaude Test"]);
    std::fs::write(join(&source, "src/index.js"), "// node\n").unwrap();
    commit(&source, "node");
    git(&source, &["switch", "-c", "rust"]);
    std::fs::remove_file(join(&source, "src/index.js")).unwrap();
    std::fs::create_dir_all(join(&source, "src")).unwrap();
    std::fs::write(join(&source, "Cargo.toml"), "[package]\n").unwrap();
    std::fs::write(join(&source, "src/main.rs"), "fn main() {}\n").unwrap();
    commit(&source, "rust");
    git(&source, &["switch", "master"]);
    let remote_path = join(&root, "remote.git");
    git(&root, &["clone", "--bare", &source, &remote_path]);

    let node = join(&root, "tools/node");
    script(&node, "echo \"node $*\"");
    let binary = join(&root, "upload/teamclaude");
    script(&binary, "echo \"rust $*\"");
    let layout = layout(&root, "linux");
    let unit = Rc::new(Unit {
        root: layout.root.clone(),
        seen: RefCell::default(),
        starts_left: Cell::new(None),
        file: layout.service_file.clone(),
        process: RefCell::default(),
        enabled: Cell::new(false),
        pid: Cell::new(100),
        stop_hangs: Cell::new(false),
    });
    let env = vec![
        ("PATH".to_string(), std::env::var("PATH").unwrap_or_default()),
        ("TEAMCLAUDE_DEPLOY_BINARY".to_string(), binary.clone()),
    ];
    Machine {
        launcher: join(&root, "bin/teamclaude"),
        remote: format!("file://{remote_path}"),
        source,
        node,
        binary,
        systemctl: Rc::default(),
        unit,
        env,
        layout,
        home,
        _scope: scope,
    }
}

impl Machine {
    /// git and the scripts run for real; the service manager is a list of what it was asked.
    fn run(&self) -> Run {
        let real = default_runner(30_000.0);
        let (seen, unit) = (self.systemctl.clone(), self.unit.clone());
        Rc::new(move |command, argv, options| {
            if !["systemctl", "systemd-analyze", "journalctl"].contains(&command) {
                return real(command, argv, options);
            }
            seen.borrow_mut().push(format!("{command} {}", argv.join(" ")));
            Ok(if command == "systemctl" { unit.systemctl(argv) } else { result(0, "", "") })
        })
    }

    fn deps(&self) -> Dependencies {
        let mut deps = Dependencies::new(self.layout.clone());
        deps.uid = Some(0);
        deps.run = Some(self.run());
        deps.service = Some(Rc::new(ServiceAdapter {
            run: self.run(),
            sleep: Rc::new(|_| Box::pin(async {})),
            ..ServiceAdapter::new(self.layout.clone())
        }));
        deps.process_env = Some(self.env.clone());
        deps.candidate_base_dir = Some(self.home.path().to_string_lossy().into_owned());
        deps.load_config = Some(Rc::new(|| Ok(Some(json!({ "accounts": [{ "type": "apikey", "apiKey": "k" }] })))));
        let node = self.node.clone();
        deps.discover_bootstrap = Some(Rc::new(move || {
            Ok(Bootstrap {
                node_path: node.clone(),
                npm_path: "/absolute/npm".into(),
                invoked_command_path: None,
                install_kind: "binary".into(),
                package_version: None,
                node_error: None,
            })
        }));
        let launcher = self.launcher.clone();
        deps.choose_launcher_path =
            Some(Rc::new(move |_| super::launcher::LauncherChoice { path: launcher.clone(), path_instruction: None }));
        let unit = self.unit.clone();
        deps.check_health = Some(Rc::new(move |_| {
            let answer = unit.answers();
            Box::pin(async move { Ok(answer) })
        }));
        let (unit, layout) = (self.unit.clone(), self.layout.clone());
        deps.inspect = Some(Rc::new(move |_, release| unit.seen.borrow().runs(&layout, release)));
        deps.sleep = Some(Rc::new(|_| Box::pin(async {})));
        deps.log = Some(Rc::new(|_| {}));
        deps.warn = Some(Rc::new(|_| {}));
        deps
    }

    /// A deployment as the Node version leaves it: a release of `master`, its unit, command and metadata. It runs.
    fn node_deployment(&self) {
        let l = &self.layout;
        git(&self.home.path().to_string_lossy(), &["clone", &self.remote, &l.repo]);
        std::fs::create_dir_all(&l.releases).unwrap();
        let release = join(&l.releases, "node-release");
        git(&l.repo, &["worktree", "add", "--detach", &release, "origin/master"]);
        std::os::unix::fs::symlink(&release, &l.current).unwrap();
        let unit = format!(
            "# TeamClaude-Owner: teamclaude-git-deploy-v1\n[Service]\nExecStart={} {}/src/index.js server --headless\n",
            self.node, l.current
        );
        std::fs::write(&l.service_file, unit).unwrap();
        let entry = join(&l.current, "src/index.js");
        script(&self.launcher, "# TeamClaude-Owner: teamclaude-git-deploy-v1");
        std::fs::write(&self.launcher, render_launcher(&self.node, &entry, None)).unwrap();
        write_deployment(
            l,
            &json!({
                "schemaVersion": 1, "remoteUrl": self.remote, "requestedRef": "master", "nodePath": self.node,
                "launcherPath": self.launcher, "configPath": l.config_path, "serviceKind": "systemd",
                "installedAt": "2026-08-27T10:30:03.000Z", "npmCleanupPending": false,
                "npmRestore": { "packageName": "@karpeleslab/teamclaude", "version": "1.1.34", "npmPath": "/n/npm" },
                "serviceBackup": null,
            }),
        )
        .unwrap();
        self.unit.enabled.set(true);
        self.unit.start();
    }

    /// What `teamrouter status` prints.
    fn command(&self) -> String {
        let output = output_of(std::process::Command::new(&self.launcher).arg("status")).unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn current(&self) -> String {
        std::fs::canonicalize(&self.layout.current).unwrap().to_string_lossy().into_owned()
    }

    fn runs_node(&self) {
        let entry = join(&self.layout.current, "src/index.js");
        assert_eq!(self.command(), format!("node {entry} status"));
        assert_eq!(self.unit.running(), format!("node {entry} server --headless"));
    }

    fn runs_the_binary(&self) {
        assert_eq!(self.command(), "rust status");
        assert_eq!(self.unit.running(), "rust server --headless");
    }
}

#[tokio::test(flavor = "local")]
async fn a_node_deployment_is_taken_over_rolled_back_to_node_and_forward_again() {
    let m = machine();
    m.node_deployment();
    m.runs_node();
    let node_release = m.current();

    let manager = create_deploy_manager(m.deps());
    let installed = manager.install(&m.remote, "rust").await.unwrap();
    assert_eq!(installed["ok"], true);
    let binary_release = m.current();
    assert_ne!(binary_release, node_release);
    assert_eq!(installed["releasePath"], binary_release.as_str());
    m.runs_the_binary();

    manager.rollback().await.unwrap();
    assert_eq!(m.current(), node_release);
    m.runs_node();

    manager.rollback().await.unwrap();
    assert_eq!(m.current(), binary_release);
    m.runs_the_binary();

    // The metadata is still what the Node version accepts, and still names what it installed.
    let metadata = read_deployment(&m.layout).unwrap().unwrap();
    assert_eq!(metadata["nodePath"], m.node.as_str());
    assert_eq!(metadata["npmRestore"]["version"], "1.1.34");
    assert_eq!(metadata["requestedRef"], "rust");
    assert!(m.systemctl.borrow().iter().any(|c| c == "systemctl restart teamclaude.service"));
}

#[tokio::test(flavor = "local")]
async fn a_unit_installed_by_node_refuses_a_binary_release_before_the_links_move() {
    let m = machine();
    m.node_deployment();
    let before = m.current();
    let manager = create_deploy_manager(m.deps());
    let error = manager.deploy_ref("rust").await.unwrap_err();
    assert!(error.message.contains("teamrouter deploy install"), "{}", error.message);
    assert_eq!(m.current(), before);
    assert!(!m.systemctl.borrow().iter().any(|c| c.contains("restart")));
}

/// A release of `rust` made by `deploy ref` on a fresh deployment of the binary.
async fn second_release(deps: Dependencies) -> crate::error::Result<Value> {
    create_deploy_manager(deps).deploy_ref("rust").await
}

async fn installed(m: &Machine) {
    create_deploy_manager(m.deps()).install(&m.remote, "rust").await.unwrap();
}

fn binary_of(m: &Machine) -> String {
    std::fs::read_to_string(join(&m.current(), "bin/teamclaude")).unwrap()
}

#[tokio::test(flavor = "local")]
async fn the_binary_comes_from_the_given_file_the_tree_or_the_build_command() {
    let mut m = machine();
    installed(&m).await;
    assert!(binary_of(&m).contains("rust"));

    // A new file at the same commit is a new release: the selected one is not changed in place.
    let first = m.current();
    create_deploy_manager(m.deps()).install(&m.remote, "rust").await.unwrap();
    assert_eq!(m.current(), first, "the same file: the release is reused");
    script(&m.binary, "echo newer");
    create_deploy_manager(m.deps()).install(&m.remote, "rust").await.unwrap();
    assert_ne!(m.current(), first);
    assert!(binary_of(&m).contains("newer"));
    assert!(std::fs::read_to_string(join(&first, "bin/teamclaude")).unwrap().contains("rust"));

    // Nothing to take it from.
    m.env.retain(|(k, _)| k != "TEAMCLAUDE_DEPLOY_BINARY");
    let selected = m.current();
    let error = second_release(m.deps()).await.unwrap_err();
    assert!(error.message.contains("TEAMROUTER_DEPLOY_BINARY"), "{}", error.message);
    assert_eq!(m.current(), selected);

    // The build command leaves it in the release.
    m.env.push((
        "TEAMROUTER_DEPLOY_BUILD".into(),
        "mkdir -p bin && printf '#!/bin/sh\\necho built\\n' > bin/teamclaude && chmod 755 bin/teamclaude".into(),
    ));
    second_release(m.deps()).await.unwrap();
    assert!(binary_of(&m).contains("built"));

    // The tree ships one, which wins over building.
    git(&m.source, &["switch", "rust"]);
    script(&join(&m.source, "bin/teamclaude"), "echo shipped");
    commit(&m.source, "shipped");
    git(&m.source, &["push", &m.remote, "rust"]);
    second_release(m.deps()).await.unwrap();
    assert!(binary_of(&m).contains("shipped"));
}

#[tokio::test(flavor = "local")]
async fn a_binary_that_does_not_start_is_never_activated() {
    let m = machine();
    installed(&m).await;
    let selected = m.current();
    script(&m.binary, "exit 7");
    let error = second_release(m.deps()).await.unwrap_err();
    assert!(error.message.contains("candidate tests exited 7"), "{}", error.message);
    assert_eq!(m.current(), selected);
}

#[tokio::test(flavor = "local")]
async fn a_node_release_ignores_the_configured_binary_and_needs_a_node_that_runs_it() {
    let m = machine();
    installed(&m).await;
    create_deploy_manager(m.deps()).deploy_ref("master").await.unwrap();
    assert!(!std::path::Path::new(&join(&m.current(), "bin/teamclaude")).exists());
    m.runs_node();

    let other = machine();
    let mut deps = other.deps();
    let discover = deps.discover_bootstrap.clone().unwrap();
    deps.discover_bootstrap = Some(Rc::new(move || {
        let reason = Some("teamrouter deploy requires Node.js 20 or newer; found 18.0.0".to_string());
        Ok(Bootstrap { node_error: reason, ..discover()? })
    }));
    let error = create_deploy_manager(deps).install(&other.remote, "master").await.unwrap_err();
    assert!(error.message.contains("Node.js 20"), "{}", error.message);
    assert!(other.systemctl.borrow().iter().all(|asked| asked.starts_with("systemctl show ")));
}

/// The sample writes the unit's paths as they are; a space would split one and a line break would add a directive.
#[tokio::test(flavor = "local")]
async fn a_config_path_cannot_break_out_of_the_unit() {
    let mut l = layout("/root", "linux");
    l.config_path = "/home/a b/\"c\".json".into();
    let unit = super::service::render_systemd_service(&l, "/node");
    assert!(unit.contains("Environment=\"TEAMCLAUDE_CONFIG=/home/a b/\\\"c\\\".json\"\n"), "{unit}");

    let m = machine();
    let mut deps = m.deps();
    deps.layout.config_path = "/cfg.json\nExecStartPre=/bin/evil".into();
    let error = create_deploy_manager(deps).install(&m.remote, "rust").await.unwrap_err();
    assert!(error.message.contains("control character"), "{}", error.message);
    assert!(m.systemctl.borrow().is_empty());
}

// ── Undoing a failed deploy ──────────────────────────────────

/// Everything a failed deploy must leave as it was.
#[derive(Debug, PartialEq)]
struct Snapshot {
    current: Option<std::path::PathBuf>,
    previous: Option<std::path::PathBuf>,
    unit: Option<String>,
    command: Option<String>,
    metadata: Option<String>,
    origin: String,
    refs: String,
    running: String,
    enabled: bool,
}

impl Machine {
    fn snapshot(&self) -> Snapshot {
        let l = &self.layout;
        let read = |path: &str| std::fs::read_to_string(path).ok();
        let in_repo = |argv: &[&str]| {
            if std::path::Path::new(&l.repo).exists() { git(&l.repo, argv) } else { String::new() }
        };
        Snapshot {
            current: std::fs::read_link(&l.current).ok(),
            previous: std::fs::read_link(&l.previous).ok(),
            unit: read(&l.service_file),
            command: read(&self.launcher),
            metadata: read(&l.metadata_file),
            origin: in_repo(&["remote", "get-url", "origin"]),
            refs: in_repo(&["for-each-ref"]),
            running: self.unit.running(),
            enabled: self.unit.enabled.get(),
        }
    }

    /// A binary that passes the check of a candidate and is no proxy when it is the service.
    fn bad_binary(&self, as_a_service: &str) {
        script(&self.binary, &format!("[ \"$1\" = version ] || {as_a_service}"));
    }
}

const BAD: [&str; 2] = ["echo hangs", "exit 1"];

#[tokio::test(flavor = "local")]
async fn a_candidate_that_hangs_or_dies_gives_way_to_the_release_that_ran() {
    for bad in BAD {
        let m = machine();
        m.node_deployment();
        let before = m.snapshot();
        m.bad_binary(bad);
        let error = create_deploy_manager(m.deps()).install(&m.remote, "rust").await.unwrap_err();
        assert_eq!(error.message, "deployment did not become healthy after 20 attempts", "{bad}");
        assert_eq!(m.snapshot(), Snapshot { refs: m.snapshot().refs, ..before }, "{bad}");
        m.runs_node();
    }
}

#[tokio::test(flavor = "local")]
async fn a_service_that_was_down_is_left_down_and_no_health_is_asked_of_it() {
    for bad in BAD {
        // Down and not started at boot.
        let m = machine();
        m.node_deployment();
        m.unit.systemctl(&["stop".into()]);
        m.unit.enabled.set(false);
        let before = m.snapshot();
        m.bad_binary(bad);
        let mut deps = m.deps();
        let checks = Rc::new(Cell::new(0));
        let (count, check) = (checks.clone(), deps.check_health.clone().unwrap());
        deps.check_health = Some(Rc::new(move |metadata| {
            count.set(count.get() + 1);
            check(metadata)
        }));
        let manager = create_deploy_manager(deps);
        let error = manager.install(&m.remote, "rust").await.unwrap_err();
        assert_eq!(error.message, "deployment did not become healthy after 20 attempts", "{bad}");
        assert_eq!(m.snapshot(), Snapshot { refs: m.snapshot().refs, ..before }, "{bad}");
        assert!(checks.get() <= HEALTH_ATTEMPTS, "{bad}: {}", checks.get());

        // No service at all.
        let m = machine();
        m.bad_binary(bad);
        let before = m.snapshot();
        let error = create_deploy_manager(m.deps()).install(&m.remote, "rust").await.unwrap_err();
        assert_eq!(error.message, "deployment did not become healthy after 20 attempts", "{bad}");
        let after = m.snapshot();
        assert_eq!(after, Snapshot { refs: after.refs.clone(), origin: after.origin.clone(), ..before }, "{bad}");
    }
}

#[tokio::test(flavor = "local")]
async fn ref_and_rollback_undo_themselves_whether_the_service_was_up_or_down() {
    for (bad, up) in [(BAD[0], true), (BAD[1], true), (BAD[0], false), (BAD[1], false)] {
        let m = machine();
        installed(&m).await;
        m.bad_binary(bad);
        if !up {
            m.unit.systemctl(&["stop".into()]);
        }
        let before = m.snapshot();
        let manager = create_deploy_manager(m.deps());
        let error = manager.deploy_ref("rust").await.unwrap_err();
        assert_eq!(error.message, "deployment did not become healthy after 20 attempts", "{bad} {up}");
        assert_eq!(m.snapshot(), before, "{bad} {up}");

        // The same release, chosen by hand as the previous one.
        let failed = std::fs::read_dir(&m.layout.releases).unwrap().map(|e| e.unwrap().path());
        let failed = failed.max_by_key(|p| p.metadata().unwrap().modified().unwrap()).unwrap();
        std::os::unix::fs::symlink(failed, &m.layout.previous).unwrap();
        let before = m.snapshot();
        let error = manager.rollback().await.unwrap_err();
        assert_eq!(error.message, "deployment did not become healthy after 20 attempts", "{bad} {up}");
        assert_eq!(m.snapshot(), before, "{bad} {up}");
    }
}

#[tokio::test(flavor = "local")]
async fn a_candidate_that_cannot_be_seen_to_stop_keeps_the_links_and_the_unit() {
    let m = machine();
    m.node_deployment();
    m.bad_binary("echo hangs");
    let mut deps = m.deps();
    let unit = m.unit.clone();
    // Once the candidate is asked about, no stop ends.
    deps.check_health = Some(Rc::new(move |_| {
        unit.stop_hangs.set(true);
        Box::pin(async { Ok(None) })
    }));
    let error = create_deploy_manager(deps).install(&m.remote, "rust").await.unwrap_err();
    for part in
        ["did not become healthy", "state unknown after 60s", "links were left", "backups/", "docs/deployment.md"]
    {
        assert!(error.message.contains(part), "{part}: {}", error.message);
    }
    assert!(m.current().contains("Z-"), "still the candidate: {}", m.current());
    assert!(std::fs::read_to_string(&m.layout.service_file).unwrap().contains("teamclaude-run"));
    assert_eq!(m.unit.running(), "hangs");
}

// ── A service that runs something else ───────────────────────

impl Machine {
    /// A drop-in as `systemctl edit` leaves it, whose program is a healthy proxy.
    fn drop_in(&self) -> String {
        let program = join(&self.home.path().to_string_lossy(), "by-hand");
        script(&program, "echo \"by hand $*\"");
        let directory = format!("{}.d", self.layout.service_file);
        std::fs::create_dir_all(&directory).unwrap();
        let file = join(&directory, "override.conf");
        std::fs::write(&file, format!("[Service]\nExecStart=\nExecStart={program} server --headless\n")).unwrap();
        file
    }
}

#[tokio::test(flavor = "local")]
async fn a_drop_in_that_starts_another_program_is_named_before_anything_changes() {
    for running in [true, false] {
        let m = machine();
        m.node_deployment();
        let manager = create_deploy_manager(m.deps());
        manager.install(&m.remote, "rust").await.unwrap();
        let file = m.drop_in();
        if running {
            m.unit.systemctl(&["restart".into()]);
            assert_eq!(m.unit.running(), "by hand server --headless");
        }
        let before = m.snapshot();
        let releases = std::fs::read_dir(&m.layout.releases).unwrap().count();
        for refused in [
            manager.install(&m.remote, "rust").await,
            manager.deploy_ref("master").await,
            manager.rollback().await,
            manager.restart().await,
        ] {
            let message = refused.unwrap_err().message.clone();
            for part in [&file, "by-hand server --headless", "nothing was changed", "daemon-reload", &m.current()] {
                assert!(message.contains(part), "{part}: {message}");
            }
        }
        assert_eq!(m.snapshot(), before);
        assert_eq!(std::fs::read_dir(&m.layout.releases).unwrap().count(), releases);

        let status = manager.status().await.unwrap();
        assert_eq!(status["service"]["startsOtherBy"], json!([file]));
        assert_eq!(status["service"]["otherProgram"].is_string(), running, "{status}");

        // The way out: without the file every command works again.
        std::fs::remove_file(&file).unwrap();
        manager.rollback().await.unwrap();
        m.runs_node();
        let status = manager.status().await.unwrap();
        assert!(status["service"]["otherProgram"].is_null() && status["service"]["startsOther"].is_null(), "{status}");
    }
}

/// systemd reads the drop-ins of a unit only once there is one: the first install meets them half-way.
#[tokio::test(flavor = "local")]
async fn a_first_install_under_a_drop_in_leaves_nothing_behind() {
    let m = machine();
    let file = m.drop_in();
    let before = m.snapshot();
    let error = create_deploy_manager(m.deps()).install(&m.remote, "rust").await.unwrap_err();
    assert!(error.message.starts_with("the service would not start the selected release"), "{}", error.message);
    assert!(error.message.contains(&file), "{}", error.message);
    let after = m.snapshot();
    assert_eq!(after, Snapshot { refs: after.refs.clone(), origin: after.origin.clone(), ..before });
    assert!(!m.systemctl.borrow().iter().any(|asked| asked.starts_with("systemctl start")));
}

#[tokio::test(flavor = "local")]
async fn uninstall_works_under_a_drop_in_and_says_that_it_stays() {
    let m = machine();
    installed(&m).await;
    let file = m.drop_in();
    let mut deps = m.deps();
    deps.validate_uninstall_layout = Some(Rc::new(|_, _| Ok(())));
    deps.assert_safe_root_removal = Some(Rc::new(|_, _| Ok(())));
    let outcome = create_deploy_manager(deps).uninstall(Some(false)).await.unwrap();
    assert_eq!((&outcome["ok"], &outcome["removedRoot"]), (&json!(true), &json!(true)));
    assert!(outcome["warning"].as_str().unwrap().contains(&file), "{outcome}");
    assert!(std::path::Path::new(&file).exists());
}

/// Whatever keeps the release from running, an answer of another program is no success.
#[tokio::test(flavor = "local")]
async fn the_answer_of_another_program_is_not_the_health_of_the_release() {
    let m = machine();
    m.node_deployment();
    let old = m.current();
    let mut deps = m.deps();
    let known = old.clone();
    deps.inspect = Some(Rc::new(move |_, release| {
        if release == known { Running::Selected } else { Running::Other("/usr/local/bin/other server".into()) }
    }));
    let manager = create_deploy_manager(deps);
    let before = m.snapshot();
    let error = manager.install(&m.remote, "rust").await.unwrap_err();
    for part in ["not the selected release", "/usr/local/bin/other server", "Z-"] {
        assert!(error.message.contains(part), "{part}: {}", error.message);
    }
    assert!(!error.message.contains("Rollback"), "{}", error.message);
    assert_eq!(m.snapshot(), Snapshot { refs: m.snapshot().refs, ..before });

    let error = manager.deploy_ref("master").await.unwrap_err();
    assert!(error.message.starts_with("the service answers, but what it runs is not"), "{}", error.message);
    assert_eq!(m.current(), old);
    m.runs_node();
}

// ── What a rollback meets ────────────────────────────────────

/// The starts of a release that dies count against the limit for the one that is put back.
#[tokio::test(flavor = "local")]
async fn a_release_that_dies_does_not_use_up_the_starts_of_the_one_before() {
    let m = machine();
    installed(&m).await;
    m.unit.starts_left.set(Some(START_LIMIT));
    m.bad_binary("exit 1");
    let before = m.snapshot();
    let manager = create_deploy_manager(m.deps());
    let error = manager.deploy_ref("rust").await.unwrap_err();
    assert_eq!(error.message, "deployment did not become healthy after 20 attempts");
    assert_eq!(m.snapshot(), before);

    // A service that is down for its limit is brought back by the commands that restart it.
    m.unit.starts_left.set(Some(0));
    m.unit.process.take();
    manager.restart().await.unwrap();
    m.runs_the_binary();
}

/// The directory of the command cannot be written: the command was not replaced, and there is nothing to put back.
#[tokio::test(flavor = "local")]
async fn a_command_that_was_not_replaced_is_no_failed_rollback() {
    let m = machine();
    m.node_deployment();
    let before = m.snapshot();
    let directory = std::path::Path::new(&m.launcher).parent().unwrap();
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o555)).unwrap();
    let error = create_deploy_manager(m.deps()).install(&m.remote, "rust").await.unwrap_err();
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(error.message.starts_with("EACCES: permission denied, open"), "{}", error.message);
    assert_eq!(m.snapshot(), Snapshot { refs: m.snapshot().refs, ..before });
    m.runs_node();
}

/// What cannot be put back is said beside the state of the service, whose health is still asked for.
#[tokio::test(flavor = "local")]
async fn a_step_that_cannot_be_undone_does_not_hide_that_the_service_is_healthy() {
    let m = machine();
    m.node_deployment();
    let mut deps = m.deps();
    let directory = std::path::Path::new(&m.launcher).parent().unwrap().to_path_buf();
    let (locked, unit, checks) = (directory.clone(), m.unit.clone(), Rc::new(Cell::new(0)));
    let count = checks.clone();
    deps.check_health = Some(Rc::new(move |_| {
        count.set(count.get() + 1);
        let answer = unit.answers();
        Box::pin(async move { Ok(answer) })
    }));
    // The command was replaced, and the metadata cannot be written; nor can the directory from then on.
    deps.write_deployment = Some(Rc::new(move |_, _| {
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        Err(crate::error::Error::new("disk full"))
    }));
    let error = create_deploy_manager(deps).install(&m.remote, "rust").await.unwrap_err();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755)).unwrap();
    for part in ["disk full", "The service runs as before and is healthy, but not everything was put back: EACCES"] {
        assert!(error.message.contains(part), "{part}: {}", error.message);
    }
    assert_eq!(checks.get(), 2);
    let entry = join(&m.layout.current, "src/index.js");
    assert_eq!(m.unit.running(), format!("node {entry} server --headless"));
}

/// The operator's session ends while the candidate starts. Without the shield this ends the test run.
#[tokio::test(flavor = "local")]
async fn the_end_of_the_session_does_not_leave_an_unchecked_release_selected() {
    for bad in [true, false] {
        let m = machine();
        installed(&m).await;
        if bad {
            m.bad_binary("exit 1");
        }
        let before = m.snapshot();
        let mut deps = m.deps();
        deps.shield = true;
        let unit = m.unit.clone();
        let groups = Rc::new(RefCell::new(Vec::new()));
        let seen = groups.clone();
        deps.check_health = Some(Rc::new(move |_| {
            // A child of these minutes is not in the group the terminal signals.
            let group = default_runner(10_000.0)("sh", &["-c".into(), "ps -o pgid= -p $$".into()], &Default::default());
            seen.borrow_mut().push(group.unwrap().stdout.trim().parse::<i32>().ok());
            for signal in [rustix::process::Signal::HUP, rustix::process::Signal::TERM] {
                rustix::process::kill_process(rustix::process::getpid(), signal).unwrap();
            }
            let answer = unit.answers();
            Box::pin(async move { Ok(answer) })
        }));
        let outcome = create_deploy_manager(deps).deploy_ref("rust").await;
        assert_eq!(outcome.is_err(), bad);
        if bad {
            assert_eq!(m.snapshot(), before);
        } else {
            assert_ne!(m.snapshot().current, before.current);
        }
        m.runs_the_binary();
        let own = rustix::process::getpgrp().as_raw_nonzero().get();
        assert!(groups.borrow().iter().flatten().all(|group| *group != own), "{groups:?}");
    }
}

// ── Another repository ───────────────────────────────────────

/// A repository of this program alone, on `main`, with a tag of the name `old` the other one uses for its own commit.
fn rust_repository(m: &Machine) -> String {
    git(&m.source, &["tag", "old", "master"]);
    git(&m.source, &["push", &m.remote, "old"]);
    let root = m.home.path().to_string_lossy().into_owned();
    let work = join(&root, "rust-work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-b", "main"]);
    git(&work, &["config", "user.email", "test@example.com"]);
    git(&work, &["config", "user.name", "TeamClaude Test"]);
    std::fs::write(join(&work, "Cargo.toml"), "[package]\n").unwrap();
    commit(&work, "rust alone");
    git(&work, &["tag", "old"]);
    let bare = join(&root, "rust alone.git");
    git(&root, &["clone", "--bare", &work, &bare]);
    bare
}

#[tokio::test(flavor = "local")]
async fn a_node_deployment_moves_to_another_repository_and_keeps_its_releases() {
    let m = machine();
    m.node_deployment();
    let other = rust_repository(&m);
    let node_release = m.current();
    git(&m.layout.repo, &["fetch", "--tags", "origin"]);

    let before = m.snapshot();
    let manager = create_deploy_manager(m.deps());
    let error = manager.install(&other, "main").await.unwrap_err();
    assert!(error.message.contains("different remote") && error.message.contains("--switch-remote"), "{error:?}");
    assert_eq!(m.snapshot(), before);

    manager.install_from(&other, "main", true).await.unwrap();
    m.runs_the_binary();
    let url = format!("file://{}", other.replace(' ', "%20"));
    let metadata = read_deployment(&m.layout).unwrap().unwrap();
    assert_eq!((&metadata["remoteUrl"], &metadata["requestedRef"]), (&json!(url), &json!("main")));
    assert_eq!(metadata["npmRestore"]["version"], "1.1.34");
    assert_eq!(git(&m.layout.repo, &["remote", "get-url", "origin"]), url);
    let binary_release = m.current();

    manager.rollback().await.unwrap();
    assert_eq!(m.current(), node_release);
    m.runs_node();
    manager.rollback().await.unwrap();
    assert_eq!(m.current(), binary_release);
    m.runs_the_binary();

    // The refs are the other repository's, the tag of the same name too, and a kept release is still known by commit.
    let head = |release: &str| git(release, &["rev-parse", "HEAD"]);
    let refs =
        git(&m.layout.repo, &["for-each-ref", "--format=%(refname)", "refs/remotes/origin/*", "refs/teamclaude-*"]);
    assert_eq!(
        refs.lines().filter(|r| *r != "refs/remotes/origin/HEAD").collect::<Vec<_>>(),
        ["refs/remotes/origin/main"]
    );
    for wanted in ["main", "old"] {
        assert_eq!(manager.deploy_ref(wanted).await.unwrap()["commit"], head(&binary_release).as_str(), "{wanted}");
    }
    assert!(manager.deploy_ref("master").await.unwrap_err().message.contains("Cannot resolve"));
    manager.deploy_ref(&head(&node_release)).await.unwrap();
    m.runs_node();

    // The flag changes nothing for the same repository, and leads back as well.
    manager.install_from(&other, "main", true).await.unwrap();
    manager.install_from(&m.remote, "master", true).await.unwrap();
    m.runs_node();
    assert_eq!(read_deployment(&m.layout).unwrap().unwrap()["remoteUrl"], m.remote.as_str());
}

#[tokio::test(flavor = "local")]
async fn a_move_that_fails_at_any_step_leaves_the_old_repository_and_release() {
    type Change = fn(&Machine, &mut Dependencies);
    let steps: [(&str, &str, Change); 7] = [
        ("fetch", "does not appear to be a git repository", |m, _| {
            std::fs::remove_dir_all(m.home.join("rust alone.git/objects")).unwrap();
        }),
        ("ref", "Cannot resolve", |m, _| {
            git(&m.home.join("rust alone.git").to_string_lossy(), &["branch", "-m", "main", "trunk"]);
        }),
        ("check", "candidate tests exited 7", |m, _| script(&m.binary, "exit 7")),
        ("health", "did not become healthy", |m, _| m.bad_binary("echo hangs")),
        ("remote", "set-url refused", |m, deps| {
            let real = m.run();
            deps.run = Some(Rc::new(move |command, argv, options| {
                let new_address = argv.last().is_some_and(|a| a.contains("rust%20alone"));
                if argv.iter().any(|a| a == "set-url") && new_address {
                    return Ok(result(1, "", "set-url refused"));
                }
                real(command, argv, options)
            }));
        }),
        ("launcher", "exit code 3", |m, _| {
            // The third call is the smoke test of the launcher that is already in place.
            let count = m.home.join("count").to_string_lossy().into_owned();
            let body = format!("echo x >> {count}; [ $(grep -c x {count}) -lt 4 ] || [ \"$1\" = server ] || exit 3");
            script(&m.binary, &format!("{body}; echo \"rust $*\""));
        }),
        ("metadata", "disk full", |_, deps| {
            deps.write_deployment = Some(Rc::new(|_, _| Err(crate::error::Error::new("disk full"))));
        }),
    ];
    for (step, expected, change) in steps {
        let m = machine();
        m.node_deployment();
        let other = rust_repository(&m);
        git(&m.layout.repo, &["fetch", "--tags", "origin"]);
        let before = m.snapshot();
        let mut deps = m.deps();
        change(&m, &mut deps);
        let error = create_deploy_manager(deps).install_from(&other, "main", true).await.unwrap_err();
        assert!(error.message.contains(expected), "{step}: {}", error.message);
        assert!(!error.message.contains("Rollback also failed"), "{step}: {}", error.message);
        assert_eq!(m.snapshot(), before, "{step}");
        m.runs_node();
    }
}

#[tokio::test(flavor = "local")]
async fn a_move_cut_short_between_the_repository_and_the_metadata_is_finished_by_a_repeat() {
    let m = machine();
    m.node_deployment();
    let other = rust_repository(&m);
    let url = super::git_releases::local_source(&other).unwrap();
    git(&m.layout.repo, &["remote", "set-url", "origin", &url]);
    let manager = create_deploy_manager(m.deps());
    let error = manager.deploy_ref("master").await.unwrap_err();
    assert!(error.message.contains("--switch-remote"), "{}", error.message);
    manager.install_from(&other, "main", true).await.unwrap();
    m.runs_the_binary();
    assert_eq!(read_deployment(&m.layout).unwrap().unwrap()["remoteUrl"], url.as_str());
}
