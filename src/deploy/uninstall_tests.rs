use std::rc::Rc;

use serde_json::{Value, json};

use super::git_releases::Selection;
use super::launcher::{Removal, ResolvedNpm};
use super::launcher_tests::result;
use super::manager::*;
use super::manager_tests::{Fixture, fixture, metadata};
use crate::error::Error;

const PACKAGE: &str = "@karpeleslab/teamclaude";

struct Uninstall {
    f: Fixture,
    resolved: ResolvedNpm,
}

/// The fixture of the manager tests with every step of a teardown faked and recorded.
fn uninstall_fixture(version: Option<&str>, restore_on_uninstall: bool, was_running: bool) -> Uninstall {
    let mut f = fixture();
    let backup = json!({
        "source": f.layout.service_file,
        "backupPath": "/opt/teamclaude/backups/original/teamclaude.service",
        "sha256": "a".repeat(64), "wasRunning": was_running, "restoreOnUninstall": restore_on_uninstall,
    });
    let mut recorded = metadata(&f.layout);
    recorded["npmRestore"]["version"] = json!(version);
    recorded["serviceBackup"] = backup;
    let resolved = ResolvedNpm {
        package_spec: format!("{PACKAGE}@{}", version.unwrap_or("latest")),
        node_path: "/absolute/node".into(),
        npm_path: "/absolute/npm".into(),
        command_path: "/npm-prefix/bin/teamclaude".into(),
    };
    let calls = f.calls.clone();
    let note = |name: &'static str| {
        let (calls, faults) = (calls.clone(), f.faults.clone());
        move || {
            calls.borrow_mut().push(name.into());
            faults.check(name)
        }
    };
    let read = note("readMetadata");
    f.deps.read_deployment = Some(Rc::new(move |_| read().map(|()| Some(recorded.clone()))));
    let layout_check = note("validateLayout");
    f.deps.validate_uninstall_layout = Some(Rc::new(move |_, _| layout_check()));
    f.deps.assert_safe_root_removal = Some(Rc::new(|_, _| Ok(())));
    *f.store.selection.borrow_mut() =
        Selection { current: Some("/opt/teamclaude/releases/current".into()), previous: None };
    let definition = note("validateOwnedService");
    f.deps.read_service_definition =
        Some(Rc::new(move || definition().map(|()| "# TeamClaude-Owner: teamclaude-git-deploy-v1\n".into())));
    f.deps.validate_launcher = Some(Rc::new(|_| Ok(LauncherState { exists: true, owned: true, symlink: false })));
    let resolve = note("resolveNpmRestore");
    let answer = resolved.clone();
    f.deps.resolve_npm_restore = Some(Rc::new(move |_| resolve().map(|()| answer.clone())));
    let stage = note("stageOwnedLauncher");
    f.deps.stage_launcher = Some(Rc::new(move |_| stage().map(|()| "/tmp/staged-teamclaude".into())));
    let restore = note("restoreGlobalNpm");
    f.deps.restore_global_npm = Some(Rc::new(move |_, _| restore()));
    let remove = note("removeOwnedLauncherIfStillPresent");
    f.deps.remove_owned_launcher =
        Some(Rc::new(move |_| remove().map(|()| Removal { removed: false, preserved: true })));
    let root = note("removeDeploymentRoot");
    f.deps.remove_deployment_root = Some(Rc::new(root));
    let verify = note("verifyRestoredNpmCommand");
    f.deps.verify_restored_command = Some(Rc::new(move |_| verify()));
    let staged = note("restoreStagedLauncher");
    f.deps.restore_staged_launcher = Some(Rc::new(move |_, _| staged()));
    let cleanup = note("cleanupStagedLauncher");
    f.deps.cleanup_staged_launcher = Some(Rc::new(move |_| cleanup()));
    f.deps.check_health = Some(Rc::new({
        let (calls, pid) = (f.calls.clone(), f.service.main_pid.clone());
        move |_| {
            calls.borrow_mut().push("verifyDeploymentHealth".into());
            let answer = Some(pid.get());
            Box::pin(async move { Ok(answer) })
        }
    }));
    f.deps.run = Some(Rc::new(|_, _, _| Ok(result(0, "", ""))));
    *f.service.state.borrow_mut() = json!({ "installed": true, "running": was_running });
    Uninstall { f, resolved }
}

