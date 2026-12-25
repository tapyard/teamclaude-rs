//! Directories and links of a deployment (`src/deploy/layout.js`).

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

use serde_json::Value;

use super::process::{is_at_or_below, join, resolve};
use crate::error::{Error, Result};
use crate::{config, js};

pub const DEPLOYMENT_SCHEMA_VERSION: u64 = 1;
const PACKAGE_NAME: &str = crate::updater::PKG_NAME;

fn platform_root(platform: &str, home: &str) -> String {
    if platform == "linux" {
        "/opt/teamclaude".into()
    } else {
        join(home, "Library/Application Support/TeamClaude/deploy")
    }
}

/// `process.platform`.
pub fn current_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    pub platform: String,
    pub home: String,
    /// `systemd` or `launchd`.
    pub kind: String,
    pub root: String,
    pub repo: String,
    pub releases: String,
    pub current: String,
    pub previous: String,
    pub bin_dir: String,
    pub backups: String,
    pub metadata_file: String,
    pub service_file: String,
    pub log_file: Option<String>,
    pub default_launcher: Option<String>,
    pub config_path: String,
}

#[derive(Clone, Debug, Default)]
pub struct LayoutOptions<'a> {
    pub platform: Option<&'a str>,
    pub home: Option<&'a str>,
    pub config_path: Option<&'a str>,
}

pub fn resolve_deploy_layout(options: LayoutOptions) -> Result<Layout> {
    let platform = options.platform.unwrap_or(current_platform());
    let home = options.home.map_or_else(|| config::home_dir().to_string_lossy().into_owned(), str::to_string);
    let config_path =
        options.config_path.map_or_else(|| config::get_config_path().to_string_lossy().into_owned(), str::to_string);
    if platform != "linux" && platform != "darwin" {
        return Err(Error::new(format!("teamclaude deploy supports Linux and macOS, not {platform}")));
    }
    let root = platform_root(platform, &home);
    if is_at_or_below(&root, &config_path) {
        return Err(Error::new(format!(
            "TeamClaude config cannot be stored inside the deployment root: {config_path}"
        )));
    }
    let linux = platform == "linux";
    Ok(Layout {
        platform: platform.into(),
        kind: if linux { "systemd" } else { "launchd" }.into(),
        repo: join(&root, "repo"),
        releases: join(&root, "releases"),
        current: join(&root, "current"),
        previous: join(&root, "previous"),
        bin_dir: join(&root, "bin"),
        backups: join(&root, "backups"),
        metadata_file: join(&root, "deployment.json"),
        service_file: if linux {
            "/etc/systemd/system/teamclaude.service".into()
        } else {
            join(&home, "Library/LaunchAgents/com.karpeleslab.teamclaude.plist")
        },
        log_file: (!linux).then(|| join(&home, "Library/Logs/teamclaude.log")),
        default_launcher: linux.then(|| "/usr/local/bin/teamclaude".into()),
        config_path,
        root,
        home,
    })
}

