//! Putting a new version in the place of a program that somebody put where it is.
//!
//! Everything is prepared in a directory beside the program, so that the last step is a rename on one filesystem: at every
//! moment the path holds a whole program, the old one or the new one, and a failure before that step changes nothing.

use std::fs::{File, Metadata, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use rustix::fs::{Access, FlockOperation};

use super::source::{Binaries, CRATE_NAME, Sources, prebuilt_target, release_numbers};
use crate::archive_extract::{Limits, extract_tar_gz_entry};
use crate::error::{Error, Result, errno_code};
use crate::{clock, crypto, oxinfer_install};

/// The program inside an archive.
const PROGRAM: &str = "teamrouter";
const PROGRAM_LIMITS: Limits = Limits { max_entry_bytes: 256 * 1024 * 1024, max_total_bytes: 512 * 1024 * 1024 };
const WORK_PREFIX: &str = ".teamrouter-update-";
/// The same up to 0.1.0, which may have been killed over it.
const LEGACY_WORK_PREFIX: &str = ".teamclaude-update-";
/// Of the index, when somebody waits for the answer.
pub const INDEX_TIMEOUT_MS: f64 = 15_000.0;
const VERSION_TIMEOUT_MS: f64 = 15_000.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome {
    Installed,
    /// Another process has done it since this one started.
    AlreadyThere,
}

/// Whether this user may replace `program` without a word from anybody: the file is his own, and so is the right to
/// change its directory.
pub fn is_own(program: &Path) -> bool {
    let own = std::fs::metadata(program).is_ok_and(|file| file.uid() == rustix::process::geteuid().as_raw());
    own && program.parent().is_some_and(|dir| rustix::fs::access(dir, Access::WRITE_OK | Access::EXEC_OK).is_ok())
}

/// The directory where an update is prepared, and the lock that keeps a second update out.
pub struct Workplace {
    pub dir: PathBuf,
    _lock: File,
}

impl Workplace {
    pub fn beside(program: &Path) -> Result<Self> {
        let parent = program.parent().ok_or_else(|| Error::new("the program has no directory"))?;
        let refused = |err: &io::Error| {
            let code = errno_code(err);
            match code {
                "EACCES" | "EPERM" => Error::new(format!(
                    "{} is not writable for this user; run: sudo teamrouter update",
                    parent.display()
                )),
                "EROFS" => Error::new(format!("{} is on a read-only filesystem", parent.display())),
                _ => Error::fs("mkdir", parent, err),
            }
        };
        // The directory itself is locked: a lock file would stay behind, and the program's own file is replaced.
        let lock = File::open(parent).map_err(|err| refused(&err))?;
        match rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => sweep(parent),
            Err(rustix::io::Errno::WOULDBLOCK) => return Err(Error::new("another update is running")),
            // A filesystem without locks. The rename is atomic without one; only leftovers are not told apart from live work.
            Err(_) => {}
        }
        let dir = parent.join(format!("{WORK_PREFIX}{}", crypto::hex(&crypto::random_bytes(6))));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).map_err(|err| refused(&err))?;
        Ok(Self { dir, _lock: lock })
    }
}