fn usual() -> Uninstall {
    uninstall_fixture(Some("1.1.13"), true, true)
}

async fn uninstall(u: &Uninstall, restore_npm: bool) -> Value {
    u.f.manager().uninstall(Some(restore_npm)).await.unwrap()
}

async fn refusal(u: &Uninstall, restore_npm: Option<bool>) -> String {
    u.f.manager().uninstall(restore_npm).await.unwrap_err().message.clone()
}

/// What the sample's fake calls its steps, where the shared fake service has another name.
fn renamed(calls: Vec<String>) -> Vec<String> {
    calls
        .into_iter()
        .map(|c| {
            let name = match c.as_str() {
                "stopOldService" => "stopDeploymentService",
                "restoreService" => "restorePriorService",
                "serviceHealth" => "verifyPriorService",
                "installService" => "restoreDeploymentDefinition",
                "startService" => "restartDeploymentService",
                other => other,
            };
            name.to_string()
        })
        .collect()
}

const MUTATIONS: [&str; 8] = [
    "resolveNpmRestore",
    "stageOwnedLauncher",
    "restoreGlobalNpm",
    "stopDeploymentService",
    "removeDeploymentService",
    "restorePriorService",
    "removeOwnedLauncherIfStillPresent",
    "removeDeploymentRoot",
];

// js: deploy-uninstall.test.js:67
#[tokio::test(flavor = "local")]
async fn uninstall_preflight_rejects_unsafe_states_before_teardown_mutation() {
    type Change = Box<dyn Fn(&mut Uninstall)>;
    let fail = |operation: &'static str, message: &'static str| -> Change {
        Box::new(move |u| u.f.faults.always(operation, message))
    };
    let cases: Vec<(&str, Option<bool>, Change, &str)> = vec![
        ("restoreNpm type", None, Box::new(|_| {}), "boolean"),
        (
            "missing metadata",
            Some(true),
            Box::new(|u| u.f.deps.read_deployment = Some(Rc::new(|_| Ok(None)))),
            "not installed",
        ),
        ("non-root Linux", Some(true), Box::new(|u| u.f.deps.uid = Some(501)), "require root"),
        ("unsafe root", Some(true), fail("validateLayout", "unsafe deployment root"), "unsafe deployment root"),
        ("unsafe links", Some(true), fail("readSelection", "current outside releases"), "outside releases"),
        (
            "unowned service",
            Some(true),
            Box::new(|u| u.f.deps.read_service_definition = Some(Rc::new(|| Ok("# operator service\n".into())))),
            "not deployment-owned",
        ),
        ("bad backup", Some(true), fail("validateBackup", "backup hash mismatch"), "hash mismatch"),
    ];
    for (name, restore_npm, change, expected) in cases {
        let mut u = usual();
        change(&mut u);
        let message = refusal(&u, restore_npm).await;
        assert!(message.contains(expected), "{name}: {message}");
        let mutated: Vec<String> =
            renamed(u.f.taken()).into_iter().filter(|c| MUTATIONS.contains(&c.as_str())).collect();
        assert!(mutated.is_empty(), "{name}: {mutated:?}");
    }
}

