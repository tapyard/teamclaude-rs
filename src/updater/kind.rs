//! How the running copy was installed, which decides who may replace it.

use std::path::{Path, PathBuf};

use super::source::{CRATE_NAME, LEGACY_CRATE_NAME};
use crate::brand::command_name;
use crate::deploy::layout::{LayoutOptions, resolve_deploy_layout};
use crate::{config, env, js};

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// `cargo install` or `cargo binstall` from crates.io, into this root.
    Cargo(PathBuf),
    /// A file somebody put where it is.
    File,
    /// The rest is replaced by whoever made it.
    Checkout,
    BuildTree,
    Deployment,
    Container,
    Nix,
    /// The same under the package's old name, which gets no more versions. cargo has it on record as the owner of the program,
    /// so only the user can change over.
    LegacyCargo,
    /// By cargo, but not from crates.io: what cargo recorded, `teamrouter-rs 0.2.0 (path+file:///…)`.
    OtherCargo(String),
}

impl Kind {
    /// How to update a copy which this program leaves alone.
    pub fn advice(&self) -> Option<String> {
        Some(match self {
            Self::Cargo(_) | Self::LegacyCargo | Self::File => return None,
            Self::Checkout => "This is a git checkout — update it with `git pull` and build it again.".into(),
            Self::BuildTree => "This copy lies in a build tree — update the sources and build it again.".into(),
            Self::Deployment => {
                // The launcher of a deployment is called `teamclaude`.
                format!("This copy belongs to a Git deployment — update it with: {} deploy ref <ref>", command_name())
            }
            Self::Container => {
                "This copy is part of a container image — take a newer image and start the container again.".into()
            }
            Self::Nix => "Nix installed this copy — update the flake input and rebuild.".into(),
            Self::OtherCargo(package) => format!(
                "cargo installed this copy from elsewhere than crates.io ({package}) — update it there, or change over \
                 with: cargo install --locked --force {CRATE_NAME}"
            ),
        })
    }
}

/// What `install_kind` knows of the machine beside the path of the program.
#[derive(Clone, Debug, Default)]
pub struct Surroundings {
    pub home: Option<PathBuf>,
    /// `$CARGO_HOME`, or `~/.cargo`.
    pub cargo_home: Option<PathBuf>,
    /// `releases/` of the deployment layout.
    pub deployed: Option<PathBuf>,
    /// The program lies in a layer of a container image, not in a directory mounted into the container.
    pub in_image: bool,
}

impl Surroundings {
    pub fn of(program: &Path) -> Self {
        let home = config::home_dir();
        let cargo_home = env::var("CARGO_HOME").filter(|dir| !dir.is_empty()).map(PathBuf::from);
        // The config's place does not matter here, but the layout refuses some.
        let layout = resolve_deploy_layout(LayoutOptions { config_path: Some("/"), ..LayoutOptions::default() });
        Self {
            cargo_home: Some(cargo_home.unwrap_or_else(|| home.join(".cargo"))),
            home: Some(home),
            deployed: layout.ok().map(|layout| layout.releases.into()),
            in_image: in_image(program),
        }
    }
}

/// The marker files docker and podman leave in a container also stand in a distrobox, where the home directory is the
/// host's. The image itself is the overlay that is mounted at `/`.
fn in_image(program: &Path) -> bool {
    let in_container = ["/.dockerenv", "/run/.containerenv"].iter().any(|marker| Path::new(marker).exists());
    // Where our own Dockerfile puts it, whatever the storage driver.
    let ours = Path::new("/usr/local/libexec/teamrouter");
    #[cfg(target_os = "linux")]
    let on_overlay = {
        const OVERLAYFS_SUPER_MAGIC: rustix::fs::FsWord = 0x794c_7630;
        rustix::fs::statfs(program).is_ok_and(|fs| fs.f_type == OVERLAYFS_SUPER_MAGIC)
    };
    #[cfg(not(target_os = "linux"))]
    let on_overlay = false;
    in_container && (program == ours || on_overlay)
}

