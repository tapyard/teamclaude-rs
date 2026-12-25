use std::os::unix::fs::PermissionsExt;
use std::rc::Rc;

use serde_json::{Value, json};

use super::*;
use crate::archive_extract::fixtures::{Tar, make_tar_gz};
use crate::support::{FakeUpstream, Reply, TempDir};
use crate::transport::fetch::fetch;

const BIN: &[u8] = b"#!/bin/sh\necho fake oxinfer\n";

fn sha256(bytes: &[u8]) -> String {
    crypto::sha256_hex(bytes)
}

#[derive(Clone)]
struct Asset {
    bytes: Vec<u8>,
    digest: Option<String>,
}

fn release(tag: &str, draft: bool) -> Value {
    json!({ "tag_name": tag, "draft": draft, "prerelease": false })
}

struct GitHub {
    server: FakeUpstream,
    settings: FetchSettings,
}

impl GitHub {
    fn hits(&self) -> Vec<String> {
        self.server.requests().into_iter().map(|r| r.path).collect()
    }

    fn downloads(&self) -> usize {
        self.hits().iter().filter(|u| u.starts_with("/assets/")).count()
    }
}

/// A fake GitHub: the API and the asset download on one loopback server, and a URL policy widened to it.
/// `assets` maps a version to the archive served for it and the digest the API states.
async fn fake_github(releases: Vec<Value>, assets: Vec<(&'static str, Asset)>) -> GitHub {
    let base: Rc<std::cell::RefCell<String>> = Rc::default();
    let at = base.clone();
    let server = FakeUpstream::start(move |request| {
        let base = at.borrow().clone();
        let asset = |version: &str| assets.iter().find(|(v, _)| *v == version).map(|(_, a)| a);
        let with_assets = |release: &Value| {
            let tag = release["tag_name"].as_str().unwrap();
            let version = tag.trim_start_matches('v');
            let name = platform_asset(version, "linux", "x64").unwrap().name;
            let mut release = release.clone();
            release["assets"] = asset(version).map_or_else(
                || json!([]),
                |a| {
                    let mut entry = json!({
                        "name": name,
                        "state": "uploaded",
                        "size": a.bytes.len(),
                        "browser_download_url": format!("{base}/KarpelesLab/oxinfer/releases/download/{tag}/{name}"),
                    });
                    if let Some(digest) = &a.digest {
                        entry["digest"] = json!(digest);
                    }
                    json!([entry])
                },
            );
            release
        };
        let path = request.path.as_str();
        if path == "/repos/KarpelesLab/oxinfer/releases?per_page=20" {
            return Reply::json(200, &json!(releases.iter().map(with_assets).collect::<Vec<_>>()));
        }
        if let Some(tag) = path.strip_prefix("/repos/KarpelesLab/oxinfer/releases/tags/") {
            return releases.iter().find(|r| r["tag_name"] == tag).map_or_else(
                || Reply::json(404, &json!({ "message": "Not Found" })),
                |r| Reply::json(200, &with_assets(r)),
            );
        }
        // The download URL redirects, as GitHub's does, to where the bytes are.
        if let Some(rest) = path.strip_prefix("/KarpelesLab/oxinfer/releases/download/v") {
            let version = rest.split('/').next().unwrap();
            return Reply::full(302, &[("location", &format!("/assets/{version}"))], "");
        }
        if let Some(found) = path.strip_prefix("/assets/").and_then(asset) {
            return Reply::full(200, &[("content-type", "application/octet-stream")], found.bytes.clone());
        }
        Reply::full(404, &[], "")
    })
    .await;
    *base.borrow_mut() = server.url();
    let allowed = format!("{}/", server.url());
    let settings = FetchSettings {
        api_base: format!("{}/repos/KarpelesLab/oxinfer", server.url()),
        fetch: Some(Rc::new(|url, options| Box::pin(async move { fetch(&url, options).await }))),
        is_allowed_url: Rc::new(move |url| url.starts_with(&allowed)),
        platform: "linux".into(),
        arch: "x64".into(),
        ..FetchSettings::default()
    };
    GitHub { server, settings }
}

fn archive() -> Vec<u8> {
    let dir = "oxinfer-v1.2.3-linux-x86_64-static";
    make_tar_gz(&[
        Tar::of(&format!("{dir}/"), b'5', ""),
        Tar::file(&format!("{dir}/oxinfer"), BIN),
        Tar::file(&format!("{dir}/README.md"), b"# oxinfer"),
    ])
}

fn honest() -> Asset {
    let bytes = archive();
    let digest = Some(format!("sha256:{}", sha256(&bytes)));
    Asset { bytes, digest }
}

fn names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> =
        std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

// js: local-ai-install.test.js:94
#[tokio::test(flavor = "local")]
async fn an_archive_whose_sha256_matches_the_release_digest_is_installed_executable_only() {
    let bytes = archive();
    let gh = fake_github(vec![release("v1.2.3", false)], vec![("1.2.3", honest())]).await;
    let root = TempDir::new();
    let outcome = install_oxinfer("1.2.3", root.path(), &gh.settings).await.unwrap();
    let installed = &outcome.installed;
    assert_eq!(installed.version, "1.2.3");
    assert_eq!(installed.digest, sha256(&bytes));
    assert!(outcome.fresh);
    assert_eq!(installed.binary, root.join("1.2.3/oxinfer"));
    assert_eq!(std::fs::read(&installed.binary).unwrap(), BIN);
    assert_eq!(std::fs::metadata(&installed.binary).unwrap().permissions().mode() & 0o777, 0o755);
    // Only the executable and the record of what was installed; no README, no archive.
    assert_eq!(names(&root.join("1.2.3")), ["install.json", "oxinfer"]);
    assert_eq!(names(root.path()), ["1.2.3"], "no temporary directory is left behind");
    let record = js::parse(&root.read("1.2.3/install.json")).unwrap();
    assert_eq!(record["digest"], sha256(&bytes));
    assert_eq!(record["binarySha256"], sha256(BIN));

    // Installing again finds it in place: nothing is downloaded.
    let downloads = gh.downloads();
    assert!(!install_oxinfer("1.2.3", root.path(), &gh.settings).await.unwrap().fresh);
    assert_eq!(gh.downloads(), downloads);
    assert_eq!(list_installed(root.path()), std::slice::from_ref(&outcome.installed));
}

// js: local-ai-install.test.js:120
#[tokio::test(flavor = "local")]
async fn a_digest_mismatch_is_refused_and_nothing_is_installed() {
    let asset = Asset { digest: Some(format!("sha256:{}", "0".repeat(64))), ..honest() };
    let gh = fake_github(vec![release("v1.2.3", false)], vec![("1.2.3", asset)]).await;
    let root = TempDir::new();
    let error = install_oxinfer("1.2.3", root.path(), &gh.settings).await.unwrap_err();
    assert!(error.message.contains("does not match"), "{}", error.message);
    assert!(names(root.path()).is_empty(), "neither the version nor a temporary directory remains");
}

// js: local-ai-install.test.js:129
#[tokio::test(flavor = "local")]
async fn an_asset_without_a_digest_is_refused_before_anything_is_downloaded() {
    let asset = Asset { digest: None, ..honest() };
    let gh = fake_github(vec![release("v1.2.3", false)], vec![("1.2.3", asset)]).await;
    let root = TempDir::new();
    let error = install_oxinfer("1.2.3", root.path(), &gh.settings).await.unwrap_err();
    assert!(error.message.contains("no sha256 digest"), "{}", error.message);
    assert!(!gh.hits().iter().any(|u| u.contains("/download/") || u.starts_with("/assets/")));
}

// js: local-ai-install.test.js:138
#[tokio::test(flavor = "local")]
async fn latest_is_the_newest_published_release_that_has_this_platforms_build() {
    let releases = vec![
        release("v1.4.0", true),
        release("v1.3.0", false), // created minutes ago: no binaries attached yet
        release("v1.2.3", false),
        release("v1.2.0", false),
    ];
    let gh = fake_github(releases, vec![("1.2.3", honest()), ("1.2.0", honest())]).await;
    assert_eq!(resolve_release("latest", &gh.settings).await.unwrap().version, "1.2.3");
}

// js: local-ai-install.test.js:154
#[tokio::test(flavor = "local")]
async fn a_redirect_off_the_allowed_hosts_is_refused() {
    let gh = fake_github(vec![release("v1.2.3", false)], vec![("1.2.3", honest())]).await;
    let root = TempDir::new();
    // The policy admits the API and the release path, and not where it redirects.
    let allowed = gh.settings.is_allowed_url.clone();
    let settings = FetchSettings {
        is_allowed_url: Rc::new(move |url| allowed(url) && !url.contains("/assets/")),
        ..gh.settings.clone()
    };
    let error = install_oxinfer("1.2.3", root.path(), &settings).await.unwrap_err();
    assert!(error.message.contains("refusing to fetch"), "{}", error.message);
    assert!(names(root.path()).is_empty());
}

// js: local-ai-install.test.js:165
#[test]
fn the_default_url_policy_is_https_on_github_hosts_only() {
    let allowed = is_allowed_download_url;
    assert!(allowed("https://api.github.com/repos/KarpelesLab/oxinfer/releases"));
    assert!(allowed("https://github.com/KarpelesLab/oxinfer/releases/download/v0.0.36/x.tar.gz"));
    assert!(allowed("https://release-assets.githubusercontent.com/github-production-release-asset/1"));
    assert!(allowed("https://objects.githubusercontent.com/x"));
    assert!(!allowed("http://github.com/KarpelesLab/oxinfer"), "plain http");
    assert!(!allowed("https://evil.example/KarpelesLab/oxinfer"));
    assert!(!allowed("https://github.com.evil.example/x"));
    assert!(!allowed("https://user:pw@github.com/x"));
    assert!(!allowed("https://github.com:8443/x"));
    assert!(!allowed("not a url"));
}

// js: local-ai-install.test.js:178
#[test]
fn platform_assets_are_the_names_oxinfer_publishes() {
    let asset = |platform, arch| platform_asset("0.0.36", platform, arch);
    let linux = PlatformAsset {
        name: "oxinfer-v0.0.36-linux-x86_64-static.tar.gz".into(),
        kind: ArchiveKind::TarGz,
        binary: "oxinfer",
    };
    assert_eq!(asset("linux", "x64"), Some(linux));
    assert_eq!(asset("linux", "arm64").unwrap().name, "oxinfer-v0.0.36-linux-aarch64-static.tar.gz");
    assert_eq!(asset("darwin", "arm64").unwrap().name, "oxinfer-v0.0.36-macos-universal.tar.gz");
    let windows = PlatformAsset {
        name: "oxinfer-v0.0.36-windows-x86_64.zip".into(),
        kind: ArchiveKind::Zip,
        binary: "oxinfer.exe",
    };
    assert_eq!(asset("win32", "x64"), Some(windows));
    assert_eq!(asset("win32", "arm64").unwrap().name, "oxinfer-v0.0.36-windows-aarch64.zip");
    assert_eq!(asset("freebsd", "x64"), None);
}
