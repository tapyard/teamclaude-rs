use std::cell::{Cell, RefCell};
use std::io::{BufRead, Cursor, Write};
use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use serde_json::{Value, json};

use super::cli::*;
use crate::error::{Error, Result};

fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| (*a).to_string()).collect()
}

fn parsed(args: &[&str]) -> DeployCommand {
    parse_deploy_args(&argv(args)).unwrap()
}

// js: deploy-cli.test.js:56
#[test]
fn deploy_parser_accepts_every_public_command_form() {
    let install = |git_ref: &str| DeployCommand::Install {
        remote_url: "https://example/repo.git".into(),
        git_ref: git_ref.into(),
        switch_remote: false,
    };
    assert_eq!(parsed(&["install", "https://example/repo.git"]), install("master"));
    assert_eq!(parsed(&["install", "https://example/repo.git", "--ref", "feature"]), install("feature"));
    assert_eq!(parsed(&["ref", "v1.2.0"]), DeployCommand::Ref { git_ref: "v1.2.0".into() });
    assert_eq!(parsed(&["rollback"]), DeployCommand::Rollback);
    assert_eq!(parsed(&["restart"]), DeployCommand::Restart);
    assert_eq!(parsed(&["logs"]), DeployCommand::Logs { lines: 100.0, follow: true });
    assert_eq!(parsed(&["logs", "--lines", "250", "--no-follow"]), DeployCommand::Logs { lines: 250.0, follow: false });
    assert_eq!(parsed(&["status", "--json"]), DeployCommand::Status { json: true });
    let uninstall = |yes, restore_npm| DeployCommand::Uninstall { yes, restore_npm };
    assert_eq!(parsed(&["uninstall"]), uninstall(false, None));
    assert_eq!(parsed(&["uninstall", "--yes", "--restore-npm"]), uninstall(true, Some(true)));
    assert_eq!(parsed(&["uninstall", "--yes", "--no-restore-npm"]), uninstall(true, Some(false)));
    assert_eq!(parsed(&[]), DeployCommand::Help);
    assert_eq!(parsed(&["help"]), DeployCommand::Help);
}

// js: deploy-cli.test.js:77
#[test]
fn deploy_parser_rejects_ambiguous_or_malformed_arguments_with_usage_status() {
    let cases: [&[&str]; 14] = [
        &["install"],
        &["install", "url", "--ref"],
        &["install", "url", "--json"],
        &["ref"],
        &["ref", "a", "b"],
        &["rollback", "extra"],
        &["logs", "--lines", "0"],
        &["logs", "--lines", "1.5"],
        &["logs", "--lines", "100001"],
        &["logs", "--wat"],
        &["status", "--json", "--json"],
        &["uninstall", "--yes", "--yes"],
        &["uninstall", "--restore-npm", "--no-restore-npm"],
        &["unknown"],
    ];
    for case in cases {
        assert_eq!(parse_deploy_args(&argv(case)).unwrap_err().exit_code, Some(64), "{case:?}");
    }
}

// js: deploy-cli.test.js:89
#[test]
fn deploy_help_is_the_exact_public_command_surface() {
    let mut output = Vec::new();
    show_deploy_help(&mut output);
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "teamclaude deploy install <git-url> [--ref master] [--switch-remote]
teamclaude deploy ref <branch|tag|commit>
teamclaude deploy rollback
teamclaude deploy restart
teamclaude deploy logs [--lines 100] [--no-follow]
teamclaude deploy status [--json]
teamclaude deploy uninstall [--yes] [--restore-npm|--no-restore-npm]
teamclaude deploy help
"
    );
}

// js: deploy-cli.test.js:103
#[test]
fn yes_no_prompt_handles_defaults_case_retries_and_eof() {
    for (input, default_value, expected) in [
        ("y\n", false, Some(true)),
        ("YES\n", false, Some(true)),
        ("n\n", true, Some(false)),
        ("No\n", true, Some(false)),
        ("\n", false, Some(false)),
        ("\n", true, Some(true)),
        ("maybe\nyes\n", false, Some(true)),
        ("", false, None),
    ] {
        let mut input = Cursor::new(input);
        let answer = prompt_yes_no(&mut input, &mut Vec::new(), "Continue?", default_value).unwrap();
        assert_eq!(answer, expected);
    }
}

