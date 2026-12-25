//! Installing oxinfer (`src/oxinfer-install.js`), the local inference server behind `localAI`.
//!
//! - The release is found through the GitHub API, and the archive's SHA-256 is checked against the `digest` GitHub
//!   computed for the asset. An asset without one is refused. This catches a corrupted or tampered download, not a
//!   compromised release; an operator who vets the binary installs it and names it in `localAI.binary`.
//! - Every URL, each redirect included, must be https on a GitHub host; the asset URL must name oxinfer's releases.
//! - The download is capped, written to a temporary directory, verified, and only then is the one executable
//!   extracted, made 0755 and the directory renamed into place.
//!
//! The installed binary's own SHA-256 is recorded beside it and checked again each time it is launched.

use std::cmp::Ordering;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use serde_json::{Value, json};

use crate::archive_extract::{Limits, extract_tar_gz_entry, extract_zip_entry};
use crate::deploy::layout::current_platform;
use crate::error::{Error, Result};
use crate::transport::fetch::{FetchFn, FetchOptions, FetchResponse, Redirect};
use crate::upstream_fetch::{UpstreamOptions, proxy_fetch};
use crate::{abort::AbortSignal, clock, crypto, js};

/// The GitHub API base of the oxinfer repository.
pub const OXINFER_API_BASE: &str = "https://api.github.com/repos/KarpelesLab/oxinfer";
/// The largest archive downloaded.
pub const MAX_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;
const ALLOWED_HOSTS: [&str; 4] =
    ["api.github.com", "github.com", "objects.githubusercontent.com", "release-assets.githubusercontent.com"];
const FETCH_TIMEOUT_MS: f64 = 30.0 * 60_000.0;
const USER_AGENT: &str = "teamclaude-local-ai";

/// The `name` of an error that stops an install.
pub const INSTALL_ERROR: &str = "InstallError";

fn refused(message: impl Into<String>) -> Error {
    Error::new(message).with_name(INSTALL_ERROR)
}

/// Whether the installer may fetch `url`: https, on a GitHub host.
pub fn is_allowed_download_url(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| {
        u.scheme() == "https"
            && u.username().is_empty()
            && u.password().is_none_or(str::is_empty)
            && u.port().is_none()
            && u.host_str().is_some_and(|host| ALLOWED_HOSTS.contains(&host.to_ascii_lowercase().as_str()))
    })
}

/// The version of a tag, `v0.0.36` or `0.0.36`, without its `v`; `None` when it is not one.
pub fn parse_version(tag: &str) -> Option<String> {
    let version = tag.strip_prefix('v').unwrap_or(tag);
    let parts: Vec<&str> = version.split('.').collect();
    let number = |p: &&str| (1..=6).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit());
    (parts.len() == 3 && parts.iter().all(number)).then(|| version.to_string())
}

/// Compare two versions numerically.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let numbers = |v: &str| v.split('.').map(|n| n.parse().unwrap_or(0)).collect::<Vec<u64>>();
    numbers(a).cmp(&numbers(b))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ArchiveKind {
    TarGz,
    Zip,
}

impl ArchiveKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TarGz => "tar.gz",
            Self::Zip => "zip",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlatformAsset {
    pub name: String,
    pub kind: ArchiveKind,
    pub binary: &'static str,
}

/// `process.arch`.
pub fn current_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    }
}

/// The release asset for a platform, `None` where oxinfer publishes none.
pub fn platform_asset(version: &str, platform: &str, arch: &str) -> Option<PlatformAsset> {
    let (suffix, kind) = match (platform, arch) {
        ("linux", "x64") => ("linux-x86_64-static.tar.gz", ArchiveKind::TarGz),
        ("linux", "arm64") => ("linux-aarch64-static.tar.gz", ArchiveKind::TarGz),
        ("darwin", "x64" | "arm64") => ("macos-universal.tar.gz", ArchiveKind::TarGz),
        ("win32", "x64") => ("windows-x86_64.zip", ArchiveKind::Zip),
        ("win32", "arm64") => ("windows-aarch64.zip", ArchiveKind::Zip),
        _ => return None,
    };
    Some(PlatformAsset { name: format!("oxinfer-v{version}-{suffix}"), kind, binary: binary_name(platform) })
}

