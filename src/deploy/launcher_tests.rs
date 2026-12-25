use std::cell::{Cell, RefCell};
use std::rc::Rc;

use serde_json::json;

use super::launcher::*;
use super::layout::{Layout, LayoutOptions, resolve_deploy_layout};
use super::process::{Run, RunOptions, RunResult, args};
use crate::support::TempDir;

const PACKAGE: &str = "@karpeleslab/teamclaude";

type FindExecutable = dyn Fn(&str, &str) -> Option<String>;
/// Every command run, with its options.
type Ran = Rc<RefCell<Vec<(String, Vec<String>, RunOptions)>>>;

pub(super) fn result(code: i32, stdout: &str, stderr: &str) -> RunResult {
    RunResult { code, stdout: stdout.into(), stderr: stderr.into(), timed_out: false }
}

fn runner(f: impl Fn(&str, &[String]) -> RunResult + 'static) -> Run {
    Rc::new(move |command, argv, _| Ok(f(command, argv)))
}

fn found(node: String, npm: String) -> Rc<FindExecutable> {
    Rc::new(move |command, _| Some(if command == "node" { node.clone() } else { npm.clone() }))
}

fn matching(node_path: &'static str) -> Discover {
    let dir = node_path.rsplit_once('/').unwrap().0;
    Discover {
        exec_path: Some(node_path.into()),
        node_version: Some("24.19.0".into()),
        path_env: format!("{dir}:/usr/bin"),
        find_executable: found(node_path.into(), format!("{dir}/npm")),
        realpath: Rc::new(|p| Some(p.into())),
        is_executable: Rc::new(|_| true),
        install_kind: Some("global".into()),
        package_version: Some("1.1.13".into()),
        invoked_command_path: Some("/usr/local/bin/teamclaude".into()),
        require_node: true,
        ..Discover::default()
    }
}

// js: deploy-launcher.test.js:22
#[test]
fn bootstrap_discovery_keeps_the_executable_matching_the_running_node_across_homebrew_and_nvm() {
    for node in ["/opt/homebrew/bin/node", "/Users/a/.nvm/versions/node/v24.19.0/bin/node"] {
        assert_eq!(discover_bootstrap(matching(node)).unwrap().node_path, node);
    }
}

// js: deploy-launcher.test.js:42
#[test]
fn bootstrap_discovery_rejects_old_node_and_ignores_a_path_node_from_another_installation() {
    let old = Discover {
        exec_path: Some("/node".into()),
        node_version: Some("18.20.0".into()),
        require_node: true,
        ..Discover::default()
    };
    assert!(discover_bootstrap(old).unwrap_err().message.contains("Node.js 20"));

    let bootstrap = discover_bootstrap(Discover {
        exec_path: Some("/opt/homebrew/bin/node".into()),
        node_version: Some("24.19.0".into()),
        find_executable: found("/usr/local/bin/node".into(), "/opt/homebrew/bin/npm".into()),
        realpath: Rc::new(|p| Some(p.into())),
        is_executable: Rc::new(|p| p != "/usr/local/bin/node"),
        install_kind: Some("git".into()),
        package_version: Some("1.1.13".into()),
        invoked_command_path: Some("/checkout/src/index.js".into()),
        require_node: true,
        ..Discover::default()
    })
    .unwrap();
    assert_eq!(bootstrap.node_path, "/opt/homebrew/bin/node");
    assert_eq!(bootstrap.npm_path, "/opt/homebrew/bin/npm");
}

const NVM_NODE: &str = "/root/.nvm/versions/node/v24.19.0/bin/node";
const NVM_NPM: &str = "/root/.nvm/versions/node/v24.19.0/bin/npm";