/// The sample's `validateLinks` is the reading of the selection, which the fixture does not record; that it is made
/// and refuses is in the "unsafe links" row above.
// js: deploy-uninstall.test.js:89
#[tokio::test(flavor = "local")]
async fn restore_first_uninstall_supports_exact_and_latest_npm_package_restoration() {
    for version in [Some("1.1.13"), None] {
        let u = uninstall_fixture(version, true, true);
        let outcome = uninstall(&u, true).await;
        let calls = renamed(u.f.taken());
        assert_eq!(
            calls[..calls.len() - 1],
            [
                "readMetadata",
                "validateLayout",
                "validateOwnedService",
                "validateBackup",
                "resolveNpmRestore",
                "stageOwnedLauncher",
                "restoreGlobalNpm",
                "stopDeploymentService",
                "removeDeploymentService",
                "restorePriorService",
                "verifyPriorService",
                "removeOwnedLauncherIfStillPresent",
                "removeDeploymentRoot",
                "verifyRestoredNpmCommand",
            ]
        );
        assert_eq!(calls.last().unwrap(), "cleanupStagedLauncher");
        assert_eq!(
            outcome,
            json!({
                "ok": true, "partial": false, "restoredNpm": true,
                "packageSpec": format!("{PACKAGE}@{}", version.unwrap_or("latest")),
                "commandPath": "/npm-prefix/bin/teamclaude", "restoredService": true,
                "launcherRemoved": false, "removedRoot": true, "remainingPaths": [],
            })
        );
    }
}

// js: deploy-uninstall.test.js:110
#[tokio::test(flavor = "local")]
async fn uninstall_does_not_restore_a_legacy_git_service_rooted_in_the_removed_deployment() {
    let u = uninstall_fixture(Some("1.1.13"), false, true);
    let outcome = uninstall(&u, true).await;
    let calls = renamed(u.f.taken());
    assert!(!calls.iter().any(|c| c == "restorePriorService" || c == "verifyPriorService"));
    assert_eq!(outcome["restoredService"], false);
}

// js: deploy-uninstall.test.js:118
#[tokio::test(flavor = "local")]
async fn restored_npm_command_verification_uses_the_selected_node_when_path_has_no_node() {
    let mut u = usual();
    u.f.deps.verify_restored_command = None;
    let resolved = u.resolved.clone();
    u.f.deps.run = Some(Rc::new(move |command, argv, _| {
        Ok(if command == resolved.command_path {
            result(127, "", "/usr/bin/env: node: not found")
        } else if command == resolved.node_path && argv.first() == Some(&resolved.command_path) && argv[1] == "version"
        {
            result(0, "1.1.13\n", "")
        } else {
            result(0, "", "")
        })
    }));
    let outcome = uninstall(&u, true).await;
    assert_eq!(outcome["ok"], true);
    assert_eq!(outcome["partial"], false);
}

// js: deploy-uninstall.test.js:134
#[tokio::test(flavor = "local")]
async fn no_restore_uninstall_removes_only_deployment_owned_resources() {
    let mut u = usual();
    let calls = u.f.calls.clone();
    u.f.deps.remove_owned_launcher = Some(Rc::new(move |_| {
        calls.borrow_mut().push("removeOwnedLauncherIfStillPresent".into());
        Ok(Removal { removed: true, preserved: false })
    }));
    let outcome = uninstall(&u, false).await;
    let calls = renamed(u.f.taken());
    assert!(!calls.iter().any(|c| c.contains("Npm") || c.contains("PriorService")));
    assert_eq!(
        calls,
        [
            "readMetadata",
            "validateLayout",
            "validateOwnedService",
            "validateBackup",
            "stageOwnedLauncher",
            "stopDeploymentService",
            "removeDeploymentService",
            "removeOwnedLauncherIfStillPresent",
            "removeDeploymentRoot",
            "cleanupStagedLauncher",
        ]
    );
    assert_eq!(
        outcome,
        json!({
            "ok": true, "partial": false, "restoredNpm": false, "packageSpec": null, "commandPath": null,
            "restoredService": false, "launcherRemoved": true, "removedRoot": true, "remainingPaths": [],
            "warning": "TeamRouter was intentionally left uninstalled; the config, state, nginx, and retained logs \
                        were preserved.",
        })
    );
}

