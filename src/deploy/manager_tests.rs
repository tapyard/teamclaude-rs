use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use serde_json::{Value, json};

use super::git_releases::{Release, ReleaseStore, RemoteBefore, Repository, Selection};
use super::launcher::{Bootstrap, Handoff, HandoffOutcome, LauncherChoice};
use super::launcher_tests::result;
use super::layout::Layout;
use super::manager::*;
use super::process::{Run, RunOptions, RunResult, args, basename, dirname, join};
use super::running::Running;
use super::service::{Backup, DeployService, MainPid, ServiceAdapter};
use crate::error::{Error, Result};
use crate::support::{FakeUpstream, Reply, TempDir};

pub(super) const REMOTE: &str = "https://github.com/dzamataev/teamclaude.git";
pub(super) const OLD_RELEASE: &str = "/opt/teamclaude/releases/old";
const CANDIDATE: &str = "/opt/teamclaude/releases/20260827T103003Z-1342e92b7207";
const COMMIT: &str = "1342e92b7207d5e3bb5af08402909810d7378019";

pub(super) type Calls = Rc<RefCell<Vec<String>>>;

/// Failures to inject into the fakes, by operation: once, or every time.
#[derive(Clone, Default)]
pub(super) struct Faults(Rc<RefCell<HashMap<String, (Error, bool)>>>);

impl Faults {
    pub fn once(&self, operation: &str, error: &Error) {
        self.0.borrow_mut().insert(operation.into(), (error.clone(), false));
    }

    pub fn always(&self, operation: &str, message: &str) {
        self.0.borrow_mut().insert(operation.into(), (Error::new(message), true));
    }

    pub fn check(&self, operation: &str) -> Result<()> {
        let mut faults = self.0.borrow_mut();
        match faults.get(operation) {
            Some((error, true)) => Err(error.clone()),
            Some(_) => Err(faults.remove(operation).map(|(error, _)| error).unwrap()),
            None => Ok(()),
        }
    }
}

pub(super) struct FakeStore {
    calls: Calls,
    faults: Faults,
    pub cloned: Cell<bool>,
    pub remote: RefCell<Option<String>>,
    pub selection: RefCell<Selection>,
}

impl FakeStore {
    fn step(&self, name: &str) -> Result<()> {
        self.calls.borrow_mut().push(name.into());
        self.faults.check(name)
    }
}

impl ReleaseStore for FakeStore {
    fn remote_url(&self) -> Result<Option<String>> {
        Ok(self.remote.borrow().clone())
    }
    fn stage_remote(&self, _: &str) -> Result<()> {
        self.step("stageRemote")
    }
    fn resolve_staged_ref(&self, _: &str) -> Result<String> {
        self.step("resolveStagedRef")?;
        Ok(COMMIT.into())
    }
    fn switch_remote(&self, remote_url: &str) -> Result<RemoteBefore> {
        self.step("switchRemote")?;
        let before = self.remote.borrow_mut().replace(remote_url.into()).unwrap();
        Ok(RemoteBefore { remote_url: before })
    }
    fn restore_remote(&self, before: &RemoteBefore) -> Result<()> {
        *self.remote.borrow_mut() = Some(before.remote_url.clone());
        self.step("restoreRemote")
    }
    fn drop_staged(&self) -> Result<()> {
        self.step("dropStaged")
    }
    fn ensure_repository(&self, remote_url: &str) -> Result<Repository> {
        self.step("ensureRepository")?;
        Ok(Repository { cloned: self.cloned.get(), remote_url: remote_url.into() })
    }
    fn fetch(&self) -> Result<()> {
        self.step("fetch")
    }
    fn resolve_ref(&self, _: &str) -> Result<String> {
        self.step("resolveRef")?;
        Ok(COMMIT.into())
    }
    fn create_candidate(&self, _: &str) -> Result<Release> {
        self.step("createCandidate")?;
        Ok(Release { path: CANDIDATE.into(), commit: COMMIT.into() })
    }
    fn read_selection(&self) -> Result<Selection> {
        self.faults.check("readSelection")?;
        Ok(self.selection.borrow().clone())
    }
    fn activate(&self, _: &str) -> Result<Selection> {
        self.step("activateCandidate")?;
        Ok(Selection { current: Some(CANDIDATE.into()), previous: Some(OLD_RELEASE.into()) })
    }
    fn swap_for_rollback(&self) -> Result<Selection> {
        self.step("swapForRollback")?;
        Ok(Selection { current: Some(OLD_RELEASE.into()), previous: Some(CANDIDATE.into()) })
    }
    fn restore_selection(&self, _: &Selection) -> Result<()> {
        self.step("restoreSelection")
    }
    fn describe_release(&self, path: &str) -> Result<Release> {
        let commit = if path == CANDIDATE { COMMIT.into() } else { "b".repeat(40) };
        Ok(Release { path: path.into(), commit })
    }
}

pub(super) struct FakeService {
    calls: Calls,
    faults: Faults,
    pub main_pid: Rc<Cell<i64>>,
    pub backup: Backup,
    /// What `status` answers.
    pub state: RefCell<Value>,
    /// What the MainPID reads answer, one after the other; empty is the live pid.
    pub main_pid_reads: RefCell<Vec<MainPid>>,
    /// Whether a restart starts a new process.
    pub restart_renews: Cell<bool>,
}

impl FakeService {
    fn step(&self, name: &str) -> Result<()> {
        self.calls.borrow_mut().push(name.into());
        self.faults.check(name)
    }
}

impl DeployService for FakeService {
    fn validate_definition(&self, _: &str) -> Result<()> {
        self.step("validateService")
    }
    fn backup_existing(&self) -> Result<Option<Backup>> {
        self.step("backupService")?;
        Ok(Some(self.backup.clone()))
    }
    fn validate_backup(&self, backup: &Backup) -> Result<Backup> {
        self.step("validateBackup")?;
        Ok(Backup { contents: Some("[Service]\nExecStart=/npm/teamclaude\n".into()), ..backup.clone() })
    }
    fn stop(&self) -> LocalBoxFuture<'_, Result<()>> {
        Box::pin(async move { self.step("stopOldService") })
    }
    fn install(&self, _: &str) -> Result<()> {
        self.step("installService")
    }
    fn remove_owned_definition(&self) -> Result<bool> {
        self.step("removeDeploymentService")?;
        Ok(true)
    }
    fn restore(&self, _: Option<&Backup>) -> Result<()> {
        self.step("restoreService")
    }
    fn start(&self) -> Result<()> {
        self.step("startService")
    }
    fn restart(&self) -> LocalBoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.step("restartService")?;
            if self.restart_renews.get() {
                self.main_pid.set(self.main_pid.get() + 1);
            }
            Ok(())
        })
    }
    fn status(&self) -> Result<Value> {
        self.step("serviceHealth")?;
        Ok(self.state.borrow().clone())
    }
    fn logs(&self, lines: f64, follow: bool) -> Result<i32> {
        self.calls.borrow_mut().push(format!("logs:{lines}:{follow}"));
        Ok(0)
    }
    fn main_pid(&self) -> Result<MainPid> {
        let mut reads = self.main_pid_reads.borrow_mut();
        Ok(if reads.is_empty() { MainPid::Pid(self.main_pid.get()) } else { reads.remove(0) })
    }
}

pub(super) fn linux_layout() -> Layout {
    let root = "/opt/teamclaude";
    Layout {
        platform: "linux".into(),
        home: "/root".into(),
        kind: "systemd".into(),
        root: root.into(),
        repo: join(root, "repo"),
        releases: join(root, "releases"),
        current: join(root, "current"),
        previous: join(root, "previous"),
        bin_dir: join(root, "bin"),
        backups: join(root, "backups"),
        metadata_file: join(root, "deployment.json"),
        service_file: "/etc/systemd/system/teamclaude.service".into(),
        log_file: None,
        default_launcher: Some("/usr/local/bin/teamclaude".into()),
        config_path: "/root/.config/teamclaude.json".into(),
    }
}

pub(super) fn metadata(layout: &Layout) -> Value {
    json!({
        "schemaVersion": 1,
        "remoteUrl": REMOTE,
        "requestedRef": "master",
        "nodePath": "/absolute/node",
        "launcherPath": "/usr/local/bin/teamclaude",
        "configPath": layout.config_path,
        "serviceKind": "systemd",
        "installedAt": "2026-08-27T10:30:03.000Z",
        "npmCleanupPending": false,
        "npmRestore": { "packageName": "@karpeleslab/teamclaude", "version": null, "npmPath": "/absolute/npm" },
        "serviceBackup": null,
    })
}

pub(super) struct Fixture {
    pub calls: Calls,
    pub faults: Faults,
    pub writes: Rc<RefCell<Vec<Value>>>,
    pub store: Rc<FakeStore>,
    pub service: Rc<FakeService>,
    pub layout: Layout,
    pub deps: Dependencies,
}