/// The executable's file name on a platform.
pub fn binary_name(platform: &str) -> &'static str {
    if platform == "win32" { "oxinfer.exe" } else { "oxinfer" }
}

/// Where and how to fetch; the default is GitHub.
#[derive(Clone)]
pub struct FetchSettings {
    pub api_base: String,
    /// `None` is `proxy_fetch`.
    pub fetch: Option<FetchFn>,
    pub is_allowed_url: Rc<dyn Fn(&str) -> bool>,
    pub platform: String,
    pub arch: String,
    pub max_archive_bytes: u64,
    pub log: Rc<dyn Fn(&str)>,
}

impl Default for FetchSettings {
    fn default() -> Self {
        Self {
            api_base: OXINFER_API_BASE.into(),
            fetch: None,
            is_allowed_url: Rc::new(is_allowed_download_url),
            platform: current_platform().into(),
            arch: current_arch().into(),
            max_archive_bytes: MAX_ARCHIVE_BYTES,
            log: Rc::new(|_| {}),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReleaseAsset {
    pub version: String,
    pub asset_name: String,
    pub kind: ArchiveKind,
    pub binary: &'static str,
    pub url: String,
    /// 0 when the API gave none.
    pub size: u64,
    /// Lowercase hex SHA-256.
    pub digest: String,
}

/// The URL without its query, for messages: a signed asset URL carries a token.
fn safe_url(url: &str) -> String {
    url::Url::parse(url).map_or_else(
        |_| "(not a URL)".into(),
        |u| {
            let host = u.host_str().unwrap_or_default();
            let port = u.port().map_or_else(String::new, |p| format!(":{p}"));
            format!("{}://{host}{port}{}", u.scheme(), u.path()).chars().take(200).collect()
        },
    )
}

/// GET `url`, following up to five redirects by hand so that each hop is checked against the URL policy.
async fn fetch_checked(url: &str, settings: &FetchSettings, headers: &[(&str, &str)]) -> Result<FetchResponse> {
    let mut current = url.to_string();
    for _ in 0..=5 {
        if !(settings.is_allowed_url)(&current) {
            return Err(refused(format!(
                "refusing to fetch {}: only https on a GitHub host is allowed",
                safe_url(&current)
            )));
        }
        let signal = Some(AbortSignal::timeout(FETCH_TIMEOUT_MS));
        let response = match &settings.fetch {
            Some(fetch) => {
                let mut options = FetchOptions { redirect: Redirect::Manual, signal, ..FetchOptions::default() };
                for (name, value) in headers {
                    options.headers.set(name, *value);
                }
                fetch(current.clone(), options).await?
            }
            None => {
                let mut options =
                    UpstreamOptions { redirect: Some(Redirect::Manual), signal, ..UpstreamOptions::default() };
                for (name, value) in headers {
                    options.headers.set(name, *value);
                }
                proxy_fetch(&current, options).await?
            }
        };
        if !(300..400).contains(&response.status) {
            return Ok(response);
        }
        let location = response.header("location").map(str::to_string);
        // The body of a redirect is not read.
        let _ = response.body.bytes().await;
        let location = location
            .filter(|l| !l.is_empty())
            .ok_or_else(|| refused(format!("{} redirected without a location", safe_url(&current))))?;
        current = url::Url::parse(&current)
            .and_then(|base| base.join(&location))
            .map_err(|_| Error::type_error("Invalid URL"))?
            .to_string();
    }
    Err(refused(format!("too many redirects fetching {}", safe_url(url))))
}

/// GET a GitHub API path, parsed; `None` for a 404.
async fn api_get(path: &str, settings: &FetchSettings) -> Result<Option<Value>> {
    let headers =
        [("accept", "application/vnd.github+json"), ("x-github-api-version", "2022-11-28"), ("user-agent", USER_AGENT)];
    let response = fetch_checked(&format!("{}{path}", settings.api_base), settings, &headers).await?;
    if response.status == 404 || !response.ok() {
        let status = response.status;
        let _ = response.body.bytes().await;
        return if status == 404 {
            Ok(None)
        } else {
            Err(refused(format!("the GitHub API answered {status} for {path}")))
        };
    }
    response.json().await.map(Some)
}

/// Whether `url`'s path is a download from oxinfer's own releases. The host is left to the URL policy.
fn is_release_download_path(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| u.path().starts_with("/KarpelesLab/oxinfer/releases/download/"))
}

/// The asset of `release` for this platform, `None` when it has none (binaries appear some minutes after a release).
fn asset_of(release: &Value, platform: &str, arch: &str) -> Result<Option<ReleaseAsset>> {
    if !js::truthy(release) || js::truthy(&release["draft"]) {
        return Ok(None);
    }
    let Some(version) = release["tag_name"].as_str().and_then(parse_version) else { return Ok(None) };
    let Some(want) = platform_asset(&version, platform, arch) else {
        return Err(refused(format!(
            "oxinfer publishes no build for {platform}/{arch}; install it yourself and set localAI.binary"
        )));
    };
    let asset = release["assets"].as_array().and_then(|assets| {
        assets.iter().find(|a| {
            a["name"].as_str() == Some(want.name.as_str())
                && a.get("state").is_none_or(|s| s.is_null() || s.as_str() == Some("uploaded"))
        })
    });
    let Some(asset) = asset else { return Ok(None) };
    let digest = asset["digest"]
        .as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()));
    let Some(digest) = digest else {
        return Err(refused(format!(
            "release v{version}'s {} carries no sha256 digest; refusing to install what cannot be checked",
            want.name
        )));
    };
    let url = asset["browser_download_url"].as_str().filter(|u| is_release_download_path(u));
    let Some(url) = url else {
        return Err(refused(format!("release v{version}'s {} has an unexpected download URL", want.name)));
    };
    let size = asset["size"].as_f64().filter(|s| js::is_safe_integer(*s) && *s > 0.0).map_or(0, |s| s as u64);
    Ok(Some(ReleaseAsset {
        version,
        asset_name: want.name,
        kind: want.kind,
        binary: want.binary,
        url: url.to_string(),
        size,
        digest: digest.to_ascii_lowercase(),
    }))
}