// js: deploy-launcher.test.js:58
#[test]
fn bootstrap_discovery_finds_npm_beside_nvm_node_when_path_omits_nvm() {
    let bootstrap = discover_bootstrap(Discover {
        exec_path: Some(NVM_NODE.into()),
        node_version: Some("24.19.0".into()),
        path_env: "/usr/local/bin:/usr/bin:/bin".into(),
        find_executable: Rc::new(|command, _| (command == "node").then(|| "/usr/bin/node".into())),
        realpath: Rc::new(|p| Some(if p == "/usr/bin/node" { "/usr/bin/node-v18".into() } else { p.into() })),
        is_executable: Rc::new(|p| p == NVM_NODE || p == NVM_NPM),
        install_kind: Some("git".into()),
        package_version: Some("1.1.13".into()),
        invoked_command_path: Some("/usr/local/bin/teamclaude".into()),
        require_node: true,
        ..Discover::default()
    })
    .unwrap();
    assert_eq!(bootstrap.node_path, NVM_NODE);
    assert_eq!(bootstrap.npm_path, NVM_NPM);
}

// js: deploy-launcher.test.js:76
#[test]
fn bootstrap_discovery_classifies_global_npm_with_the_selected_node_when_path_omits_nvm() {
    const ROOT: &str = "/root/.nvm/versions/node/v24.19.0/lib/node_modules";
    let bootstrap = discover_bootstrap(Discover {
        exec_path: Some(NVM_NODE.into()),
        node_version: Some("24.19.0".into()),
        path_env: "/usr/local/bin:/usr/bin:/bin".into(),
        find_executable: Rc::new(|_, _| None),
        realpath: Rc::new(|p| Some(p.into())),
        is_executable: Rc::new(|p| p == NVM_NODE || p == NVM_NPM),
        classify_install: Rc::new(|root| if root == Some(ROOT) { "global".into() } else { "local".into() }),
        run: runner(|command, argv| {
            if command == NVM_NODE && argv.join(" ") == format!("{NVM_NPM} root --global") {
                result(0, &format!("{ROOT}\n"), "")
            } else {
                result(127, "", "not found")
            }
        }),
        package_version: Some("1.1.13".into()),
        invoked_command_path: Some(NVM_NPM.into()),
        require_node: true,
        ..Discover::default()
    })
    .unwrap();
    assert_eq!(bootstrap.install_kind, "global");
    assert_eq!(bootstrap.package_version.as_deref(), Some("1.1.13"));
}

fn mac_layout() -> Layout {
    resolve_deploy_layout(LayoutOptions {
        platform: Some("darwin"),
        home: Some("/Users/a"),
        config_path: Some("/Users/a/.config/teamclaude.json"),
    })
    .unwrap()
}

// js: deploy-launcher.test.js:101
#[test]
fn launcher_selection_is_fixed_on_linux_and_stable_on_macos() {
    let linux = resolve_deploy_layout(LayoutOptions {
        platform: Some("linux"),
        home: Some("/root"),
        config_path: Some("/root/.config/teamclaude.json"),
    })
    .unwrap();
    let choice = choose_launcher_path(&linux, "", |_| false);
    assert_eq!(choice, LauncherChoice { path: "/usr/local/bin/teamclaude".into(), path_instruction: None });

    let mac = mac_layout();
    let selected = choose_launcher_path(&mac, "/Users/a/.nvm/versions/node/v24/bin:/opt/homebrew/bin:/usr/bin", |p| {
        p == "/opt/homebrew/bin"
    });
    assert_eq!(selected, LauncherChoice { path: "/opt/homebrew/bin/teamclaude".into(), path_instruction: None });

    let fallback = choose_launcher_path(&mac, "/usr/bin", |_| false);
    assert_eq!(
        fallback,
        LauncherChoice {
            path: "/Users/a/Library/Application Support/TeamClaude/deploy/bin/teamclaude".into(),
            path_instruction: Some(
                "path=(\"$HOME/Library/Application Support/TeamClaude/deploy/bin\" $path)\nexport PATH".into()
            ),
        }
    );
}

// js: deploy-launcher.test.js:125
#[test]
fn macos_launcher_selection_excludes_version_owned_runtime_directories() {
    let mut layout = mac_layout();
    layout.bin_dir = "/deploy/bin".into();
    for directory in [
        "/Users/a/.nvm/versions/node/v24/bin",
        "/Users/a/.asdf/installs/nodejs/24/bin",
        "/Users/a/.volta/tools/image/node/24/bin",
        "/opt/homebrew/Cellar/node/24/bin",
    ] {
        assert_eq!(choose_launcher_path(&layout, directory, |_| true).path, "/deploy/bin/teamclaude");
    }
}