impl Fixture {
    pub fn manager(&self) -> DeployManager {
        create_deploy_manager(self.deps.clone())
    }

    pub fn called(&self, name: &str) -> bool {
        self.calls.borrow().iter().any(|c| c == name)
    }

    pub fn first(&self, name: &str) -> usize {
        self.calls.borrow().iter().position(|c| c == name).unwrap_or_else(|| panic!("never called: {name}"))
    }

    pub fn last(&self, name: &str) -> usize {
        self.calls.borrow().iter().rposition(|c| c == name).unwrap_or_else(|| panic!("never called: {name}"))
    }

    pub fn taken(&self) -> Vec<String> {
        self.calls.borrow().clone()
    }

    pub fn installed(&mut self, value: Value) {
        self.deps.read_deployment = Some(Rc::new(move |_| Ok(Some(value.clone()))));
    }

    pub fn deployed(&mut self) {
        let value = metadata(&self.layout);
        self.installed(value);
    }
}

fn outcome(cleanup_pending: bool, version: Option<&str>, npm: &str) -> HandoffOutcome {
    HandoffOutcome {
        launcher_path: "/usr/local/bin/teamclaude".into(),
        npm_cleanup_pending: cleanup_pending,
        npm_restore: json!({ "packageName": "@karpeleslab/teamclaude", "version": version, "npmPath": npm }),
        warning: None,
    }
}

pub(super) fn fixture() -> Fixture {
    let calls = Calls::default();
    let faults = Faults::default();
    let writes: Rc<RefCell<Vec<Value>>> = Rc::default();
    let layout = linux_layout();
    let main_pid = Rc::new(Cell::new(4242));
    let store = Rc::new(FakeStore {
        calls: calls.clone(),
        faults: faults.clone(),
        cloned: Cell::new(true),
        remote: RefCell::default(),
        selection: RefCell::new(Selection { current: Some(OLD_RELEASE.into()), previous: None }),
    });
    let service = Rc::new(FakeService {
        calls: calls.clone(),
        faults: faults.clone(),
        main_pid: main_pid.clone(),
        backup: Backup {
            source: layout.service_file.clone(),
            backup_path: "/opt/teamclaude/backups/20260827T103003Z/teamclaude.service".into(),
            contents: Some("[Service]\nExecStart=/npm/teamclaude\n".into()),
            sha256: "a".repeat(64),
            was_running: true,
            was_enabled: None,
            restore_on_uninstall: true,
        },
        state: RefCell::new(json!({ "kind": "systemd", "running": true })),
        main_pid_reads: RefCell::default(),
        restart_renews: Cell::new(true),
    });

    let mut deps = Dependencies::new(layout.clone());
    deps.uid = Some(0);
    deps.process_env = Some(Vec::new());
    deps.exists = Some(Rc::new(|_| false));
    deps.store = Some(store.clone());
    deps.service = Some(service.clone());
    deps.load_config = Some(Rc::new(|| Ok(Some(json!({ "accounts": [{ "type": "apikey", "apiKey": "secret" }] })))));
    deps.read_deployment = Some(Rc::new(|_| Ok(None)));
    let (seen, written) = (calls.clone(), writes.clone());
    deps.write_deployment = Some(Rc::new(move |_, value| {
        seen.borrow_mut().push("writeMetadataWithRestoreState".into());
        written.borrow_mut().push(value.clone());
        Ok(())
    }));
    deps.run = Some(Rc::new(|command, argv: &[String], _: &RunOptions| {
        let version = command == "git" && argv.first().is_some_and(|a| a == "--version");
        Ok(result(0, if version { "git version 2.51.0\n" } else { "" }, ""))
    }));
    deps.discover_bootstrap = Some(Rc::new(|| {
        Ok(Bootstrap {
            node_path: "/absolute/node".into(),
            npm_path: "/absolute/npm".into(),
            invoked_command_path: Some("/usr/local/bin/teamclaude".into()),
            install_kind: "global".into(),
            package_version: Some("1.1.13".into()),
            node_error: None,
        })
    }));
    deps.choose_launcher_path =
        Some(Rc::new(|_| LauncherChoice { path: "/usr/local/bin/teamclaude".into(), path_instruction: None }));
    let (seen, fail) = (calls.clone(), faults.clone());
    deps.handoff_launcher = Some(Rc::new(move |_| {
        seen.borrow_mut().push("handoffLauncher".into());
        fail.check("handoffLauncher")?;
        Ok(outcome(false, Some("1.1.13"), "/absolute/npm"))
    }));
    let seen = calls.clone();
    deps.render_service = Some(Rc::new(move |_, _| {
        seen.borrow_mut().push("renderService".into());
        "# owned service".into()
    }));
    deps.write_run_script = Some(Rc::new(|_| Ok(())));
    deps.read_service_definition = Some(Rc::new(|| Ok("# TeamClaude-Owner: teamclaude-git-deploy-v1\n".into())));
    let (seen, fail) = (calls.clone(), faults.clone());
    deps.run_candidate_tests = Some(Rc::new(move |_, _| {
        seen.borrow_mut().push("testCandidate".into());
        let outcome = fail.check("testCandidate");
        Box::pin(async move { outcome })
    }));
    let (seen, fail) = (calls.clone(), faults.clone());
    deps.check_health = Some(Rc::new(move |_| {
        seen.borrow_mut().push("applicationHealth".into());
        let outcome = fail.check("applicationHealth").map(|()| Some(main_pid.get()));
        Box::pin(async move { outcome })
    }));
    // The pids are made up.
    deps.inspect = Some(Rc::new(|_, _| Running::Selected));
    deps.sleep = Some(Rc::new(|_| Box::pin(async {})));
    deps.now = Some(Rc::new(|| crate::js::date::utc(2026, 8, 27, 10, 30, 3, 0)));
    let seen = calls.clone();
    deps.on_stage = Some(Rc::new(move |stage| {
        if stage == "preflight" {
            seen.borrow_mut().push("preflight".into());
        }
    }));
    deps.log = Some(Rc::new(|_| {}));
    deps.warn = Some(Rc::new(|_| {}));
    Fixture { calls, faults, writes, store, service, layout, deps }
}

async fn refusal(fixture: &Fixture, remote: &str, git_ref: &str) -> String {
    fixture.manager().install(remote, git_ref).await.unwrap_err().message.clone()
}

fn only_preflight(fixture: &Fixture, name: &str) {
    assert_eq!(fixture.taken().into_iter().filter(|c| c != "preflight").collect::<Vec<_>>(), [""; 0], "{name}");
}

// js: deploy-manager.test.js:112
#[tokio::test(flavor = "local")]
async fn preflight_failures_never_begin_repository_service_or_launcher_mutation() {
    type Change = Box<dyn Fn(&mut Fixture)>;
    let cases: Vec<(&str, Change, &str)> = vec![
        ("unsupported platform", Box::new(|f| f.deps.layout.platform = "win32".into()), "supports Linux and macOS"),
        ("non-root Linux", Box::new(|f| f.deps.uid = Some(501)), "require root"),
        (
            "old Node",
            Box::new(|f| {
                f.deps.discover_bootstrap = Some(Rc::new(|| Err(Error::new("Node.js 20 or newer is required"))));
            }),
            "Node.js 20",
        ),
        (
            "missing Git",
            Box::new(|f| f.deps.run = Some(Rc::new(|_, _, _| Ok(result(127, "", "not found"))))),
            "Git is required",
        ),
        ("missing config", Box::new(|f| f.deps.load_config = Some(Rc::new(|| Ok(None)))), "config"),
        (
            "empty config",
            Box::new(|f| f.deps.load_config = Some(Rc::new(|| Ok(Some(json!({ "accounts": [] })))))),
            "accounts configured",
        ),
    ];
    for (name, change, expected) in cases {
        let mut f = fixture();
        change(&mut f);
        let message = refusal(&f, REMOTE, "master").await;
        assert!(message.contains(expected), "{name}: {message}");
        only_preflight(&f, name);
    }

    for (name, remote, git_ref, expected) in [
        ("bad URL", "https://user:secret@example.test/repo.git", "master", "credential"),
        ("bad ref", REMOTE, "--upload-pack=evil", "ref"),
    ] {
        let f = fixture();
        let message = refusal(&f, remote, git_ref).await;
        assert!(message.contains(expected), "{name}: {message}");
        only_preflight(&f, name);
    }
}

