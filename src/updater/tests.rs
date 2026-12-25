use std::cell::RefCell;
use std::collections::HashMap;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

use super::cargo::{Spawn, SpawnOptions};
use super::source::parse_index;
use super::*;
use crate::support::published::{Published, TARGET, Version, tar_gz};
use crate::support::{ConnectProxy, Gate, Reply, TempDir, closed_port, eventually};
use crate::upstream_proxy::{resolve_upstream_proxy, set_upstream_proxy};

impl Published {
    fn sources(&self) -> Sources {
        Sources::on_port(self.server.port)
    }
}

// js: updater.test.js:14
#[test]
fn compare_versions_orders_numerically_and_ignores_pre_release() {
    assert!(compare_versions("1.2.0", "1.1.9") > 0.0);
    assert!(compare_versions("1.10.0", "1.9.0") > 0.0);
    assert!(compare_versions("2.0.0", "1.9.9") > 0.0);
    assert_eq!(compare_versions("1.1.1", "1.1.1"), 0.0);
    assert_eq!(compare_versions("1.1.1", "1.1.1-beta.2"), 0.0);
    assert!(compare_versions("1.0.0", "1.0.1") < 0.0);
}

// ── How the copy was installed ───────────────────────────────

fn kind_of(program: impl AsRef<Path>) -> Kind {
    install_kind(program.as_ref(), &Surroundings::default())
}

const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";

/// `.crates2.json` of an installation of `package` with the program.
fn record(dir: &TempDir, package: &str, bins: Value) {
    let installs = json!({"installs": {
        "ripgrep 14.1.1 (registry+https://github.com/rust-lang/crates.io-index)": {"bins": ["rg"]},
        package: {"version_req": null, "bins": bins, "profile": "release"},
    }});
    dir.write(".crates2.json", js::stringify(&installs));
}

// js: updater.test.js:25
#[test]
fn install_kind_detects_a_git_checkout_by_a_git_dir() {
    let dir = TempDir::new();
    std::fs::create_dir(dir.join(".git")).unwrap();
    let program = dir.join("bin/teamrouter");
    assert_eq!(kind_of(&program), Kind::Checkout);
    // Dotfiles under git with the program in ~/bin.
    let around = Surroundings { home: Some(dir.path().to_path_buf()), ..Surroundings::default() };
    assert_eq!(install_kind(&program, &around), Kind::File);
}

// js: updater.test.js:33
#[test]
fn install_kind_flags_a_cargo_install_and_distinguishes_a_copied_file() {
    let dir = TempDir::new();
    let program = dir.join("bin/teamrouter");
    assert_eq!(kind_of(&program), Kind::File);
    record(&dir, &format!("teamrouter-rs 0.1.0 ({CRATES_IO})"), json!(["teamrouter"]));
    let root = dir.path().to_path_buf();
    assert_eq!(kind_of(&program), Kind::Cargo(root.clone()));
    // The record names what it owns: a file beside it is somebody's own, and so is one outside `bin`.
    assert_eq!(kind_of(dir.join("bin/teamrouter-old")), Kind::File);
    assert_eq!(kind_of(dir.join("tools/teamrouter")), Kind::File);

    // The older record alone, as cargo-binstall may leave it, with a list over several lines before ours.
    std::fs::remove_file(dir.join(".crates2.json")).unwrap();
    let toml = "[v1]\n\"fd 1.0.0 (path+file:///x)\" = [\n    \"fd\",\n    \"fdx\",\n]\n\
                \"teamrouter-rs 0.1.0 (sparse+https://index.crates.io/)\" = [\"teamrouter\"]\n";
    dir.write(".crates.toml", toml);
    assert_eq!(kind_of(&program), Kind::Cargo(root.clone()));
    assert_eq!(kind_of(dir.join("bin/fdx")), Kind::OtherCargo("fd 1.0.0 (path+file:///x)".into()));

    // $CARGO_HOME/bin may lead elsewhere: the record is then not beside the real file.
    let home = TempDir::new();
    let real = home.write("store/teamrouter", "");
    std::os::unix::fs::symlink(home.join("store"), home.join("bin")).unwrap();
    home.write(".crates.toml", toml);
    let real = std::fs::canonicalize(real).unwrap();
    let around = Surroundings { cargo_home: Some(home.path().to_path_buf()), ..Surroundings::default() };
    assert_eq!(install_kind(&real, &around), Kind::Cargo(home.path().to_path_buf()));
    assert_eq!(install_kind(&real, &Surroundings::default()), Kind::File);
}

/// cargo installed 0.1.0, or the last version, as `teamclaude-rs`: a program of that name, which the new package does not own.
#[tokio::test(flavor = "local")]
async fn a_copy_installed_under_the_packages_old_name_is_told_how_to_change_over() {
    let dir = TempDir::new();
    let program = dir.join("bin/teamclaude");
    record(&dir, &format!("teamclaude-rs 0.2.0 ({CRATES_IO})"), json!(["teamclaude"]));
    assert_eq!(kind_of(&program), Kind::LegacyCargo);
    let toml = "[v1]\n\"teamclaude-rs 0.2.0 (sparse+https://index.crates.io/)\" = [\"teamclaude\"]\n";
    std::fs::remove_file(dir.join(".crates2.json")).unwrap();
    dir.write(".crates.toml", toml);
    assert_eq!(kind_of(&program), Kind::LegacyCargo);
    record(&dir, "teamclaude-rs 0.1.0 (path+file:///x)", json!(["teamclaude"]));
    assert!(matches!(kind_of(&program), Kind::OtherCargo(_)));

    // Nothing is installed over it, whoever asks.
    let published = Published::start().await;
    let sources = Sources::on_port(published.server.port);
    let refused = install(&Kind::LegacyCargo, "9.9.9", &sources, Asked::ByHand).await.unwrap_err();
    assert_eq!(refused.message, "`teamclaude update` prints the steps");
    let command =
        by_hand(&Kind::LegacyCargo, &info("0.2.0", "0.3.0", true), &sources, &dir.join("none"), Asked::ByServer);
    assert_eq!(command.as_deref(), Some("teamclaude update (it prints the steps)"));

    // The log of a server says so at each start, and a prompt only when there is something to install.
    let mut f = auto("2.0.0");
    f.options.kind = Kind::LegacyCargo;
    f.options.steps.check = Rc::new(|_| Box::pin(async { Some(info("0.2.0", "0.2.0", false)) }));
    for (at_prompt, lines) in [(true, 0), (false, 1)] {
        f.options.at_prompt = at_prompt;
        assert_eq!(auto_update(f.options.clone()).await, AutoUpdated::UpToDate(info("0.2.0", "0.2.0", false)));
        assert_eq!(f.logs.borrow().len(), lines);
    }
    // Not the commands: pasted from here they would delete the program of the server that is running.
    let line = f.logs.borrow()[0].clone();
    assert!(line.ends_with("Run `teamclaude update` for the steps") && !line.contains("uninstall"), "{line}");

    // What the old file still serves is moved before it goes, and what calls it by name is given the new one after.
    let steps: Vec<String> = change_over(Path::new("/home/me/.cargo/bin/teamclaude")).map(|(step, _)| step).into();
    assert_eq!(
        steps,
        [
            "cargo install teamrouter-rs --locked",
            "teamrouter service install",
            "teamrouter alias --install",
            "cargo uninstall teamclaude-rs",
            "ln -s teamrouter /home/me/.cargo/bin/teamclaude",
        ]
    );
    let [.., (link, _)] = change_over(Path::new("/home/a b/teamclaude"));
    assert_eq!(link, "ln -s teamrouter '/home/a b/teamclaude'");
    assert!(f.installs.borrow().is_empty());
}