/// Whether `root` is a checkout this copy belongs to. A home directory under git (dotfiles) with the program in `~/bin` is not.
pub fn is_checkout(root: &Path, home: Option<&Path>) -> bool {
    root.join(".git").exists() && Some(root) != home
}

/// `program` is the real path of the running file.
pub fn install_kind(program: &Path, around: &Surroundings) -> Kind {
    if program.starts_with("/nix/store") {
        return Kind::Nix;
    }
    if around.deployed.as_ref().is_some_and(|releases| program.starts_with(releases)) {
        return Kind::Deployment;
    }
    if around.in_image {
        return Kind::Container;
    }
    let Some(dir) = program.parent() else { return Kind::File };
    if dir.parent().is_some_and(|root| is_checkout(root, around.home.as_deref())) {
        return Kind::Checkout;
    }
    // cargo marks its target directory for backup programs, unless the directory was there before; its records are in the
    // directory of the profile. How deep below them a program lies depends on what it is and on the version of cargo.
    let of_cargo = |dir: &Path| {
        dir.join(".fingerprint").is_dir()
            || std::fs::read_to_string(dir.join("CACHEDIR.TAG")).is_ok_and(|tag| tag.contains("created by cargo"))
    };
    if dir.ancestors().any(of_cargo) {
        return Kind::BuildTree;
    }
    cargo_install(program, around).unwrap_or(Kind::File)
}

/// cargo keeps a record of what it installed beside `bin/`, in the root it installed into: `$CARGO_HOME` unless told otherwise.
fn cargo_install(program: &Path, around: &Surroundings) -> Option<Kind> {
    let name = program.file_name()?;
    let beside = program.parent().filter(|dir| dir.ends_with("bin")).and_then(Path::parent);
    // `$CARGO_HOME` may lead there through a link.
    let home = around
        .cargo_home
        .as_deref()
        .filter(|home| std::fs::canonicalize(home.join("bin").join(name)).is_ok_and(|real| real == program));
    beside.into_iter().chain(home).find_map(|root| {
        let package = recorded_package(root, name.to_str()?)?;
        let is = |name: &str| package.strip_prefix(name).is_some_and(|rest| rest.starts_with(' '));
        let from_crates_io =
            ["(registry+https://github.com/rust-lang/crates.io-index)", "(sparse+https://index.crates.io/)"]
                .iter()
                .any(|source| package.ends_with(source));
        Some(if from_crates_io && is(CRATE_NAME) {
            Kind::Cargo(root.to_path_buf())
        } else if from_crates_io && is(LEGACY_CRATE_NAME) {
            Kind::LegacyCargo
        } else {
            Kind::OtherCargo(package)
        })
    })
}

/// The package `name version (source)` which cargo recorded as the owner of `bin/<name>` in `root`.
fn recorded_package(root: &Path, name: &str) -> Option<String> {
    let newer = std::fs::read(root.join(".crates2.json")).ok().and_then(|text| js::parse_bytes(&text).ok());
    let recorded = newer.as_ref().and_then(|record| record["installs"].as_object()).and_then(|installs| {
        let owns =
            |entry: &serde_json::Value| entry["bins"].as_array().is_some_and(|bins| bins.iter().any(|b| b == name));
        installs.iter().find(|(_, entry)| owns(entry)).map(|(package, _)| package.clone())
    });
    recorded.or_else(|| package_in_toml(&std::fs::read_to_string(root.join(".crates.toml")).ok()?, name))
}

/// The older record, which cargo still writes and cargo-binstall may write alone: under `[v1]`, lines of the form
/// `"name version (source)" = ["bin", …]`, where a longer list takes several lines.
fn package_in_toml(text: &str, name: &str) -> Option<String> {
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("\" = [") {
        let (bins, next) = after.split_once(']')?;
        let package = before.rsplit('"').next()?;
        if bins.split(',').any(|bin| bin.trim().trim_matches('"') == name) {
            return Some(package.to_string());
        }
        rest = next;
    }
    None
}
