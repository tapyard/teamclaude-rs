//! `docker-entrypoint.sh`: whom the server runs as and where its stderr goes. The sample does not test its script.
//! The script's way as root is taken here with stand-ins on PATH for what only root or the image can do.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a failure here is a failed test")]

mod support;

use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};

use support::TempDir;

/// Run the script as `uid 0` would, with `su-exec` printing what it was asked to run.
fn entrypoint(dir: &TempDir, vars: &[(&str, &str)]) -> Output {
    entrypoint_of(dir, vars, concat!(env!("CARGO_MANIFEST_DIR"), "/docker-entrypoint.sh").as_ref())
}

fn entrypoint_of(dir: &TempDir, vars: &[(&str, &str)], script: &std::path::Path) -> Output {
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
    Command::new("/bin/sh")
        .arg(script)
        .args(["teamrouter", "server"])
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", dir.join("bin").display()))
        .envs(vars.iter().copied())
        .output()
        .expect("run the entrypoint")
}

fn started_as(vars: &[(&str, &str)]) -> String {
    let dir = TempDir::new();
    let config = dir.write("teamrouter.json", "{}").display().to_string();
    let mut all = vec![("TEAMROUTER_CONFIG", config.as_str())];
    all.extend_from_slice(vars);
    let out = entrypoint(&dir, &all);
    let printed = String::from_utf8_lossy(&out.stdout).into_owned();
    let line = printed.lines().find(|line| line.starts_with("su-exec "));
    line.unwrap_or_else(|| panic!("nothing was started: {out:?}")).to_string()
}

#[test]
fn the_uid_and_gid_variables_outrank_the_owner_of_the_config() {
    let command = "/sbin/tini -- teamrouter server";
    for prefix in ["TEAMROUTER", "TEAMCLAUDE"] {
        let (uid, gid) = (format!("{prefix}_UID"), format!("{prefix}_GID"));
        assert_eq!(started_as(&[(&uid, "1234")]), format!("su-exec 1234:1234 {command}"));
        assert_eq!(started_as(&[(&uid, "1234"), (&gid, "55")]), format!("su-exec 1234:55 {command}"));
        // A group alone says nothing: the owner of the config is taken, both numbers.
        assert_eq!(started_as(&[(&gid, "55")]), format!("su-exec 4242:4343 {command}"));
        assert_eq!(started_as(&[(&uid, "")]), format!("su-exec 4242:4343 {command}"));
    }
    let both = [("TEAMROUTER_UID", "1"), ("TEAMCLAUDE_UID", "2")];
    assert_eq!(started_as(&both), format!("su-exec 1:1 {command}"));
}

/// The old variable names the config as before; without one it is in /data, which this machine does not have.
#[test]
fn the_config_is_the_named_one_or_the_new_one_in_data() {
    let config_of = |vars: &[(&str, &str)]| {
        let dir = TempDir::new();
        let out = String::from_utf8_lossy(&entrypoint(&dir, vars).stdout).into_owned();
        let line = out.lines().find(|line| line.contains("starting as")).unwrap_or_else(|| panic!("{out}")).to_string();
        line.rsplit("config=").next().unwrap().to_string()
    };
    assert_eq!(config_of(&[("TEAMCLAUDE_CONFIG", "/srv/tc.json")]), "/srv/tc.json");
    assert_eq!(config_of(&[("TEAMCLAUDE_CONFIG", "/a"), ("TEAMROUTER_CONFIG", "/b")]), "/b");
    assert_eq!(config_of(&[]), "/data/teamrouter.json");
}

/// What lies in /data decides, by the rule of the program (`config::get_config_path`).
#[test]
fn the_config_goes_by_what_is_in_data() {
    let script = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/docker-entrypoint.sh")).unwrap();
    for (files, expected, warned) in [
        (vec![], "teamrouter.json", false),
        (vec!["teamclaude.json"], "teamclaude.json", false),
        (vec!["teamrouter.json", "teamclaude.state.json"], "teamrouter.json", false),
        (vec!["teamrouter.json", "teamclaude.json"], "teamrouter.json", true),
        (vec!["teamclaude.usage.db"], "teamclaude.json", false),
        (vec!["teamclaude-crash.log", "teamrouter.state.json"], "teamrouter.json", false),
        (vec!["teamclaude-ca.pem"], "teamrouter.json", false),
    ] {
        let dir = TempDir::new();
        files.iter().for_each(|file| drop(dir.write(&format!("data/{file}"), "{}")));
        let data = dir.join("data").display().to_string();
        let here = dir.write("entrypoint.sh", script.replace("/data", &data));
        let out = String::from_utf8_lossy(&entrypoint_of(&dir, &[], &here).stdout).into_owned();
        assert!(out.contains(&format!("config={data}/{expected}\n")), "{files:?}: {out}");
        assert_eq!(out.contains("there are two configs"), warned, "{files:?}: {out}");
    }
}

#[test]
fn stderr_is_folded_into_stdout_unless_it_is_asked_to_stay_apart() {
    for (split, on_stdout) in [(None, true), (Some(""), true), (Some("1"), false)] {
        let dir = TempDir::new();
        let mut vars = vec![("TEAMROUTER_UID", "1234")];
        vars.extend(split.map(|value| ("TEAMROUTER_SPLIT_STDERR", value)));
        let out = entrypoint(&dir, &vars);
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).contains("to-stderr");
        assert_eq!((text(&out.stdout), text(&out.stderr)), (on_stdout, !on_stdout), "{split:?}: {out:?}");
    }
}