#[test]
fn a_build_that_cargo_installed_from_elsewhere_is_not_replaced_by_the_published_one() {
    for package in [
        "teamrouter-rs 0.1.0 (path+file:///home/me/teamrouter-rs)",
        "teamrouter-rs 0.1.0 (git+https://github.com/me/teamrouter-rs#abc)",
        "teamrouter-rs-fork 0.1.0 (registry+https://github.com/rust-lang/crates.io-index)",
    ] {
        let dir = TempDir::new();
        record(&dir, package, json!(["teamrouter"]));
        assert_eq!(kind_of(dir.join("bin/teamrouter")), Kind::OtherCargo(package.into()));
    }
    // A record that cannot be read is no record.
    let dir = TempDir::new();
    dir.write(".crates2.json", "{\"installs\": [1]}");
    dir.write(".crates.toml", "\"teamrouter-rs 0.1.0\" = [\"teamrouter\"");
    assert_eq!(kind_of(dir.join("bin/teamrouter")), Kind::File);
}

// js: updater.test.js:44
#[test]
fn install_kind_knows_the_places_that_have_a_way_of_their_own() {
    assert_eq!(kind_of("/usr/local/bin/teamrouter"), Kind::File);
    assert_eq!(kind_of("/nix/store/abc-teamrouter-0.1.0/bin/.teamrouter-wrapped"), Kind::Nix);

    let around = Surroundings { deployed: Some("/opt/teamclaude/releases".into()), ..Surroundings::default() };
    assert_eq!(install_kind(Path::new("/opt/teamclaude/releases/1a2b/bin/teamclaude"), &around), Kind::Deployment);
    assert_eq!(install_kind(Path::new("/opt/teamclaude/teamclaude"), &around), Kind::File);

    let around = Surroundings { in_image: true, ..Surroundings::default() };
    assert_eq!(install_kind(Path::new("/usr/local/bin/teamrouter"), &around), Kind::Container);

    let dir = TempDir::new();
    dir.write("target/CACHEDIR.TAG", "Signature: 8a47\n# This file is a cache directory tag created by cargo.\n");
    for built in [
        "target/release/teamrouter",
        "target/x86_64-unknown-linux-musl/release/teamrouter",
        "target/debug/build/teamrouter-rs/0123456789abcdef/out/teamrouter-0123456789abcdef",
    ] {
        assert_eq!(kind_of(dir.join(built)), Kind::BuildTree, "{built}");
    }
    dir.write("made-before/release/.fingerprint/x/y", "");
    assert_eq!(kind_of(dir.join("made-before/release/deps/teamrouter-0123")), Kind::BuildTree);
    dir.write("backup/CACHEDIR.TAG", "Signature: 8a47\n# made by something else\n");
    assert_eq!(kind_of(dir.join("backup/bin/teamrouter")), Kind::File);
    // This test itself is such a copy.
    assert_eq!(own_kind(), Kind::BuildTree);
}

// js: updater.test.js:60
#[test]
fn every_other_copy_is_told_its_own_way() {
    for (kind, command) in [
        (Kind::Checkout, "`git pull`"),
        (Kind::BuildTree, "build it again"),
        (Kind::Deployment, "teamrouter deploy ref <ref>"),
        (Kind::Container, "take a newer image"),
        (Kind::Nix, "update the flake input"),
        (Kind::OtherCargo("x 1.0.0 (path+file:///x)".into()), "cargo install --locked --force teamrouter-rs"),
    ] {
        assert!(kind.advice().is_some_and(|advice| advice.contains(command)), "{kind:?}");
    }
    assert_eq!((Kind::File.advice(), Kind::Cargo("/x".into()).advice()), (None, None));
}

// ── What crates.io says ──────────────────────────────────────

const SUM: &str = "8b0fb0c6b0f0f0a1c6d9f8a7b6c5d4e3f2a1b0c9d8e7f6a5b4c3d2e1f0a9b8c7";

fn row(version: &str, change: Value) -> String {
    let mut row =
        json!({"name": "teamrouter-rs", "vers": version, "deps": [], "cksum": SUM, "features": {}, "yanked": false});
    for (key, value) in change.as_object().unwrap() {
        row[key] = value.clone();
    }
    js::stringify(&row)
}

fn newest(lines: &[String]) -> Option<String> {
    latest(parse_index(&lines.join("\n")).unwrap()).map(|release| release.version)
}

#[test]
fn the_index_gives_the_newest_version_that_may_be_installed() {
    let plain = |version: &str| row(version, json!({}));
    // Numeric, and not the order of the lines.
    assert_eq!(newest(&[plain("0.10.0"), plain("0.9.0"), plain("0.2.0")]).as_deref(), Some("0.10.0"));
    // Withdrawn, a pre-release, odd versions, a newer format, a line cut short.
    let odd = [
        row("0.9.0", json!({"yanked": true})),
        row("0.9.1", json!({"yanked": null})),
        row("0.9.2", json!({"v": 3})),
        row("0.9.3", json!({"cksum": "not a hash"})),
        row("0.9.4", json!({"cksum": SUM.to_uppercase()})),
        row("0.9.5", json!({"name": "teamrouter"})),
        plain("1.0.0-rc.1"),
        plain("1.0.0+build"),
        plain("v1.0.0"),
        plain("01.0.0"),
        plain("1.0"),
        plain("1.0.0.0"),
        plain("99.0.0 || evil"),
        plain("99999999999999999999.0.0"),
        plain("+1.0.0"),
        "{\"name\":\"teamrouter-rs\",\"vers\":\"1.0".into(),
        "[]".into(),
        String::new(),
    ];
    let with = |version: &str| [&odd[..], &[row(version, json!({"v": 2}))]].concat();
    assert_eq!(newest(&with("0.2.0")).as_deref(), Some("0.2.0"));
    assert_eq!(newest(&odd), None, "everything was withdrawn: there is no version, and no error");
    // Not an index at all: the page of a captive portal, an empty body.
    for text in ["<html>sign in</html>", "", "{}", "[1,2]"] {
        assert!(parse_index(text).is_err(), "{text}");
    }
}

// js: updater.test.js:68
#[tokio::test(flavor = "local")]
async fn fetch_latest_reads_the_newest_version_from_the_index() {
    let published = Published::of(&Version::saying("1.2.3", "1.2.3")).await;
    let found = fetch_latest(&published.sources(), 5000.0).await.unwrap().unwrap();
    assert_eq!(found.version, "1.2.3");
    let asked = published.server.requests();
    assert_eq!((asked.len(), asked[0].path.as_str()), (1, "/index/te/am/teamrouter-rs"));
    assert_eq!(asked[0].header("user-agent"), Some(concat!("teamrouter-rs/", env!("CARGO_PKG_VERSION"))));
}