// js: deploy-launcher.test.js:137
#[test]
fn rendered_launcher_safely_quotes_paths_and_forwards_all_arguments() {
    assert_eq!(
        render_launcher("/opt/O'Brien/node", "/deploy/current/src/index.js", None),
        "#!/bin/sh\n# TeamClaude-Owner: teamclaude-git-deploy-v1\nexec '/opt/O'\"'\"'Brien/node' \
         '/deploy/current/src/index.js' \"$@\"\n"
    );
}

fn bootstrap(node: &str, npm: &str, kind: &str, version: Option<&str>) -> Bootstrap {
    Bootstrap {
        node_path: node.into(),
        npm_path: npm.into(),
        invoked_command_path: None,
        install_kind: kind.into(),
        package_version: version.map(str::to_string),
        node_error: None,
    }
}

type Calls = Rc<RefCell<Vec<Vec<String>>>>;

fn recording(calls: &Calls, outcome: impl Fn(&str, &[String]) -> RunResult + 'static) -> Run {
    let calls = calls.clone();
    runner(move |command, argv| {
        let mut call = vec![command.to_string()];
        call.extend(argv.iter().cloned());
        calls.borrow_mut().push(call);
        outcome(command, argv)
    })
}

// js: deploy-launcher.test.js:142
#[test]
fn global_npm_handoff_smoke_tests_uninstalls_publishes_atomically_and_verifies() {
    let root = TempDir::new();
    let launcher = root.join("bin/teamclaude").to_string_lossy().into_owned();
    let events: Rc<RefCell<Vec<HandoffEvent>>> = Rc::default();
    let seen = events.clone();
    let ran = events.clone();
    let mut handoff = Handoff::new(
        bootstrap("/absolute/node", "/absolute/npm", "global", Some("1.1.13")),
        &launcher,
        "/deploy/current/src/index.js",
    );
    handoff.nonce = "fixed".into();
    handoff.pid = 42;
    handoff.run = runner(move |command, argv| {
        ran.borrow_mut().push(HandoffEvent::Run(command.into(), argv.to_vec()));
        result(0, "", "")
    });
    handoff.on_event = Rc::new(move |event| seen.borrow_mut().push(event));
    let outcome = handoff_launcher(handoff).unwrap();

    let staged = format!("{launcher}.next-42-fixed");
    assert_eq!(
        *events.borrow(),
        vec![
            HandoffEvent::Write(staged.clone()),
            HandoffEvent::Chmod(staged.clone(), 0o755),
            HandoffEvent::Run(staged.clone(), args(&["version"])),
            HandoffEvent::Run("/absolute/node".into(), args(&["/absolute/npm", "uninstall", "-g", PACKAGE])),
            HandoffEvent::Rename(staged.clone(), launcher.clone()),
            HandoffEvent::Run(launcher.clone(), args(&["version"])),
        ]
    );
    assert_eq!(
        outcome,
        HandoffOutcome {
            launcher_path: launcher.clone(),
            npm_cleanup_pending: false,
            npm_restore: json!({ "packageName": PACKAGE, "version": "1.1.13", "npmPath": "/absolute/npm" }),
            warning: None,
        }
    );
    assert!(std::fs::read_to_string(&launcher).unwrap().contains("TeamClaude-Owner: teamclaude-git-deploy-v1"));
}

// js: deploy-launcher.test.js:179
#[test]
fn source_handoff_keeps_npm_installed_and_records_latest_as_the_future_restore_target() {
    let root = TempDir::new();
    let calls = Calls::default();
    let mut handoff = Handoff::new(
        bootstrap("/node", "/npm", "git", Some("1.1.13")),
        root.join("teamclaude").to_string_lossy(),
        "/deploy/current/src/index.js",
    );
    handoff.run = recording(&calls, |_, _| result(0, "", ""));
    let outcome = handoff_launcher(handoff).unwrap();
    assert!(!calls.borrow().iter().any(|call| call.iter().any(|a| a == "uninstall")));
    assert_eq!(outcome.npm_restore, json!({ "packageName": PACKAGE, "version": null, "npmPath": "/npm" }));
}

