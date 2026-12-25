//! The program under the name it had up to 0.1.0, `teamclaude`: the link in the archives of a release, and a file that was updated in
//! its place. The sample's `package.json` installs both names too.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a failure here is a failed test")]

mod support;

use support::TempDir;

#[test]
fn a_link_named_teamclaude_runs_the_same_program() {
    let dir = TempDir::new();
    let run = |name: &str, args: &[&str]| {
        let link = dir.join(name);
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_teamrouter"), &link).ok();
        let out = std::process::Command::new(&link)
            .args(args)
            .env_clear()
            .env("HOME", dir.path())
            .output()
            .expect("run the program");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let version = concat!(env!("CARGO_PKG_VERSION"), "\nteamrouter-rs, a port of TeamClaude 1.1.34\n");
    for name in ["teamclaude", "teamrouter"] {
        assert_eq!(run(name, &["version"]), version);
    }
    assert_eq!(run("teamclaude", &["help"]), run("teamrouter", &["help"]));
    assert_eq!(run("teamclaude", &["statusline"]), "teamrouter offline\n");
    // On the server of a deployment this is the only name there is.
    assert!(run("teamclaude", &["deploy", "help"]).starts_with("teamclaude deploy install "));
    assert!(run("teamrouter", &["deploy", "help"]).starts_with("teamrouter deploy install "));
}