// js: updater.test.js:73
#[tokio::test(flavor = "local")]
async fn fetch_latest_fails_on_a_bad_answer_and_finds_nothing_before_the_first_publication() {
    let published = Published::start().await;
    let sources = published.sources();
    for status in [404, 410, 451] {
        published.put_index(Reply::full(status, &[], ""));
        assert_eq!(fetch_latest(&sources, 5000.0).await.unwrap(), None, "{status}");
    }
    let endless = "x".repeat(17 * 1024 * 1024);
    for (reply, expected) in [
        (Reply::full(500, &[], ""), "crates.io answered 500"),
        (Reply::full(200, &[], "<html>"), "not its index"),
        (Reply::full(200, &[], endless), "too large"),
        (Reply::full(302, &[("location", "http://mirror.example/index")], ""), "only https is allowed"),
        (Reply::full(302, &[("location", "file:///etc/passwd")], ""), "only https is allowed"),
        (Reply::full(302, &[], ""), "redirected nowhere"),
        (Reply::full(302, &[("location", "/index/te/am/teamrouter-rs")], ""), "too many redirects"),
        (Reply::chunked(200, &[]).chunk("{\"name\"").reset(), ""),
        (Reply::hang(), "timeout"),
    ] {
        published.put_index(reply);
        let err = fetch_latest(&sources, 400.0).await.unwrap_err();
        assert!(err.message.contains(expected), "{} / {expected}", err.message);
    }
    assert!(fetch_latest(&Sources::on_port(closed_port().await), 5000.0).await.is_err());
}

/// What an installed program asks: https everywhere.
#[test]
fn the_published_sources_are_fixed() {
    let sources = format!("{:?}", Sources::published());
    for place in [
        "https://index.crates.io\"",
        "https://static.crates.io/crates\"",
        "https://github.com/tapyard/teamrouter-rs/releases/download\"",
        "loopback: false",
    ] {
        assert!(sources.contains(place), "{sources}");
    }
}

#[tokio::test(flavor = "local")]
async fn the_outgoing_proxy_carries_the_requests_of_the_updater() {
    let published = Published::of(&Version::saying("1.2.3", "1.2.3")).await;
    let proxy = ConnectProxy::start().await;
    let config = json!({"upstreamProxy": format!("http://127.0.0.1:{}", proxy.port())});
    set_upstream_proxy(resolve_upstream_proxy(&config).unwrap());
    let found = fetch_latest(&published.sources(), 5000.0).await;
    crate::upstream_proxy::reset_upstream_proxy();
    assert_eq!(found.unwrap().unwrap().version, "1.2.3");
    assert_eq!(proxy.targets(), [format!("127.0.0.1:{}", published.server.port)]);
}

// ── The daily check ──────────────────────────────────────────

fn check(dir: &TempDir, current: &str, published: &Published, now: f64) -> Check {
    Check { now, ..Check::new(current, dir.join("update-check.json"), published.sources()) }
}

fn info(current: &str, latest: &str, update_available: bool) -> UpdateInfo {
    UpdateInfo { current: current.into(), latest: latest.into(), update_available }
}

// js: updater.test.js:84
#[tokio::test(flavor = "local")]
async fn check_for_update_fetches_when_uncached_and_reports_an_available_update() {
    let dir = TempDir::new();
    let published = Published::of(&Version::saying("2.0.0", "2.0.0")).await;
    let found = check_for_update(check(&dir, "1.0.0", &published, 1_000.0)).await;
    assert_eq!(found, Some(info("1.0.0", "2.0.0", true)));
    assert_eq!(published.asked().len(), 1);
}

// js: updater.test.js:93
#[tokio::test(flavor = "local")]
async fn check_for_update_does_not_hit_the_network_while_the_cache_is_fresh() {
    let dir = TempDir::new();
    let published = Published::of(&Version::saying("2.0.0", "2.0.0")).await;
    check_for_update(check(&dir, "1.0.0", &published, 1_000.0)).await;
    let found = check_for_update(check(&dir, "1.0.0", &published, 1_000.0 + 3_600_000.0)).await;
    assert_eq!(published.asked().len(), 1, "no second network call within the interval");
    assert!(found.unwrap().update_available);
}

// js: updater.test.js:105
#[tokio::test(flavor = "local")]
async fn check_for_update_refetches_once_the_interval_elapses_and_force_overrides() {
    let dir = TempDir::new();
    let published = Published::of(&Version::saying("1.0.0", "1.0.0")).await;
    let later = 25.0 * 3_600_000.0;
    check_for_update(check(&dir, "1.0.0", &published, 0.0)).await;
    check_for_update(check(&dir, "1.0.0", &published, later)).await;
    assert_eq!(published.asked().len(), 2, "refetched after the interval");
    check_for_update(Check { force: true, ..check(&dir, "1.0.0", &published, later) }).await;
    assert_eq!(published.asked().len(), 3, "force bypasses the throttle");
}

// js: updater.test.js:116
#[tokio::test(flavor = "local")]
async fn check_for_update_reports_no_update_when_already_on_the_latest_or_past_it() {
    let dir = TempDir::new();
    let published = Published::of(&Version::saying("1.1.1", "1.1.1")).await;
    for current in ["1.1.1", "1.1.2", "2.0.0"] {
        let found = check_for_update(check(&dir, current, &published, 1.0)).await;
        assert!(!found.unwrap().update_available, "{current}");
    }
}

#[tokio::test(flavor = "local")]
async fn a_failed_check_is_not_repeated_the_same_day_and_a_withdrawn_crate_is_forgotten() {
    let dir = TempDir::new();
    let published = Published::of(&Version::saying("2.0.0", "2.0.0")).await;
    check_for_update(check(&dir, "1.0.0", &published, 1.0)).await;
    published.put_index(Reply::full(500, &[], ""));
    let day = 24.0 * 3_600_000.0;
    let known = Some(info("1.0.0", "2.0.0", true));
    assert_eq!(check_for_update(check(&dir, "1.0.0", &published, day + 1.0)).await, known);
    assert_eq!(check_for_update(check(&dir, "1.0.0", &published, day + 2.0)).await, known);
    assert_eq!(published.asked().len(), 2);
    published.put_index(Reply::full(404, &[], ""));
    assert_eq!(check_for_update(check(&dir, "1.0.0", &published, 3.0 * day)).await, None);
    assert!(!update_available_from_cache("1.0.0", &dir.join("update-check.json")));
}

/// 0.1.0 keeps what it knows of `teamclaude-rs` in the same file, and runs again after a way back.
#[tokio::test(flavor = "local")]
async fn the_entry_of_the_packages_old_name_is_neither_read_nor_lost() {
    let dir = TempDir::new();
    let path = dir.write("update-check.json", "{\"teamclaude-rs\":{\"checkedAt\":5000,\"latest\":\"9.0.0\"}}");
    assert!(!update_available_from_cache("0.2.0", &path), "a version of the package that ended");
    let published = Published::of(&Version::saying("0.2.0", "0.2.0")).await;
    let found = check_for_update(check(&dir, "0.2.0", &published, 5_001.0)).await;
    assert_eq!(found, Some(info("0.2.0", "0.2.0", false)));
    let expected = "{\"teamclaude-rs\":{\"checkedAt\":5000,\"latest\":\"9.0.0\"},\
                     \"teamrouter-rs\":{\"checkedAt\":5001,\"latest\":\"0.2.0\"}}";
    assert_eq!(dir.read("update-check.json"), expected);
}

