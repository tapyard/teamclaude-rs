//! `teamclaude deploy` through the program. Only forms that build no deployment manager: nothing here may reach a
//! service manager or `/opt`.

mod support;

use support::{TempDir, spawn};

// js: deploy-cli.test.js:228
#[tokio::test(flavor = "local")]
async fn top_level_deploy_dispatch_exposes_help_and_usage_failures() {
    let dir = TempDir::new();
    let help = spawn::run(&dir, &["deploy", "help"]).await;
    assert_eq!(help.status.code(), Some(0));
    assert!(help.stdout.contains("teamclaude deploy install"));
    let unknown = spawn::run(&dir, &["deploy", "wat"]).await;
    assert_eq!(unknown.status.code(), Some(64));
    assert!(unknown.stderr.contains("Unknown deploy command"));
}