type Calls = Rc<RefCell<Vec<Value>>>;

/// A manager which records what it was asked and succeeds, unless told otherwise.
#[derive(Clone, Default)]
struct FakeManager {
    calls: Calls,
    status: Option<Value>,
    restart_fails: bool,
    install: Option<Value>,
}

impl FakeManager {
    fn answer(&self, call: Value, result: Value) -> LocalBoxFuture<'static, Result<Value>> {
        self.calls.borrow_mut().push(call);
        Box::pin(async move { Ok(result) })
    }
}

impl Deployment for FakeManager {
    fn install<'a>(
        &'a self,
        remote_url: &'a str,
        git_ref: &'a str,
        switch_remote: bool,
    ) -> LocalBoxFuture<'a, Result<Value>> {
        let result = self.install.clone().unwrap_or_else(
            || json!({ "ok": true, "partial": false, "commit": "a".repeat(40), "releasePath": "/release" }),
        );
        let mut options = json!({ "remoteUrl": remote_url, "ref": git_ref });
        if switch_remote {
            options["switchRemote"] = json!(true);
        }
        self.answer(json!(["install", options]), result)
    }
    fn deploy_ref<'a>(&'a self, git_ref: &'a str) -> LocalBoxFuture<'a, Result<Value>> {
        let result = json!({ "ok": true, "commit": "b".repeat(40), "releasePath": "/release" });
        self.answer(json!(["deployRef", { "ref": git_ref }]), result)
    }
    fn rollback(&self) -> LocalBoxFuture<'_, Result<Value>> {
        self.answer(json!(["rollback"]), json!({ "ok": true, "current": "/current", "previous": "/previous" }))
    }
    fn restart(&self) -> LocalBoxFuture<'_, Result<Value>> {
        if self.restart_fails {
            return Box::pin(async { Err(Error::new("restart failed")) });
        }
        self.answer(json!(["restart"]), json!({ "ok": true }))
    }
    fn logs(&self, lines: f64, follow: bool) -> LocalBoxFuture<'_, Result<Value>> {
        let lines = lines as u32;
        self.answer(json!(["logs", { "lines": lines, "follow": follow }]), json!({ "ok": true, "code": 0 }))
    }
    fn status(&self) -> LocalBoxFuture<'_, Result<Value>> {
        let status = self.status.clone().unwrap_or_else(
            || json!({ "installed": false, "platform": "linux", "root": "/opt/teamclaude", "detail": "not installed" }),
        );
        self.answer(json!(["status"]), status)
    }
    fn uninstall(&self, restore_npm: bool) -> LocalBoxFuture<'_, Result<Value>> {
        let result = json!({
            "ok": true, "partial": false, "restoredNpm": restore_npm,
            "packageSpec": restore_npm.then_some("@karpeleslab/teamclaude@1.1.13"),
            "commandPath": restore_npm.then_some("/prefix/bin/teamclaude"),
            "restoredService": restore_npm, "launcherRemoved": !restore_npm,
            "removedRoot": true, "remainingPaths": [],
        });
        self.answer(json!(["uninstall", { "restoreNpm": restore_npm }]), result)
    }
}

struct Ran {
    code: i32,
    output: String,
    stdout: String,
    factory_calls: u32,
}

/// `runDeployCli` with `input` typed at a terminal, or piped.
async fn run(args: &[&str], input: &str, is_tty: bool, manager: &FakeManager) -> Ran {
    let mut input = Cursor::new(input.to_string());
    let (mut output, mut stdout) = (Vec::new(), Vec::new());
    let factory_calls = Rc::new(Cell::new(0));
    let count = factory_calls.clone();
    let io = DeployIo {
        input: &mut input as &mut dyn BufRead,
        input_is_tty: is_tty,
        output: &mut output as &mut dyn Write,
        stdout: &mut stdout as &mut dyn Write,
    };
    let manager = manager.clone();
    let code = run_deploy_cli(&argv(args), io, move || {
        count.set(count.get() + 1);
        Ok(Box::new(manager) as Box<dyn Deployment>)
    })
    .await;
    Ran {
        code,
        output: String::from_utf8(output).unwrap(),
        stdout: String::from_utf8(stdout).unwrap(),
        factory_calls: factory_calls.get(),
    }
}