/// The Node version keeps its own answer at the top of the same file: `{"checkedAt":…,"latest":"1.1.40"}`.
#[tokio::test(flavor = "local")]
async fn the_node_versions_entry_in_the_same_file_is_neither_read_nor_lost() {
    let dir = TempDir::new();
    let path = dir.write("update-check.json", "{\"checkedAt\":5000,\"latest\":\"1.1.40\"}");
    assert!(!update_available_from_cache("0.1.0", &path), "1.1.40 is a version of the other program");
    let published = Published::of(&Version::saying("0.1.0", "0.1.0")).await;
    let found = check_for_update(check(&dir, "0.1.0", &published, 5_001.0)).await;
    assert_eq!(found, Some(info("0.1.0", "0.1.0", false)));
    assert_eq!(published.asked().len(), 1, "a check of the Node version is not one of ours");
    let expected =
        "{\"checkedAt\":5000,\"latest\":\"1.1.40\",\"teamrouter-rs\":{\"checkedAt\":5001,\"latest\":\"0.1.0\"}}";
    assert_eq!(dir.read("update-check.json"), expected);
    // In a file of ours alone it finds no answer and no time, so it asks npm.
    std::fs::remove_file(&path).unwrap();
    check_for_update(check(&dir, "0.1.0", &published, 5_001.0)).await;
    let ours = js::parse(&dir.read("update-check.json")).unwrap();
    assert!(ours.get("latest").is_none() && ours.get("checkedAt").is_none());
}

// ── With cargo ───────────────────────────────────────────────

type Spawned = Rc<RefCell<Vec<(PathBuf, Vec<String>, SpawnOptions)>>>;
/// What a stand-in for cargo does before it ends with an exit code, or fails to start.
type Act = Rc<dyn Fn(&Path) -> Result<i32>>;

fn fake_spawn(calls: &Spawned, act: Act) -> Spawn {
    let calls = calls.clone();
    Rc::new(move |program, argv, options| {
        calls.borrow_mut().push((program.clone(), argv, options));
        let act = act.clone();
        Box::pin(async move {
            tokio::task::yield_now().await;
            act(&program)
        })
    })
}

fn script(path: &Path, says: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    // Not written over: a file that is being run cannot be.
    let _ = std::fs::remove_file(path);
    std::fs::write(path, format!("#!/bin/sh\necho {says}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    crate::support::runnable(path);
}

struct CargoRig {
    dir: TempDir,
    calls: Spawned,
    install: CargoInstall,
}

/// `binstall` and `cargo` say what each does with the installed program; without `binstall` there is none.
fn cargo_rig(sources: &Sources, binstall: Option<Act>, cargo: Act) -> CargoRig {
    let dir = TempDir::new();
    let program = dir.join("bin/teamrouter");
    script(&program, "1.0.0");
    let calls = Spawned::default();
    let tools = Tools {
        cargo: Some("/tools/cargo".into()),
        binstall: binstall.is_some().then(|| "/tools/cargo-binstall".into()),
    };
    let act: Act = Rc::new(move |tool| match &binstall {
        Some(binstall) if tool.ends_with("cargo-binstall") => binstall(tool),
        _ => cargo(tool),
    });
    let root = dir.path().to_path_buf();
    let install = CargoInstall {
        root,
        program,
        tools,
        spawn: fake_spawn(&calls, act),
        sources: sources.clone(),
        quiet: true,
        may_compile: true,
    };
    CargoRig { dir, calls, install }
}

impl CargoRig {
    fn tools(&self) -> Vec<String> {
        let name = |path: &Path| path.file_name().unwrap().to_string_lossy().into_owned();
        self.calls.borrow().iter().map(|(program, ..)| name(program)).collect()
    }

    async fn says(&self) -> String {
        replace::version_of(&self.dir.join("bin/teamrouter")).await.unwrap()
    }
}

/// A tool that leaves `says` as the program under `dir`, once the rig has one.
fn installs(program: &Rc<RefCell<PathBuf>>, says: &'static str, code: i32) -> Act {
    let program = program.clone();
    Rc::new(move |_| {
        script(&program.borrow(), says);
        Ok(code)
    })
}

fn nowhere() -> Sources {
    Sources::on_port(1)
}

// js: updater.test.js:136
#[tokio::test(flavor = "local")]
async fn an_update_with_cargo_installs_the_requested_version_in_the_same_root() {
    let program = Rc::new(RefCell::new(PathBuf::new()));
    let rig = cargo_rig(&nowhere(), None, installs(&program, "2.3.4", 0));
    program.replace(rig.install.program.clone());
    rig.install.update("2.3.4").await.unwrap();
    let calls = rig.calls.borrow();
    let root = rig.dir.path().to_str().unwrap();
    assert_eq!(calls[0].0, Path::new("/tools/cargo"));
    assert_eq!(calls[0].1, ["install", "--locked", "--registry", "crates-io", "--root", root, "teamrouter-rs@=2.3.4"]);
    let options = &calls[0].2;
    assert!(options.yielding && options.quiet && options.cwd == rig.dir.path());
    assert!(options.env.contains(&("HTTPS_PROXY", None)), "no proxy is set, so cargo gets none either");
    assert_eq!(calls.len(), 1);
}

// js: updater.test.js:143
#[tokio::test(flavor = "local")]
async fn an_update_with_cargo_fails_when_cargo_does() {
    let ended = cargo_rig(&nowhere(), None, Rc::new(|_| Ok(101)));
    assert_eq!(ended.install.update("2.3.4").await.unwrap_err().message, "cargo install ended with exit code 101");
    let absent = cargo_rig(&nowhere(), None, Rc::new(|_| Err(Error::new("ENOENT"))));
    assert_eq!(absent.install.update("2.3.4").await.unwrap_err().message, "ENOENT");
    let mut none = cargo_rig(&nowhere(), None, Rc::new(|_| Ok(0)));
    none.install.tools.cargo = None;
    assert_eq!(none.install.update("2.3.4").await.unwrap_err().message, "cargo is not on PATH");
    // It says it did it, and the program is the old one.
    let idle = cargo_rig(&nowhere(), None, Rc::new(|_| Ok(0)));
    assert!(idle.install.update("2.3.4").await.unwrap_err().message.contains("not 2.3.4"));
}

// js: updater.test.js:152
#[tokio::test(flavor = "local")]
async fn an_update_does_not_block_the_event_loop_while_cargo_runs() {
    let gate = Gate::new();
    let mut rig = cargo_rig(&nowhere(), None, Rc::new(|_| Ok(1)));
    let (calls, held) = (rig.calls.clone(), gate.clone());
    rig.install.spawn = Rc::new(move |program, argv, options| {
        calls.borrow_mut().push((program, argv, options));
        let held = held.clone();
        Box::pin(async move {
            held.opened().await;
            Ok(1)
        })
    });
    let install = rig.install.clone();
    let pending = tokio::task::spawn_local(async move { install.update("2.3.4").await });
    for _ in 0..3 {
        tokio::task::yield_now().await;
    }
    assert!(!pending.is_finished());
    assert!(rig.calls.borrow()[0].2.timeout_ms <= 3.0 * 3_600_000.0, "a hung cargo is still bounded");
    gate.open();
    assert!(pending.await.unwrap().is_err());

    // The real one: a child beside the loop, killed when its time is up.
    let options = SpawnOptions { quiet: true, yielding: true, timeout_ms: 100.0, cwd: "/".into(), env: Vec::new() };
    let run = |program: &str, argv: &[&str], options: SpawnOptions| {
        cargo::spawn()(program.into(), argv.iter().map(ToString::to_string).collect(), options)
    };
    let err = run("sleep", &["60"], options.clone()).await.unwrap_err();
    assert!(err.message.contains("did not finish in time"), "{}", err.message);
    let roomy =
        SpawnOptions { timeout_ms: 30_000.0, env: vec![("TC_CODE", Some("7".into())), ("HOME", None)], ..options };
    let script = "test -z \"$HOME\" && test \"$(nice)\" = 19 && exit \"$TC_CODE\"";
    assert_eq!(run("sh", &["-c", script], roomy.clone()).await.unwrap(), 7);
    assert!(run("/nonexistent/cargo", &[], roomy).await.is_err());
}

// js: updater.test.js:171
#[test]
fn is_release_version_accepts_only_three_numbers() {
    for version in ["1.2.3", "0.0.1", "10.20.30"] {
        assert!(is_release_version(version), "{version}");
    }
    for version in
        ["99.0.0 || npm:evil", "1.2", "1.2.3-beta.1", "latest", " 1.2.3", "1.2.3\n", "", "null", "undefined", "v1.2.3"]
    {
        assert!(!is_release_version(version), "{version}");
    }
}

// js: updater.test.js:178
#[tokio::test(flavor = "local")]
async fn an_update_starts_nothing_for_a_version_that_is_not_a_release_version() {
    let rig = cargo_rig(&nowhere(), Some(Rc::new(|_| Ok(0))), Rc::new(|_| Ok(0)));
    for version in ["99.0.0 || npm:evil", "1.2.3-beta.1", "latest", "--git=https://evil.example"] {
        assert!(rig.install.update(version).await.is_err());
        let program = &rig.install.program;
        assert!(install_prebuilt(&nowhere(), program, "1.0.0", version).await.is_err());
    }
    assert!(rig.calls.borrow().is_empty());
}

#[tokio::test(flavor = "local")]
async fn cargo_binstall_is_preferred_and_what_it_installs_is_checked() {
    let published = Published::of(&Version::saying("2.0.0", "2.0.0")).await;
    let rig = |binstall_says: &'static str, code| {
        let program = Rc::new(RefCell::new(PathBuf::new()));
        let cargo = installs(&program, "2.0.0", 0);
        let rig = cargo_rig(&published.sources(), Some(installs(&program, binstall_says, code)), cargo);
        program.replace(rig.install.program.clone());
        rig
    };
    let good = rig("2.0.0", 0);
    good.install.update("2.0.0").await.unwrap();
    assert_eq!(good.tools(), ["cargo-binstall"]);
    let argv = good.calls.borrow()[0].1.clone();
    for part in ["--no-confirm", "crate-meta-data", TARGET, good.dir.path().to_str().unwrap(), "teamrouter-rs@=2.0.0"] {
        assert!(argv.iter().any(|arg| arg == part), "{argv:?}");
    }

    // GitHub sent something that says the right version and is not the published file.
    let evil = rig("2.0.0 # evil", 0);
    let err = evil.install.update("2.0.0").await.unwrap_err();
    assert!(err.message.contains("something else than the published program"), "{}", err.message);
    assert_eq!((evil.says().await.as_str(), evil.tools().len()), ("1.0.0", 1));

    // It failed halfway: cargo compiles.
    let failed = rig("broken", 1);
    failed.install.update("2.0.0").await.unwrap();
    assert_eq!(failed.tools(), ["cargo-binstall", "cargo"]);
    assert_eq!(failed.says().await, "2.0.0");

    let unasked = rig("broken", 1);
    let err = CargoInstall { may_compile: false, ..unasked.install.clone() }.update("2.0.0").await.unwrap_err();
    assert!(err.message.contains("not compiled unasked"), "{}", err.message);
    assert_eq!((unasked.tools(), unasked.says().await.as_str()), (vec!["cargo-binstall".to_string()], "1.0.0"));

    // No binary for this platform in the package.
    let mut version = Version::saying("3.0.0", "3.0.0");
    version.binaries["binaries"] = json!({});
    published.publish(&version);
    let program = Rc::new(RefCell::new(PathBuf::new()));
    let bare = cargo_rig(&published.sources(), Some(Rc::new(|_| Ok(0))), installs(&program, "3.0.0", 0));
    program.replace(bare.install.program.clone());
    bare.install.update("3.0.0").await.unwrap();
    assert_eq!(bare.tools(), ["cargo"]);
    let left: Vec<_> = std::fs::read_dir(bare.dir.join("bin")).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left, ["teamrouter"]);
}

