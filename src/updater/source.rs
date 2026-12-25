//! Where a newer version comes from (docs/release.md, "Decisions").
//!
//! The sparse index of crates.io says which versions there are and what the package of each hashes to. The package
//! holds `release/binaries.json`, which says what the prebuilt archives on the GitHub release hash to. So one answer
//! is taken on trust, that of the index over TLS, and what every other host sends is checked against it.

use std::path::Path;

use serde_json::Value;
use tokio::io::AsyncWriteExt;

use crate::abort::AbortSignal;
use crate::archive_extract::{Limits, extract_tar_gz_entry};
use crate::error::{Error, Result};
use crate::safe_text::safe_line;
use crate::transport::fetch::{FetchResponse, Redirect};
use crate::upstream_fetch::{UpstreamOptions, proxy_fetch};
use crate::{crypto, js};

/// The package on crates.io. npm's `@karpeleslab/teamclaude` is the Node program, another one. Not `CARGO_PKG_NAME`: the last version
/// under the old name (`LEGACY_CRATE_NAME`) is this same program, and leads here.
pub const CRATE_NAME: &str = "teamrouter-rs";
/// The package up to 0.2.0. It gets no more versions.
pub const LEGACY_CRATE_NAME: &str = "teamclaude-rs";
/// People are sent here when the updater cannot do it.
pub const RELEASES_PAGE: &str = "https://github.com/tapyard/teamrouter-rs/releases";

const INDEX: &str = "https://index.crates.io";
/// `dl` of the index's config.json; cargo appends `/{crate}/{version}/download`.
const PACKAGES: &str = "https://static.crates.io/crates";
const RELEASES: &str = "https://github.com/tapyard/teamrouter-rs/releases/download";
/// What crates.io asks of its clients.
const USER_AGENT: &str = concat!("teamrouter-rs/", env!("CARGO_PKG_VERSION"));

const MAX_REDIRECTS: usize = 5;
/// A line per version, some 5 KB each with these dependencies.
const MAX_INDEX_BYTES: u64 = 16 * 1024 * 1024;
/// crates.io takes no package over 10 MB.
const MAX_PACKAGE_BYTES: u64 = 16 * 1024 * 1024;
const PACKAGE_LIMITS: Limits = Limits { max_entry_bytes: 64 * 1024, max_total_bytes: 128 * 1024 * 1024 };
const MAX_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;
const PACKAGE_TIMEOUT_MS: f64 = 60_000.0;
const ARCHIVE_TIMEOUT_MS: f64 = 15.0 * 60_000.0;

/// The three places, fixed in a release build.
#[derive(Clone, Debug)]
pub struct Sources {
    index: String,
    packages: String,
    releases: String,
    /// Plain http to 127.0.0.1 is allowed: the servers of a test.
    loopback: bool,
}

impl Sources {
    pub fn published() -> Self {
        // `cargo test` runs the real program against servers of its own. Only a debug build has this branch, so nothing an
        // installed program reads can point its updater elsewhere; scripts/build-release.sh checks that the name is not in the
        // file. Even a debug build takes nothing but a port of this machine, and takes it from the environment alone.
        #[cfg(debug_assertions)]
        if let Some(sources) =
            crate::env::var("TC_TEST_UPDATE_PORT").and_then(|port| port.parse().ok()).map(Self::on_port)
        {
            return sources;
        }
        Self { index: INDEX.into(), packages: PACKAGES.into(), releases: RELEASES.into(), loopback: false }
    }

    /// A test's server in the place of all three.
    #[cfg(any(test, debug_assertions))]
    pub fn on_port(port: u16) -> Self {
        let at = |path| format!("http://127.0.0.1:{port}/{path}");
        Self { index: at("index"), packages: at("crates"), releases: at("releases"), loopback: true }
    }

    /// Only the scheme is restricted, not the host: what comes back is checked by its hash, and GitHub has moved its downloads
    /// to another host before.
    fn allows(&self, url: &str) -> bool {
        url::Url::parse(url).is_ok_and(|url| match url.scheme() {
            "https" => url.username().is_empty() && url.password().is_none(),
            "http" => self.loopback && url.host_str() == Some("127.0.0.1"),
            _ => false,
        })
    }