impl Drop for Workplace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// What an update that was killed left behind. Called under the lock.
fn sweep(parent: &Path) {
    for entry in std::fs::read_dir(parent).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let ours = name.starts_with(WORK_PREFIX) || name.starts_with(LEGACY_WORK_PREFIX);
        if ours && entry.file_type().is_ok_and(|t| t.is_dir()) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The first line `<program> version` prints.
pub async fn version_of(program: &Path) -> Result<String> {
    let mut command = tokio::process::Command::new(program);
    command.arg("version").env_clear().stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    let mut attempt = 0;
    let output = loop {
        match clock::with_timeout(VERSION_TIMEOUT_MS, command.output()).await.ok_or_else(Error::timeout)? {
            // The file has just been written, and a child some other thread started meanwhile still holds it open for
            // writing until its exec.
            Err(err) if err.kind() == io::ErrorKind::ExecutableFileBusy && attempt < 10 => {
                clock::sleep(f64::from(1 << attempt)).await;
                attempt += 1;
            }
            done => break done.map_err(|err| Error::fs("spawn", program, &err))?,
        }
    };
    if !output.status.success() {
        return Err(Error::new(format!("{} version: {}", program.display(), output.status)));
    }
    Ok(String::from_utf8_lossy(&output.stdout).lines().next().unwrap_or_default().trim().to_string())
}

/// The list of binaries from the package of `version`. The index is asked again, whatever the daily check remembers: it has the
/// checksum, and the version may have been withdrawn since.
pub async fn published_binaries(sources: &Sources, version: &str, dir: &Path) -> Result<Binaries> {
    let release = sources
        .releases(INDEX_TIMEOUT_MS)
        .await?
        .into_iter()
        .find(|release| release.version == version)
        .ok_or_else(|| Error::new(format!("crates.io does not offer {version} any more")))?;
    sources.binaries(&release, dir).await
}

/// Replace `program` with the published binary of `version`. `current` is what runs now: nothing older is ever installed.
pub async fn install_prebuilt(sources: &Sources, program: &Path, current: &str, version: &str) -> Result<Outcome> {
    let target = prebuilt_target().ok_or_else(|| {
        Error::new(format!(
            "no binary is published for this platform; build it with: cargo install --locked {CRATE_NAME}"
        ))
    })?;
    let wanted = release_numbers(version).ok_or_else(|| Error::new("not a release version"))?;
    if release_numbers(current).is_some_and(|current| current >= wanted) {
        return Err(Error::new(format!("{version} is not newer than {current}")));
    }
    let old = std::fs::metadata(program).map_err(|err| Error::fs("stat", program, &err))?;
    let user = rustix::process::geteuid();
    if !user.is_root() && old.uid() != user.as_raw() {
        return Err(Error::new(format!("{} belongs to another user; run: sudo teamrouter update", program.display())));
    }
    let work = Workplace::beside(program)?;
    // A server that has been up for long is older than the file it was started from.
    let there = version_of(program).await.ok().and_then(|version| release_numbers(&version));
    if there.is_some_and(|there| there >= wanted) {
        return Ok(Outcome::AlreadyThere);
    }

    let binary = published_binaries(sources, version, &work.dir)
        .await?
        .of(target)?
        .ok_or_else(|| Error::new(format!("no binary of {version} is published for {target}")))?;
    let archive = work.dir.join("archive.tar.gz");
    sources.archive(version, &binary, &archive).await?;
    let new = work.dir.join("new");
    extract_tar_gz_entry(&archive, PROGRAM, &new, PROGRAM_LIMITS).await?;
    if oxinfer_install::sha256_file(&new).await? != binary.program_sha256 {
        return Err(Error::new(format!("the program in {} is not the published one; not installed", binary.archive)));
    }
    let says = version_of(&new).await?;
    if says != version {
        return Err(Error::new(format!("the new program says it is {says:?}, not {version}; not installed")));
    }
    let (program, dir) = (program.to_path_buf(), work.dir.clone());
    // Not on the runtime thread: syncing can take long on a slow disk.
    tokio::task::spawn_blocking(move || swap(&new, &program, &old, &dir))
        .await
        .map_err(|err| Error::new(err.to_string()))??;
    Ok(Outcome::Installed)
}

/// Give `new` the owner and mode of `old`, keep the old file as `<name>.previous`, and move `new` into its place.
fn swap(new: &Path, program: &Path, old: &Metadata, dir: &Path) -> Result<()> {
    let at = |what: &'static str| move |err: io::Error| Error::fs(what, program, &err);
    let made = std::fs::metadata(new).map_err(at("stat"))?;
    if (made.uid(), made.gid()) != (old.uid(), old.gid()) {
        std::os::unix::fs::chown(new, Some(old.uid()), Some(old.gid())).map_err(at("chown"))?;
    }
    // After chown, which clears some of the bits.
    std::fs::set_permissions(new, Permissions::from_mode(old.mode() & 0o7777)).map_err(at("chmod"))?;
    #[cfg(target_os = "linux")]
    keep_capabilities(program, new)?;
    File::open(new).and_then(|file| file.sync_all()).map_err(at("fsync"))?;

    let mut name = program.file_name().unwrap_or_default().to_os_string();
    name.push(".previous");
    let previous = dir.join("previous");
    // The download takes a while, and the owner or a deployment may have put another program here meanwhile.
    let identity = |file: &Metadata| (file.dev(), file.ino(), file.size(), file.mtime(), file.mtime_nsec());
    if identity(&std::fs::metadata(program).map_err(at("stat"))?) != identity(old) {
        return Err(Error::new(format!("{} was replaced during the download; not touched", program.display())));
    }
    // A second name for the old file costs nothing. Some filesystems have no hard links.
    if std::fs::hard_link(program, &previous).is_err() {
        std::fs::copy(program, &previous).map_err(at("copyfile"))?;
        let _ = std::os::unix::fs::chown(&previous, Some(old.uid()), Some(old.gid()));
    }
    std::fs::rename(&previous, program.with_file_name(name)).map_err(at("rename"))?;
    std::fs::rename(new, program).map_err(at("rename"))?;
    if let Some(parent) = program.parent().and_then(|dir| File::open(dir).ok()) {
        let _ = parent.sync_all();
    }
    Ok(())
}

/// `setcap cap_net_bind_service+ep` belongs to the file, and without it a server on port 443 would not start again.
#[cfg(target_os = "linux")]
fn keep_capabilities(from: &Path, to: &Path) -> Result<()> {
    const NAME: &str = "security.capability";
    let mut value = [0_u8; 64];
    let Ok(length) = rustix::fs::getxattr(from, NAME, value.as_mut_slice()) else { return Ok(()) };
    rustix::fs::setxattr(to, NAME, value.get(..length).unwrap_or_default(), rustix::fs::XattrFlags::empty()).map_err(
        |_| {
            Error::new(format!(
                "only root can carry over the capabilities of {}; run: sudo teamrouter update",
                from.display()
            ))
        },
    )
}