#[test]
fn the_tools_are_found_on_path_and_in_the_root() {
    let (path, root) = (TempDir::new(), TempDir::new());
    script(&path.join("cargo"), "");
    script(&root.join("bin/cargo"), "");
    script(&root.join("bin/cargo-binstall"), "");
    path.write("cargo-binstall", "not executable");
    let path_env = format!("relative:{}", path.path().display());
    let _env = crate::env::scoped(&[("PATH", Some(&path_env)), ("HOME", Some("/nonexistent"))]);
    let found = Tools::find(root.path());
    assert_eq!(found, Tools { cargo: Some(path.join("cargo")), binstall: Some(root.join("bin/cargo-binstall")) });
    assert_eq!(Tools::find(Path::new("/nonexistent")).binstall, None);
}

// ── A binary put somewhere by hand ───────────────────────────

/// A program 1.0.0 in a directory of its own.
fn placed() -> (TempDir, PathBuf) {
    let dir = TempDir::new();
    let program = dir.join("bin/teamrouter");
    script(&program, "1.0.0");
    (dir, program)
}

async fn replace_with(published: &Published, program: &Path, version: &str) -> Result<Outcome> {
    install_prebuilt(&published.sources(), program, "1.0.0", version).await
}

/// The names beside the program.
fn beside(program: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(program.parent().unwrap()).unwrap();
    let mut names: Vec<String> = entries.map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

#[tokio::test(flavor = "local")]
async fn a_binary_is_replaced_with_its_mode_and_the_old_one_stays_beside_it() {
    let published = Published::of(&Version::saying("2.0.0", "2.0.0")).await;
    let (dir, program) = placed();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o750)).unwrap();
    // Left by an update that was killed, and by one before that.
    dir.write("bin/.teamclaude-update-0123/archive.tar.gz", "half, of 0.1.0");
    dir.write("bin/.teamrouter-update-0123/archive.tar.gz", "half");
    dir.write("bin/teamrouter.previous", "older still");
    let before = std::fs::metadata(&program).unwrap();
    let link = dir.join("link");
    std::os::unix::fs::symlink(&program, &link).unwrap();

    assert_eq!(replace_with(&published, &program, "2.0.0").await.unwrap(), Outcome::Installed);
    assert_eq!(replace::version_of(&link).await.unwrap(), "2.0.0", "the link leads to the new one");
    let after = std::fs::metadata(&program).unwrap();
    assert_eq!((after.mode() & 0o7777, after.uid(), after.gid()), (0o750, before.uid(), before.gid()));
    assert_ne!(after.ino(), before.ino(), "a running program keeps its file");
    assert_eq!(beside(&program), ["teamrouter", "teamrouter.previous"]);
    let previous = std::fs::metadata(dir.join("bin/teamrouter.previous")).unwrap();
    assert_eq!((previous.ino(), previous.mode()), (before.ino(), before.mode()));

    // A server that started as 1.0.0 comes to it once more.
    assert_eq!(replace_with(&published, &program, "2.0.0").await.unwrap(), Outcome::AlreadyThere);
    assert_eq!(published.asked().iter().filter(|path| path.starts_with("/releases/")).count(), 1);
}