pub fn assert_mutation_allowed(layout: &Layout, uid: u32) -> Result<()> {
    if layout.platform == "linux" && uid != 0 {
        return Err(Error::new("teamclaude deploy mutations require root on Linux"));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
pub struct InstallCheck {
    pub ok: bool,
    pub reason: Option<&'static str>,
}

pub fn validate_install_config(config: Option<&Value>) -> InstallCheck {
    let refused = |reason| InstallCheck { ok: false, reason: Some(reason) };
    let Some(config) = config.filter(|c| js::truthy(c)) else { return refused("config not found") };
    let Some(accounts) = config["accounts"].as_array().filter(|a| !a.is_empty()) else {
        return refused("no accounts configured");
    };
    let has = |account: &Value, key: &str| js::truthy(&account[key]);
    let usable = accounts.iter().any(|account| {
        if !js::truthy(account) || has(account, "disabled") {
            return false;
        }
        match account["type"].as_str() {
            Some("apikey") => has(account, "apiKey"),
            Some("oauth") => has(account, "accessToken") || has(account, "refreshToken") || has(account, "importFrom"),
            _ => false,
        }
    });
    if usable { InstallCheck { ok: true, reason: None } } else { refused("no enabled account has usable credentials") }
}

fn require_string(value: &Value, field: &str) -> Result<()> {
    match value.as_str() {
        Some(s) if !s.is_empty() => Ok(()),
        _ => Err(Error::new(format!("Invalid deployment metadata field: {field}"))),
    }
}

fn validate_remote_without_credentials(remote_url: &Value) -> Result<()> {
    require_string(remote_url, "remoteUrl")?;
    // SCP-style Git remotes are intentionally not URL-parsed here.
    if let Ok(parsed) = url::Url::parse(remote_url.as_str().unwrap_or_default())
        && matches!(parsed.scheme(), "http" | "https")
        && (!parsed.username().is_empty() || parsed.password().is_some_and(|p| !p.is_empty()))
    {
        return Err(Error::new("Deployment remote URL must not contain credentials"));
    }
    Ok(())
}

fn validate_metadata(layout: &Layout, value: &Value) -> Result<()> {
    if !value.is_object() {
        return Err(Error::new("Invalid deployment metadata object"));
    }
    if value["schemaVersion"].as_f64() != Some(DEPLOYMENT_SCHEMA_VERSION as f64) {
        let version = value.get("schemaVersion").map_or_else(|| "undefined".to_string(), js::string_of);
        return Err(Error::new(format!("Unsupported deployment metadata schema version: {version}")));
    }
    validate_remote_without_credentials(&value["remoteUrl"])?;
    if value["serviceKind"].as_str() != Some(layout.kind.as_str()) {
        let kind = value.get("serviceKind").map_or_else(|| "undefined".to_string(), js::string_of);
        return Err(Error::new(format!("Deployment service kind {kind} does not match {}", layout.kind)));
    }
    // `nodePath` is required even where no release needs Node: the Node version reads the same file after a
    // rollback.
    for field in ["nodePath", "launcherPath", "configPath", "installedAt", "requestedRef"] {
        require_string(&value[field], field)?;
    }
    let config_path = value["configPath"].as_str().unwrap_or_default();
    if resolve(config_path) != resolve(&layout.config_path) {
        return Err(Error::new("Deployment metadata configPath does not match this layout"));
    }
    if is_at_or_below(&layout.root, config_path) {
        return Err(Error::new("Deployment config cannot be inside the deployment root"));
    }
    if !value["npmCleanupPending"].is_boolean() {
        return Err(Error::new("Invalid deployment metadata field: npmCleanupPending"));
    }
    let npm = &value["npmRestore"];
    let version_ok = match npm.get("version") {
        Some(Value::Null) => true,
        Some(Value::String(v)) => !v.is_empty(),
        _ => false,
    };
    if npm["packageName"].as_str() != Some(PACKAGE_NAME) || !version_ok {
        return Err(Error::new("Invalid deployment metadata field: npmRestore"));
    }
    require_string(&npm["npmPath"], "npmRestore.npmPath")?;
    if !std::path::Path::new(npm["npmPath"].as_str().unwrap_or_default()).is_absolute() {
        return Err(Error::new("npmRestore.npmPath must be absolute"));
    }
    if let Some(backup) = value.get("serviceBackup")
        && backup.is_null()
    {
        return Ok(());
    }
    let backup = &value["serviceBackup"];
    if !backup.is_object() && !backup.is_array() {
        return Err(Error::new("Invalid service backup metadata"));
    }
    require_string(&backup["source"], "serviceBackup.source")?;
    require_string(&backup["backupPath"], "serviceBackup.backupPath")?;
    if !is_at_or_below(&layout.backups, backup["backupPath"].as_str().unwrap_or_default()) {
        return Err(Error::new("Service backup path must be below the deployment backups directory"));
    }
    let hash = backup["sha256"].as_str().unwrap_or_default();
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::new("Invalid service backup SHA-256"));
    }
    if !backup["wasRunning"].is_boolean() || !backup["restoreOnUninstall"].is_boolean() {
        return Err(Error::new("Invalid service backup state"));
    }
    Ok(())
}

pub fn read_deployment(layout: &Layout) -> Result<Option<Value>> {
    let text = match std::fs::read(&layout.metadata_file) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(Error::fs("open", &layout.metadata_file, &err)),
    };
    let value = js::parse_bytes(&text).map_err(|cause| {
        Error::new(format!("Cannot parse deployment metadata {}: {}", layout.metadata_file, cause.message))
            .with_cause(cause)
    })?;
    validate_metadata(layout, &value)?;
    Ok(Some(value))
}

pub fn write_deployment(layout: &Layout, value: &Value) -> Result<()> {
    validate_metadata(layout, value)?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(&layout.root)
        .map_err(|err| Error::fs("mkdir", &layout.root, &err))?;
    let temporary = join(
        &super::process::dirname(&layout.metadata_file),
        &format!(".deployment.json.next-{}-{}", std::process::id(), crate::crypto::random_uuid()),
    );
    let text = format!("{}\n", js::stringify_indent(value, 2));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .map_err(|err| Error::fs("open", &temporary, &err))
        .and_then(|()| {
            std::fs::rename(&temporary, &layout.metadata_file).map_err(|err| Error::fs("rename", &temporary, &err))
        });
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

pub fn assert_safe_root_removal(layout: &Layout, metadata: &Value) -> Result<()> {
    let expected_root = platform_root(&layout.platform, &layout.home);
    if resolve(&layout.root) != resolve(&expected_root) {
        return Err(Error::new(format!("Refusing to remove unexpected deployment root: {}", layout.root)));
    }
    validate_metadata(layout, metadata)?;
    let stat = std::fs::symlink_metadata(&layout.root).map_err(|err| Error::fs("lstat", &layout.root, &err))?;
    if stat.is_symlink() {
        return Err(Error::new("Refusing to remove a symlink deployment root"));
    }
    if !stat.is_dir() {
        return Err(Error::new("Deployment root is not a directory"));
    }
    let real = |path: &str| std::fs::canonicalize(path).map_err(|err| Error::fs("realpath", path, &err));
    let actual = real(&layout.root)?;
    if actual != real(&expected_root)? {
        return Err(Error::new(format!("Deployment root resolves elsewhere: {}", actual.display())));
    }
    Ok(())
}
