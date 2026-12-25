//! `teamrouter update` and the background update through the program itself: a copy of it lies where an installer or a person
//! would put it, and is told of a newer version by a crates.io and a GitHub of this test (`support/published.rs`).
#![allow(clippy::unwrap_used, reason = "a failure here is a failed test")]

mod support;

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use support::published::{Published, Version};
use support::spawn::Finished;
use support::{Gate, Reply, TempDir, closed_port, eventually, get, spawn, within};
use tokio::process::Command;

const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// A copy of the program in `dir`, and how to run it with nothing of the machine in its environment.
struct Copy {
    dir: TempDir,
    program: PathBuf,
}

impl Copy {
    fn at(path: &str) -> Self {
        let dir = TempDir::new();
        let program = dir.join(path);
        std::fs::create_dir_all(program.parent().unwrap()).unwrap();
        std::fs::copy(spawn::program(), &program).unwrap();
        support::runnable(&program);
        Self { dir, program }
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>, published: &Published) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.dir.path())
            .env("TEAMROUTER_CONFIG", self.dir.join("config.json"))
            .env("TC_TEST_UPDATE_PORT", published.server.port.to_string())
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        command
    }

    async fn update(&self, published: &Published) -> Finished {
        finish(self.command(&self.program, published).arg("update")).await
    }

    /// The program that is there now.
    async fn version(&self) -> String {
        finish(Command::new(&self.program).arg("version").env_clear()).await.stdout
    }

    fn names(&self) -> Vec<String> {
        let entries = std::fs::read_dir(self.program.parent().unwrap()).unwrap();
        let mut names: Vec<String> = entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }
}

/// Start a copy made a moment ago: a child which another test started meanwhile may hold it open for writing until its exec.
async fn start(command: &mut Command) -> tokio::process::Child {
    loop {
        match command.spawn() {
            Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy => tokio::task::yield_now().await,
            started => return started.unwrap(),
        }
    }
}

async fn finish(command: &mut Command) -> Finished {
    // What `output` sets by itself.
    command.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let child = start(command).await;
    let output = within("the command to end", child.wait_with_output()).await.unwrap();
    Finished {
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn newer() -> Version {
    Version::saying("9.9.9", "9.9.9")
}

/// Everything there is: the index, the package, the archive, the check of the new program, the swap.
#[tokio::test(flavor = "local")]
async fn the_program_updates_a_copy_of_itself() {
    let published = Published::of(&newer()).await;
    let copy = Copy::at("bin/teamrouter");
    let before = std::fs::metadata(&copy.program).unwrap();
    // As /usr/local/bin/teamrouter leads to a file elsewhere.
    let link = copy.dir.join("link");
    std::os::unix::fs::symlink(&copy.program, &link).unwrap();
    let done = finish(copy.command(&link, &published).arg("update")).await;
    assert_eq!(done.status.code(), Some(0), "{}", done.stderr);
    let expected = format!(
        "Current version: {CURRENT}\nUpdating {CURRENT} → 9.9.9 …\n\
         Updated to 9.9.9. Restart teamrouter to use the new version.\n"
    );
    assert_eq!((done.stdout.as_str(), done.stderr.as_str()), (expected.as_str(), ""));
    assert_eq!(copy.version().await, "9.9.9\n");
    assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
    let after = std::fs::metadata(&copy.program).unwrap();
    assert_eq!((after.mode(), after.uid(), after.gid()), (before.mode(), before.uid(), before.gid()));
    assert_eq!(copy.names(), ["teamrouter", "teamrouter.previous"]);
    let previous = finish(Command::new(copy.dir.join("bin/teamrouter.previous")).arg("version").env_clear()).await;
    assert!(previous.stdout.starts_with(&format!("{CURRENT}\n")), "{}", previous.stdout);
    assert_eq!(
        published.asked(),
        [
            "/index/te/am/teamrouter-rs".to_string(),
            "/index/te/am/teamrouter-rs".into(),
            Published::package_path("9.9.9"),
            Published::archive_path(&newer()),
        ]
    );
}

#[tokio::test(flavor = "local")]
async fn update_says_when_there_is_nothing_to_install_or_nobody_to_ask() {
    let copy = Copy::at("bin/teamrouter");
    let published = Published::start().await;
    let nothing = copy.update(&published).await;
    assert_eq!((nothing.status.code(), nothing.stderr.as_str()), (Some(0), ""));
    assert_eq!(nothing.stdout, format!("Current version: {CURRENT}\nNothing is published on crates.io yet.\n"));

    published.publish(&Version::saying(CURRENT, CURRENT));
    published.publish(&Version { yanked: true, ..newer() });
    let same = copy.update(&published).await;
    assert_eq!(same.status.code(), Some(0), "{}", same.stderr);
    assert!(same.stdout.ends_with(&format!("\nAlready up to date (latest is {CURRENT}).\n")), "{}", same.stdout);

    published.put_index(Reply::full(503, &[], ""));
    let down = copy.update(&published).await;
    assert_eq!(down.status.code(), Some(1));
    assert_eq!(down.stderr, "Could not reach crates.io to check for updates: crates.io answered 503\n");
    assert_eq!(copy.names(), ["teamrouter"]);
    // It is a question, not a start: no config comes of it.
    assert!(!copy.dir.join("config.json").exists());
}

#[tokio::test(flavor = "local")]
async fn a_failed_update_leaves_the_program_and_names_the_reason() {
    let version = newer();
    let published = Published::of(&version).await;
    let copy = Copy::at("bin/teamrouter");
    let bin = copy.program.parent().unwrap();
    std::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o555)).unwrap();
    let refused = copy.update(&published).await;
    std::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(refused.status.code(), Some(1));
    let expected = format!(
        "Update failed: {} is not writable for this user; run: sudo teamrouter update.\n\
         The releases are at https://github.com/tapyard/teamrouter-rs/releases\n",
        std::fs::canonicalize(bin).unwrap().display()
    );
    assert_eq!(refused.stderr, expected);

    // The disk takes no more in the middle of a file: a limit on the size of files, which fails a write as a full disk does.
    let noise: Vec<u8> = (0..300_000_u32).flat_map(|n| n.wrapping_mul(2_654_435_761).to_be_bytes()).collect();
    published.put_index(Reply::full(404, &[], ""));
    let published = Published::of(&Version::new("9.9.9", &noise)).await;
    let mut limited = copy.command("sh", &published);
    limited.args(["-c", "trap '' XFSZ; ulimit -f 64; exec \"$0\" update"]).arg(&copy.program);
    let full = finish(&mut limited).await;
    assert_eq!(full.status.code(), Some(1), "{}", full.stdout);
    assert!(full.stderr.starts_with("Update failed: EFBIG"), "{}", full.stderr);
    assert_eq!(copy.names(), ["teamrouter"]);
    assert!(copy.version().await.starts_with(CURRENT));
}