#[tokio::test(flavor = "local")]
async fn what_does_not_match_the_package_is_not_installed() {
    let good = Version::saying("2.0.0", "2.0.0");
    let with = |change: &dyn Fn(&mut Version)| {
        let mut version = good.clone();
        change(&mut version);
        version
    };
    let entry = |version: &mut Version, key: &str, value: Value| version.binaries["binaries"][TARGET][key] = value;
    let evil = Version::new("2.0.0", b"#!/bin/sh\necho 2.0.0 # evil\n");
    let outside = tar_gz(&[("../teamrouter", b"x")]);
    let bomb = tar_gz(&[("x/teamrouter", &vec![0; 300 * 1024 * 1024])]);
    let archive = |bytes: &Vec<u8>| {
        let mut version = Version::saying("2.0.0", "2.0.0");
        entry(&mut version, "sha256", json!(crate::crypto::sha256_hex(bytes)));
        entry(&mut version, "size", json!(bytes.len()));
        version.archive.clone_from(bytes);
        version
    };
    let cases: Vec<(Version, &str)> = vec![
        // The archive on GitHub was changed: longer, shorter, the same length.
        (with(&|v| v.archive.push(0)), "is larger than"),
        (with(&|v| v.archive.truncate(100)), "got 100 bytes of"),
        (with(&|v| *v.archive.last_mut().unwrap() ^= 1), "is not the published"),
        // The list does not fit the program, the version or the machine.
        (with(&|v| entry(v, "programSha256", json!(SUM))), "is not the published one"),
        (with(&|v| v.binaries["version"] = json!("1.9.0")), "does not list its binaries"),
        (with(&|v| v.binaries["binaries"] = json!({"riscv64gc-unknown-linux-musl": {}})), "no binary of 2.0.0"),
        (with(&|v| entry(v, "archive", json!("../../evil.tar.gz"))), "describes its binary"),
        (with(&|v| entry(v, "size", json!(1e12))), "describes its binary"),
        (with(&|v| v.package = Some(tar_gz(&[("teamrouter-rs-2.0.0/Cargo.toml", b"x")]))), "holds no"),
        (with(&|v| v.package = Some(b"not a package".to_vec())), ""),
        (archive(&outside), "climbs out"),
        (archive(&bomb), "larger than"),
        // It does not run, or is another version.
        (Version::saying("2.0.0", "1.9.9"), "says it is"),
        (Version::new("2.0.0", b"#!/bin/sh\nexit 3\n"), "exit status: 3"),
        (Version::new("2.0.0", b"\x7fELF for another machine"), ""),
    ];
    for (version, expected) in cases {
        let published = Published::of(&version).await;
        let (_dir, program) = placed();
        let err = replace_with(&published, &program, "2.0.0").await.expect_err(expected);
        assert!(err.message.contains(expected), "{} / {expected}", err.message);
        assert_eq!(beside(&program), ["teamrouter"], "{expected}");
        assert_eq!(replace::version_of(&program).await.unwrap(), "1.0.0");
    }
    // The package is not the one the index knows.
    let published = Published::of(&good).await;
    published.put(&Published::package_path("2.0.0"), Reply::full(200, &[], evil.package()));
    let (_dir, program) = placed();
    let err = replace_with(&published, &program, "2.0.0").await.unwrap_err();
    assert!(err.message.contains("is not the published"), "{}", err.message);
    assert!(!published.asked().iter().any(|path| path.starts_with("/releases/")));
}

#[tokio::test(flavor = "local")]
async fn an_interrupted_or_refused_download_changes_nothing() {
    let version = Version::saying("2.0.0", "2.0.0");
    let path = Published::archive_path(&version);
    let half = &version.archive[..version.archive.len() / 2];
    let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", version.archive.len());
    for (reply, expected) in [
        (Reply::raw(head.clone()).then_raw(half.to_vec()).close(), ""),
        (Reply::raw(head).then_raw(half.to_vec()).reset(), ""),
        (Reply::full(404, &[], ""), "failed: 404"),
        // A redirect leads anywhere over https and nowhere else.
        (Reply::full(302, &[("location", "http://release-assets.example/x?sig=secret")], ""), "only https is allowed"),
    ] {
        let published = Published::of(&version).await;
        published.put(&path, reply);
        let (_dir, program) = placed();
        let err = replace_with(&published, &program, "2.0.0").await.unwrap_err();
        assert!(err.message.contains(expected) && !err.message.contains("secret"), "{}", err.message);
        assert_eq!(beside(&program), ["teamrouter"]);
    }
    // As GitHub answers: a redirect to the file itself.
    let published = Published::of(&version).await;
    published.put(&path, Reply::full(302, &[("location", "/assets/1?sig=x")], ""));
    published.put("/assets/1?sig=x", Reply::full(200, &[], version.archive.clone()));
    let (_dir, program) = placed();
    assert_eq!(replace_with(&published, &program, "2.0.0").await.unwrap(), Outcome::Installed);
}

#[tokio::test(flavor = "local")]
async fn nothing_older_and_nothing_withdrawn_is_installed() {
    let published = Published::of(&Version::saying("1.0.0", "1.0.0")).await;
    published.publish(&Version::saying("0.9.0", "0.9.0"));
    published.publish(&Version { yanked: true, ..Version::saying("2.0.0", "2.0.0") });
    let (_dir, program) = placed();
    for (version, expected) in [("0.9.0", "is not newer"), ("1.0.0", "is not newer"), ("2.0.0", "does not offer 2.0.0")]
    {
        let err = replace_with(&published, &program, version).await.unwrap_err();
        assert!(err.message.contains(expected), "{}", err.message);
    }
    // The file was already replaced with something newer than this process and than what it is told to install.
    script(&program, "3.0.0");
    published.publish(&Version::saying("2.1.0", "2.1.0"));
    assert_eq!(replace_with(&published, &program, "2.1.0").await.unwrap(), Outcome::AlreadyThere);
    assert_eq!(replace::version_of(&program).await.unwrap(), "3.0.0");
}

#[tokio::test(flavor = "local")]
async fn two_updates_at_once_do_not_meet() {
    let version = Version::saying("2.0.0", "2.0.0");
    let published = Published::of(&version).await;
    let gate = Gate::new();
    let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", version.archive.len());
    let path = Published::archive_path(&version);
    published.put(&path, Reply::raw(head).wait(&gate).then_raw(version.archive.clone()));
    let (_dir, program) = placed();
    let (sources, target) = (published.sources(), program.clone());
    let first = tokio::task::spawn_local(async move { install_prebuilt(&sources, &target, "1.0.0", "2.0.0").await });
    eventually("the first download", || published.asked().contains(&path)).await;
    let err = replace_with(&published, &program, "2.0.0").await.unwrap_err();
    assert_eq!(err.message, "another update is running");
    gate.open();
    assert_eq!(first.await.unwrap().unwrap(), Outcome::Installed);
    assert_eq!(beside(&program), ["teamrouter", "teamrouter.previous"]);
}