// js: deploy-launcher.test.js:192
#[test]
fn global_npm_handoff_refuses_to_invent_a_restore_version() {
    let root = TempDir::new();
    let mut handoff = Handoff::new(
        bootstrap("/node", "/npm", "global", None),
        root.join("teamclaude").to_string_lossy(),
        "/deploy/current/src/index.js",
    );
    handoff.run = runner(|_, _| result(0, "", ""));
    let error = handoff_launcher(handoff).unwrap_err();
    assert!(error.message.contains("exact npm package version"), "{}", error.message);
}

// js: deploy-launcher.test.js:202
#[test]
fn npm_cleanup_failure_still_publishes_the_launcher_with_actionable_partial_state() {
    let root = TempDir::new();
    let launcher = root.join("teamclaude").to_string_lossy().into_owned();
    let mut handoff =
        Handoff::new(bootstrap("/node", "/npm", "global", Some("1.1.13")), &launcher, "/deploy/current/src/index.js");
    handoff.run = runner(|_, argv| {
        if argv.get(1).is_some_and(|a| a == "uninstall") {
            result(1, "", "permission denied")
        } else {
            result(0, "", "")
        }
    });
    let outcome = handoff_launcher(handoff).unwrap();
    assert!(outcome.npm_cleanup_pending);
    assert!(outcome.warning.unwrap().contains("npm uninstall -g @karpeleslab/teamclaude"));
    assert!(std::fs::read_to_string(&launcher).unwrap().contains("TeamClaude-Owner"));
}

// js: deploy-launcher.test.js:216
#[test]
fn failed_publication_reports_the_preserved_staged_launcher_without_leaking_config() {
    let root = TempDir::new();
    let launcher = root.join("teamclaude").to_string_lossy().into_owned();
    let mut handoff = Handoff::new(bootstrap("/node", "/npm", "git", None), &launcher, "/deploy/current/src/index.js");
    handoff.nonce = "kept".into();
    handoff.pid = 7;
    handoff.run = runner(|_, _| result(0, "", ""));
    handoff.rename = Rc::new(|_, _| Err(std::io::Error::other("read-only filesystem")));
    let error = handoff_launcher(handoff).unwrap_err();
    assert!(error.message.contains(&format!("{launcher}.next-7-kept")), "{}", error.message);
    assert!(!error.message.contains("super-secret-value"));
    assert!(std::path::Path::new(&format!("{launcher}.next-7-kept")).exists());
}

// js: deploy-launcher.test.js:233
#[test]
fn npm_restoration_resolves_exact_command_path_installs_requested_version_and_verifies_it() {
    let calls = Ran::default();
    let seen = calls.clone();
    let run: Run = Rc::new(move |command, argv, options| {
        seen.borrow_mut().push((command.into(), argv.to_vec(), options.clone()));
        Ok(if argv.get(1).is_some_and(|a| a == "prefix") {
            result(0, "/opt/npm-global\n", "")
        } else {
            result(0, "", "")
        })
    });
    let mut lookup = RestoreLookup::new(
        json!({ "packageName": PACKAGE, "version": "1.1.13", "npmPath": "/absolute/npm" }),
        "/absolute/node",
        run.clone(),
    );
    lookup.exists = Rc::new(|p| p == "/absolute/npm");
    let resolved = resolve_npm_restore(lookup).unwrap();
    assert_eq!(
        resolved,
        ResolvedNpm {
            package_spec: "@karpeleslab/teamclaude@1.1.13".into(),
            node_path: "/absolute/node".into(),
            npm_path: "/absolute/npm".into(),
            command_path: "/opt/npm-global/bin/teamclaude".into(),
        }
    );
    restore_global_npm(&resolved, &run).unwrap();
    let node = "/absolute/node".to_string();
    assert_eq!(
        *calls.borrow(),
        vec![
            (node.clone(), args(&["/absolute/npm", "prefix", "--global"]), RunOptions::default()),
            (
                node.clone(),
                args(&["/absolute/npm", "install", "--global", "@karpeleslab/teamclaude@1.1.13"]),
                RunOptions::inherited()
            ),
            (node, args(&["/opt/npm-global/bin/teamclaude", "version"]), RunOptions::default()),
        ]
    );
}