#[tokio::test(flavor = "local")]
async fn an_update_that_was_killed_halfway_is_made_good_by_the_next() {
    let version = newer();
    let published = Published::of(&version).await;
    let path = Published::archive_path(&version);
    let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", version.archive.len());
    published.put(&path, Reply::raw(head).then_raw(version.archive[..50].to_vec()).stall());
    let copy = Copy::at("bin/teamrouter");
    let mut child =
        start(copy.command(&copy.program, &published).arg("update").stdout(std::process::Stdio::null())).await;
    eventually("the download", || published.asked().contains(&path)).await;
    eventually("the first bytes", || copy.names().len() == 2).await;
    child.kill().await.unwrap();
    assert!(copy.names()[0].starts_with(".teamrouter-update-"), "{:?}", copy.names());
    assert!(copy.version().await.starts_with(CURRENT));

    published.publish(&version);
    let done = copy.update(&published).await;
    assert_eq!(done.status.code(), Some(0), "{}", done.stderr);
    assert_eq!(copy.names(), ["teamrouter", "teamrouter.previous"]);
}

/// A stand-in for cargo, which notes how it was called and leaves a new program in the root.
const CARGO: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$HOME/cargo.log"
rm -f "$HOME/.cargo/bin/teamrouter"
printf '#!/bin/sh\necho 9.9.9\n' > "$HOME/.cargo/bin/teamrouter"
chmod 755 "$HOME/.cargo/bin/teamrouter"
"#;

fn installed_by_cargo(source: &str) -> Copy {
    let copy = Copy::at(".cargo/bin/teamrouter");
    let package = format!("teamrouter-rs {CURRENT} ({source})");
    let record = json!({"installs": {package: {"version_req": null, "bins": ["teamrouter"]}}});
    copy.dir.write(".cargo/.crates2.json", teamrouter::js::stringify(&record));
    let cargo = copy.dir.write(".cargo/bin/cargo", CARGO);
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
    support::runnable(&cargo);
    copy
}

