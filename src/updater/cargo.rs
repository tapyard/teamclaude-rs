//! Updating a copy that cargo installed, with cargo, so that its record stays true.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::rc::Rc;

use futures_util::future::LocalBoxFuture;

use super::replace::{Workplace, published_binaries, version_of};
use super::source::{CRATE_NAME, Sources, prebuilt_target, release_numbers};
use crate::error::{Error, Result};
use crate::upstream_proxy::{get_upstream_proxy, proxy_for_host, proxy_to_url};
use crate::{clock, env, oxinfer_install};

const BINSTALL_TIMEOUT_MS: f64 = 15.0 * 60_000.0;
/// One slow core takes its time over an optimised build.
const COMPILE_TIMEOUT_MS: f64 = 3.0 * 3_600_000.0;
/// What has to be free before a server compiles its own next version in the background: the last step takes 2.9 GB.
const COMPILE_MEMORY_KB: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SpawnOptions {
    /// Say nothing: nobody is watching, and a server's log is no place for a build.
    pub quiet: bool,
    /// Give way to whatever else runs, and be the first to go when memory runs out.
    pub yielding: bool,
    pub timeout_ms: f64,
    pub cwd: PathBuf,
    /// Changes to the environment; `None` removes a variable.
    pub env: Vec<(&'static str, Option<String>)>,
}

/// Starts a program and waits for its exit code, without blocking the loop. `Err` is a program that did not start or was stopped.
pub type Spawn = Rc<dyn Fn(PathBuf, Vec<String>, SpawnOptions) -> LocalBoxFuture<'static, Result<i32>>>;

pub fn spawn() -> Spawn {
    Rc::new(|program, argv, options| {
        Box::pin(async move {
            let output = || if options.quiet { Stdio::null() } else { Stdio::inherit() };
            let mut command = tokio::process::Command::new(&program);
            command.args(&argv).current_dir(&options.cwd).stdin(Stdio::null()).stdout(output()).stderr(output());
            for (name, value) in &options.env {
                match value {
                    Some(value) => command.env(name, value),
                    None => command.env_remove(name),
                };
            }
            let mut child = command.kill_on_drop(true).spawn().map_err(|err| Error::fs("spawn", &program, &err))?;
            if options.yielding {
                yield_to_others(child.id());
            }
            let status = clock::with_timeout(options.timeout_ms, child.wait())
                .await
                .ok_or_else(|| Error::new(format!("{} did not finish in time", program.display())))??;
            Ok(status.code().unwrap_or(1))
        })
    })
}

/// Best effort, before the child has started any of its own.
fn yield_to_others(pid: Option<u32>) {
    let Some(pid) = pid.and_then(|pid| i32::try_from(pid).ok()).and_then(rustix::process::Pid::from_raw) else {
        return;
    };
    let _ = rustix::process::setpriority_process(Some(pid), 19);
    let _ = std::fs::write(format!("/proc/{}/oom_score_adj", pid.as_raw_nonzero()), "1000");
}

/// The tools of an installation with this root. A service rarely has `~/.cargo/bin` on its PATH.
#[derive(Clone, Debug, PartialEq)]
pub struct Tools {
    pub cargo: Option<PathBuf>,
    pub binstall: Option<PathBuf>,
}

impl Tools {
    pub fn find(root: &Path) -> Self {
        let path = env::var("PATH").unwrap_or_default();
        let cargo_home = env::var("CARGO_HOME").filter(|dir| !dir.is_empty()).map(PathBuf::from);
        let homes = [Some(root.to_path_buf()), cargo_home, Some(crate::config::home_dir().join(".cargo"))];
        let places: Vec<PathBuf> = std::env::split_paths(&path)
            .filter(|dir| dir.is_absolute())
            .chain(homes.into_iter().flatten().map(|home| home.join("bin")))
            .collect();
        let find = |name: &str| {
            places
                .iter()
                .map(|dir| dir.join(name))
                .find(|file| file.is_file() && rustix::fs::access(file, rustix::fs::Access::EXEC_OK).is_ok())
        };
        Self { cargo: find("cargo"), binstall: find("cargo-binstall") }
    }
}

/// Whether a build in the background would leave room for the server that asked for it.
pub fn can_compile() -> bool {
    let Ok(info) = std::fs::read_to_string("/proc/meminfo") else { return true };
    let free = info
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kb| kb.parse::<u64>().ok());
    free.is_none_or(|kb| kb >= COMPILE_MEMORY_KB)
}