/// The release to install: the newest published one that has this platform's asset for `latest`, or the named one.
pub async fn resolve_release(version: &str, settings: &FetchSettings) -> Result<ReleaseAsset> {
    let FetchSettings { platform, arch, .. } = settings;
    if version == "latest" {
        let list = api_get("/releases?per_page=20", settings).await?.unwrap_or(Value::Null);
        let Some(releases) = list.as_array() else {
            return Err(refused("the GitHub API did not answer with a release list"));
        };
        let mut candidates: Vec<(String, &Value)> = releases
            .iter()
            .filter(|r| !js::truthy(&r["draft"]) && !js::truthy(&r["prerelease"]))
            .filter_map(|r| Some((r["tag_name"].as_str().and_then(parse_version)?, r)))
            .collect();
        candidates.sort_by(|a, b| compare_versions(&b.0, &a.0));
        for (_, release) in candidates {
            if let Some(asset) = asset_of(release, platform, arch)? {
                return Ok(asset);
            }
        }
        return Err(refused(format!("no oxinfer release has a build for {platform}/{arch} yet")));
    }
    let wanted = parse_version(version)
        .ok_or_else(|| refused(format!("\"{version}\" is not a version (use \"latest\" or e.g. \"0.0.36\")")))?;
    let release = api_get(&format!("/releases/tags/v{wanted}"), settings)
        .await?
        .filter(js::truthy)
        .ok_or_else(|| refused(format!("oxinfer has no release v{wanted}")))?;
    asset_of(&release, platform, arch)?.ok_or_else(|| {
        refused(format!(
            "oxinfer v{wanted} has no build for {platform}/{arch} (yet: builds are attached some minutes after a \
             release)"
        ))
    })
}