    /// GET `url`; redirects are followed by hand, so that each hop is checked. The time limit covers the body too.
    async fn get(&self, url: &str, timeout_ms: f64) -> Result<FetchResponse> {
        let mut current = url.to_string();
        let signal = AbortSignal::timeout(timeout_ms);
        for _ in 0..=MAX_REDIRECTS {
            if !self.allows(&current) {
                return Err(Error::new(format!(
                    "refusing to fetch {}: only https is allowed",
                    without_query(&current)
                )));
            }
            let mut options = UpstreamOptions {
                redirect: Some(Redirect::Manual),
                signal: Some(signal.clone()),
                ..UpstreamOptions::default()
            };
            options.headers.set("accept", "*/*");
            options.headers.set("user-agent", USER_AGENT);
            let response = proxy_fetch(&current, options).await?;
            if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
                return Ok(response);
            }
            current = response
                .header("location")
                .and_then(|location| url::Url::parse(&current).ok()?.join(location).ok())
                .ok_or_else(|| Error::new(format!("{} redirected nowhere", without_query(&current))))?
                .to_string();
        }
        Err(Error::new(format!("too many redirects from {}", without_query(url))))
    }

    /// The releases on crates.io that may be installed. None before the first publication.
    pub async fn releases(&self, timeout_ms: f64) -> Result<Vec<Release>> {
        // `te/am/teamrouter-rs`.
        let directory = format!("{}/{}", CRATE_NAME.get(..2).unwrap_or(""), CRATE_NAME.get(2..4).unwrap_or(""));
        let mut response = self.get(&format!("{}/{directory}/{CRATE_NAME}", self.index), timeout_ms).await?;
        // What cargo takes for "no such crate".
        if matches!(response.status, 404 | 410 | 451) {
            return Ok(Vec::new());
        }
        if !response.ok() {
            return Err(Error::new(format!("crates.io answered {}", response.status)));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.body.next().await {
            body.extend_from_slice(&chunk?);
            if body.len() as u64 > MAX_INDEX_BYTES {
                return Err(Error::new("the answer of crates.io is too large"));
            }
        }
        parse_index(&String::from_utf8_lossy(&body))
    }

    /// Download the package of `release` into `dir`, check it, and read which binaries belong to it.
    pub async fn binaries(&self, release: &Release, dir: &Path) -> Result<Binaries> {
        let package = dir.join("package.crate");
        let list = dir.join("binaries.json");
        let version = &release.version;
        self.download(
            &format!("{}/{CRATE_NAME}/{version}/download", self.packages),
            &Expected { what: format!("the package {CRATE_NAME} {version}"), sha256: &release.sha256, size: None },
            &package,
        )
        .await?;
        extract_tar_gz_entry(&package, "release/binaries.json", &list, PACKAGE_LIMITS).await?;
        let list = std::fs::read(&list).map_err(|err| Error::fs("open", &list, &err))?;
        Binaries::parse(&list, version)
    }

    /// Download the prebuilt archive of `version` to `dest`.
    pub async fn archive(&self, version: &str, binary: &Binary, dest: &Path) -> Result<()> {
        let expected = Expected { what: binary.archive.clone(), sha256: &binary.sha256, size: Some(binary.size) };
        self.download(&format!("{}/v{version}/{}", self.releases, binary.archive), &expected, dest).await
    }

    /// Write `url` to `dest`, created new, and keep it only when it is what was expected.
    async fn download(&self, url: &str, expected: &Expected<'_>, dest: &Path) -> Result<()> {
        let written = self.write_checked(url, expected, dest).await;
        if written.is_err() {
            let _ = std::fs::remove_file(dest);
        }
        written
    }

    async fn write_checked(&self, url: &str, expected: &Expected<'_>, dest: &Path) -> Result<()> {
        let Expected { what, sha256, size } = expected;
        let (limit, timeout_ms) =
            size.map_or((MAX_PACKAGE_BYTES, PACKAGE_TIMEOUT_MS), |size| (size, ARCHIVE_TIMEOUT_MS));
        let mut response = self.get(url, timeout_ms).await?;
        if !response.ok() {
            return Err(Error::new(format!("downloading {what} failed: {}", response.status)));
        }
        let failed = |err: std::io::Error| Error::fs("write", dest, &err);
        // Not std's file: the server goes on serving while a slow disk takes the bytes.
        let mut file = tokio::fs::OpenOptions::new().write(true).create_new(true).open(dest).await.map_err(failed)?;
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        let mut bytes = 0_u64;
        while let Some(chunk) = response.body.next().await {
            let chunk = chunk?;
            bytes += chunk.len() as u64;
            if bytes > limit {
                return Err(Error::new(format!("{what} is larger than {limit} bytes; not installed")));
            }
            hash.update(&chunk);
            file.write_all(&chunk).await.map_err(failed)?;
        }
        file.flush().await.map_err(failed)?;
        if let Some(size) = size.filter(|size| *size != bytes) {
            return Err(Error::new(format!("{what}: got {bytes} bytes of {size}; not installed")));
        }
        let got = crypto::hex(hash.finish().as_ref());
        if got != *sha256 {
            return Err(Error::new(format!("{what}: SHA-256 {got} is not the published {sha256}; not installed")));
        }
        Ok(())
    }
}