// js: deploy-manager.test.js:138
#[tokio::test(flavor = "local")]
async fn clean_install_takes_over_only_after_candidate_and_service_validation() {
    let f = fixture();
    let installed = f.manager().install(REMOTE, "master").await.unwrap();
    assert_eq!(
        f.taken(),
        [
            "preflight",
            "ensureRepository",
            "fetch",
            "resolveRef",
            "createCandidate",
            "testCandidate",
            "renderService",
            "validateService",
            "backupService",
            "stopOldService",
            "activateCandidate",
            "installService",
            "startService",
            "serviceHealth",
            "applicationHealth",
            "handoffLauncher",
            "writeMetadataWithRestoreState",
        ]
    );
    let backup = &f.service.backup;
    assert_eq!(
        installed,
        json!({
            "ok": true, "partial": false, "requestedRef": "master", "commit": COMMIT,
            "releasePath": CANDIDATE, "launcherPath": "/usr/local/bin/teamclaude",
            "npmCleanupPending": false,
            "npmRestore": { "packageName": "@karpeleslab/teamclaude", "version": "1.1.13", "npmPath": "/absolute/npm" },
            "serviceBackup": {
                "source": backup.source, "backupPath": backup.backup_path, "sha256": backup.sha256,
                "wasRunning": true, "restoreOnUninstall": true,
            },
        })
    );
    let writes = f.writes.borrow();
    assert!(writes[0]["serviceBackup"].get("contents").is_none());
    assert_eq!(writes[0]["nodePath"], "/absolute/node");
    assert_eq!(writes[0]["requestedRef"], "master");
}

// js: deploy-manager.test.js:163
#[tokio::test(flavor = "local")]
async fn install_compensates_every_failed_takeover_boundary_and_rechecks_restored_health() {
    for (boundary, activation_expected) in [
        ("stopOldService", false),
        ("activateCandidate", false),
        ("installService", true),
        ("startService", true),
        ("serviceHealth", true),
        ("applicationHealth", true),
        ("handoffLauncher", true),
    ] {
        let f = fixture();
        let failure = Error::new(format!("candidate failed at {boundary}"));
        f.faults.once(boundary, &failure);
        assert_eq!(f.manager().install(REMOTE, "master").await.unwrap_err(), failure, "{boundary}");
        assert!(f.writes.borrow().is_empty(), "{boundary}");
        assert_eq!(f.called("restoreSelection"), activation_expected, "{boundary}");
        let restored = f.last("restoreService");
        // The sample restores the unit before the links and never stops the candidate (docs/differences.md).
        assert!(f.last("stopOldService") > f.first(boundary), "{boundary}");
        assert!(f.last("stopOldService") < restored, "{boundary}");
        if activation_expected {
            assert!(f.last("stopOldService") < f.last("restoreSelection"), "{boundary}");
            assert!(f.last("restoreSelection") < restored, "{boundary}");
        }
        assert!(f.last("serviceHealth") > restored, "{boundary}");
        assert!(f.last("applicationHealth") > restored, "{boundary}");
    }
}

// js: deploy-manager.test.js:224
#[tokio::test(flavor = "local")]
async fn rollback_failure_reports_both_candidate_and_compensation_errors() {
    let f = fixture();
    f.faults.always("startService", "candidate start exploded");
    f.faults.always("restoreService", "old service restore exploded");
    let message = refusal(&f, REMOTE, "master").await;
    assert!(message.contains("candidate start exploded"), "{message}");
    assert!(message.contains("old service restore exploded"), "{message}");
    assert!(message.contains("logs"), "{message}");
}

// js: deploy-manager.test.js:239
#[tokio::test(flavor = "local")]
async fn pending_npm_cleanup_is_recorded_as_the_only_partial_install_result() {
    let mut f = fixture();
    let seen = f.calls.clone();
    f.deps.handoff_launcher = Some(Rc::new(move |_| {
        seen.borrow_mut().push("handoffLauncher".into());
        let warning = Some("Run npm uninstall -g @karpeleslab/teamclaude".into());
        Ok(HandoffOutcome { warning, ..outcome(true, Some("1.1.13"), "/absolute/npm") })
    }));
    let installed = f.manager().install(REMOTE, "master").await.unwrap();
    assert_eq!(installed["ok"], false);
    assert_eq!(installed["partial"], true);
    assert_eq!(installed["npmCleanupPending"], true);
    assert!(installed["warning"].as_str().unwrap().contains("npm uninstall -g"));
    assert_eq!(f.writes.borrow()[0]["npmCleanupPending"], true);
    assert!(!f.called("restoreSelection"));
    assert!(!f.called("restoreService"));
}

// js: deploy-manager.test.js:260
#[tokio::test(flavor = "local")]
async fn idempotent_install_reuses_a_healthy_current_commit_and_preserves_original_restore_metadata() {
    let mut f = fixture();
    let original_backup = json!({
        "source": f.layout.service_file,
        "backupPath": "/opt/teamclaude/backups/original/teamclaude.service",
        "sha256": "c".repeat(64), "wasRunning": true, "restoreOnUninstall": true,
    });
    let existing = json!({
        "schemaVersion": 1, "remoteUrl": REMOTE, "requestedRef": "master", "nodePath": "/old/node",
        "launcherPath": "/usr/local/bin/teamclaude", "configPath": f.layout.config_path,
        "serviceKind": "systemd", "installedAt": "2026-08-26T10:00:00.000Z", "npmCleanupPending": false,
        "npmRestore": { "packageName": "@karpeleslab/teamclaude", "version": "1.1.12", "npmPath": "/old/npm" },
        "serviceBackup": original_backup,
    });
    f.installed(existing.clone());
    f.store.cloned.set(false);
    *f.store.selection.borrow_mut() = Selection { current: Some(CANDIDATE.into()), previous: Some(OLD_RELEASE.into()) };

    let installed = f.manager().install(REMOTE, "master").await.unwrap();
    assert!(!f.called("createCandidate"));
    assert_eq!(installed["releasePath"], CANDIDATE);
    assert_eq!(installed["npmRestore"], existing["npmRestore"]);
    assert_eq!(installed["serviceBackup"], original_backup);
    assert_eq!(f.writes.borrow()[0]["installedAt"], existing["installedAt"]);
}

// js: deploy-manager.test.js:287
#[tokio::test(flavor = "local")]
async fn an_installed_deployment_with_another_remote_refuses_before_fetch_or_takeover() {
    let mut f = fixture();
    f.installed(json!({ "remoteUrl": "https://example.test/other.git" }));
    let message = refusal(&f, REMOTE, "master").await;
    assert!(message.contains("different remote"), "{message}");
    assert!(!f.called("ensureRepository"));
    assert!(!f.called("fetch"));
    assert!(!f.called("backupService"));
}

// js: deploy-manager.test.js:300
#[tokio::test(flavor = "local")]
async fn legacy_git_layout_is_adopted_without_clone_release_deletion_or_npm_version_invention() {
    let mut f = fixture();
    f.store.cloned.set(false);
    *f.store.selection.borrow_mut() = Selection { current: Some(CANDIDATE.into()), previous: Some(OLD_RELEASE.into()) };
    let handed: Rc<RefCell<Option<Bootstrap>>> = Rc::default();
    let (seen, taken) = (f.calls.clone(), handed.clone());
    f.deps.handoff_launcher = Some(Rc::new(move |handoff: Handoff| {
        seen.borrow_mut().push("handoffLauncher".into());
        *taken.borrow_mut() = Some(handoff.bootstrap.clone());
        Ok(outcome(false, None, &handoff.bootstrap.npm_path))
    }));

    let installed = f.manager().install(REMOTE, "master").await.unwrap();
    assert!(!f.called("createCandidate"));
    assert!(!f.taken().iter().any(|c| c.contains("clone") || c.contains("remove") || c.contains("nginx")));
    assert_eq!(installed["releasePath"], CANDIDATE);
    let handed = handed.borrow().clone().unwrap();
    assert_eq!(handed.install_kind, "git");
    assert_eq!(handed.package_version, None);
    assert_eq!(
        f.writes.borrow()[0]["npmRestore"],
        json!({ "packageName": "@karpeleslab/teamclaude", "version": null, "npmPath": "/absolute/npm" })
    );
}

// js: deploy-manager.test.js:326
#[tokio::test(flavor = "local")]
async fn deploy_ref_tests_an_immutable_candidate_before_activation_and_updates_only_requested_ref() {
    let mut f = fixture();
    f.deployed();
    let deployed = f.manager().deploy_ref("feature/deploy").await.unwrap();
    assert_eq!(
        f.taken(),
        [
            "ensureRepository",
            "fetch",
            "resolveRef",
            "createCandidate",
            "testCandidate",
            "activateCandidate",
            "restartService",
            "serviceHealth",
            "applicationHealth",
            "writeMetadataWithRestoreState",
        ]
    );
    assert_eq!(deployed["ok"], true);
    assert_eq!(deployed["requestedRef"], "feature/deploy");
    assert_eq!(deployed["commit"], COMMIT);
    let mut expected = metadata(&f.layout);
    expected["requestedRef"] = json!("feature/deploy");
    assert_eq!(f.writes.borrow()[0], expected);
}