// js: deploy-cli.test.js:113
#[tokio::test(flavor = "local")]
async fn interactive_uninstall_resolves_both_decisions_before_calling_manager() {
    let cases: [(&[&str], &str, bool, bool, bool); 4] = [
        (&["uninstall"], "yes\nno\n", false, true, true),
        (&["uninstall", "--yes"], "yes\n", true, false, true),
        (&["uninstall", "--restore-npm"], "yes\n", true, true, false),
        (&["uninstall", "--no-restore-npm"], "yes\n", false, true, false),
    ];
    for (args, answers, restore, first, second) in cases {
        let manager = FakeManager::default();
        let ran = run(args, answers, true, &manager).await;
        assert_eq!(ran.code, 0);
        assert_eq!(ran.factory_calls, 1);
        assert_eq!(*manager.calls.borrow(), [json!(["uninstall", { "restoreNpm": restore }])]);
        let has = |text: &str| ran.output.contains(text);
        assert_eq!(has("Remove the Git deployment, service, releases, and launcher? [y/N]"), first);
        assert_eq!(has("Restore @karpeleslab/teamclaude as a global npm package? [Y/n]"), second);
        assert_eq!(has("The teamclaude command will be removed with the Git deployment."), !restore);
    }
}

// js: deploy-cli.test.js:137
#[tokio::test(flavor = "local")]
async fn interactive_uninstall_cancellation_is_a_successful_no_op() {
    for answer in ["no\n", "\n", ""] {
        let ran = run(&["uninstall"], answer, true, &FakeManager::default()).await;
        assert_eq!(ran.code, 0);
        assert_eq!(ran.factory_calls, 0);
    }
}

// js: deploy-cli.test.js:149
#[tokio::test(flavor = "local")]
async fn non_interactive_uninstall_requires_confirmation_and_an_explicit_npm_decision() {
    let refused: [&[&str]; 3] = [&["uninstall"], &["uninstall", "--yes"], &["uninstall", "--restore-npm"]];
    for args in refused {
        let ran = run(args, "", false, &FakeManager::default()).await;
        assert_eq!(ran.code, 64);
        assert_eq!(ran.factory_calls, 0);
        assert!(ran.output.contains("uninstall --yes --restore-npm"));
        assert!(ran.output.contains("uninstall --yes --no-restore-npm"));
    }
    for (flag, restore) in [("--restore-npm", true), ("--no-restore-npm", false)] {
        let manager = FakeManager::default();
        assert_eq!(run(&["uninstall", "--yes", flag], "", false, &manager).await.code, 0);
        assert_eq!(*manager.calls.borrow(), [json!(["uninstall", { "restoreNpm": restore }])]);
    }
}

// js: deploy-cli.test.js:172
#[tokio::test(flavor = "local")]
async fn each_deploy_command_dispatches_once_with_parsed_options() {
    let cases: [(&[&str], Value); 5] = [
        (
            &["install", "https://example/repo.git", "--ref", "dev"],
            json!(["install", { "remoteUrl": "https://example/repo.git", "ref": "dev" }]),
        ),
        (&["ref", "v1.2.0"], json!(["deployRef", { "ref": "v1.2.0" }])),
        (&["rollback"], json!(["rollback"])),
        (&["restart"], json!(["restart"])),
        (&["logs", "--lines", "25", "--no-follow"], json!(["logs", { "lines": 25, "follow": false }])),
    ];
    for (args, expected) in cases {
        let manager = FakeManager::default();
        assert_eq!(run(args, "", true, &manager).await.code, 0);
        assert_eq!(*manager.calls.borrow(), [expected]);
    }
}

