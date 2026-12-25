//! The program installed under its new name, `teamrouter`, as `package.json` of the sample installs both.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a failure here is a failed test")]

mod support;

use support::TempDir;

#[test]
fn a_link_named_teamrouter_runs_the_same_program() {
    let dir = TempDir::new();
    let link = dir.join("teamrouter");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_teamclaude"), &link).expect("link the program");
    let out =
        std::process::Command::new(&link).arg("version").env_clear().env("HOME", dir.path()).output().expect("run it");
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().next(), Some(env!("CARGO_PKG_VERSION")));
}