/// Download `asset` to `dest` (created new), checking size and SHA-256. A failed download leaves nothing.
pub async fn download_verified(asset: &ReleaseAsset, dest: &Path, settings: &FetchSettings) -> Result<()> {
    let cap = if asset.size > 0 { asset.size.min(settings.max_archive_bytes) } else { settings.max_archive_bytes };
    let headers = [("accept", "application/octet-stream"), ("user-agent", USER_AGENT)];
    let mut response = fetch_checked(&asset.url, settings, &headers).await?;
    if !response.ok() {
        let status = response.status;
        let _ = response.body.bytes().await;
        return Err(refused(format!("downloading {} failed: {status}", asset.asset_name)));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dest)
        .map_err(|err| Error::fs("open", dest, &err))?;
    let written = async {
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        let mut bytes = 0_u64;
        while let Some(chunk) = response.body.next().await {
            let chunk = chunk?;
            bytes += chunk.len() as u64;
            if bytes > cap {
                return Err(refused(format!("{} is larger than {cap} bytes; refusing it", asset.asset_name)));
            }
            hash.update(&chunk);
            file.write_all(&chunk).map_err(|err| Error::fs("write", dest, &err))?;
        }
        if asset.size > 0 && bytes != asset.size {
            return Err(refused(format!("{}: got {bytes} bytes, the release says {}", asset.asset_name, asset.size)));
        }
        let got = crypto::hex(hash.finish().as_ref());
        if got != asset.digest {
            return Err(refused(format!(
                "{}: SHA-256 {got} does not match the release's {}; not installed",
                asset.asset_name, asset.digest
            )));
        }
        Ok(())
    }
    .await;
    if written.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    written
}

/// The SHA-256 of a file, hex, read on a blocking thread.
pub async fn sha256_file(path: &Path) -> Result<String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let failed = |err: std::io::Error| Error::fs("open", &path, &err);
        let mut file = std::fs::File::open(&path).map_err(failed)?;
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let n = file.read(&mut buffer).map_err(failed)?;
            if n == 0 {
                return Ok(crypto::hex(hash.finish().as_ref()));
            }
            hash.update(buffer.get(..n).unwrap_or_default());
        }
    })
    .await
    .map_err(|err| Error::new(err.to_string()))?
}

/// An install on disk.
#[derive(Clone, Debug, PartialEq)]
pub struct Installed {
    pub version: String,
    pub digest: String,
    pub asset: String,
    /// The executable's path.
    pub binary: PathBuf,
    pub binary_sha256: String,
    pub installed_at: String,
    pub dir: PathBuf,
}

/// The install recorded in `dir`, `None` when there is none to use.
fn read_install(dir: &Path) -> Option<Installed> {
    let record = js::parse_bytes(&std::fs::read(dir.join("install.json")).ok()?).ok()?;
    let version = record["version"].as_str().and_then(parse_version)?;
    let binary =
        record["binaryName"].as_str().filter(|n| matches!(*n, "oxinfer" | "oxinfer.exe")).map(|n| dir.join(n))?;
    if !binary.exists() {
        return None;
    }
    let binary_sha256 = record["binarySha256"]
        .as_str()
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))?;
    let text = |key: &str| Some(&record[key]).filter(|v| js::truthy(v)).map_or_else(String::new, js::string_of);
    Some(Installed {
        version,
        digest: text("digest"),
        asset: text("asset"),
        binary,
        binary_sha256: binary_sha256.to_string(),
        installed_at: text("installedAt"),
        dir: dir.to_path_buf(),
    })
}

/// The installs under `root`, newest first.
pub fn list_installed(root: &Path) -> Vec<Installed> {
    let Ok(entries) = std::fs::read_dir(root) else { return Vec::new() };
    let mut installs: Vec<Installed> = entries
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().into_string().ok()?;
            if name.starts_with('v') || parse_version(&name).is_none() {
                return None;
            }
            read_install(&root.join(&name)).filter(|install| install.version == name)
        })
        .collect();
    installs.sort_by(|a, b| compare_versions(&b.version, &a.version));
    installs
}