// js: deploy-launcher.test.js:268
#[test]
fn npm_restoration_uses_latest_only_for_a_null_recorded_version_and_falls_back_beside_node() {
    let mut lookup =
        RestoreLookup::new(
            json!({ "packageName": PACKAGE, "version": null, "npmPath": "/missing/npm" }),
            "/opt/homebrew/bin/node",
            runner(|_, argv| {
                if argv.get(1).is_some_and(|a| a == "prefix") { result(0, "/prefix", "") } else { result(0, "", "") }
            }),
        );
    lookup.exists = Rc::new(|p| p == "/opt/homebrew/bin/npm");
    let resolved = resolve_npm_restore(lookup).unwrap();
    assert_eq!(resolved.package_spec, "@karpeleslab/teamclaude@latest");
    assert_eq!(resolved.node_path, "/opt/homebrew/bin/node");
    assert_eq!(resolved.npm_path, "/opt/homebrew/bin/npm");
    assert_eq!(resolved.command_path, "/prefix/bin/teamclaude");
}

// js: deploy-launcher.test.js:281
#[test]
fn failed_npm_restore_does_not_touch_the_active_git_launcher() {
    let root = TempDir::new();
    let launcher = root.write("teamclaude", "# TeamClaude-Owner: teamclaude-git-deploy-v1\n");
    let resolved = ResolvedNpm {
        package_spec: "@karpeleslab/teamclaude@1.1.13".into(),
        node_path: "/node".into(),
        npm_path: "/npm".into(),
        command_path: "/prefix/bin/teamclaude".into(),
    };
    let error = restore_global_npm(&resolved, &runner(|_, _| result(1, "", "registry unavailable"))).unwrap_err();
    assert!(error.message.contains("registry unavailable"), "{}", error.message);
    assert!(std::fs::read_to_string(launcher).unwrap().contains("TeamClaude-Owner"));
}

// js: deploy-launcher.test.js:293
#[test]
fn owned_launcher_removal_preserves_symlinks_and_unmarked_or_replaced_files() {
    let root = TempDir::new();
    let text = |p: std::path::PathBuf| p.to_string_lossy().into_owned();
    let owned = text(root.write("owned", "#!/bin/sh\n# TeamClaude-Owner: teamclaude-git-deploy-v1\n"));
    let operator = text(root.write("operator", "#!/bin/sh\n# operator file\n"));
    let link = text(root.join("link"));
    std::os::unix::fs::symlink(&operator, &link).unwrap();
    let read: ReadFile = Rc::new(read_lossy);
    let removal = |removed, preserved| Removal { removed, preserved };
    assert_eq!(remove_owned_launcher(&owned, &read).unwrap(), removal(true, false));
    assert_eq!(remove_owned_launcher(&operator, &read).unwrap(), removal(false, true));
    assert_eq!(remove_owned_launcher(&link, &read).unwrap(), removal(false, true));

    let changing = text(root.write("changing", "# TeamClaude-Owner: teamclaude-git-deploy-v1\n"));
    let reads = Cell::new(0);
    let read: ReadFile = Rc::new(move |path| {
        reads.set(reads.get() + 1);
        if reads.get() == 2 {
            std::fs::write(path, "# operator replacement\n")?;
        }
        read_lossy(path)
    });
    assert_eq!(remove_owned_launcher(&changing, &read).unwrap(), removal(false, true));
    assert_eq!(std::fs::read_to_string(&changing).unwrap(), "# operator replacement\n");
}