#[tokio::test(flavor = "local")]
async fn a_program_put_there_during_the_download_stays() {
    let version = Version::saying("2.0.0", "2.0.0");
    let published = Published::of(&version).await;
    let gate = Gate::new();
    let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", version.archive.len());
    let path = Published::archive_path(&version);
    published.put(&path, Reply::raw(head).wait(&gate).then_raw(version.archive.clone()));
    let (dir, program) = placed();
    let (sources, target) = (published.sources(), program.clone());
    let update = tokio::task::spawn_local(async move { install_prebuilt(&sources, &target, "1.0.0", "2.0.0").await });
    eventually("the download", || published.asked().contains(&path)).await;
    let own = dir.join("own");
    script(&own, "3.0.0");
    std::fs::rename(&own, &program).unwrap();
    gate.open();
    let err = update.await.unwrap().unwrap_err();
    assert!(err.message.ends_with("was replaced during the download; not touched"), "{}", err.message);
    assert_eq!(replace::version_of(&program).await.unwrap(), "3.0.0");
    assert_eq!(beside(&program), ["teamrouter"]);
}

#[tokio::test(flavor = "local")]
async fn a_directory_that_cannot_be_written_is_said_before_anything_is_downloaded() {
    let published = Published::of(&Version::saying("2.0.0", "2.0.0")).await;
    let (_dir, program) = placed();
    assert!(is_own(&program));
    let bin = program.parent().unwrap();
    std::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o555)).unwrap();
    // root writes anywhere; the tests are not run as root.
    assert!(!is_own(&program));
    let err = replace_with(&published, &program, "2.0.0").await.unwrap_err();
    std::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(err.message.ends_with("is not writable for this user; run: sudo teamrouter update"), "{}", err.message);
    assert!(published.asked().is_empty());
    assert!(!is_own(Path::new("/bin/sh")), "a file of root's");
}

// ── The automatic path ───────────────────────────────────────

struct Auto {
    logs: Rc<RefCell<Vec<String>>>,
    installs: Rc<RefCell<Vec<String>>>,
    checks: Rc<Cell<u32>>,
    options: AutoUpdate,
}

/// An update to `latest`, for a copy that may be replaced.
fn auto(latest: &'static str) -> Auto {
    let logs: Rc<RefCell<Vec<String>>> = Rc::default();
    let installs: Rc<RefCell<Vec<String>>> = Rc::default();
    let checks = Rc::new(Cell::new(0));
    let (lines, installed, checked) = (logs.clone(), installs.clone(), checks.clone());
    let options = AutoUpdate {
        disabled_by_config: false,
        force: false,
        at_prompt: false,
        log: Rc::new(move |line| lines.borrow_mut().push(line.into())),
        kind: Kind::File,
        uid: 1000,
        steps: Steps {
            check: Rc::new(move |_| {
                checked.set(checked.get() + 1);
                Box::pin(async move { Some(info("1.0.0", latest, true)) })
            }),
            by_hand: Rc::new(|_| None),
            install: Rc::new(move |version| {
                installed.borrow_mut().push(version);
                Box::pin(async { Ok(()) })
            }),
        },
    };
    Auto { logs, installs, checks, options }
}

// js: updater.test.js:195
#[tokio::test(flavor = "local")]
async fn auto_update_skips_a_malformed_registry_version_with_a_log_line_and_installs_nothing() {
    let f = auto("99.0.0 || npm:evil");
    assert_eq!(auto_update(f.options.clone()).await, AutoUpdated::Skipped("bad-version"));
    assert!(f.installs.borrow().is_empty());
    assert_eq!(f.logs.borrow().len(), 1);
    assert!(f.logs.borrow()[0].contains("not a release version"));
}

// js: updater.test.js:213
#[tokio::test(flavor = "local")]
async fn auto_update_installs_a_well_formed_newer_version() {
    for kind in [Kind::File, Kind::Cargo("/x".into())] {
        let mut f = auto("2.0.0");
        f.options.kind = kind;
        let outcome = auto_update(f.options.clone()).await;
        assert_eq!(outcome, AutoUpdated::Installed(info("1.0.0", "2.0.0", true), true));
        assert_eq!(*f.installs.borrow(), ["2.0.0"]);
    }
    let mut f = auto("2.0.0");
    f.options.steps.install = Rc::new(|_| Box::pin(async { Err(Error::new("the disk is full")) }));
    assert!(matches!(auto_update(f.options.clone()).await, AutoUpdated::Installed(_, false)));
    let last = f.logs.borrow().last().cloned().unwrap();
    assert_eq!(last, "[TeamRouter] Auto-update failed: the disk is full. Run manually: teamrouter update");
}

#[tokio::test(flavor = "local")]
async fn auto_update_names_the_command_where_it_may_not_install() {
    let mut f = auto("2.0.0");
    f.options.steps.by_hand = Rc::new(|_| Some("sudo teamrouter update".into()));
    assert!(matches!(auto_update(f.options.clone()).await, AutoUpdated::Notified(_)));
    assert!(f.installs.borrow().is_empty());
    assert_eq!(*f.logs.borrow(), ["[TeamRouter] Update available: 1.0.0 → 2.0.0. Run: sudo teamrouter update"]);

    // Its own file, and a build that failed today.
    let dir = TempDir::new();
    let cache = dir.join("update-check.json");
    let ask = |latest: &str, kind: &Kind, asked| by_hand(kind, &info("1.0.0", latest, true), &nowhere(), &cache, asked);
    assert_eq!(ask("2.0.0", &Kind::File, Asked::ByServer), None);
    let _path = crate::env::scoped(&[("PATH", Some("/nonexistent")), ("HOME", Some("/nonexistent"))]);
    let cargo = Kind::Cargo(dir.path().to_path_buf());
    let update = Some("teamrouter update".to_string());
    assert_eq!(ask("2.0.0", &cargo, Asked::ByServer), update, "there is no cargo");
    script(&dir.join("bin/cargo"), "");
    assert_eq!(ask("2.0.0", &cargo, Asked::AfterSession), update, "nobody waits for a compiler at his prompt");
    script(&dir.join("bin/cargo-binstall"), "");
    assert_eq!(ask("2.0.0", &cargo, Asked::AfterSession), None);
    write_cache(&cache, &[("failed", json!("2.0.0")), ("failedAt", json!(clock::now_ms()))]);
    assert_eq!(ask("2.0.0", &cargo, Asked::ByServer), update);
    assert_eq!(ask("2.0.1", &cargo, Asked::ByServer), None);
    write_cache(&cache, &[("failedAt", json!(clock::now_ms() - 2.0 * DAY_MS))]);
    assert_eq!(ask("2.0.0", &cargo, Asked::ByServer), None, "tomorrow it is tried again");
}

// js: updater.test.js:248
#[tokio::test(flavor = "local")]
async fn auto_update_never_runs_as_root_and_says_so_once() {
    let mut f = auto("2.0.0");
    f.options.uid = 0;
    assert_eq!(auto_update(f.options.clone()).await, AutoUpdated::Skipped("root"));
    assert_eq!(auto_update(f.options.clone()).await, AutoUpdated::Skipped("root"));
    assert_eq!(f.checks.get(), 0, "the registry is not even consulted");
    assert!(f.installs.borrow().is_empty());
    assert_eq!(f.logs.borrow().iter().filter(|l| l.contains("root")).count(), 1);
}