/// What a download has to be.
struct Expected<'a> {
    what: String,
    sha256: &'a str,
    size: Option<u64>,
}

/// For messages: the address GitHub redirects to is signed.
fn without_query(url: &str) -> String {
    safe_line(url.split(['?', '#']).next().unwrap_or_default(), 200)
}

/// `x.y.z` as numbers, and nothing else: no pre-release, no leading zero, no `v`.
pub fn release_numbers(version: &str) -> Option<[u64; 3]> {
    let mut parts = version.split('.').map(|part| part.parse::<u64>().ok().filter(|n| n.to_string() == part));
    let numbers = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(numbers)
}

/// One version of the package that may be installed.
#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    /// Of the `.crate`, hex.
    pub sha256: String,
}

/// The newest of `releases`.
pub fn latest(releases: Vec<Release>) -> Option<Release> {
    releases.into_iter().max_by_key(|release| release_numbers(&release.version))
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The file of one crate in the index: a JSON object per line and version. As cargo does, a line that cannot be read or is of a
/// newer format is passed over; a file without a single line of ours is not an index file.
pub fn parse_index(text: &str) -> Result<Vec<Release>> {
    let rows = || {
        text.lines()
            .filter_map(|line| js::parse(line).ok())
            .filter(|row| row["name"].as_str() == Some(CRATE_NAME) && row["vers"].is_string())
    };
    if rows().next().is_none() {
        return Err(Error::new("crates.io answered with something that is not its index"));
    }
    Ok(rows()
        .filter(|row| row["yanked"] == Value::Bool(false) && row["v"].as_f64().unwrap_or(1.0) <= 2.0)
        .filter_map(|row| {
            let version = row["vers"].as_str().filter(|version| release_numbers(version).is_some())?;
            let sha256 = row["cksum"].as_str().filter(|sum| is_sha256(sum))?;
            Some(Release { version: version.into(), sha256: sha256.into() })
        })
        .collect())
}

/// A prebuilt archive, as `release/binaries.json` describes it (scripts/release-binaries.sh writes it).
#[derive(Clone, Debug, PartialEq)]
pub struct Binary {
    /// Its name on the GitHub release.
    pub archive: String,
    pub sha256: String,
    pub size: u64,
    /// Of the program inside.
    pub program_sha256: String,
}

/// `release/binaries.json`: what the workflow built for a version, by target.
#[derive(Clone, Debug, PartialEq)]
pub struct Binaries(Value);

impl Binaries {
    fn parse(text: &[u8], version: &str) -> Result<Self> {
        let list = js::parse_bytes(text)?;
        if list["version"].as_str() != Some(version) || !list["binaries"].is_object() {
            return Err(Error::new(format!("the package {CRATE_NAME} {version} does not list its binaries")));
        }
        Ok(Self(list["binaries"].clone()))
    }

    /// `None` when none was published for `target`.
    pub fn of(&self, target: &str) -> Result<Option<Binary>> {
        let Some(entry) = self.0.get(target) else { return Ok(None) };
        let sum = |key: &str| entry[key].as_str().filter(|sum| is_sha256(sum)).map(str::to_string);
        let archive = entry["archive"].as_str().filter(|name| {
            !name.starts_with('.') && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        });
        let read = || {
            Some(Binary {
                archive: archive?.to_string(),
                sha256: sum("sha256")?,
                size: entry["size"]
                    .as_f64()
                    .filter(|size| js::is_safe_integer(*size) && (1.0..=MAX_ARCHIVE_BYTES as f64).contains(size))?
                    as u64,
                program_sha256: sum("programSha256")?,
            })
        };
        read().map(Some).ok_or_else(|| Error::new(format!("the package describes its binary for {target} badly")))
    }
}

/// The target whose prebuilt binary runs here, `None` where none is published.
pub fn prebuilt_target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("x86_64-unknown-linux-musl"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-musl"),
        _ => None,
    }
}