/// The proxy cargo has to use, as the variables it and cargo-binstall read: the one that applies to our own requests, and not
/// another that only the environment knows of.
fn proxy_variables() -> Vec<(&'static str, Option<String>)> {
    let proxy = proxy_for_host("static.crates.io").map(|proxy| proxy_to_url(&proxy));
    let mut variables: Vec<_> =
        ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy", "CARGO_HTTP_PROXY"]
            .map(|name| (name, proxy.clone()))
            .into();
    if let Some(no_proxy) = &get_upstream_proxy().no_proxy {
        variables.extend(["NO_PROXY", "no_proxy"].map(|name| (name, Some(no_proxy.clone()))));
    }
    variables
}

/// An update of one installation.
#[derive(Clone)]
pub struct CargoInstall {
    pub root: PathBuf,
    /// The program in it.
    pub program: PathBuf,
    pub tools: Tools,
    pub spawn: Spawn,
    pub sources: Sources,
    pub quiet: bool,
    /// Compiling is allowed: it takes long and much memory.
    pub may_compile: bool,
}

impl CargoInstall {
    /// Whether an update means compiling.
    pub fn compiles(&self) -> bool {
        self.tools.binstall.is_none() || prebuilt_target().is_none()
    }

    /// Whether there is anything to update with.
    pub fn can_try(&self) -> bool {
        !self.compiles() || (self.may_compile && self.tools.cargo.is_some())
    }

    fn options(&self) -> SpawnOptions {
        SpawnOptions {
            quiet: self.quiet,
            yielding: false,
            timeout_ms: BINSTALL_TIMEOUT_MS,
            // Not where the server was started: a project there may choose another toolchain or registry.
            cwd: self.root.clone(),
            env: proxy_variables(),
        }
    }

    /// With cargo-binstall when it is there and a binary is published, else by compiling. Anything but a release version
    /// starts nothing.
    pub async fn update(&self, version: &str) -> Result<()> {
        if release_numbers(version).is_none() {
            return Err(Error::new("not a release version"));
        }
        let package = format!("{CRATE_NAME}@={version}");
        let root = self.root.to_string_lossy().into_owned();
        if let (Some(binstall), Some(target)) = (&self.tools.binstall, prebuilt_target()) {
            let argv = [
                "--no-confirm",
                "--disable-telemetry",
                "--strategies",
                "crate-meta-data",
                "--targets",
                target,
                "--root",
            ];
            let argv = argv.into_iter().chain([root.as_str(), package.as_str()]).map(str::to_string).collect();
            if self.binstall(binstall, argv, version, target).await? {
                return self.check(version).await;
            }
        }
        if !self.may_compile {
            return Err(Error::new("cargo-binstall could not install it, and it is not compiled unasked"));
        }
        let cargo = self.tools.cargo.as_ref().ok_or_else(|| Error::new("cargo is not on PATH"))?;
        // Named, because a config can make another registry the default one.
        let argv = ["install", "--locked", "--registry", "crates-io", "--root", &root, &package].map(str::to_string);
        let options = SpawnOptions { yielding: true, timeout_ms: COMPILE_TIMEOUT_MS, ..self.options() };
        match (self.spawn)(cargo.clone(), argv.into(), options).await? {
            0 => self.check(version).await,
            code => Err(Error::new(format!("cargo install ended with exit code {code}"))),
        }
    }

    /// Whether cargo-binstall installed the published program. It takes what GitHub sends for granted, so the result is held
    /// against the checksum in the package, and the old program comes back when that is not what arrived.
    async fn binstall(&self, binstall: &Path, argv: Vec<String>, version: &str, target: &str) -> Result<bool> {
        let work = Workplace::beside(&self.program)?;
        let Some(binary) = published_binaries(&self.sources, version, &work.dir).await?.of(target)? else {
            return Ok(false);
        };
        let old = work.dir.join("old");
        std::fs::hard_link(&self.program, &old)
            .or_else(|_| std::fs::copy(&self.program, &old).map(drop))
            .map_err(|err| Error::fs("copyfile", &self.program, &err))?;
        let code = (self.spawn)(binstall.to_path_buf(), argv, self.options()).await?;
        let now = oxinfer_install::sha256_file(&self.program).await.unwrap_or_default();
        if code == 0 && now == binary.program_sha256 {
            return Ok(true);
        }
        if now != oxinfer_install::sha256_file(&old).await? {
            std::fs::rename(&old, &self.program).map_err(|err| Error::fs("rename", &old, &err))?;
        }
        if code == 0 {
            return Err(Error::new(
                "cargo-binstall installed something else than the published program; the old one is back",
            ));
        }
        Ok(false)
    }

    async fn check(&self, version: &str) -> Result<()> {
        let says = version_of(&self.program).await?;
        if says != version {
            return Err(Error::new(format!("{} says it is {says:?}, not {version}", self.program.display())));
        }
        Ok(())
    }
}
