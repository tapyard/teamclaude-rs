//! `docker-entrypoint.sh`: whom the server runs as and where its stderr goes. The sample does not test its script.
//! The script's way as root is taken here with stand-ins on PATH for what only root or the image can do.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a failure here is a failed test")]

mod support;

use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};

use support::TempDir;

/// Run the script as `uid 0` would, with `su-exec` printing what it was asked to run.
fn entrypoint(dir: &TempDir, vars: &[(&str, &str)]) -> Output {
    let stubs = [
        ("id", "echo 0"),
        // The config's owner; /data is taken to be root's.
        ("stat", "case \"$2 $3\" in '%u /data') echo 0 ;; '%u '*) echo 4242 ;; *) echo 4343 ;; esac"),
        ("mkdir", ":"),
        ("chown", ":"),
        ("su-exec", "echo \"su-exec $*\"; echo to-stderr >&2"),
    ];
    for (name, body) in stubs {
        let path = dir.write(&format!("bin/{name}"), format!("#!/bin/sh\n{body}\n"));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("mark a stub executable");
        support::runnable(&path);
    }
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/docker-entrypoint.sh");
    Command::new("/bin/sh")
        .args([script, "teamclaude", "server"])
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", dir.join("bin").display()))
        .envs(vars.iter().copied())
        .output()
        .expect("run the entrypoint")
}

fn started_as(vars: &[(&str, &str)]) -> String {
    let dir = TempDir::new();
    let config = dir.write("teamclaude.json", "{}").display().to_string();
    let mut all = vec![("TEAMCLAUDE_CONFIG", config.as_str())];
    all.extend_from_slice(vars);
    let out = entrypoint(&dir, &all);
    let printed = String::from_utf8_lossy(&out.stdout).into_owned();
    let line = printed.lines().find(|line| line.starts_with("su-exec "));
    line.unwrap_or_else(|| panic!("nothing was started: {out:?}")).to_string()
}

#[test]
fn the_uid_and_gid_variables_outrank_the_owner_of_the_config() {
    let command = "/sbin/tini -- teamclaude server";
    assert_eq!(started_as(&[("TEAMCLAUDE_UID", "1234")]), format!("su-exec 1234:1234 {command}"));
    let both = [("TEAMCLAUDE_UID", "1234"), ("TEAMCLAUDE_GID", "55")];
    assert_eq!(started_as(&both), format!("su-exec 1234:55 {command}"));
    // A group alone says nothing: the owner of the config is taken, both numbers.
    assert_eq!(started_as(&[("TEAMCLAUDE_GID", "55")]), format!("su-exec 4242:4343 {command}"));
    assert_eq!(started_as(&[("TEAMCLAUDE_UID", "")]), format!("su-exec 4242:4343 {command}"));
}

#[test]
fn stderr_is_folded_into_stdout_unless_it_is_asked_to_stay_apart() {
    for (split, on_stdout) in [(None, true), (Some(""), true), (Some("1"), false)] {
        let dir = TempDir::new();
        let mut vars = vec![("TEAMCLAUDE_UID", "1234")];
        vars.extend(split.map(|value| ("TEAMCLAUDE_SPLIT_STDERR", value)));
        let out = entrypoint(&dir, &vars);
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).contains("to-stderr");
        assert_eq!((text(&out.stdout), text(&out.stderr)), (on_stdout, !on_stdout), "{split:?}: {out:?}");
    }
}
