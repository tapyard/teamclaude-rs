use std::os::unix::fs::PermissionsExt;

use serde_json::{Value, json};

use super::layout::*;
use super::process::join;
use crate::support::TempDir;

fn layout_of(platform: &str, home: &str, config_path: &str) -> Result<Layout, crate::error::Error> {
    resolve_deploy_layout(LayoutOptions { platform: Some(platform), home: Some(home), config_path: Some(config_path) })
}

fn darwin(home: &TempDir) -> Layout {
    let home = home.path().to_str().unwrap();
    layout_of("darwin", home, &join(home, ".config/teamclaude.json")).unwrap()
}

fn metadata(layout: &Layout) -> Value {
    json!({
        "schemaVersion": DEPLOYMENT_SCHEMA_VERSION,
        "remoteUrl": "https://github.com/dzamataev/teamclaude.git",
        "serviceKind": layout.kind,
        "nodePath": "/absolute/node",
        "launcherPath": join(&layout.bin_dir, "teamclaude"),
        "configPath": layout.config_path,
        "installedAt": "2026-08-27T10:30:03.000Z",
        "requestedRef": "master",
        "npmCleanupPending": false,
        "npmRestore": { "packageName": "@karpeleslab/teamclaude", "version": null, "npmPath": "/absolute/npm" },
        "serviceBackup": null,
    })
}

fn with(mut value: Value, key: &str, replacement: Value) -> Value {
    value[key] = replacement;
    value
}

// js: deploy-layout.test.js:37
#[test]
fn linux_deployment_is_system_wide_and_root_only() {
    let layout = layout_of("linux", "/root", "/root/.config/teamclaude.json").unwrap();
    assert_eq!(layout.root, "/opt/teamclaude");
    assert_eq!(layout.service_file, "/etc/systemd/system/teamclaude.service");
    assert_eq!(layout.default_launcher.as_deref(), Some("/usr/local/bin/teamclaude"));
    assert!(assert_mutation_allowed(&layout, 1000).unwrap_err().message.contains("root"));
    assert!(assert_mutation_allowed(&layout, 0).is_ok());
}

// js: deploy-layout.test.js:48
#[test]
fn macos_deployment_is_per_user_and_does_not_require_root() {
    let layout = layout_of("darwin", "/Users/a", "/Users/a/.config/teamclaude.json").unwrap();
    assert_eq!(layout.root, "/Users/a/Library/Application Support/TeamClaude/deploy");
    assert_eq!(layout.service_file, "/Users/a/Library/LaunchAgents/com.karpeleslab.teamclaude.plist");
    assert_eq!(layout.log_file.as_deref(), Some("/Users/a/Library/Logs/teamclaude.log"));
    assert!(assert_mutation_allowed(&layout, 501).is_ok());
}

// js: deploy-layout.test.js:58
#[test]
fn unsupported_platforms_fail_before_a_layout_can_be_created() {
    let error =
        resolve_deploy_layout(LayoutOptions { platform: Some("win32"), home: Some("C:\\Users\\a"), config_path: None })
            .unwrap_err();
    assert!(error.message.contains("Linux and macOS"), "{}", error.message);
}

// js: deploy-layout.test.js:65
#[test]
fn config_cannot_live_inside_the_removable_deployment_root() {
    let error = layout_of("darwin", "/Users/a", "/Users/a/Library/Application Support/TeamClaude/deploy/config.json")
        .unwrap_err();
    assert!(error.message.contains("config cannot be stored inside the deployment root"), "{}", error.message);
}

// js: deploy-layout.test.js:73
#[test]
fn install_config_requires_at_least_one_enabled_usable_account() {
    let check = |config: Value| validate_install_config(Some(&config));
    assert_eq!(validate_install_config(None), InstallCheck { ok: false, reason: Some("config not found") });
    assert!(!check(json!({ "accounts": [] })).ok);
    assert!(check(json!({ "accounts": [{ "type": "apikey", "apiKey": "k" }] })).ok);
    assert!(check(json!({ "accounts": [{ "type": "oauth", "refreshToken": "r" }] })).ok);
    assert!(check(json!({ "accounts": [{ "type": "oauth", "importFrom": "/credentials" }] })).ok);
    assert!(!check(json!({ "accounts": [{ "type": "apikey", "apiKey": "k", "disabled": true }] })).ok);
}

// js: deploy-layout.test.js:82
#[test]
fn deployment_metadata_round_trips_atomically_with_private_mode() {
    let home = TempDir::new();
    let layout = darwin(&home);
    let value = with(
        metadata(&layout),
        "serviceBackup",
        json!({
            "source": layout.service_file,
            "backupPath": join(&layout.backups, "stamp/service.plist"),
            "sha256": "a".repeat(64),
            "wasRunning": true,
            "restoreOnUninstall": false,
        }),
    );
    write_deployment(&layout, &value).unwrap();
    assert_eq!(read_deployment(&layout).unwrap(), Some(value));
    let mode = std::fs::symlink_metadata(&layout.metadata_file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    assert!(std::fs::read_to_string(&layout.root).is_err());
    let left = std::fs::read_dir(&layout.root)
        .unwrap()
        .any(|entry| entry.unwrap().file_name().to_string_lossy().contains(".next-"));
    assert!(!left);
}

// js: deploy-layout.test.js:105
#[test]
fn metadata_rejects_unsafe_or_credential_bearing_values() {
    let home = TempDir::new();
    let layout = darwin(&home);
    let refused = |value: Value| write_deployment(&layout, &value).unwrap_err().message.clone();
    let remote = json!("https://token@github.com/o/r.git");
    assert!(refused(with(metadata(&layout), "remoteUrl", remote)).contains("credentials"));
    let backup = json!({
        "source": layout.service_file,
        "backupPath": home.join("outside.service").to_str().unwrap(),
        "sha256": "b".repeat(64),
        "wasRunning": false,
        "restoreOnUninstall": true,
    });
    assert!(refused(with(metadata(&layout), "serviceBackup", backup)).to_lowercase().contains("backup"));
    assert!(refused(with(metadata(&layout), "schemaVersion", json!(99))).contains("schema version"));
}

// js: deploy-layout.test.js:133
#[test]
fn malformed_metadata_names_its_file() {
    let home = TempDir::new();
    let layout = darwin(&home);
    std::fs::create_dir_all(&layout.root).unwrap();
    std::fs::write(&layout.metadata_file, "{broken").unwrap();
    let error = read_deployment(&layout).unwrap_err();
    assert!(error.message.contains(&layout.metadata_file), "{}", error.message);
}

// js: deploy-layout.test.js:144
#[test]
fn safe_root_removal_rejects_symlink_roots_and_mismatched_metadata() {
    let home = TempDir::new();
    let layout = darwin(&home);
    std::fs::create_dir_all(&layout.root).unwrap();
    assert_safe_root_removal(&layout, &metadata(&layout)).unwrap();
    let other = with(metadata(&layout), "serviceKind", json!("systemd"));
    let error = assert_safe_root_removal(&layout, &other).unwrap_err();
    assert!(error.message.contains("service kind"), "{}", error.message);

    std::fs::remove_dir_all(&layout.root).unwrap();
    let target = home.join("not-the-deploy-root");
    std::fs::create_dir(&target).unwrap();
    std::fs::create_dir_all(home.join("Library/Application Support/TeamClaude")).unwrap();
    std::os::unix::fs::symlink(&target, &layout.root).unwrap();
    let error = assert_safe_root_removal(&layout, &metadata(&layout)).unwrap_err();
    assert!(error.message.contains("symlink"), "{}", error.message);
}