// js: cli-update.test.js:93
#[tokio::test(flavor = "local")]
async fn update_of_a_copy_that_cargo_installed_runs_cargo() {
    let published = Published::of(&newer()).await;
    let copy = installed_by_cargo("registry+https://github.com/rust-lang/crates.io-index");
    let result = copy.update(&published).await;
    assert_eq!(result.status.code(), Some(0), "{}", result.stderr);
    assert!(result.stdout.contains("\nUpdated to 9.9.9."), "{}", result.stdout);
    let root = std::fs::canonicalize(copy.dir.join(".cargo")).unwrap();
    let expected = format!("install --locked --registry crates-io --root {} teamrouter-rs@=9.9.9\n", root.display());
    assert_eq!(copy.dir.read("cargo.log"), expected);
    assert!(!published.asked().iter().any(|path| path.starts_with("/releases/")), "cargo builds it");
}

#[tokio::test(flavor = "local")]
async fn a_copy_with_a_way_of_its_own_is_told_so_and_nothing_is_asked() {
    let published = Published::of(&newer()).await;
    let elsewhere = installed_by_cargo("path+file:///home/me/teamrouter-rs");
    let checkout = Copy::at("release/bin/teamrouter");
    // A release of a deployment is a detached worktree: `.git` is a file.
    checkout.dir.write("release/.git", "gitdir: ../repo/.git/worktrees/release\n");
    let built = Copy::at("target/release/teamrouter");
    built.dir.write("target/CACHEDIR.TAG", "# This file is a cache directory tag created by cargo.\n");
    for (copy, expected) in
        [(&elsewhere, "elsewhere than crates.io"), (&checkout, "`git pull`"), (&built, "lies in a build tree")]
    {
        let result = copy.update(&published).await;
        assert_eq!((result.status.code(), result.stderr.as_str()), (Some(0), ""));
        assert!(result.stdout.contains(expected) && !result.stdout.contains("Updating"), "{}", result.stdout);
    }
    assert!(published.asked().is_empty());
    assert!(!elsewhere.dir.join("cargo.log").exists());
}

// ── In the background ────────────────────────────────────────

fn config(port: u16, upstream: u16) -> Value {
    json!({
        "proxy": {"apiKey": "tc-test", "port": port}, "upstream": format!("http://127.0.0.1:{upstream}"), "upstreamProxy": false,
        "accounts": [{"name": "a", "type": "apikey", "apiKey": "k1"}],
    })
}

async fn status(port: u16) -> Option<Value> {
    tokio::net::TcpStream::connect(("127.0.0.1", port)).await.ok()?;
    let answer = get(port, "/teamrouter/status", &[("x-api-key", "tc-test")]).await;
    Some(answer.json()["server"].clone())
}