// js: deploy-manager.test.js:342
#[tokio::test(flavor = "local")]
async fn deploy_ref_test_failure_never_activates_or_restarts() {
    let mut f = fixture();
    f.deployed();
    f.faults.always("testCandidate", "test failure");
    let error = f.manager().deploy_ref("broken").await.unwrap_err();
    assert!(error.message.contains("test failure"));
    assert!(!f.called("activateCandidate"));
    assert!(!f.called("restartService"));
    assert!(f.writes.borrow().is_empty());
}

// js: deploy-manager.test.js:352
#[tokio::test(flavor = "local")]
async fn deploy_ref_restores_selection_and_old_runtime_after_post_activation_failure() {
    let mut f = fixture();
    f.deployed();
    f.faults.once("restartService", &Error::new("candidate restart failed"));
    let error = f.manager().deploy_ref("broken").await.unwrap_err();
    assert_ne!(error.name, "AggregateError");
    assert!(error.message.contains("candidate restart failed"), "{}", error.message);
    let restored = f.first("restoreSelection");
    assert!(restored > f.first("activateCandidate"));
    assert!(f.last("restartService") > restored);
    assert!(f.last("serviceHealth") > restored);
    assert!(f.last("applicationHealth") > restored);
    assert!(f.writes.borrow().is_empty());
}

// js: deploy-manager.test.js:383
#[tokio::test(flavor = "local")]
async fn rollback_swaps_releases_verifies_them_and_restores_the_exact_pair_on_failure() {
    let mut f = fixture();
    f.deployed();
    let rolled = f.manager().rollback().await.unwrap();
    assert_eq!(f.taken(), ["swapForRollback", "restartService", "serviceHealth", "applicationHealth"]);
    assert_eq!(rolled, json!({ "ok": true, "current": OLD_RELEASE, "previous": CANDIDATE }));

    let mut f = fixture();
    f.deployed();
    let checks = Cell::new(0);
    let (seen, pid) = (f.calls.clone(), f.service.main_pid.clone());
    f.deps.check_health = Some(Rc::new(move |_| {
        seen.borrow_mut().push("applicationHealth".into());
        checks.set(checks.get() + 1);
        let answer = (checks.get() > 20).then(|| pid.get());
        Box::pin(async move { Ok(answer) })
    }));
    let error = f.manager().rollback().await.unwrap_err();
    assert!(error.message.contains("deployment did not become healthy"), "{}", error.message);
    let restored = f.first("restoreSelection");
    assert!(restored > f.first("swapForRollback"));
    assert!(f.last("restartService") > restored);
    assert!(f.writes.borrow().is_empty());
}

// js: deploy-manager.test.js:405
#[tokio::test(flavor = "local")]
async fn restart_checks_health_without_touching_git_links_or_metadata() {
    let mut f = fixture();
    f.deployed();
    assert_eq!(f.manager().restart().await.unwrap(), json!({ "ok": true }));
    assert_eq!(f.taken(), ["restartService", "serviceHealth", "applicationHealth"]);
    assert!(f.writes.borrow().is_empty());
}

// js: deploy-manager.test.js:413
#[tokio::test(flavor = "local")]
async fn logs_validates_bounded_integer_line_counts_and_delegates_follow_mode() {
    let mut f = fixture();
    f.deployed();
    let manager = f.manager();
    for lines in [0.0, -1.0, 1.5, 100_001.0] {
        assert!(manager.logs(lines, true).await.unwrap_err().message.contains("lines"));
    }
    assert_eq!(manager.logs(100.0, true).await.unwrap(), json!({ "ok": true, "code": 0 }));
    assert_eq!(manager.logs(25.0, false).await.unwrap(), json!({ "ok": true, "code": 0 }));
    assert_eq!(f.taken(), ["logs:100:true", "logs:25:false"]);
}

// js: deploy-manager.test.js:426
#[tokio::test(flavor = "local")]
async fn status_is_json_safe_and_describes_actual_release_commits() {
    let mut f = fixture();
    let backup = json!({
        "source": f.layout.service_file,
        "backupPath": "/opt/teamclaude/backups/20260827T103003Z/teamclaude.service",
        "sha256": "d".repeat(64), "wasRunning": true, "restoreOnUninstall": false,
    });
    let mut recorded = metadata(&f.layout);
    recorded["serviceBackup"] = backup.clone();
    f.installed(recorded.clone());
    *f.store.selection.borrow_mut() = Selection { current: Some(CANDIDATE.into()), previous: Some(OLD_RELEASE.into()) };
    assert_eq!(
        f.manager().status().await.unwrap(),
        json!({
            "schemaVersion": 1,
            "platform": "linux",
            "root": "/opt/teamclaude",
            "remoteUrl": REMOTE,
            "requestedRef": "master",
            "current": { "path": CANDIDATE, "commit": COMMIT },
            "previous": { "path": OLD_RELEASE, "commit": "b".repeat(40) },
            "service": { "kind": "systemd", "running": true },
            "nodePath": "/absolute/node",
            "launcherPath": "/usr/local/bin/teamclaude",
            "configPath": f.layout.config_path,
            "npmCleanupPending": false,
            "npmRestore": recorded["npmRestore"],
            "serviceBackup": backup,
        })
    );

    let absent = fixture();
    assert_eq!(
        absent.manager().status().await.unwrap(),
        json!({ "installed": false, "platform": "linux", "root": "/opt/teamclaude", "detail": "not installed" })
    );
    assert!(absent.taken().is_empty());
}

// js: deploy-manager.test.js:465
#[tokio::test(flavor = "local")]
async fn operations_other_than_status_explain_how_to_install_when_metadata_is_absent() {
    let f = fixture();
    let manager = f.manager();
    for outcome in [
        manager.deploy_ref("master").await,
        manager.rollback().await,
        manager.restart().await,
        manager.logs(100.0, true).await,
    ] {
        let message = outcome.unwrap_err().message.clone();
        assert!(message.contains("teamrouter deploy install <git-url>"), "{message}");
    }
    assert!(f.taken().is_empty());
}

// The candidate check runs beside the live proxy, so the next tests pin the isolation the default runner gives it:
// a fresh home and a built environment, a systemd scope when one is available, and cleanup after a failure or a
// timeout.