// js: deploy-uninstall.test.js:155
#[tokio::test(flavor = "local")]
async fn teardown_failures_compensate_deployment_service_and_launcher_in_reverse_order() {
    for (boundary, operation) in [
        ("stop", "stopOldService"),
        ("removeOwnedDefinition", "removeDeploymentService"),
        ("restore", "restoreService"),
        ("status", "serviceHealth"),
        ("removeOwnedLauncher", "removeOwnedLauncherIfStillPresent"),
    ] {
        let u = usual();
        u.f.faults.once(operation, &Error::new(format!("failed {boundary}")));
        let message = refusal(&u, Some(true)).await;
        assert!(message.contains(&format!("failed {boundary}")), "{boundary}: {message}");
        let calls = renamed(u.f.taken());
        let called = |name: &str| calls.iter().any(|c| c == name);
        assert!(!called("removeDeploymentRoot"), "{boundary}");
        for step in [
            "restoreDeploymentDefinition",
            "restoreStagedLauncher",
            "restartDeploymentService",
            "verifyDeploymentHealth",
        ] {
            assert!(called(step), "{boundary}: {step}");
        }
    }
}

// js: deploy-uninstall.test.js:179
#[tokio::test(flavor = "local")]
async fn npm_restore_failure_stops_before_service_or_root_mutation_with_an_exact_recovery_command() {
    let u = usual();
    u.f.faults.always("restoreGlobalNpm", "registry unavailable");
    let message = refusal(&u, Some(true)).await;
    assert!(message.contains("npm install --global @karpeleslab/teamclaude@1.1.13"), "{message}");
    assert!(!u.f.called("stopOldService"));
    assert!(!u.f.called("removeDeploymentRoot"));
}

// js: deploy-uninstall.test.js:190
#[tokio::test(flavor = "local")]
async fn root_removal_failure_returns_committed_partial_state_without_destructive_compensation() {
    let u = usual();
    u.f.faults.always("removeDeploymentRoot", "filesystem busy");
    let outcome = uninstall(&u, true).await;
    assert_eq!(outcome["ok"], false);
    assert_eq!(outcome["partial"], true);
    assert_eq!(outcome["restoredNpm"], true);
    assert_eq!(outcome["restoredService"], true);
    assert_eq!(outcome["removedRoot"], false);
    assert_eq!(outcome["remainingPaths"], json!(["/opt/teamclaude"]));
    assert!(outcome["warning"].as_str().unwrap().contains("filesystem busy"));
    assert!(!renamed(u.f.taken()).iter().any(|c| c == "restoreDeploymentDefinition" || c == "restoreStagedLauncher"));
}

// js: deploy-uninstall.test.js:208
#[tokio::test(flavor = "local")]
async fn final_npm_command_verification_failure_is_partial_after_root_removal() {
    let u = usual();
    u.f.faults.always("verifyRestoredNpmCommand", "restored command is unavailable");
    let outcome = uninstall(&u, true).await;
    assert_eq!(outcome["ok"], false);
    assert_eq!(outcome["partial"], true);
    assert_eq!(outcome["removedRoot"], true);
    assert_eq!(outcome["restoredNpm"], true);
    assert_eq!(outcome["remainingPaths"], json!(["/npm-prefix/bin/teamclaude"]));
    assert!(outcome["warning"].as_str().unwrap().contains("restored command is unavailable"));
    assert!(!u.f.called("installService"));
}

/// Compensation starts only what ran, and leaves alone a service nobody can see stop.
#[tokio::test(flavor = "local")]
async fn a_failed_teardown_does_not_start_what_was_down_or_race_a_stop() {
    let mut down = uninstall_fixture(Some("1.1.13"), true, false);
    down.f.service.main_pid.set(0);
    down.f.faults.once("removeOwnedLauncherIfStillPresent", &Error::new("launcher is busy"));
    down.f.deps.check_health = Some(Rc::new(|_| Box::pin(async { Ok(None) })));
    assert_eq!(refusal(&down, Some(true)).await, "launcher is busy");
    assert!(down.f.called("installService") && !down.f.called("startService"));

    let unknown = || super::service::state_unknown("systemctl stop teamclaude.service: state unknown after 60s");
    let first = usual();
    first.f.faults.once("stopOldService", &unknown());
    let message = refusal(&first, Some(true)).await;
    assert!(message.contains("state unknown") && message.contains("systemctl status teamclaude"), "{message}");
    let calls = renamed(first.f.taken());
    assert!(calls.iter().any(|c| c == "restoreStagedLauncher"));
    assert!(!calls.iter().any(|c| c == "restoreDeploymentDefinition" || c == "restartDeploymentService"));
}
