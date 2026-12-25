use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};

use super::process::join;
use super::running::{Process, Running, StartCommand};
use super::service_tests::layout;
use crate::support::TempDir;

/// As systemd 249 prints them.
const OWN: &str = "{ path=/opt/teamclaude/bin/teamclaude-run ; argv[]=/opt/teamclaude/bin/teamclaude-run /usr/bin/node \
                   /opt/teamclaude/current/src/index.js server --headless ; ignore_errors=no ; start_time=[Fri 2026-12-25 \
                   14:41:49 UTC] ; stop_time=[n/a] ; pid=214 ; code=(null) ; status=0/0 }";

#[test]
fn the_start_command_is_read_with_its_drop_ins() {
    let start = StartCommand::parse(OWN, "/etc/a.conf /run/b.conf").unwrap();
    assert_eq!(start.path, "/opt/teamclaude/bin/teamclaude-run");
    assert!(start.argv.ends_with("/opt/teamclaude/current/src/index.js server --headless"), "{}", start.argv);
    assert_eq!(start.drop_ins, ["/etc/a.conf", "/run/b.conf"]);
    assert_eq!(StartCommand::parse("", ""), None);

    let l = super::manager_tests::linux_layout();
    let at = |path: &str, argv: &str| StartCommand { path: path.into(), argv: argv.into(), drop_ins: Vec::new() };
    let command = Some("/usr/local/bin/teamclaude");
    assert!(start.starts_the_selected(&l, None));
    assert!(at("/usr/bin/node", "/usr/bin/node /opt/teamclaude/current/src/index.js").starts_the_selected(&l, None));
    assert!(at("/usr/local/bin/teamclaude", "teamrouter server").starts_the_selected(&l, command));
    for other in ["/usr/local/bin/tc-dropin", "/opt/teamclaude/releases/old/bin/teamclaude", "/usr/bin/node"] {
        assert!(!at(other, &format!("{other} server")).starts_the_selected(&l, command), "{other}");
    }
}

#[test]
fn only_a_drop_in_with_a_command_of_its_own_overrides_it() {
    let dir = TempDir::new();
    let file = |name: &str, text: &str| dir.write(name, text).to_string_lossy().into_owned();
    let own = file("a.conf", "[Service]\nExecStart=\n  ExecStart = /x\n");
    let others = ["[Service]\nMemoryMax=300M\nExecStartPre=/x\n", "# ExecStart=/x\n", ""];
    let mut drop_ins: Vec<String> = others.iter().enumerate().map(|(i, t)| file(&format!("{i}.conf"), t)).collect();
    drop_ins.push("/missing.conf".into());
    drop_ins.push(own.clone());
    assert_eq!(StartCommand { drop_ins, ..StartCommand::default() }.overriding(), [own.as_str()]);
}

/// A process that waits for its input, killed when the test is over.
struct Waiting(Child);

impl Waiting {
    fn start(command: &mut Command) -> Self {
        let mut started = Self(command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap());
        // It answers, so it is past its own start.
        started.0.stdin.as_mut().unwrap().write_all(b"\n").unwrap();
        started.0.stdout.as_mut().unwrap().read_exact(&mut [0]).unwrap();
        started
    }

    fn seen(&self) -> Process {
        Process::read(self.0.id().into())
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_process_is_told_from_one_of_another_release() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::os::unix::process::CommandExt;
    let dir = TempDir::new();
    let l = layout(&dir.path().to_string_lossy(), "linux");
    let release = |name: &str| join(&l.releases, name);
    let select = |release: &str| {
        let _ = std::fs::remove_file(&l.current);
        symlink(release, &l.current).unwrap();
    };
    for name in ["binary", "script", "node", "next"] {
        std::fs::create_dir_all(join(&release(name), "bin")).unwrap();
        std::fs::create_dir_all(join(&release(name), "src")).unwrap();
        std::fs::write(join(&release(name), "src/index.js"), "read line; echo; read line\n").unwrap();
    }
    std::fs::copy("/bin/cat", join(&release("binary"), "bin/teamclaude")).unwrap();
    crate::support::runnable(join(&release("binary"), "bin/teamclaude"));
    let script = join(&release("script"), "bin/teamclaude");
    std::fs::write(&script, "#!/bin/sh\nread line; echo; read line\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    crate::support::runnable(&script);

    let program = join(&l.current, "bin/teamclaude");
    let entry = join(&l.current, "src/index.js");
    for (name, command) in [("binary", None), ("script", None), ("node", Some("/bin/sh"))] {
        let selected = release(name);
        select(&selected);
        let mut start = Command::new(command.unwrap_or(&program));
        if command.is_some() {
            start.arg(&entry);
        } else {
            start.arg0("cat");
        }
        // The unit's `WorkingDirectory` is the link too.
        let process = Waiting::start(start.current_dir(&l.current));
        assert_eq!(process.seen().runs(&l, &selected), Running::Selected, "{name}: {:?}", process.seen());
        // The links went on; the process did not.
        select(&release("next"));
        let Running::Other(said) = process.seen().runs(&l, &release("next")) else { panic!("{name}") };
        assert!(said.contains(if name == "binary" { "releases/binary/bin" } else { "/current/" }), "{said}");
    }

    let other = Waiting::start(Command::new("/bin/cat").arg("-").current_dir(&l.current));
    let Running::Other(said) = other.seen().runs(&l, &release("next")) else { panic!() };
    assert!(said.contains("cat") && said.contains('-'), "{said}");
    assert_eq!(Process::read(i64::from(i32::MAX)).runs(&l, &release("next")), Running::Unreadable);
    // What another user sees: the words, and neither the file nor the directory.
    let words = |first: &str| Process { argv: vec![first.into(), "server".into()], ..Process::default() };
    assert_eq!(words(&program).runs(&l, &release("next")), Running::Selected);
    assert_eq!(words("/usr/local/bin/x").runs(&l, &release("next")), Running::Other("/usr/local/bin/x server".into()));
}