#[derive(Clone)]
enum Shown {
    State(&'static str),
    Failed(&'static str),
}

struct CandidateOptions {
    exists: Vec<String>,
    env: Vec<(&'static str, &'static str)>,
    result: RunResult,
    throws: Option<&'static str>,
    kill: RunResult,
    systemd_state: &'static str,
    scope_states: Vec<Shown>,
    platform: &'static str,
}

impl Default for CandidateOptions {
    fn default() -> Self {
        Self {
            exists: vec!["/run/systemd/system".into()],
            env: Vec::new(),
            result: result(0, "", ""),
            throws: None,
            kill: result(0, "", ""),
            systemd_state: "running",
            scope_states: vec![Shown::State("inactive")],
            platform: "linux",
        }
    }
}

#[derive(Clone)]
struct Observed {
    command: String,
    argv: Vec<String>,
    options: RunOptions,
    mode: u32,
}

impl Observed {
    fn env(&self, name: &str) -> Option<String> {
        self.options.env.as_ref().unwrap().iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
    }

    fn home(&self) -> String {
        self.env("HOME").unwrap()
    }
}

/// Every command run.
type Commands = Rc<RefCell<Vec<(String, Vec<String>)>>>;

struct Candidate {
    base: TempDir,
    f: Fixture,
    calls: Commands,
    events: Calls,
    logs: Calls,
    warnings: Calls,
    removals: Calls,
    observed: Rc<RefCell<Option<Observed>>>,
    sleeps: Rc<Cell<u32>>,
}

impl Candidate {
    async fn deploy(&self) -> Result<Value> {
        self.f.manager().deploy_ref("master").await
    }

    async fn failure(&self) -> String {
        self.deploy().await.unwrap_err().message.clone()
    }

    fn observed(&self) -> Observed {
        self.observed.borrow().clone().unwrap()
    }

    fn systemctl(&self, verb: &str) -> Vec<Vec<String>> {
        let calls = self.calls.borrow();
        calls.iter().filter(|(c, a)| c == "systemctl" && a[0] == verb).map(|(_, a)| a.clone()).collect()
    }

    fn runs(&self) -> usize {
        let calls = self.calls.borrow();
        calls.iter().filter(|(c, _)| ["systemd-run", "choom", "nice"].contains(&c.as_str())).count()
    }

    fn event(&self, name: &str, last: bool) -> usize {
        let events = self.events.borrow();
        let found = |e: &String| e == name;
        if last { events.iter().rposition(found) } else { events.iter().position(found) }.unwrap()
    }

    fn unit(&self) -> String {
        format!("{}.scope", basename(&self.observed().home()))
    }
}

fn candidate(options: CandidateOptions) -> Candidate {
    let base = TempDir::new();
    let mut f = fixture();
    f.deps.layout.platform = options.platform.into();
    f.deployed();
    let calls = Commands::default();
    let events = Calls::default();
    let logs = Calls::default();
    let warnings = Calls::default();
    let removals = Calls::default();
    let observed: Rc<RefCell<Option<Observed>>> = Rc::default();
    let sleeps = Rc::new(Cell::new(0));

    f.deps.run_candidate_tests = None;
    f.deps.candidate_base_dir = Some(base.path().to_string_lossy().into_owned());
    let mut env: Vec<(String, String)> = [
        ("PATH", "/opt/node/bin:/usr/bin:/bin"),
        ("LANG", "en_US.UTF-8"),
        ("LC_ALL", "en_US.UTF-8"),
        ("TEAMCLAUDE_CONFIG", "/root/.config/teamclaude.json"),
        ("TEAMROUTER_CONFIG", "/root/.config/teamrouter.json"),
        ("NODE_OPTIONS", "--max-old-space-size=64"),
    ]
    .iter()
    .chain(&options.env)
    .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
    .collect();
    env.reverse();
    f.deps.process_env = Some(env);
    let files = options.exists.clone();
    f.deps.exists = Some(Rc::new(move |path| files.iter().any(|f| f == path)));
    let lines = logs.clone();
    f.deps.log = Some(Rc::new(move |m| lines.borrow_mut().push(m.into())));
    let lines = warnings.clone();
    f.deps.warn = Some(Rc::new(move |m| lines.borrow_mut().push(m.into())));
    let count = sleeps.clone();
    f.deps.sleep = Some(Rc::new(move |_| {
        count.set(count.get() + 1);
        Box::pin(async {})
    }));
    let (seen, removed) = (events.clone(), removals.clone());
    f.deps.remove_candidate_home = Some(Rc::new(move |home| {
        seen.borrow_mut().push("rm".into());
        removed.borrow_mut().push(home.into());
        std::fs::remove_dir_all(home).unwrap();
    }));
    let states = RefCell::new(options.scope_states.clone());
    let (seen, ran, taken) = (calls.clone(), events.clone(), observed.clone());
    let run: Run = Rc::new(move |command, argv, run_options| {
        seen.borrow_mut().push((command.into(), argv.to_vec()));
        ran.borrow_mut().push(format!("run {command} {}", argv.first().map_or("", String::as_str)));
        let first = argv.first().map_or("", String::as_str);
        if command == "systemctl" && first == "is-system-running" {
            let code = i32::from(options.systemd_state != "running");
            return Ok(result(code, &format!("{}\n", options.systemd_state), ""));
        }
        if command == "systemctl" && first == "kill" {
            assert!(argv[2].ends_with(".scope"), "systemctl kill received a bare unit name: {}", argv[2]);
            return Ok(options.kill.clone());
        }
        if command == "systemctl" && first == "show" {
            let mut states = states.borrow_mut();
            let state = if states.len() > 1 { states.remove(0) } else { states[0].clone() };
            return Ok(match state {
                Shown::Failed(stderr) => result(1, "", stderr),
                Shown::State(name) => {
                    let shown = match name {
                        "active" => "ActiveState=active\nSubState=running\nJob=\n",
                        "deactivating" => {
                            "ActiveState=deactivating\nSubState=stop-sigterm\n\
                             Job=42 /org/freedesktop/systemd1/job/42\n"
                        }
                        "inactive" => "ActiveState=inactive\nSubState=dead\nJob=\n",
                        other => other,
                    };
                    result(0, shown, "")
                }
            });
        }
        if ["systemd-run", "choom", "nice"].contains(&command) {
            use std::os::unix::fs::PermissionsExt;
            let home = run_options.env.as_ref().unwrap().iter().find(|(k, _)| k == "HOME").unwrap().1.clone();
            *taken.borrow_mut() = Some(Observed {
                command: command.into(),
                argv: argv.to_vec(),
                options: run_options.clone(),
                mode: std::fs::metadata(home).unwrap().permissions().mode() & 0o777,
            });
            return match options.throws {
                Some(message) => Err(Error::new(message)),
                None => Ok(options.result.clone()),
            };
        }
        Ok(result(0, "", ""))
    });
    f.deps.run = Some(run);
    Candidate { base, f, calls, events, logs, warnings, removals, observed, sleeps }
}

fn exists_with(paths: &[&str]) -> CandidateOptions {
    CandidateOptions { exists: paths.iter().map(|p| (*p).to_string()).collect(), ..CandidateOptions::default() }
}

fn helper() -> String {
    join(CANDIDATE, "test-helpers/isolate-env.js")
}

const TEST_ARGS: [&str; 3] = ["--test", "--test-concurrency=1", "--test-timeout=120000"];

fn scope_argv(unit: &str, tail: &[&str]) -> Vec<String> {
    let unit = format!("--unit={unit}");
    let mut argv = args(&[
        "--scope",
        "--quiet",
        "--collect",
        &unit,
        "-p",
        "MemoryMax=300M",
        "-p",
        "MemorySwapMax=512M",
        "-p",
        "CPUWeight=20",
        "--",
        "choom",
        "-n",
        "500",
        "--",
        "nice",
        "-n",
        "19",
        "/absolute/node",
    ]);
    argv.extend(args(tail));
    argv
}

// js: deploy-manager.test.js:580
#[tokio::test(flavor = "local")]
async fn candidate_tests_run_in_a_capped_systemd_scope_with_a_built_environment() {
    let helper = helper();
    let c = candidate(exists_with(&["/run/systemd/system", &helper]));
    let decoy = c.base.join("teamclaude-candidate-incumbent");
    std::fs::create_dir(&decoy).unwrap();
    std::fs::write(decoy.join("sentinel"), "keep").unwrap();
    c.deploy().await.unwrap();

    let seen = c.observed();
    let home = seen.home();
    assert_eq!(dirname(&home), c.base.path().to_string_lossy());
    assert!(basename(&home).starts_with("teamclaude-candidate-"));
    assert_eq!(seen.command, "systemd-run");
    let mut tail = TEST_ARGS.to_vec();
    tail.extend(["--import", "./test-helpers/isolate-env.js"]);
    assert_eq!(seen.argv, scope_argv(&c.unit(), &tail));
    assert_eq!(seen.options.cwd.as_deref(), Some(CANDIDATE));
    assert_eq!(seen.options.timeout_ms, Some(30.0 * 60_000.0));
    assert!(seen.options.inherit);
    assert!(seen.options.kill_hard);
    assert_eq!(c.calls.borrow()[0].1, ["is-system-running"]);

    let mut keys: Vec<&str> = seen.options.env.as_ref().unwrap().iter().map(|(k, _)| k.as_str()).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "HOME",
            "LANG",
            "LC_ALL",
            "PATH",
            "TMPDIR",
            "XDG_CACHE_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
        ]
    );
    let env = |name: &str| seen.env(name).unwrap();
    assert_eq!(env("TMPDIR"), home);
    assert_eq!(env("XDG_CONFIG_HOME"), join(&home, ".config"));
    assert_eq!(env("XDG_DATA_HOME"), join(&home, ".local/share"));
    assert_eq!(env("XDG_STATE_HOME"), join(&home, ".local/state"));
    assert_eq!(env("XDG_CACHE_HOME"), join(&home, ".cache"));
    assert_eq!(env("PATH"), "/opt/node/bin:/usr/bin:/bin");
    assert_eq!(env("LANG"), "en_US.UTF-8");
    assert_eq!(env("LC_ALL"), "en_US.UTF-8");
    assert_eq!(seen.mode, 0o700);
    assert_eq!(*c.removals.borrow(), std::slice::from_ref(&home));
    assert!(!std::path::Path::new(&home).exists());
    assert!(decoy.join("sentinel").exists(), "only the created home is removed");
    assert!(c.logs.borrow().join("\n").contains("systemd scope"));
}

// js: deploy-manager.test.js:634
#[tokio::test(flavor = "local")]
async fn manager_detection_needs_a_running_or_degraded_system_manager() {
    let cases: [(&str, CandidateOptions, &str, &str); 5] = [
        (
            "a degraded manager still counts",
            CandidateOptions { systemd_state: "degraded", ..CandidateOptions::default() },
            "systemd-run",
            "systemd scope",
        ),
        (
            "a manager that is not running does not",
            CandidateOptions { systemd_state: "offline", ..exists_with(&["/run/systemd/system", "/usr/bin/choom"]) },
            "choom",
            "choom and nice",
        ),
        ("no systemd system dir", exists_with(&["/usr/bin/choom"]), "choom", "choom and nice"),
        ("Linux without choom uses nice", exists_with(&[]), "nice", "nice only"),
        (
            "macOS uses nice only",
            CandidateOptions { platform: "darwin", ..exists_with(&["/run/systemd/system", "/usr/bin/choom"]) },
            "nice",
            "nice only",
        ),
    ];
    for (name, options, expected, log) in cases {
        let has_system_dir = options.exists.iter().any(|p| p == "/run/systemd/system");
        let c = candidate(options);
        c.deploy().await.unwrap();
        let seen = c.observed();
        assert_eq!(seen.command, expected, "{name}");
        let mut argv = match expected {
            "systemd-run" => scope_argv(&c.unit(), &[]),
            "choom" => args(&["-n", "500", "--", "nice", "-n", "19", "/absolute/node"]),
            _ => args(&["-n", "19", "/absolute/node"]),
        };
        argv.extend(args(&TEST_ARGS));
        assert_eq!(seen.argv, argv, "{name}");
        assert!(c.logs.borrow().join("\n").contains(log), "{name}");
        if !has_system_dir {
            assert!(c.systemctl("is-system-running").is_empty(), "{name}");
        }
    }
}