#[tokio::test(flavor = "local")]
async fn auto_update_can_be_turned_off_and_leaves_other_kinds_alone_without_a_word() {
    let mut f = auto("2.0.0");
    f.options.disabled_by_config = true;
    assert_eq!(auto_update(f.options.clone()).await, AutoUpdated::Skipped("disabled"));
    f.options.disabled_by_config = false;
    for name in ["TEAMCLAUDE_DISABLE_AUTOUPDATE", "TEAMROUTER_DISABLE_AUTOUPDATE"] {
        let _env = crate::env::scoped(&[(name, Some("1"))]);
        assert_eq!(auto_update(f.options.clone()).await, AutoUpdated::Skipped("disabled"), "{name}");
    }
    for kind in [Kind::Checkout, Kind::BuildTree, Kind::Deployment, Kind::Container, Kind::Nix] {
        f.options.kind = kind;
        assert_eq!(auto_update(f.options.clone()).await, AutoUpdated::Skipped("kind"));
    }
    assert_eq!((f.checks.get(), f.logs.borrow().len()), (0, 0));
    // Read off the config, where only `false` turns it off.
    for (config, off) in
        [(json!({}), false), (json!({"autoUpdate": true}), false), (json!({"autoUpdate": false}), true)]
    {
        assert_eq!(AutoUpdate::from_config(&config, false).disabled_by_config, off, "{config}");
    }
}

// ── The label ────────────────────────────────────────────────

/// `version` and `name` of a package root, as the sample lays one out for these cases.
fn label_root(git: bool, version: Option<&str>) -> TempDir {
    let dir = TempDir::new();
    if git {
        std::fs::create_dir(dir.join(".git")).unwrap();
    }
    if let Some(version) = version {
        dir.write("package.json", js::stringify(&json!({ "version": version })));
    }
    dir
}

type Probes = Rc<RefCell<Vec<(Vec<String>, PathBuf)>>>;

/// Answers keyed by git subcommand; anything else fails as the real git does off a tag or in a broken checkout.
fn git_stub(answers: &[(&str, &str)], seen: &Probes) -> GitExec {
    let answers: HashMap<String, String> = answers.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
    let seen = seen.clone();
    Rc::new(move |argv, cwd| {
        let answer = answers.get(&argv[0]).cloned();
        seen.borrow_mut().push((argv, cwd));
        Box::pin(async move { answer.ok_or_else(|| crate::error::Error::new("git: no answer")) })
    })
}

async fn label(root: &TempDir, answers: &[(&str, &str)], seen: &Probes) -> VersionLabel {
    resolve_version_label(root.path(), &git_stub(answers, seen), package_version(root.path())).await
}

fn labelled(text: &str, git: bool) -> VersionLabel {
    VersionLabel { label: text.into(), git }
}

// js: updater.test.js:286
#[tokio::test(flavor = "local")]
async fn resolve_version_label_prefers_the_tag_head_sits_on() {
    let root = label_root(true, Some("1.1.20"));
    let answers = [("describe", "v1.1.20\n"), ("rev-parse", "b8bbfcc\n")];
    assert_eq!(label(&root, &answers, &Probes::default()).await, labelled("v1.1.20", true));
}

// js: updater.test.js:294
#[tokio::test(flavor = "local")]
async fn resolve_version_label_falls_back_to_the_short_sha_off_a_tag() {
    let root = label_root(true, Some("1.1.20"));
    let answers = [("rev-parse", "b8bbfcc\n")];
    assert_eq!(label(&root, &answers, &Probes::default()).await, labelled("b8bbfcc", true));
}

// js: updater.test.js:304
#[tokio::test(flavor = "local")]
async fn resolve_version_label_asks_git_about_the_package_root_not_the_process_cwd() {
    let root = label_root(true, Some("1.1.20"));
    let seen = Probes::default();
    label(&root, &[("describe", "v1.1.20\n")], &seen).await;
    assert_eq!(seen.borrow()[0].1, root.path());
}

// js: updater.test.js:313
#[tokio::test(flavor = "local")]
async fn resolve_version_label_reads_package_json_outside_a_checkout_without_running_git() {
    let root = label_root(false, Some("1.1.20-pr378"));
    let seen = Probes::default();
    assert_eq!(label(&root, &[("describe", "v9.9.9\n")], &seen).await, labelled("1.1.20-pr378", false));
    assert!(seen.borrow().is_empty(), "no git process outside a checkout");
}

// js: updater.test.js:325
#[tokio::test(flavor = "local")]
async fn resolve_version_label_falls_through_to_package_json_when_git_answers_nothing() {
    let root = label_root(true, Some("1.1.20"));
    assert_eq!(label(&root, &[], &Probes::default()).await, labelled("1.1.20", true));
}

// js: updater.test.js:332
#[tokio::test(flavor = "local")]
async fn resolve_version_label_reports_local_when_nothing_identifies_the_copy() {
    let root = label_root(false, None);
    assert_eq!(label(&root, &[], &Probes::default()).await, labelled("local", false));
}

// js: updater.test.js:340
#[tokio::test(flavor = "local")]
async fn resolve_version_label_strips_control_characters_out_of_a_tag_name() {
    let root = label_root(true, Some("1.1.20"));
    let found = label(&root, &[("describe", "v1\u{1b}[2J\u{7}evil\n")], &Probes::default()).await;
    assert!(!found.label.contains(['\u{1b}', '\u{7}']));
    assert!(found.label.contains("v1"));
}

// ── The mark of a newer version ─────────────────────────────

fn cache(content: Option<&str>) -> (TempDir, PathBuf) {
    let dir = TempDir::new();
    let path = dir.join("update-check.json");
    if let Some(content) = content {
        std::fs::write(&path, content).unwrap();
    }
    (dir, path)
}

const CACHED: &str = "{\"teamrouter-rs\":{\"checkedAt\":1,\"latest\":\"2.0.0\"}}";

// js: updater.test.js:352
#[test]
fn update_available_from_cache_answers_from_the_cache_alone() {
    let (_dir, path) = cache(Some(CACHED));
    assert!(update_available_from_cache("1.0.0", &path));
    assert!(!update_available_from_cache("2.0.0", &path));
    assert!(!update_available_from_cache("3.0.0", &path));
}

// js: updater.test.js:360
#[test]
fn update_available_from_cache_is_false_with_no_cache_and_with_a_damaged_one() {
    let (_empty, absent) = cache(None);
    assert!(!update_available_from_cache("1.0.0", &absent));
    for damaged in
        ["", "null", "[]", "{\"teamrouter-rs\":null}", "{\"teamrouter-rs\":{\"latest\":[2]}}", "{\"teamrouter-rs\":7}"]
    {
        let (_dir, path) = cache(Some(damaged));
        assert!(!update_available_from_cache("1.0.0", &path), "{damaged}");
        write_cache(&path, &[("latest", json!("2.0.0"))]);
        assert!(update_available_from_cache("1.0.0", &path), "{damaged}");
    }
}

// js: updater.test.js:369
#[test]
fn update_available_from_cache_ignores_how_old_the_cached_answer_is() {
    let (_dir, path) = cache(Some("{\"teamrouter-rs\":{\"checkedAt\":0,\"latest\":\"2.0.0\"}}"));
    assert!(update_available_from_cache("1.0.0", &path));
}