// js: deploy-cli.test.js:188
#[tokio::test(flavor = "local")]
async fn status_supports_clean_json_and_readable_human_output() {
    let status = json!({
        "schemaVersion": 1, "platform": "linux", "root": "/opt/teamclaude",
        "remoteUrl": "https://example/repo.git", "requestedRef": "master",
        "current": { "commit": "a".repeat(40), "path": "/release/a" },
        "previous": { "commit": "b".repeat(40), "path": "/release/b" },
        "service": { "running": true, "detail": "active" }, "nodePath": "/node",
        "launcherPath": "/usr/local/bin/teamclaude", "configPath": "/root/.config/teamclaude.json",
        "npmCleanupPending": false, "npmRestore": {}, "serviceBackup": null,
    });
    for as_json in [true, false] {
        let manager = FakeManager { status: Some(status.clone()), ..FakeManager::default() };
        let args: &[&str] = if as_json { &["status", "--json"] } else { &["status"] };
        let ran = run(args, "", true, &manager).await;
        assert_eq!(ran.code, 0);
        if as_json {
            assert_eq!(ran.stdout, format!("{}\n", crate::js::stringify_indent(&status, 2)));
        } else {
            for value in [
                "linux",
                "/opt/teamclaude",
                "https://example/repo.git",
                "master",
                &"a".repeat(40),
                "/release/a",
                &"b".repeat(40),
                "/release/b",
                "active",
                "/node",
                "/usr/local/bin/teamclaude",
                "/root/.config/teamclaude.json",
            ] {
                assert!(ran.stdout.contains(value), "{value}");
            }
        }
        assert_eq!(ran.output, "");
    }
}

#[tokio::test(flavor = "local")]
async fn status_says_when_something_else_runs_or_would_be_started() {
    let service = json!({ "running": true, "detail": "active", "otherProgram": "/usr/local/bin/tc server",
        "startsOther": "/usr/local/bin/tc server --headless", "startsOtherBy": ["/etc/x.d/a.conf", "/etc/x.d/b.conf"] });
    let status = json!({ "platform": "linux", "root": "/r", "service": service, "nodePath": "/node" });
    let manager = FakeManager { status: Some(status), ..FakeManager::default() };
    let ran = run(&["status"], "", true, &manager).await;
    let expected = "Service:      active\n              NOT the current release; it runs /usr/local/bin/tc server\n              \
                    a restart starts /usr/local/bin/tc server --headless, set by /etc/x.d/a.conf, /etc/x.d/b.conf\nNode: ";
    assert!(ran.stdout.contains(expected), "{}", ran.stdout);
}

// js: deploy-cli.test.js:211
#[tokio::test(flavor = "local")]
async fn operational_and_partial_failures_return_one_without_exiting_the_process() {
    let failing = FakeManager { restart_fails: true, ..FakeManager::default() };
    let ran = run(&["restart"], "", true, &failing).await;
    assert_eq!(ran.code, 1);
    assert!(ran.output.contains("restart failed"));

    let partial = FakeManager {
        install: Some(json!({
            "ok": false, "partial": true, "commit": "a".repeat(40), "releasePath": "/release",
            "warning": "npm cleanup pending",
        })),
        ..FakeManager::default()
    };
    let ran = run(&["install", "https://example/repo.git"], "", true, &partial).await;
    assert_eq!(ran.code, 1);
    assert!(ran.output.contains("npm cleanup pending"));
}

#[tokio::test(flavor = "local")]
async fn install_passes_the_leave_to_change_the_repository() {
    for args in [
        ["install", "--switch-remote", "/srv/teamclaude.git", "--ref", "main"],
        ["install", "/srv/teamclaude.git", "--ref", "main", "--switch-remote"],
    ] {
        let manager = FakeManager::default();
        assert_eq!(run(&args, "", true, &manager).await.code, 0);
        let options = json!({ "remoteUrl": "/srv/teamclaude.git", "ref": "main", "switchRemote": true });
        assert_eq!(*manager.calls.borrow(), [json!(["install", options])]);
    }
    let twice = argv(&["install", "url", "--switch-remote", "--switch-remote"]);
    assert_eq!(parse_deploy_args(&twice).unwrap_err().exit_code, Some(64));
}