fn limits(memory: &'static str, swap: &'static str) -> CandidateOptions {
    CandidateOptions {
        env: vec![("TEAMCLAUDE_DEPLOY_TEST_MEMORY_MAX", memory), ("TEAMCLAUDE_DEPLOY_TEST_SWAP_MAX", swap)],
        ..CandidateOptions::default()
    }
}

// js: deploy-manager.test.js:677
#[tokio::test(flavor = "local")]
async fn candidate_memory_caps_accept_a_valid_override_and_ignore_a_bad_one_with_a_warning() {
    let has = |c: &Candidate, value: &str| c.observed().argv.iter().any(|a| a == value);
    let good = candidate(limits("650M", "1G"));
    good.deploy().await.unwrap();
    assert!(has(&good, "MemoryMax=650M") && has(&good, "MemorySwapMax=1G"));
    assert!(good.warnings.borrow().is_empty());

    let bad = candidate(limits("lots", "512MB"));
    bad.deploy().await.unwrap();
    assert!(has(&bad, "MemoryMax=300M") && has(&bad, "MemorySwapMax=512M"));
    let warnings = bad.warnings.borrow().clone();
    assert_eq!(warnings.len(), 2);
    assert!(warnings[0].contains("TEAMCLAUDE_DEPLOY_TEST_MEMORY_MAX=lots"));
    assert!(warnings[1].contains("TEAMCLAUDE_DEPLOY_TEST_SWAP_MAX=512MB"));

    // systemd 249 rejects MemoryMax=0 but a zero swap cap is valid.
    for value in ["0", "0K", "0M", "0G"] {
        let zero = candidate(limits(value, "0"));
        zero.deploy().await.unwrap();
        assert!(has(&zero, "MemoryMax=300M") && has(&zero, "MemorySwapMax=0"), "{value}");
        let warnings = zero.warnings.borrow().clone();
        assert_eq!(warnings.len(), 1, "{value}");
        assert!(warnings[0].contains(&format!("TEAMCLAUDE_DEPLOY_TEST_MEMORY_MAX={value}")), "{value}");
    }
}

// js: deploy-manager.test.js:724
#[tokio::test(flavor = "local")]
async fn the_isolate_env_import_is_added_only_when_the_candidate_ships_the_helper() {
    let helper = helper();
    let with_helper = candidate(exists_with(&["/run/systemd/system", &helper]));
    with_helper.deploy().await.unwrap();
    let argv = with_helper.observed().argv;
    let at = argv.iter().position(|a| a == "--import").unwrap();
    assert_eq!(argv[at + 1], "./test-helpers/isolate-env.js");

    let without = candidate(CandidateOptions::default());
    without.deploy().await.unwrap();
    assert!(!without.observed().argv.iter().any(|a| a == "--import"));
}

/// What every failed candidate leaves behind: nothing activated, and its home gone once the scope is drained.
fn assert_discarded(c: &Candidate) {
    let home = c.observed().home();
    assert!(!c.f.called("activateCandidate"));
    assert!(!c.f.called("restartService"));
    assert_eq!(*c.removals.borrow(), std::slice::from_ref(&home));
    assert!(!std::path::Path::new(&home).exists());
}

// js: deploy-manager.test.js:745
#[tokio::test(flavor = "local")]
async fn a_timed_out_candidate_fails_kills_the_scoped_unit_waits_for_it_to_drain_then_removes_the_home() {
    for code in [1, 0] {
        let c = candidate(CandidateOptions {
            result: RunResult { timed_out: true, ..result(code, "", "timed out") },
            scope_states: vec![Shown::State("active"), Shown::State("deactivating"), Shown::State("inactive")],
            ..CandidateOptions::default()
        });
        // Exit code 0 after the deadline must not activate: the timeout alone fails it.
        assert!(c.failure().await.contains("candidate tests timed out"), "exit code {code}");
        let unit = c.unit();
        let kills = c.systemctl("kill");
        assert_eq!(kills[0], ["kill", "--signal=KILL", &unit]);
        assert_eq!(kills.len(), 2);
        let shows = c.systemctl("show");
        assert_eq!(shows.len(), 3);
        assert_eq!(shows[0], ["show", "-p", "ActiveState,SubState,Job", &unit]);
        assert_eq!(c.sleeps.get(), 2);
        assert!(c.event("run systemctl show", false) < c.event("run systemctl kill", false));
        assert!(c.event("run systemctl show", true) < c.event("rm", false));
        assert_discarded(&c);
    }
}

// js: deploy-manager.test.js:777
#[tokio::test(flavor = "local")]
async fn a_failed_scope_probe_does_not_count_as_drained() {
    let c = candidate(CandidateOptions {
        result: RunResult { timed_out: true, ..result(1, "", "timed out") },
        scope_states: vec![Shown::Failed("D-Bus timeout"), Shown::Failed("D-Bus timeout"), Shown::State("inactive")],
        ..CandidateOptions::default()
    });
    assert!(c.failure().await.contains("candidate tests timed out"));
    assert_eq!(c.systemctl("show").len(), 3);
    assert_eq!(c.sleeps.get(), 2);
    assert!(c.event("run systemctl show", true) < c.event("rm", false));
    assert!(c.warnings.borrow().is_empty());
    assert_discarded(&c);
}

// js: deploy-manager.test.js:802
#[tokio::test(flavor = "local")]
async fn a_nonzero_candidate_exit_still_tears_down_and_drains_its_scope_before_removing_the_home() {
    let c = candidate(CandidateOptions {
        result: result(2, "", "runner died"),
        scope_states: vec![Shown::State("active"), Shown::State("inactive")],
        ..CandidateOptions::default()
    });
    assert!(c.failure().await.contains("candidate tests exited 2"));
    assert_eq!(c.systemctl("kill")[0], ["kill", "--signal=KILL", &c.unit()]);
    assert_eq!(c.systemctl("show").len(), 2);
    assert_eq!(c.sleeps.get(), 1);
    assert!(c.event("run systemctl show", true) < c.event("rm", false));
    assert_discarded(&c);
}

// js: deploy-manager.test.js:826
#[tokio::test(flavor = "local")]
async fn a_failing_candidate_suite_is_not_retried_never_activates_and_removes_its_temp_home() {
    let c = candidate(CandidateOptions { result: result(3, "", "boom"), ..CandidateOptions::default() });
    assert!(c.failure().await.contains("candidate tests exited 3"));
    assert_eq!(c.runs(), 1);
    // The unit was already collected: a successful show says inactive.
    assert!(c.systemctl("kill").is_empty());
    assert_eq!(c.sleeps.get(), 0);
    assert!(c.f.writes.borrow().is_empty());
    assert_discarded(&c);
}

// js: deploy-manager.test.js:849
#[tokio::test(flavor = "local")]
async fn a_collected_scope_after_a_passing_suite_needs_no_kill_and_no_sleep() {
    let c = candidate(CandidateOptions::default());
    assert_eq!(c.deploy().await.unwrap()["ok"], true);
    assert!(c.systemctl("kill").is_empty());
    assert_eq!(c.systemctl("show").len(), 1);
    assert_eq!(c.sleeps.get(), 0);
    assert_eq!(c.removals.borrow().len(), 1);
    assert!(!std::path::Path::new(&c.removals.borrow()[0]).exists());
}

// js: deploy-manager.test.js:865
#[tokio::test(flavor = "local")]
async fn an_unverifiable_scope_teardown_fails_before_activation_and_keeps_the_home() {
    let c = candidate(CandidateOptions {
        scope_states: vec![Shown::State("active")],
        kill: result(1, "", "kill refused"),
        ..CandidateOptions::default()
    });
    let message = c.failure().await;
    let home = c.observed().home();
    assert!(message.contains("could not be verified stopped"), "{message}");
    assert!(message.contains("kill refused") || message.contains("active/running"), "{message}");
    assert!(message.contains(&home), "{message}");
    assert!(!c.f.called("activateCandidate"));
    assert!(c.f.writes.borrow().is_empty());
    assert!(c.removals.borrow().is_empty(), "the home was kept");
    assert!(std::path::Path::new(&home).exists());
    assert_eq!(c.systemctl("kill").len(), 15);
}