async fn started(port: u16) -> Value {
    within("the server to answer", async {
        loop {
            if let Some(server) = status(port).await {
                return server;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
}

fn log(path: &Path) -> std::process::Stdio {
    std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap().into()
}

#[tokio::test(flavor = "local")]
async fn a_headless_server_updates_its_file_while_it_serves_and_goes_on_as_it_is() {
    let version = newer();
    let published = Published::of(&version).await;
    let gate = Gate::new();
    let archive = Published::archive_path(&version);
    let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", version.archive.len());
    published.put(&archive, Reply::raw(head).wait(&gate).then_raw(version.archive.clone()));
    let copy = Copy::at("bin/teamrouter");
    let port = closed_port().await;
    copy.dir.write("config.json", teamrouter::js::stringify(&config(port, closed_port().await)));
    let output = copy.dir.join("server.log");
    let mut server = copy.command(&copy.program, &published);
    server.args(["server", "--headless"]).stdout(log(&output)).stderr(log(&output));
    let mut child = start(&mut server).await;
    let first = started(port).await;
    // What clients read as the version is the original's, whose features they ask about.
    assert_eq!((&first["version"], &first["versionLabel"]), (&json!("1.1.34"), &json!(CURRENT)));
    assert_eq!(first["implementation"], json!({"name": "teamrouter-rs", "version": CURRENT}));
    assert_eq!(first["updateAvailable"], false);

    eventually("the download", || published.asked().contains(&archive)).await;
    assert_eq!(started(port).await["pid"], first["pid"], "it answers while the download hangs");
    gate.open();
    let said = || copy.dir.read("server.log");
    eventually("the update", || said().contains("[TeamRouter] Updated to 9.9.9. Restart teamrouter")).await;
    assert!(said().contains(&format!("[TeamRouter] Updating {CURRENT} → 9.9.9…")), "{}", said());
    assert_eq!(copy.version().await, "9.9.9\n");
    assert_eq!(started(port).await, {
        let mut same = first.clone();
        same["uptimeSeconds"] = started(port).await["uptimeSeconds"].clone();
        same["eventLoop"] = started(port).await["eventLoop"].clone();
        same
    });
    child.kill().await.unwrap();

    // Off by the config, with a version known to be newer: only the mark is left.
    std::fs::rename(copy.dir.join("bin/teamrouter.previous"), &copy.program).unwrap();
    let mut off = config(port, closed_port().await);
    off["autoUpdate"] = json!(false);
    copy.dir.write("config.json", teamrouter::js::stringify(&off));
    let asked = published.asked().len();
    let mut child = start(&mut server).await;
    assert_eq!(started(port).await["updateAvailable"], true);
    child.kill().await.unwrap();
    assert_eq!((published.asked().len(), copy.names().len()), (asked, 1));
    assert_eq!(said().matches("Updating").count(), 1);
}

/// `teamrouter run` looks once a day after the session; a copy it may not write gets a line.
#[tokio::test(flavor = "local")]
async fn run_updates_after_the_session_and_only_says_so_where_it_may_not_write() {
    let published = Published::of(&newer()).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    for (mode, expected) in [
        (0o555, format!("[TeamRouter] Update available: {CURRENT} → 9.9.9. Run: sudo teamrouter update\n")),
        (0o755, "[TeamRouter] Updated to 9.9.9. Restart teamrouter to use the new version.\n".to_string()),
    ] {
        let copy = Copy::at("bin/teamrouter");
        copy.dir.write("config.json", teamrouter::js::stringify(&config(port, port)));
        let claude = copy.dir.write("tools/claude", "#!/bin/sh\nexit 5\n");
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        support::runnable(&claude);
        let bin = copy.program.parent().unwrap();
        std::fs::set_permissions(bin, std::fs::Permissions::from_mode(mode)).unwrap();
        let path = format!("{}:/usr/bin:/bin", copy.dir.join("tools").display());
        let ran = finish(copy.command(&copy.program, &published).args(["run", "--no-mitm"]).env("PATH", path)).await;
        std::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(ran.status.code(), Some(5), "{}{}", ran.stdout, ran.stderr);
        assert!(ran.stderr.ends_with(&expected), "{}", ran.stderr);
    }
}

/// A copy cargo installed under the old name of the package cannot be replaced: it is told what to do, and nothing is asked.
#[tokio::test(flavor = "local")]
async fn a_copy_of_the_old_package_is_told_the_steps_in_their_order() {
    let published = Published::of(&newer()).await;
    let copy = Copy::at("bin/teamclaude");
    let package = "teamclaude-rs 0.2.0 (registry+https://github.com/rust-lang/crates.io-index)";
    copy.dir.write(".crates2.json", json!({"installs": {package: {"bins": ["teamclaude"]}}}).to_string());
    let done = copy.update(&published).await;
    assert_eq!((done.status.code(), done.stderr.as_str()), (Some(0), ""));
    let link = format!("ln -s teamrouter {}", std::fs::canonicalize(&copy.program).unwrap().display());
    let mut rest = done.stdout.as_str();
    for step in [
        "\n  cargo install teamrouter-rs --locked\n",
        "\n  teamrouter service install ",
        "\n  teamrouter alias --install ",
        "\n  cargo uninstall teamclaude-rs ",
        &format!("\n  {link} "),
    ] {
        let at = rest.find(step).unwrap_or_else(|| panic!("no {step:?} in {rest:?} of {}", done.stdout));
        rest = &rest[at + step.len() - 1..];
    }
}

/// `service print` writes the unit for this very file and touches nothing.
#[tokio::test(flavor = "local")]
async fn service_print_names_the_program_itself() {
    let dir = TempDir::new();
    let printed = spawn::run(&dir, &["service", "print"]).await;
    assert_eq!(printed.status.code(), Some(0), "{}", printed.stderr);
    assert!(printed.stdout.contains("server --headless"), "{}", printed.stdout);
    assert!(printed.stdout.contains("teamrouter"), "{}", printed.stdout);
    assert!(printed.stdout.contains("TEAMROUTER_CONFIG="), "{}", printed.stdout);
    assert!(!dir.join(".config/systemd").exists());
}