/// Whether the installed binary is still the one that was installed.
pub async fn verify_installed(install: &Installed) -> bool {
    sha256_file(&install.binary).await.is_ok_and(|hash| hash == install.binary_sha256)
}

#[derive(Clone, Debug, PartialEq)]
pub struct InstallOutcome {
    pub installed: Installed,
    pub fresh: bool,
}

struct TempDirectory(PathBuf);

impl Drop for TempDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn make_private_dir(path: &Path, recursive: bool) -> Result<()> {
    std::fs::DirBuilder::new()
        .recursive(recursive)
        .mode(0o700)
        .create(path)
        .map_err(|err| Error::fs("mkdir", path, &err))
}

/// Install `version` (`latest` or e.g. `0.0.36`) as `<root>/<version>/oxinfer`. An install already there with the
/// same release digest, whose binary still hashes as recorded, is kept.
pub async fn install_oxinfer(version: &str, root: &Path, settings: &FetchSettings) -> Result<InstallOutcome> {
    let asset = resolve_release(version, settings).await?;
    let final_dir = root.join(&asset.version);
    if let Some(existing) = read_install(&final_dir)
        && existing.digest == asset.digest
        && verify_installed(&existing).await
    {
        return Ok(InstallOutcome { installed: existing, fresh: false });
    }

    make_private_dir(root, true)?;
    let temporary = root.join(format!(".tmp-{}-{}", asset.version, crypto::hex(&crypto::random_bytes(6))));
    make_private_dir(&temporary, false)?;
    let guard = TempDirectory(temporary.clone());
    let archive = temporary.join(match asset.kind {
        ArchiveKind::Zip => "archive.zip",
        ArchiveKind::TarGz => "archive.tar.gz",
    });
    (settings.log)(&format!("[TeamClaude] Local AI: downloading {}", asset.asset_name));
    download_verified(&asset, &archive, settings).await?;
    let binary = temporary.join(asset.binary);
    match asset.kind {
        ArchiveKind::Zip => extract_zip_entry(&archive, asset.binary, &binary, Limits::default()).await?,
        ArchiveKind::TarGz => extract_tar_gz_entry(&archive, asset.binary, &binary, Limits::default()).await?,
    };
    std::fs::remove_file(&archive).map_err(|err| Error::fs("unlink", &archive, &err))?;
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
        .map_err(|err| Error::fs("chmod", &binary, &err))?;
    let binary_sha256 = sha256_file(&binary).await?;
    let installed_at = js::date::iso_string(clock::now_ms());
    let record = json!({
        "version": asset.version,
        "digest": asset.digest,
        "asset": asset.asset_name,
        "binaryName": asset.binary,
        "binarySha256": binary_sha256,
        "installedAt": installed_at,
    });
    let record_path = temporary.join("install.json");
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&record_path)
        .and_then(|mut file| file.write_all(format!("{}\n", js::stringify_indent(&record, 2)).as_bytes()))
        .map_err(|err| Error::fs("open", &record_path, &err))?;
    match std::fs::remove_dir_all(&final_dir) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(Error::fs("rm", &final_dir, &err)),
        _ => {}
    }
    std::fs::rename(&temporary, &final_dir).map_err(|err| Error::fs("rename", &temporary, &err))?;
    drop(guard);
    (settings.log)(&format!("[TeamClaude] Local AI: installed oxinfer {} (sha256 {})", asset.version, asset.digest));
    Ok(InstallOutcome {
        installed: Installed {
            binary: final_dir.join(asset.binary),
            version: asset.version,
            digest: asset.digest,
            asset: asset.asset_name,
            binary_sha256,
            installed_at,
            dir: final_dir,
        },
        fresh: true,
    })
}

/// Remove every install under `root` but `keep`. Only directories named as a version are touched.
pub fn prune_installs(root: &Path, keep: &str) {
    for install in list_installed(root) {
        if install.version != keep {
            let _ = std::fs::remove_dir_all(&install.dir);
        }
    }
}

#[cfg(test)]
mod tests;