// js: deploy-manager.test.js:887
#[tokio::test(flavor = "local")]
async fn a_throwing_runner_still_tears_its_scope_down_before_the_home_is_removed() {
    let c = candidate(CandidateOptions {
        throws: Some("runner exploded"),
        scope_states: vec![Shown::State("active"), Shown::State("inactive")],
        ..CandidateOptions::default()
    });
    assert!(c.failure().await.contains("runner exploded"));
    assert_eq!(c.systemctl("show").len(), 2);
    assert_eq!(c.systemctl("kill").len(), 1);
    assert_eq!(c.sleeps.get(), 1);
    assert!(c.event("run systemctl show", true) < c.event("rm", false));
    assert_discarded(&c);
}

// The deploy's health check comes from the service itself, not from the exit code of a status command. The config
// read is the file the unit was installed with, not this process's.

fn port_of(upstream: &FakeUpstream) -> u16 {
    upstream.url().rsplit(':').next().unwrap().parse().unwrap()
}

async fn status_responder(status: u16, payload: Value, required_key: Option<&'static str>) -> FakeUpstream {
    FakeUpstream::start(move |request| {
        if required_key.is_none_or(|key| request.header("x-api-key") == Some(key)) {
            Reply::json(status, &payload)
        } else {
            Reply::json(401, &json!({ "error": "unauthorized" }))
        }
    })
    .await
}

/// A deployed fixture whose health check reads the config file with this `proxy` section.
fn health_fixture(dir: &TempDir, proxy: Value) -> Fixture {
    let path = dir.write("teamclaude.json", crate::js::stringify(&json!({ "proxy": proxy })));
    let mut f = fixture();
    let mut recorded = metadata(&f.layout);
    recorded["configPath"] = json!(path.to_str().unwrap());
    f.installed(recorded);
    f.deps.load_config = Some(Rc::new(|| Err(Error::new("must not read the process config"))));
    f.deps.check_health = None;
    f
}

async fn deploy_fails_health(f: &Fixture) {
    let error = f.manager().deploy_ref("master").await.unwrap_err();
    let message = &error.message;
    assert!(message.contains("did not become healthy") || message.contains("Rollback also failed"), "{message}");
}

// js: deploy-manager.test.js:933
#[tokio::test(flavor = "local")]
async fn a_json_401_status_answer_fails_deploy_health_and_rolls_back() {
    let responder = status_responder(401, json!({ "error": "unauthorized" }), None).await;
    let dir = TempDir::new();
    let f = health_fixture(&dir, json!({ "port": port_of(&responder), "apiKey": "deploy-key" }));
    deploy_fails_health(&f).await;
    let requests = responder.requests();
    assert!(!requests.is_empty());
    assert!(requests.iter().all(|r| r.path == "/teamclaude/status"));
    assert_eq!(requests[0].header("x-api-key"), Some("deploy-key"));
    assert!(f.called("activateCandidate"));
    assert!(f.called("restoreSelection"));
}

// js: deploy-manager.test.js:956
#[tokio::test(flavor = "local")]
async fn a_2xx_status_payload_passes_deploy_health_from_the_unit_config() {
    let payload = json!({ "accounts": [], "server": { "pid": 4243, "port": 3456 } });
    let responder = status_responder(200, payload, None).await;
    let dir = TempDir::new();
    let f = health_fixture(&dir, json!({ "port": port_of(&responder), "apiKey": "deploy-key" }));
    assert_eq!(f.manager().deploy_ref("master").await.unwrap()["ok"], true);
    assert!(!f.called("restoreSelection"));
    let requests = responder.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("x-api-key"), Some("deploy-key"));
}

// js: deploy-manager.test.js:978
#[tokio::test(flavor = "local")]
async fn a_200_answer_without_the_status_payload_shape_fails_health() {
    let responder = status_responder(200, json!({ "ok": true }), None).await;
    let dir = TempDir::new();
    let f = health_fixture(&dir, json!({ "port": port_of(&responder), "apiKey": "deploy-key" }));
    deploy_fails_health(&f).await;
    assert!(f.called("restoreSelection"));
}

// js: deploy-manager.test.js:997
#[tokio::test(flavor = "local")]
async fn a_wildcard_proxy_host_probes_loopback() {
    for bound in ["0.0.0.0", "::"] {
        let dir = TempDir::new();
        let mut f = health_fixture(&dir, json!({ "port": 3456, "host": bound }));
        let seen = Calls::default();
        let urls = seen.clone();
        f.deps.fetch = Some(Rc::new(move |url, _| {
            urls.borrow_mut().push(url);
            let payload = json!({ "accounts": [], "server": { "pid": 4243 } });
            Box::pin(async move { Ok(crate::transport::fetch::FetchResponse::json_body(200, &payload)) })
        }));
        assert_eq!(f.manager().deploy_ref("master").await.unwrap()["ok"], true);
        assert_eq!(*seen.borrow(), ["http://127.0.0.1:3456/teamclaude/status"]);
    }
}

// js: deploy-manager.test.js:1021
#[tokio::test(flavor = "local")]
async fn a_client_key_only_host_sends_a_full_scope_key_never_an_inference_key() {
    let payload = json!({ "accounts": [], "server": { "pid": 4243, "port": 3456 } });
    let responder = status_responder(200, payload, Some("full-key")).await;
    let dir = TempDir::new();
    let proxy = json!({
        "port": port_of(&responder),
        "trustLoopback": false,
        "clientKeys": [
            { "name": "analytics", "key": "inference-key", "scope": "inference" },
            { "name": "operator", "key": "full-key", "scope": "full" },
        ],
    });
    let f = health_fixture(&dir, proxy);
    assert_eq!(f.manager().deploy_ref("master").await.unwrap()["ok"], true);
    let requests = responder.requests();
    assert_eq!(requests[0].header("x-api-key"), Some("full-key"));
    assert!(!requests.iter().any(|r| r.header("x-api-key") == Some("inference-key")));
}

/// A client key that repeats the shared one narrows it: the server takes the client's entry first.
#[tokio::test(flavor = "local")]
async fn the_health_check_picks_a_key_the_server_takes_for_the_whole_api() {
    let inference = json!({ "name": "phone", "key": "shared", "scope": "inference" });
    let typo = json!({ "name": "tablet", "key": "typo-key", "scope": "ful" });
    let operator = json!({ "name": " operator ", "key": "full-key" });
    let cases = [
        (json!([inference, typo, operator]), Some("full-key")),
        // None would do: the request goes without one, which a server that trusts loopback accepts.
        (json!([inference, typo]), None),
        (json!([operator]), Some("shared")),
    ];
    for (client_keys, expected) in cases {
        let payload = json!({ "accounts": [], "server": { "pid": 4243, "port": 3456 } });
        let responder = status_responder(200, payload, None).await;
        let dir = TempDir::new();
        let proxy = json!({ "port": port_of(&responder), "apiKey": "shared", "clientKeys": client_keys });
        let auth = expected.map(|key| crate::server::auth::resolve_client_auth(&proxy, Some(key)));
        assert!(auth.is_none_or(|auth| auth.ok && !auth.inference_only));
        let f = health_fixture(&dir, proxy);
        assert_eq!(f.manager().deploy_ref("master").await.unwrap()["ok"], true);
        assert_eq!(responder.requests()[0].header("x-api-key"), expected);
    }
}

// js: deploy-manager.test.js:1162
#[tokio::test(flavor = "local")]
async fn a_redirecting_status_answer_is_refused() {
    let responder = FakeUpstream::start(|request| {
        if request.path == "/teamclaude/status" {
            Reply::full(302, &[("location", "/ok")], "")
        } else {
            Reply::json(200, &json!({ "accounts": [], "server": { "pid": 4243 } }))
        }
    })
    .await;
    let dir = TempDir::new();
    let f = health_fixture(&dir, json!({ "port": port_of(&responder), "apiKey": "deploy-key" }));
    deploy_fails_health(&f).await;
    assert!(!responder.requests().iter().any(|r| r.path == "/ok"), "the redirect target was never fetched");
}

// A timed-out `systemctl restart` is not yet a failed deploy: systemd may finish the job after the CLI deadline.

/// The real service adapter over a scripted `systemctl`, in a deployed fixture.
fn adapter_fixture(run: Run) -> Fixture {
    let mut f = fixture();
    f.deployed();
    let adapter =
        ServiceAdapter { run, sleep: Rc::new(|_| Box::pin(async {})), ..ServiceAdapter::new(f.layout.clone()) };
    f.deps.service = Some(Rc::new(adapter));
    f
}

