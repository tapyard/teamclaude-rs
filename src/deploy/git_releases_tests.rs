use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;

use super::git_releases::*;
use super::layout::{Layout, LayoutOptions, resolve_deploy_layout};
use super::process::{dirname, join};
use crate::support::TempDir;

/// A git command in `cwd`, which never sees the developer's own git settings.
pub(super) fn git(cwd: &str, argv: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(argv)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {argv:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

pub(super) struct Fixture {
    pub home: TempDir,
    pub source: String,
    pub remote_url: String,
    pub layout: Layout,
    pub first: String,
    pub feature: String,
    _env: crate::env::Scope,
}

/// A source repository with a tag and a branch, a bare clone of it, and a deployment below a temporary HOME.
pub(super) fn fixture() -> Fixture {
    let home = TempDir::new();
    let text = |p: std::path::PathBuf| p.to_string_lossy().into_owned();
    let root = text(home.path().to_path_buf());
    let env = crate::env::scoped(&[("HOME", Some(&root)), ("GIT_CONFIG_NOSYSTEM", Some("1"))]);
    let source = text(home.join("source"));
    let remote = text(home.join("remote.git"));
    std::fs::create_dir(&source).unwrap();
    git(&source, &["init", "-b", "master"]);
    git(&source, &["config", "user.email", "test@example.com"]);
    git(&source, &["config", "user.name", "TeamClaude Test"]);
    std::fs::write(join(&source, "value.txt"), "one\n").unwrap();
    git(&source, &["add", "value.txt"]);
    git(&source, &["commit", "-m", "first"]);
    let first = git(&source, &["rev-parse", "HEAD"]);
    git(&source, &["tag", "v1.0.0"]);
    git(&source, &["switch", "-c", "feature"]);
    std::fs::write(join(&source, "value.txt"), "two\n").unwrap();
    git(&source, &["commit", "-am", "feature"]);
    let feature = git(&source, &["rev-parse", "HEAD"]);
    git(&source, &["switch", "master"]);
    git(&root, &["clone", "--bare", &source, &remote]);
    let layout = resolve_deploy_layout(LayoutOptions {
        platform: Some("darwin"),
        home: Some(&join(&root, "deploy-home")),
        config_path: Some(&join(&root, "config/teamclaude.json")),
    })
    .unwrap();
    let remote_url = format!("file://{remote}");
    Fixture { home, source, remote_url, layout, first, feature, _env: env }
}

fn real(path: &str) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap()
}

fn link(target: &str, at: &str) {
    std::os::unix::fs::symlink(target, at).unwrap();
}

fn make_releases(layout: &Layout, names: &[&str]) -> Vec<String> {
    names
        .iter()
        .map(|name| {
            let path = join(&layout.releases, name);
            std::fs::create_dir_all(&path).unwrap();
            path
        })
        .collect()
}

// js: deploy-git-releases.test.js:47
#[test]
fn remote_and_ref_validation_rejects_injection_shaped_inputs() {
    assert!(validate_remote_url("https://github.com/dzamataev/teamclaude.git").is_ok());
    assert!(validate_remote_url("git@github.com:dzamataev/teamclaude.git").is_ok());
    assert!(validate_remote_url("file:///tmp/teamclaude.git").is_ok());
    let refused = |url: &str| validate_remote_url(url).unwrap_err().message.clone();
    assert!(refused("https://token@github.com/org/repo.git").contains("credentials"));
    assert!(refused("/tmp/local-path").contains("remote URL"));
    let bad_ref = |git_ref: &str| validate_requested_ref(git_ref).unwrap_err().message.clone();
    assert!(bad_ref("-c core.sshCommand=evil").contains("start with"));
    assert!(bad_ref("master~1").to_lowercase().contains("invalid ref"));
    assert!(bad_ref("master..other").to_lowercase().contains("invalid ref"));
    assert!(validate_requested_ref("feature/deploy-cli").is_ok());
    assert!(validate_requested_ref("1342e92b7207").is_ok());
}

// js: deploy-git-releases.test.js:60
#[test]
fn repository_setup_is_idempotent_and_refuses_a_different_origin() {
    let f = fixture();
    let store = GitReleaseStore::new(f.layout.clone());
    store.ensure_repository(&f.remote_url).unwrap();
    assert_eq!(git(&f.layout.repo, &["remote", "get-url", "origin"]), f.remote_url);
    store.ensure_repository(&f.remote_url).unwrap();
    let error = store.ensure_repository("file:///tmp/other.git").unwrap_err();
    assert!(error.message.contains("different remote"), "{}", error.message);
    assert_eq!(git(&f.layout.repo, &["remote", "get-url", "origin"]), f.remote_url);
}

// js: deploy-git-releases.test.js:70
#[test]
fn branches_tags_and_commits_resolve_to_immutable_commits() {
    let f = fixture();
    let store = GitReleaseStore::new(f.layout.clone());
    store.ensure_repository(&f.remote_url).unwrap();
    store.fetch().unwrap();
    assert_eq!(store.resolve_ref("feature").unwrap(), f.feature);
    assert_eq!(store.resolve_ref("v1.0.0").unwrap(), f.first);
    assert_eq!(store.resolve_ref(&f.first[..12]).unwrap(), f.first);
    let error = store.resolve_ref("does-not-exist").unwrap_err();
    assert!(error.message.contains("Cannot resolve"), "{}", error.message);

    let blob = git(&f.layout.repo, &["hash-object", "-w", &join(&f.source, "value.txt")]);
    let error = store.resolve_ref(&blob).unwrap_err();
    assert!(error.message.contains("Cannot resolve"), "{}", error.message);
}

// js: deploy-git-releases.test.js:84
#[test]
fn candidate_releases_are_detached_worktrees_below_releases() {
    let f = fixture();
    let mut store = GitReleaseStore::new(f.layout.clone());
    // 2026-08-27T10:30:03.000Z
    store.now = Rc::new(|| crate::js::date::utc(2026, 8, 27, 10, 30, 3, 0));
    store.ensure_repository(&f.remote_url).unwrap();
    store.fetch().unwrap();
    let candidate = store.create_candidate(&f.feature).unwrap();
    assert_eq!(dirname(&candidate.path), f.layout.releases);
    let name = Path::new(&candidate.path).file_name().unwrap().to_str().unwrap().to_string();
    assert_eq!(name, format!("20260827T103003Z-{}", &f.feature[..12]));
    assert_eq!(candidate.commit, f.feature);
    assert_eq!(git(&candidate.path, &["rev-parse", "HEAD"]), f.feature);
    let symbolic = std::process::Command::new("git")
        .args(["symbolic-ref", "-q", "HEAD"])
        .current_dir(&candidate.path)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .status()
        .unwrap();
    assert_eq!(symbolic.code(), Some(1));
}

// js: deploy-git-releases.test.js:100
#[test]
fn activation_and_rollback_toggle_only_safe_release_links() {
    let f = fixture();
    let store = GitReleaseStore::new(f.layout.clone());
    let releases = make_releases(&f.layout, &["release-a", "release-b"]);
    let (a, b) = (&releases[0], &releases[1]);
    link(a, &f.layout.current);

    store.activate(b).unwrap();
    assert_eq!(real(&f.layout.current), real(b));
    assert_eq!(real(&f.layout.previous), real(a));

    store.swap_for_rollback().unwrap();
    assert_eq!(real(&f.layout.current), real(a));
    assert_eq!(real(&f.layout.previous), real(b));

    store.swap_for_rollback().unwrap();
    assert_eq!(real(&f.layout.current), real(b));
    assert_eq!(real(&f.layout.previous), real(a));
    assert!(std::fs::read_link(&f.layout.current).unwrap().to_string_lossy().contains("release-b"));
}

// js: deploy-git-releases.test.js:123
#[test]
fn selection_rejects_regular_files_dangling_links_and_outside_targets() {
    let f = fixture();
    let store = GitReleaseStore::new(f.layout.clone());
    std::fs::create_dir_all(&f.layout.releases).unwrap();
    let refused = || store.read_selection().unwrap_err().message.clone();

    std::fs::write(&f.layout.current, "not a link").unwrap();
    assert!(refused().contains("symbolic link"));
    std::fs::remove_file(&f.layout.current).unwrap();

    link(&join(&f.layout.releases, "missing"), &f.layout.current);
    assert!(refused().contains("dangling"));
    std::fs::remove_file(&f.layout.current).unwrap();

    let outside = f.home.join("outside");
    std::fs::create_dir(&outside).unwrap();
    link(outside.to_str().unwrap(), &f.layout.current);
    assert!(refused().contains("outside"));
}

// js: deploy-git-releases.test.js:142
#[test]
fn a_failed_second_rename_restores_the_original_selection() {
    let f = fixture();
    let releases = make_releases(&f.layout, &["release-a", "release-b", "release-c"]);
    let (a, b, c) = (&releases[0], &releases[1], &releases[2]);
    link(a, &f.layout.current);
    link(b, &f.layout.previous);

    let mut store = GitReleaseStore::new(f.layout.clone());
    let renames = Rc::new(Cell::new(0));
    store.rename = Rc::new(move |from, to| {
        renames.set(renames.get() + 1);
        if renames.get() == 2 {
            return Err(std::io::Error::other("injected rename failure"));
        }
        std::fs::rename(from, to)
    });

    let error = store.activate(c).unwrap_err();
    assert!(error.message.contains("injected rename failure"), "{}", error.message);
    assert_eq!(real(&f.layout.current), real(a));
    assert_eq!(real(&f.layout.previous), real(b));
}

#[test]
fn a_local_repository_is_taken_by_its_path_and_a_bundle_is_told_how_to_be_used() {
    let f = fixture();
    let remote = f.remote_url.strip_prefix("file://").unwrap();
    assert_eq!(local_source(remote).unwrap(), f.remote_url);
    assert_eq!(local_source(&f.remote_url).unwrap(), f.remote_url);
    for other in ["https://example.test/repo.git", "git@example.test:org/repo.git", "relative/path"] {
        assert_eq!(local_source(other).unwrap(), other);
    }
    let spaced = f.home.join("with 100% space");
    std::fs::create_dir(&spaced).unwrap();
    git(spaced.to_str().unwrap(), &["init", "-q", "--bare"]);
    let url = local_source(spaced.to_str().unwrap()).unwrap();
    assert!(url.ends_with("/with%20100%25%20space"), "{url}");
    git(&f.source, &["push", "-q", &url, "master"]);

    let bundle = f.home.join("teamclaude.bundle");
    let bundle = bundle.to_str().unwrap();
    git(&f.source, &["bundle", "create", bundle, "--all"]);
    for source in [bundle.to_string(), format!("file://{bundle}")] {
        let error = local_source(&source).unwrap_err();
        assert!(error.message.contains(&format!("git clone --mirror {bundle} ")), "{}", error.message);
    }
    assert!(local_source("/no/such/repository").unwrap_err().message.contains("No such local"));
}

/// The sample's fetch fails on it, and on every ref asked for afterwards.
#[test]
fn a_tag_that_moved_in_the_remote_moves_here_too() {
    let f = fixture();
    let store = GitReleaseStore::new(f.layout.clone());
    store.ensure_repository(&f.remote_url).unwrap();
    store.fetch().unwrap();
    git(&f.source, &["tag", "-f", "v1.0.0", "feature"]);
    git(&f.source, &["push", "-f", &f.remote_url, "v1.0.0"]);
    store.fetch().unwrap();
    assert_eq!(store.resolve_ref("v1.0.0").unwrap(), f.feature);
}