// js: deploy-manager.test.js:1049
#[tokio::test(flavor = "local")]
async fn an_unknown_systemd_state_fails_without_rolling_back_the_links() {
    let restarts = Rc::new(Cell::new(0));
    let count = restarts.clone();
    let run: Run = Rc::new(move |command, argv, _| {
        Ok(match (command, argv[0].as_str()) {
            ("systemctl", "restart") => {
                count.set(count.get() + 1);
                RunResult { timed_out: true, ..result(1, "", "timed out") }
            }
            ("systemctl", "show") if argv[2] == "MainPID" => result(0, "4242\n", ""),
            ("systemctl", "show") => result(1, "", "D-Bus timeout"),
            ("systemctl", "is-enabled") => result(0, "enabled\n", ""),
            ("systemctl", "is-active") => result(0, "active\n", ""),
            _ => result(0, "", ""),
        })
    });
    let f = adapter_fixture(run);
    let message = f.manager().deploy_ref("master").await.unwrap_err().message.clone();
    assert!(message.contains("state unknown after 60s"), "{message}");
    assert!(message.contains("systemctl status teamclaude"), "{message}");
    assert!(message.contains("docs/deployment.md"), "{message}");
    assert!(f.called("activateCandidate"));
    assert!(!f.called("restoreSelection"));
    assert_eq!(restarts.get(), 1);
}

// js: deploy-manager.test.js:1081
#[tokio::test(flavor = "local")]
async fn restart_health_rejects_an_unchanged_main_pid() {
    let mut f = fixture();
    f.deployed();
    f.service.restart_renews.set(false);
    deploy_fails_health(&f).await;
    assert!(f.called("restoreSelection"));
}

// js: deploy-manager.test.js:1094
#[tokio::test(flavor = "local")]
async fn restart_health_rejects_an_http_pid_that_does_not_match_main_pid() {
    let mut f = fixture();
    f.deployed();
    let pid = f.service.main_pid.clone();
    f.deps.check_health = Some(Rc::new(move |_| {
        let answer = Some(pid.get() + 1);
        Box::pin(async move { Ok(answer) })
    }));
    deploy_fails_health(&f).await;
    assert!(f.called("restoreSelection"));
}

// js: deploy-manager.test.js:1108
#[tokio::test(flavor = "local")]
async fn restart_health_accepts_a_fresh_main_pid_matching_the_http_pid() {
    let mut f = fixture();
    f.deployed();
    assert_eq!(f.manager().deploy_ref("master").await.unwrap()["ok"], true);
    assert!(!f.called("restoreSelection"));
}

// js: deploy-manager.test.js:1120
#[tokio::test(flavor = "local")]
async fn an_unreadable_baseline_main_pid_refuses_before_changing_links() {
    const REFUSAL: &str = "cannot read the running teamrouter service MainPID";
    let mut deploy = fixture();
    deploy.deployed();
    *deploy.service.main_pid_reads.borrow_mut() = vec![MainPid::Unreadable; 3];
    let message = deploy.manager().deploy_ref("master").await.unwrap_err().message.clone();
    assert!(message.contains(REFUSAL), "{message}");
    assert!(!deploy.called("activateCandidate"));

    let mut rollback = fixture();
    rollback.deployed();
    *rollback.service.main_pid_reads.borrow_mut() = vec![MainPid::Unreadable; 3];
    let message = rollback.manager().rollback().await.unwrap_err().message.clone();
    assert!(message.contains(REFUSAL), "{message}");
    assert!(!rollback.called("swapForRollback"));
}

// js: deploy-manager.test.js:1140
#[tokio::test(flavor = "local")]
async fn http_healthy_with_an_unreadable_main_pid_is_unknown_state_and_leaves_links() {
    let mut f = fixture();
    f.deployed();
    let mut reads = vec![MainPid::Pid(4242)];
    reads.extend([MainPid::Unreadable; 20]);
    *f.service.main_pid_reads.borrow_mut() = reads;
    f.service.restart_renews.set(false);
    f.deps.check_health = Some(Rc::new(|_| Box::pin(async { Ok(Some(4243)) })));
    let message = f.manager().deploy_ref("master").await.unwrap_err().message.clone();
    assert!(message.contains("MainPID cannot be read"), "{message}");
    assert!(message.contains("systemctl status teamclaude"), "{message}");
    assert!(f.called("activateCandidate"));
    assert!(!f.called("restoreSelection"));
}

/// `systemctl` where the first restart outlives its deadline; `states` answers the follow-up probes.
fn slow_restart(states: Vec<&'static str>, pid_after_first: i64) -> (Rc<Cell<i64>>, Rc<Cell<u32>>, Run) {
    let pid = Rc::new(Cell::new(4242));
    let restarts = Rc::new(Cell::new(0));
    let states = RefCell::new(states);
    let (current, count) = (pid.clone(), restarts.clone());
    let run: Run = Rc::new(move |command, argv, _| {
        Ok(match (command, argv[0].as_str()) {
            ("systemctl", "restart") => {
                count.set(count.get() + 1);
                if count.get() == 1 {
                    // A failed unit has no process.
                    current.set(pid_after_first);
                    RunResult { timed_out: true, ..result(1, "", "timed out") }
                } else {
                    current.set(4243);
                    result(0, "", "")
                }
            }
            ("systemctl", "show") if argv[2] == "MainPID" => result(0, &format!("{}\n", current.get()), ""),
            ("systemctl", "show") => {
                let mut states = states.borrow_mut();
                let state =
                    if states.is_empty() { "ActiveState=failed\nSubState=failed\nJob=\n" } else { states.remove(0) };
                result(0, state, "")
            }
            ("systemctl", "is-enabled") => result(0, "enabled\n", ""),
            ("systemctl", "is-active") => result(0, "active\n", ""),
            _ => result(0, "", ""),
        })
    });
    (pid, restarts, run)
}

fn health_from(f: &mut Fixture, pid: Rc<Cell<i64>>) {
    f.deps.check_health = Some(Rc::new(move |_| {
        let answer = Some(pid.get());
        Box::pin(async move { Ok(answer) })
    }));
}

// js: deploy-manager.test.js:1192
#[tokio::test(flavor = "local")]
async fn a_timed_out_restart_that_settles_active_is_success_and_does_not_roll_back() {
    let states = vec![
        "ActiveState=activating\nSubState=start\nJob=42 /org/freedesktop/systemd1/job/42\n",
        "ActiveState=active\nSubState=running\nJob=\n",
    ];
    let (pid, restarts, run) = slow_restart(states, 4243);
    let mut f = adapter_fixture(run);
    health_from(&mut f, pid);
    assert_eq!(f.manager().deploy_ref("master").await.unwrap()["ok"], true);
    assert!(!f.called("restoreSelection"));
    assert_eq!(restarts.get(), 1);
}

// js: deploy-manager.test.js:1225
#[tokio::test(flavor = "local")]
async fn a_timed_out_restart_that_settles_failed_rolls_back() {
    let states =
        vec!["ActiveState=activating\nSubState=auto-restart\nJob=\n", "ActiveState=failed\nSubState=failed\nJob=\n"];
    let (pid, restarts, run) = slow_restart(states, 0);
    let mut f = adapter_fixture(run);
    health_from(&mut f, pid);
    let message = f.manager().deploy_ref("master").await.unwrap_err().message.clone();
    assert!(message.contains("final state failed/failed"), "{message}");
    assert!(f.called("activateCandidate"));
    assert!(f.called("restoreSelection"));
    assert_eq!(restarts.get(), 2);
}

/// Each step of the rollback after an unhealthy candidate fails in turn; the later ones are still taken.
#[tokio::test(flavor = "local")]
async fn a_rollback_goes_on_past_a_step_that_fails_and_names_it() {
    for (step, steps_after) in [
        ("restoreSelection", vec!["restoreService"]),
        ("restoreService", vec!["startService"]),
        ("stopOldService", vec!["restoreSelection", "restoreService", "restartService", "applicationHealth"]),
    ] {
        let mut f = fixture();
        let (faults, seen, pid) = (f.faults.clone(), f.calls.clone(), f.service.main_pid.clone());
        let checks = Cell::new(0);
        f.deps.check_health = Some(Rc::new(move |_| {
            seen.borrow_mut().push("applicationHealth".into());
            checks.set(checks.get() + 1);
            if checks.get() == HEALTH_ATTEMPTS {
                faults.once(step, &Error::new(format!("{step} exploded")));
            }
            let answer = (checks.get() > HEALTH_ATTEMPTS).then(|| pid.get());
            Box::pin(async move { Ok(answer) })
        }));
        let message = refusal(&f, REMOTE, "master").await;
        assert!(message.contains("did not become healthy after 20 attempts"), "{step}: {message}");
        // A restart gets past a stop that failed, so only the other two are left to report.
        assert_eq!(message.contains(&format!("{step} exploded")), step != "stopOldService", "{step}: {message}");
        for after in steps_after {
            assert!(f.last(after) > f.last(step), "{step}: {after}");
        }
    }
}
