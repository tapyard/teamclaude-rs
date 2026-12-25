use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use super::*;
use crate::account_pairing::{PendingRotation, SourceMode, apply_refreshed_tokens, merge_accounts_for_save};
use crate::console::{Capture, capture};
use crate::support::{Gate, TempDir, TempHome, eventually, within};
use crate::upstream_proxy::get_upstream_proxy;

// ── Stand-ins for the system calls of the lock ───────────────

/// A pid, and what happens the first time its liveness is asked for.
type Probe = (i32, Box<dyn FnOnce()>);
type LinkHook = Box<dyn Fn(&Path, &Path) -> Option<io::Result<()>>>;

thread_local! {
    pub(super) static DIRECTORY_SYNC: Cell<Option<SyncDirectory>> = const { Cell::new(None) };
    static LINK: RefCell<Option<LinkHook>> = const { RefCell::new(None) };
    static WRITE_ERROR: Cell<Option<i32>> = const { Cell::new(None) };
    static PROBE: RefCell<Option<Probe>> = const { RefCell::new(None) };
}

pub(super) fn link_hook(from: &Path, to: &Path) -> Option<io::Result<()>> {
    LINK.with_borrow(|hook| hook.as_ref().and_then(|f| f(from, to)))
}

pub(super) fn write_hook() -> io::Result<()> {
    WRITE_ERROR.get().map_or(Ok(()), |code| Err(io::Error::from_raw_os_error(code)))
}

pub(super) fn probe_hook(pid: i32) {
    let act = PROBE.with_borrow_mut(|probe| probe.take_if(|(expected, _)| *expected == pid));
    if let Some((_, act)) = act {
        act();
    }
}

/// The sample's case, but for the first lines: what a fresh installation gets has the new name since 0.2.0.
// js: brand-rename.test.js:52
#[test]
fn the_config_path_prefers_the_variables_then_a_renamed_file_that_exists() {
    let dir = TempDir::new();
    let _env = env::scoped(&[("XDG_CONFIG_HOME", Some(&dir.path().to_string_lossy()))]);
    assert_eq!(get_config_path(), dir.join("teamrouter.json"));
    assert_eq!(get_state_path(), dir.join("teamrouter.state.json"));
    dir.write("teamclaude.json", "{}");
    assert_eq!(get_config_path(), dir.join("teamclaude.json"));
    assert_eq!(get_state_path(), dir.join("teamclaude.state.json"));
    dir.write("teamrouter.json", "{}");
    assert_eq!(get_config_path(), dir.join("teamrouter.json"));
    assert_eq!(get_state_path(), dir.join("teamrouter.state.json"));
    let _old = env::scoped(&[("TEAMCLAUDE_CONFIG", Some("/explicit/old.json"))]);
    assert_eq!(get_config_path(), PathBuf::from("/explicit/old.json"));
    let _new = env::scoped(&[("TEAMROUTER_CONFIG", Some("/explicit/new.json"))]);
    assert_eq!(get_config_path(), PathBuf::from("/explicit/new.json"));
    assert_eq!(get_crash_log_path(), PathBuf::from("/explicit/new-crash.log"));
}

/// A home directory without `XDG_CONFIG_HOME`, and a link of the old name to a disk that is not there: a new config beside it would
/// hide the real one once the disk is back.
#[test]
fn an_old_config_is_found_in_the_home_directory_and_behind_a_link_that_leads_nowhere() {
    let dir = TempDir::new();
    let _env = env::scoped(&[("XDG_CONFIG_HOME", None), ("HOME", Some(&dir.path().to_string_lossy()))]);
    assert_eq!(get_config_path(), dir.join(".config/teamrouter.json"));
    std::fs::create_dir(dir.join(".config")).unwrap();
    std::os::unix::fs::symlink(dir.join("disk/tc.json"), dir.join(".config/teamclaude.json")).unwrap();
    assert_eq!(get_config_path(), dir.join(".config/teamclaude.json"));
}

/// The config is gone, what lies beside it is not: a config of the new name would start with an empty state and history.
#[test]
fn a_new_config_keeps_the_old_name_where_files_of_that_name_lie() {
    let files =
        ["state.json", "usage.db", "quota-series.json", "callback.json"].map(|kind| format!("teamclaude.{kind}"));
    for file in files.iter().map(String::as_str).chain(["teamclaude-crash.log", "teamclaude-local-ai/x"]) {
        let dir = TempDir::new();
        let _env = env::scoped(&[("XDG_CONFIG_HOME", Some(&dir.path().to_string_lossy()))]);
        dir.write(file, "");
        assert_eq!(get_config_path(), dir.join("teamclaude.json"), "{file}");
        // An installation under the new name left its own.
        dir.write("teamrouter.state.json", "{}");
        assert_eq!(get_config_path(), dir.join("teamrouter.json"), "{file}");
    }
    // Both names have the certificates, and the Node version writes the other.
    let dir = TempDir::new();
    let _env = env::scoped(&[("XDG_CONFIG_HOME", Some(&dir.path().to_string_lossy()))]);
    for file in ["teamclaude-ca.pem", "teamclaude-leaf.key", "update-check.json", "teamclaude-backup/teamclaude.json"] {
        dir.write(file, "");
    }
    assert_eq!(get_config_path(), dir.join("teamrouter.json"));
}

#[test]
fn two_configs_are_pointed_out_once_with_the_one_that_is_used() {
    let dir = TempDir::new();
    let _env = env::scoped(&[("XDG_CONFIG_HOME", Some(&dir.path().to_string_lossy()))]);
    let said = capture();
    dir.write("teamclaude.json", "{}");
    std::os::unix::fs::symlink(dir.join("teamclaude.json"), dir.join("teamrouter.json")).unwrap();
    load_config().unwrap();
    std::fs::remove_file(dir.join("teamrouter.json")).unwrap();
    dir.write("teamrouter.json", "{\"new\": 1}");
    {
        let _named = env::scoped(&[("TEAMCLAUDE_CONFIG", Some(&dir.join("teamclaude.json").to_string_lossy()))]);
        load_config().unwrap();
    }
    // The status line and the hooks of Claude Code read it in passing.
    load_config_with(false).unwrap();
    assert_eq!(said.text(), "");
    assert_eq!(load_config().unwrap().unwrap()["new"], 1);
    load_config().unwrap();
    let (used, other) = (dir.join("teamrouter.json"), dir.join("teamclaude.json"));
    assert_eq!(said.lines().len(), 1);
    assert!(
        said.text().contains(&format!("{} is used, {} is not read", used.display(), other.display())),
        "{}",
        said.text()
    );
}

/// Everything an installation keeps, for a config of either name: named after it, or the same in its directory.
#[test]
fn every_file_of_an_installation_stays_with_its_config() {
    let dir = TempDir::new();
    let _env = env::scoped(&[("XDG_CONFIG_HOME", Some(&dir.path().to_string_lossy()))]);
    for (name, others) in [("teamclaude", "teamrouter"), ("teamrouter", "teamclaude")] {
        std::fs::remove_file(dir.join(&format!("{others}.json"))).ok();
        dir.write(&format!("{name}.json"), "{}");
        let paths = [
            (get_state_path(), format!("{name}.state.json")),
            (get_quota_series_path(), format!("{name}.quota-series.json")),
            (get_usage_db_path(), format!("{name}.usage.db")),
            (get_crash_log_path(), format!("{name}-crash.log")),
            (crate::callback_auth::get_callback_auth_path(), format!("{name}.callback.json")),
            (crate::local_ai::local_ai_home(&get_config_path()), format!("{name}-local-ai")),
            (crate::mitm::ca_cert_path(), "teamclaude-ca.pem".into()),
            (crate::updater::default_cache_file(), "update-check.json".into()),
        ];
        for (path, expected) in paths {
            assert_eq!(path, dir.join(&expected));
        }
    }
}

// js: crash-log.test.js:73
// js: quota-persistence.test.js:274
#[test]
fn the_files_beside_the_config_are_named_after_it() {
    let _env = env::scoped(&[("TEAMCLAUDE_CONFIG", Some("/tmp/somewhere/teamclaude-xyz.json"))]);
    assert_eq!(get_crash_log_path(), PathBuf::from("/tmp/somewhere/teamclaude-xyz-crash.log"));
    assert_eq!(get_state_path(), PathBuf::from("/tmp/somewhere/teamclaude-xyz.state.json"));
    assert_eq!(get_quota_series_path(), PathBuf::from("/tmp/somewhere/teamclaude-xyz.quota-series.json"));
    assert_eq!(get_usage_db_path(), PathBuf::from("/tmp/somewhere/teamclaude-xyz.usage.db"));
    let _env = env::scoped(&[("TEAMCLAUDE_CONFIG", Some("/tmp/odd.conf"))]);
    assert_eq!(get_state_path(), PathBuf::from("/tmp/odd.conf.state"));
    assert_eq!(get_crash_log_path(), PathBuf::from("/tmp/odd.conf-crash.log"));
}

// js: config-missing-accounts.test.js:27
// js: config-missing-accounts.test.js:35
#[test]
fn a_missing_or_wrong_account_list_loads_as_an_empty_one() {
    let home = TempHome::new();
    for raw in [
        json!({"proxy": {"port": 3456}}),
        json!({"proxy": {"port": 3456}, "accounts": null}),
        json!({"proxy": {"port": 3456}, "accounts": {"name": "not-a-list"}}),
    ] {
        home.write_config(&raw);
        let config = load_config().unwrap().unwrap();
        assert_eq!((&config["accounts"], &config["proxy"]["port"]), (&json!([]), &json!(3456)));
    }
}

#[test]
fn a_missing_file_is_none_and_a_broken_one_an_error() {
    let home = TempHome::new();
    assert_eq!(load_config().unwrap(), None);
    home.dir.write("config.json", "{\"accounts\": [");
    assert_eq!(load_config().unwrap_err().name, "SyntaxError");
    home.write_config(&json!({"upstreamProxy": "https://p", "accounts": []}));
    let printed = capture();
    let fatal = load_config().unwrap_err();
    assert_eq!(fatal.exit_code, Some(1));
    assert!(fatal.message.starts_with("Bad proxy setting in ") && fatal.message.contains("\"https\""), "{fatal:?}");
    assert_eq!(printed.text(), format!("[TeamRouter] {}", fatal.message));
}

/// The proxy is for a start and a reload to take up: a slip in it must not cost the running server a rotated token.
#[tokio::test(flavor = "local")]
async fn an_update_goes_through_whatever_the_proxy_setting_says() {
    let home = TempHome::new();
    let in_force = set_upstream_proxy(resolve_upstream_proxy(&json!({"upstreamProxy": "http://old:3128"})).unwrap());
    for written in ["socks5://x:1", "http://new:3128"] {
        home.write_config(&json!({"upstreamProxy": written, "accounts": [{"id": "a", "refreshToken": "rt-old"}]}));
        let printed = capture();
        atomic_config_update(|config, _| {
            config["accounts"][0]["refreshToken"] = json!("rt-new");
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(printed.text(), "");
        let saved = home.read_config();
        assert_eq!(
            (&saved["accounts"][0]["refreshToken"], &saved["upstreamProxy"]),
            (&json!("rt-new"), &json!(written))
        );
        assert_eq!(get_upstream_proxy(), in_force);
    }
    let printed = capture();
    reload_upstream_proxy(&json!({"upstreamProxy": "socks5://x:1"}));
    assert_eq!(get_upstream_proxy(), in_force);
    assert!(printed.text().contains("keeping the current one: unsupported proxy protocol"), "{}", printed.text());
    reload_upstream_proxy(&home.read_config());
    assert_eq!(get_upstream_proxy().proxy.as_ref().unwrap().host, "new");
}

/// Lookups that nobody answers, or logs on a dead mount, can hold every thread the runtime has for blocking work.
#[test]
fn a_save_needs_no_thread_of_the_pool() {
    let dir = TempDir::new();
    let path = dir.join("state.json");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build_local(Default::default())
        .unwrap();
    let (release, held) = std::sync::mpsc::channel::<()>();
    runtime.block_on(async {
        let hanging = tokio::task::spawn_blocking(move || held.recv());
        within("the save", write_json_atomic(&path, &json!({"a": 1}), 0)).await.unwrap();
        assert_eq!(dir.read("state.json"), "{\"a\":1}\n");
        release.send(()).unwrap();
        hanging.await.unwrap().unwrap();
    });
}

#[tokio::test(flavor = "local")]
async fn the_end_of_the_process_waits_for_a_save_that_has_begun() {
    let dir = TempDir::new();
    let path = dir.join("state.json");
    DIRECTORY_SYNC.set(Some(|_| {
        std::thread::sleep(Duration::from_millis(50));
        Ok(())
    }));
    // The caller goes away with the save under way.
    let empty = json!([]);
    let mut save = Box::pin(write_json_atomic(&path, &empty, 0));
    assert!(save.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
    drop(save);
    finish_saves(Duration::from_secs(30));
    assert_eq!(dir.read("state.json"), "[]\n");
}

#[tokio::test(flavor = "local")]
async fn the_first_run_writes_the_defaults_and_unknown_fields_survive_a_rewrite() {
    let home = TempHome::new();
    let printed = capture();
    let created = load_or_create_config().await.unwrap();
    assert!(printed.text().starts_with("Created config at "));
    let text = home.dir.read("config.json");
    assert!(
        text.starts_with("{\n  \"proxy\": {\n    \"port\": 3456,\n    \"apiKey\": \"tc-") && text.ends_with("\n}\n")
    );
    assert_eq!(load_or_create_config().await.unwrap(), created);

    let path = home.dir.join("config.json");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let odd = json!({"future": {"b": 1, "a": [null]}, "accounts": []});
    write_json_atomic(&path, &odd, 2).await.unwrap();
    assert_eq!(home.read_config(), odd);
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::read_dir(home.dir.path()).unwrap().count(), 1, "no temporary file is left");
}

#[tokio::test(flavor = "local")]
async fn a_symlinked_config_stays_a_symlink() {
    let dir = TempDir::new();
    dir.write("dotfiles/real.json", "{}");
    let link = dir.join("config.json");
    std::os::unix::fs::symlink(dir.join("dotfiles/real.json"), &link).unwrap();
    write_json_atomic(&link, &json!({"a": 1}), 0).await.unwrap();
    assert_eq!(dir.read("dotfiles/real.json"), "{\"a\":1}\n");
    assert!(link.is_symlink());
}

// ── Saving ───────────────────────────────────────────────────

fn read(path: &Path) -> Value {
    js::parse_bytes(&std::fs::read(path).unwrap()).unwrap()
}

fn listing(home: &TempHome) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(home.dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

// js: config-atomic-save.test.js:33
#[tokio::test(flavor = "local")]
async fn save_config_writes_the_whole_document_and_no_temporary_file() {
    let home = TempHome::new();
    let mut config =
        json!({"proxy": {"port": 1, "apiKey": "tc-secret"}, "accounts": [{"name": "a", "refreshToken": "rt"}]});
    save_config(&mut config).await.unwrap();
    assert_eq!(home.read_config(), config);
    assert_eq!(listing(&home), ["config.json"]);
    assert_eq!(mode(&get_config_path()), 0o600);
}

// js: config-atomic-save.test.js:43
#[tokio::test(flavor = "local")]
async fn save_config_replaces_a_file_and_tightens_its_mode() {
    let home = TempHome::new();
    let path = home.dir.write("config.json", "{\"old\":true}\n");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    save_config(&mut json!({"fresh": true})).await.unwrap();
    assert_eq!(home.read_config(), json!({"fresh": true}));
    assert_eq!(listing(&home), ["config.json"]);
    assert_eq!(mode(&path), 0o600);
}

// js: config-atomic-save.test.js:54
#[tokio::test(flavor = "local")]
async fn save_state_is_atomic_the_same_way() {
    let home = TempHome::new();
    assert_eq!(load_state().unwrap(), None);
    save_state(&json!({"quota": {"a": 1}})).await.unwrap();
    assert_eq!(load_state().unwrap(), Some(json!({"quota": {"a": 1}})));
    assert_eq!(listing(&home), ["config.state.json"]);
    assert_eq!(mode(&get_state_path()), 0o600);
}

#[tokio::test(flavor = "local")]
async fn a_save_that_cannot_complete_leaves_the_file_and_nothing_beside_it() {
    let home = TempHome::new();
    let target = home.dir.join("taken");
    // A rename cannot put a file over a directory: everything before it has succeeded.
    std::fs::create_dir(&target).unwrap();
    let err = write_json_atomic(&target, &json!({"bad": 1}), 2).await.unwrap_err();
    assert_eq!(err.code(), Some("EISDIR"));
    assert!(err.message.ends_with(&format!(" -> '{}'", target.display())), "{}", err.message);
    assert_eq!(listing(&home), ["taken"]);
}

// js: config-atomic-save.test.js:75
#[tokio::test(flavor = "local")]
async fn what_was_saved_is_loaded() {
    let _home = TempHome::new();
    let mut config = create_default_config();
    config["accounts"] = json!([{"name": "a", "type": "oauth", "accessToken": "at", "refreshToken": "rt"}]);
    save_config(&mut config).await.unwrap();
    let loaded = load_config().unwrap().unwrap();
    assert_eq!(loaded["proxy"]["apiKey"], config["proxy"]["apiKey"]);
    assert_eq!(loaded["accounts"][0]["refreshToken"], json!("rt"));
}

// js: config-atomic-save.test.js:86
#[tokio::test(flavor = "local")]
async fn save_config_follows_a_symlink() {
    let home = TempHome::new();
    let real = home.dir.write("real.json", "{\"old\":true}\n");
    std::os::unix::fs::symlink(&real, get_config_path()).unwrap();
    save_config(&mut json!({"proxy": {"port": 2, "apiKey": "k"}, "accounts": []})).await.unwrap();
    assert!(get_config_path().is_symlink());
    assert_eq!(read(&real)["proxy"]["port"], json!(2));
    assert_eq!(listing(&home), ["config.json", "real.json"]);
}

// js: account-id.test.js:102
#[tokio::test(flavor = "local")]
async fn ids_given_by_a_load_are_written_by_the_next_save() {
    let home = TempHome::new();
    home.write_config(&json!({"accounts": [
        {"name": "a", "type": "apikey", "apiKey": "k-a"},
        {"name": "a", "type": "apikey", "apiKey": "k-b"},
    ]}));
    let mut config = load_config().unwrap().unwrap();
    assert_ne!(config["accounts"][0]["id"], config["accounts"][1]["id"]);
    save_config(&mut config).await.unwrap();
    assert_eq!(home.read_config(), config);
}

// js: config-first-run-proxy.test.js:12
#[test]
fn the_self_proxy_guard_needs_a_config() {
    let get = |name: &str| (name == "HTTPS_PROXY").then(|| "http://127.0.0.1:3456".to_string());
    let with = crate::upstream_proxy::resolve_upstream_proxy_in(&json!({"proxy": {"port": 3456}}), &get).unwrap();
    assert_eq!((with.source.as_str(), with.proxy), ("self", None));
    let without = crate::upstream_proxy::resolve_upstream_proxy_in(&json!({}), &get).unwrap();
    assert_eq!(without.source, "env:HTTPS_PROXY");
    assert!(without.proxy.is_some());
    assert!(crate::upstream_proxy::local_listener(&json!({})).is_none());
}

// js: config-first-run-proxy.test.js:27
#[tokio::test(flavor = "local")]
async fn the_first_run_applies_the_proxy_setting_to_the_config_it_creates() {
    let home = TempHome::new();
    let _env = env::scoped(&[("HTTPS_PROXY", Some("http://127.0.0.1:3456"))]);
    let _printed = capture();
    let config = load_or_create_config().await.unwrap();
    assert!(home.read_config()["proxy"]["port"].is_number() && config["proxy"]["port"].is_number());
    // Resolved against the new config, whose own address that proxy is.
    assert_eq!(crate::upstream_proxy::get_upstream_proxy().source, "self");
}

// js: config-missing-accounts.test.js:44
#[tokio::test(flavor = "local")]
async fn the_save_path_survives_a_config_without_accounts() {
    let home = TempHome::new();
    home.write_config(&json!({"proxy": {"port": 3456}}));
    let memory = json!([{"id": "i1", "name": "a", "type": "apikey", "apiKey": "k"}]);
    atomic_config_update(|disk, _| {
        disk["accounts"] = merge_accounts_for_save(&memory, &[], &disk["accounts"], &HashSet::new());
        Ok(())
    })
    .await
    .unwrap();
    let written = home.read_config();
    assert_eq!((&written["accounts"], &written["proxy"]["port"]), (&memory, &json!(3456)));
}

// js: token-persist-before-publish.test.js:564
#[tokio::test(flavor = "local")]
async fn a_directory_that_cannot_be_synced_is_said_once_and_the_write_counts() {
    let home = TempHome::new();
    home.write_config(&json!({"accounts": [{"id": "a-id", "refreshToken": "rt-old"}]}));
    DIRECTORY_SYNC.set(Some(|_| Err(io::Error::from_raw_os_error(95))));
    let printed = capture();
    for token in ["rt-1", "rt-2"] {
        atomic_config_update(|config, _| {
            config["accounts"][0]["refreshToken"] = json!(token);
            Ok(())
        })
        .await
        .unwrap();
    }
    assert_eq!(home.read_config()["accounts"][0]["refreshToken"], json!("rt-2"));
    let dir = std::fs::canonicalize(home.dir.path()).unwrap();
    assert_eq!(
        printed.lines(),
        [format!(
            "[TeamRouter] Could not sync the directory {} after writing in it (ENOTSUP); the write landed, but may not survive a power loss",
            dir.display()
        )]
    );
    // A filesystem that simply has no such thing says nothing.
    DIRECTORY_SYNC.set(Some(|_| Err(io::Error::from_raw_os_error(22))));
    write_json_atomic(&home.dir.join("sub/other.json"), &json!({}), 0).await.unwrap();
    assert_eq!(printed.lines().len(), 1);
}

// ── Ids of rows ──────────────────────────────────────────────

fn row_ids(config: &Value) -> Vec<String> {
    config["accounts"].as_array().unwrap().iter().map(|a| js::string_of(&a["id"])).collect()
}

// js: config-entry-ids.test.js:30
#[tokio::test(flavor = "local")]
async fn a_row_added_by_an_update_is_written_with_an_id_every_read_sees() {
    let home = TempHome::new();
    home.write_config(&json!({"accounts": [{"id": "first", "name": "a", "type": "apikey", "apiKey": "k1"}]}));
    atomic_config_update(|config, _| {
        config["accounts"].as_array_mut().unwrap().push(json!({"name": "b", "type": "apikey", "apiKey": "k2"}));
        Ok(())
    })
    .await
    .unwrap();
    let ids = row_ids(&home.read_config());
    assert_eq!(ids[0], "first");
    assert!(!ids[1].is_empty() && ids[1] != "null");
    for _ in 0..2 {
        assert_eq!(row_ids(&load_config().unwrap().unwrap()), ids);
    }
}

// js: config-entry-ids.test.js:42
#[tokio::test(flavor = "local")]
async fn a_minted_id_is_written_back() {
    let home = TempHome::new();
    home.write_config(&json!({"accounts": [
        {"id": "first", "name": "a", "type": "apikey", "apiKey": "k1"},
        {"name": "b", "type": "apikey", "apiKey": "k2"},
    ]}));
    let config = load_config_persisting_ids(true).await.unwrap().unwrap();
    let ids = row_ids(&config);
    assert!(!ids[1].is_empty() && ids[1] != "null");
    assert_eq!(row_ids(&home.read_config()), ids);
    assert_eq!(row_ids(&load_config().unwrap().unwrap()), ids);
}

// js: config-entry-ids.test.js:52
#[tokio::test(flavor = "local")]
async fn a_file_with_every_id_is_left_byte_for_byte() {
    let home = TempHome::new();
    let before = "{\"accounts\":[{\"id\":\"x\",\"name\":\"a\",\"type\":\"apikey\",\"apiKey\":\"k1\"}]}";
    home.dir.write("config.json", before);
    load_config_persisting_ids(true).await.unwrap();
    assert_eq!(home.dir.read("config.json"), before);
}

// js: config-entry-ids.test.js:63
#[tokio::test(flavor = "local")]
async fn an_id_two_rows_share_is_written_anew_on_the_second() {
    let home = TempHome::new();
    home.write_config(&json!({"upstreamProxy": false, "accounts": [
        {"id": "same", "name": "a", "type": "apikey", "apiKey": "k1"},
        {"id": "same", "name": "b", "type": "apikey", "apiKey": "k2"},
    ]}));
    let ids = row_ids(&load_config_ensuring_ids().await.unwrap().unwrap());
    assert_eq!(ids[0], "same");
    assert_ne!(ids[1], "same");
    assert_eq!(row_ids(&home.read_config()), ids);
}

// js: config-entry-ids.test.js:73
// js: config-entry-ids.test.js:79
#[tokio::test(flavor = "local")]
async fn ensuring_ids_reads_a_missing_list_as_empty_and_a_missing_file_as_none() {
    let home = TempHome::new();
    assert_eq!(load_config_persisting_ids(true).await.unwrap(), None);
    assert_eq!(load_config_ensuring_ids().await.unwrap(), None);
    home.write_config(&json!({"upstreamProxy": false}));
    assert_eq!(load_config_ensuring_ids().await.unwrap().unwrap()["accounts"], json!([]));
}

// ── The lock file ────────────────────────────────────────────

const LOCK: &str = "config.json.lock";

/// A home with a config, and the lock path beside it.
fn locked_home(wait_ms: Option<&str>) -> (TempHome, PathBuf, env::Scope) {
    let home = TempHome::new();
    home.write_config(&initial());
    let lock = home.dir.join(LOCK);
    let scope = env::scoped(&[("TEAMCLAUDE_CONFIG_LOCK_WAIT_MS", wait_ms)]);
    (home, lock, scope)
}

fn initial() -> Value {
    json!({"proxy": {"port": 1, "apiKey": "tc-test"}, "upstreamProxy": false, "accounts": []})
}

fn record(pid: u32, at: f64) -> String {
    js::stringify(&json!({"pid": pid, "at": at}))
}

/// The pid of a process that has ended and was waited for.
fn dead_pid() -> u32 {
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

/// A live process other than this one.
struct Bystander(std::process::Child);

impl Bystander {
    fn new() -> Self {
        Self(Command::new("sleep").arg("600").spawn().unwrap())
    }
}

impl Drop for Bystander {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn assert_gave_up_once(printed: &Capture, pattern: &str) {
    let lines = printed.lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    let expected = regex_lite::Regex::new(pattern).unwrap();
    assert!(expected.is_match(&lines[0]), "{}", lines[0]);
}

fn age(path: &Path, ms: u64) {
    let old = std::time::SystemTime::now() - std::time::Duration::from_millis(ms);
    File::open(path).unwrap().set_modified(old).unwrap();
}

// js: config-lock-file.test.js:71
#[tokio::test(flavor = "local")]
async fn two_concurrent_updates_both_land() {
    let (home, _, _wait) = locked_home(None);
    let set = |key: &'static str, value: i32| {
        atomic_config_update(move |config, _| {
            config[key] = json!(value);
            Ok(())
        })
    };
    let (first, second) = tokio::join!(set("first", 1), set("second", 2));
    first.unwrap();
    second.unwrap();
    let config = home.read_config();
    assert_eq!((&config["first"], &config["second"]), (&json!(1), &json!(2)));
    assert_eq!(listing(&home), ["config.json"]);
}

// js: config-lock-file.test.js:84
// js: config-lock-file.test.js:297
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_live_holder_is_written_around_after_the_budget_and_never_broken() {
    for old in [60_000.0, 0.0] {
        let (home, lock, _wait) = locked_home(Some("200"));
        let _clock = clock::follow_tokio(1.8e12);
        let body = record(std::process::id(), now_ms() - old);
        std::fs::write(&lock, &body).unwrap();
        let printed = capture();
        let started = now_ms();
        save_config(&mut json!({"fresh": true})).await.unwrap();
        assert!(now_ms() - started > 200.0);
        assert_eq!(home.read_config(), json!({"fresh": true}));
        assert_gave_up_once(
            &printed,
            &format!(
                r"config\.json\.lock is still held by another process after \d+ms; writing the config without it \(pid {}, recorded in it; check what that process is before deleting the file by hand\)$",
                std::process::id()
            ),
        );
        assert_eq!(std::fs::read_to_string(&lock).unwrap(), body);
    }
}

// js: config-lock-file.test.js:98
// js: config-atomic-save.test.js:160
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_fresh_lock_of_a_dead_process_is_broken_at_once() {
    let (home, lock, _wait) = locked_home(None);
    let _clock = clock::follow_tokio(1.8e12);
    std::fs::write(&lock, record(dead_pid(), now_ms())).unwrap();
    let printed = capture();
    let started = now_ms();
    save_config(&mut json!({"fresh": true})).await.unwrap();
    assert_eq!(now_ms(), started, "by its pid, not by its age");
    assert!(printed.lines().is_empty());
    assert_eq!(home.read_config(), json!({"fresh": true}));
    assert_eq!(listing(&home), ["config.json"]);
}

// js: config-lock-file.test.js:120
// js: config-atomic-save.test.js:191
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_live_lock_of_another_process_delays_the_write_until_its_release() {
    let (home, lock, _wait) = locked_home(None);
    let _clock = clock::follow_tokio(1.8e12);
    let holder = Bystander::new();
    std::fs::write(&lock, record(holder.0.id(), now_ms())).unwrap();
    let printed = capture();
    let write = tokio::task::spawn_local(async { save_config(&mut json!({"fresh": true})).await });
    // Longer than a flat cap of 2 s and inside the budget of one holder.
    clock::sleep(5_000.0).await;
    assert!(!write.is_finished());
    assert_eq!(home.read_config(), initial());
    std::fs::remove_file(&lock).unwrap();
    write.await.unwrap().unwrap();
    assert!(printed.lines().is_empty());
    assert_eq!(home.read_config(), json!({"fresh": true}));
    assert_eq!(listing(&home), ["config.json"]);
}

/// Each turn is short of the budget of one holder and all of them together are far over it. The turns are taken on the
/// file alone, as separate processes take them: inside one process its own queue would come first.
// js: config-atomic-save.test.js:132
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_long_queue_that_moves_does_not_time_out() {
    let (home, lock, _wait) = locked_home(None);
    let _clock = clock::follow_tokio(1.8e12);
    let printed = capture();
    let turns = (0..8).map(|i| {
        let (lock, path) = (lock.clone(), get_config_path());
        async move {
            let text = acquire_lock_file(&lock).await.expect("a turn");
            let mut config = read(&path);
            clock::sleep(6_000.0).await;
            config["accounts"].as_array_mut().unwrap().push(json!({"name": format!("acct-{i}")}));
            std::fs::write(&path, js::stringify(&config)).unwrap();
            assert!(remove_if_same(&lock, &text) == Removal::Removed);
        }
    });
    join_all(turns).await;
    assert!(printed.lines().is_empty());
    let mut names: Vec<String> =
        home.read_config()["accounts"].as_array().unwrap().iter().map(|a| js::string_of(&a["name"])).collect();
    names.sort();
    assert_eq!(names, (0..8).map(|i| format!("acct-{i}")).collect::<Vec<_>>());
}

/// Tells the re-run test binary which row to add and to which file.
const UPDATER: &str = "TC_TEST_CONFIG_UPDATER";

/// The same with separate processes through `atomic_config_update`. The turns are short: that a queue outlasts every
/// budget is what the test above shows.
// js: config-atomic-save.test.js:132
#[tokio::test(flavor = "local")]
async fn updates_of_separate_processes_all_land() {
    if let Ok(role) = std::env::var(UPDATER) {
        let (path, name) = role.split_once('|').unwrap();
        let _config = env::scoped(&[("TEAMCLAUDE_CONFIG", Some(path))]);
        atomic_config_update(|config, info| {
            assert!(info.locked);
            std::thread::sleep(std::time::Duration::from_millis(100));
            config["accounts"].as_array_mut().unwrap().push(json!({"name": name}));
            Ok(())
        })
        .await
        .unwrap();
        return;
    }
    let home = TempHome::new();
    let path = home.write_config(&json!({"proxy": {"port": 1}, "accounts": [], "unknown": {"kept": true}}));
    let names: Vec<String> = (0..8).map(|i| format!("acct-{i}")).collect();
    let children = names.iter().map(|name| {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "config::tests::updates_of_separate_processes_all_land", "--test-threads=1"])
            .env(UPDATER, format!("{}|{name}", path.display()))
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap()
    });
    for mut child in children.collect::<Vec<_>>() {
        assert!(child.wait().unwrap().success());
    }
    let config = home.read_config();
    let mut saved: Vec<String> =
        config["accounts"].as_array().unwrap().iter().map(|a| js::string_of(&a["name"])).collect();
    saved.sort();
    assert_eq!((saved, &config["unknown"]), (names, &json!({"kept": true})));
}

// js: config-lock-file.test.js:179
#[tokio::test(flavor = "local")]
async fn the_lock_is_released_after_a_success_and_after_a_failing_updater() {
    let (home, _, _wait) = locked_home(None);
    atomic_config_update(|config, _| {
        config["ok"] = json!(true);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(listing(&home), ["config.json"]);
    let failed = atomic_config_update(|_, _| Err::<(), _>(Error::new("boom"))).await;
    assert_eq!(failed.unwrap_err().message, "boom");
    assert_eq!(listing(&home), ["config.json"]);
    assert_eq!(home.read_config()["ok"], json!(true));
    let printed = capture();
    save_config(&mut json!({"after": true})).await.unwrap();
    assert!(printed.lines().is_empty());
    assert_eq!(home.read_config(), json!({"after": true}));
}

#[tokio::test(flavor = "local")]
async fn an_updater_can_leave_the_file_alone() {
    let (home, _, _wait) = locked_home(None);
    let before = home.dir.read("config.json");
    let config = atomic_config_update(|config, _| {
        config["seen"] = json!(1);
        Ok(Update::Skip)
    });
    assert_eq!(config.await.unwrap()["seen"], json!(1));
    assert_eq!(home.dir.read("config.json"), before);
    assert_eq!(listing(&home), ["config.json"]);
}

/// Rust can drop a future half way, JS cannot: neither the lock nor half an update may stay behind.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_dropped_save_leaves_no_lock_behind() {
    let (home, lock, _wait) = locked_home(None);
    let _clock = clock::follow_tokio(1.8e12);
    let printed = capture();
    // Dropped as the write starts: it is finished all the same, and only then is the lock given up.
    let mut config = json!({"n": 1});
    let mut save = Box::pin(save_config(&mut config));
    assert!((&mut save).now_or_never().is_none());
    assert!(lock.exists());
    drop(save);
    eventually("the write to end", || !lock.exists()).await;
    assert_eq!(home.read_config(), json!({"n": 1}));
    // Dropped while waiting for another holder.
    std::fs::write(&lock, record(std::process::id(), now_ms())).unwrap();
    let mut late = json!({"late": true});
    assert!(clock::with_timeout(100.0, save_config(&mut late)).await.is_none());
    std::fs::remove_file(&lock).unwrap();
    save_config(&mut json!({"n": 2})).await.unwrap();
    assert_eq!(home.read_config(), json!({"n": 2}));
    assert_eq!(listing(&home), ["config.json"]);
    assert!(printed.lines().is_empty());
}

// js: config-lock-file.test.js:196
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_lock_without_a_pid_goes_by_its_age() {
    let (home, lock, _wait) = locked_home(Some("200"));
    let _clock = clock::follow_tokio(1.8e12);
    std::fs::write(&lock, js::stringify(&json!({"at": now_ms() - LOCK_STALE_MS - 1_000.0}))).unwrap();
    {
        let printed = capture();
        save_config(&mut json!({"fresh": true})).await.unwrap();
        assert!(printed.lines().is_empty());
    }
    assert_eq!(home.read_config(), json!({"fresh": true}));
    assert_eq!(listing(&home), ["config.json"]);
    let young = js::stringify(&json!({"at": now_ms()}));
    std::fs::write(&lock, &young).unwrap();
    let printed = capture();
    save_config(&mut json!({"again": true})).await.unwrap();
    assert_gave_up_once(&printed, r"\(no owner pid recorded in it\)$");
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), young);
}

#[test]
fn a_garbled_lock_goes_by_its_file_time() {
    let dir = TempDir::new();
    for text in ["", "{\"pid\":", "[]", "{\"pid\": 1.5}", "{\"pid\": 99999999999}"] {
        let lock = dir.write("lock", text);
        let young = judge_lock_file(&lock).unwrap();
        assert!(!young.stale && young.pid.is_none(), "{text}");
        age(&lock, 60_000);
        assert!(judge_lock_file(&lock).unwrap().stale, "{text}");
    }
    assert!(judge_lock_file(&dir.join("absent")).is_none());
}

// js: config-lock-file.test.js:219
#[tokio::test(flavor = "local")]
async fn a_lock_appears_only_with_its_whole_record() {
    let (home, lock, _wait) = locked_home(None);
    let seen = Rc::new(RefCell::new(Vec::new()));
    let at_link = seen.clone();
    LINK.set(Some(Box::new(move |from, to| {
        assert!(!to.exists());
        at_link.borrow_mut().push(std::fs::read_to_string(from).unwrap());
        None
    })));
    let mut during = String::new();
    atomic_config_update(|_, _| {
        during = std::fs::read_to_string(&lock).unwrap();
        assert_eq!(mode(&lock), 0o600);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(*seen.borrow(), [during.clone()]);
    let record = js::parse(&during).unwrap();
    assert_eq!(record["pid"], json!(std::process::id()));
    assert!(record["at"].is_number());
    assert!(regex_lite::Regex::new("^[0-9a-f]{16}$").unwrap().is_match(record["token"].as_str().unwrap()));
    assert_eq!(listing(&home), ["config.json"]);
}

// js: config-lock-file.test.js:250
#[test]
fn publishing_a_held_lock_fails_and_leaves_the_holder() {
    let (home, lock, _wait) = locked_home(None);
    let body = record(std::process::id(), now_ms());
    std::fs::write(&lock, &body).unwrap();
    assert!(publish_lock_file(&lock, "{\"pid\":1}").unwrap_err().is("EEXIST"));
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), body);
    assert_eq!(listing(&home), ["config.json", LOCK]);
}

// js: config-lock-file.test.js:260
#[test]
fn without_hard_links_the_lock_is_created_exclusively() {
    let (home, lock, _wait) = locked_home(None);
    LINK.set(Some(Box::new(|_, _| Some(Err(io::Error::from_raw_os_error(95))))));
    let text = "{\"pid\":1,\"at\":2,\"token\":\"t\"}";
    publish_lock_file(&lock, text).unwrap();
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), text);
    assert!(publish_lock_file(&lock, "x").unwrap_err().is("EEXIST"));
    assert_eq!(listing(&home), ["config.json", LOCK]);
}

// js: config-lock-file.test.js:645
#[test]
fn a_record_that_cannot_be_written_leaves_no_file() {
    let (home, lock, _wait) = locked_home(None);
    WRITE_ERROR.set(Some(28));
    assert!(publish_lock_file(&lock, "{\"pid\":1}").unwrap_err().is("ENOSPC"));
    assert_eq!(listing(&home), ["config.json"]);
}

// js: config-lock-file.test.js:278
#[tokio::test(flavor = "local")]
async fn release_leaves_a_successors_lock() {
    let (_home, lock, _wait) = locked_home(None);
    let successor = js::stringify(&json!({"pid": std::process::id(), "at": now_ms(), "token": "successor"}));
    let printed = capture();
    atomic_config_update(|_, _| {
        std::fs::write(&lock, &successor).unwrap();
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), successor);
    assert_gave_up_once(&printed, "was replaced while this process held it; left the newer lock in place$");
}

// js: config-lock-file.test.js:320
#[tokio::test(flavor = "local")]
async fn ensuring_ids_takes_no_lock_when_every_row_has_one() {
    let (home, lock, _wait) = locked_home(Some("200"));
    home.write_config(&json!({"proxy": {"port": 1, "apiKey": "tc-test"}, "upstreamProxy": false, "accounts": [
        {"id": "a-id", "name": "a", "type": "apikey", "apiKey": "k"},
    ]}));
    let body = record(std::process::id(), now_ms());
    std::fs::write(&lock, &body).unwrap();
    let printed = capture();
    // Ready without a single wait.
    let config = load_config_ensuring_ids().now_or_never().unwrap().unwrap().unwrap();
    assert_eq!(row_ids(&config), ["a-id"]);
    assert!(printed.lines().is_empty());
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), body);
}

// ── Races between two waiters ────────────────────────────────

/// Run `act` the moment the liveness of `pid` is asked for: the waiter has read the file and not acted on it yet.
fn at_probe(pid: u32, act: impl FnOnce() + 'static) {
    PROBE.set(Some((pid as i32, Box::new(act))));
}

fn probe_reached() -> bool {
    PROBE.with_borrow(Option::is_none)
}

// js: config-lock-file.test.js:334
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_lock_judged_stale_is_not_removed_once_another_waiter_has_it() {
    let (_home, lock, _wait) = locked_home(Some("200"));
    let _clock = clock::follow_tokio(1.8e12);
    let dead = dead_pid();
    std::fs::write(&lock, record(dead, now_ms())).unwrap();
    let winner = Bystander::new();
    let body = record(winner.0.id(), now_ms());
    at_probe(dead, {
        let (lock, body) = (lock.clone(), body.clone());
        move || std::fs::write(&lock, body).unwrap()
    });
    let printed = capture();
    let mut during = String::new();
    atomic_config_update(|_, _| {
        during = std::fs::read_to_string(&lock).unwrap();
        Ok(())
    })
    .await
    .unwrap();
    assert!(probe_reached());
    assert_eq!(during, body);
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), body);
    assert_gave_up_once(&printed, "is still held by another process");
}

// js: config-lock-file.test.js:378
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_guard_left_by_a_crashed_waiter_does_not_block_the_break() {
    let (home, lock, _wait) = locked_home(Some("5000"));
    std::fs::write(&lock, record(dead_pid(), now_ms())).unwrap();
    let guard = home.dir.write("config.json.lock.steal", "");
    age(&guard, 60_000);
    let printed = capture();
    save_config(&mut json!({"fresh": true})).await.unwrap();
    assert!(printed.lines().is_empty());
    assert_eq!(home.read_config(), json!({"fresh": true}));
    assert_eq!(listing(&home), ["config.json"]);
}

// js: config-lock-file.test.js:393
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_stale_lock_that_cannot_be_removed_is_waited_on_not_spun_on() {
    let (home, lock, _wait) = locked_home(Some("200"));
    let _clock = clock::follow_tokio(now_ms());
    home.dir.write("config.json.lock/keep", "");
    age(&lock, 60_000);
    let printed = capture();
    save_config(&mut json!({"fresh": true})).await.unwrap();
    assert_gave_up_once(&printed, "is still held by another process");
    assert_eq!(home.read_config(), json!({"fresh": true}));
    assert!(lock.join("keep").exists());
}

// js: config-lock-file.test.js:410
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_stale_lock_is_left_to_the_waiter_that_holds_the_guard() {
    let (_home, lock, _wait) = locked_home(Some("200"));
    let _clock = clock::follow_tokio(now_ms());
    let dead = dead_pid();
    let body = record(dead, now_ms());
    std::fs::write(&lock, &body).unwrap();
    let guard = PathBuf::from(format!("{}.steal", lock.display()));
    at_probe(dead, move || drop(File::create_new(guard).unwrap()));
    let printed = capture();
    save_config(&mut json!({"fresh": true})).await.unwrap();
    assert!(probe_reached());
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), body);
    assert_gave_up_once(&printed, "is still held by another process");
}

// js: config-lock-file.test.js:438
#[tokio::test(flavor = "local", start_paused = true)]
async fn an_abandoned_guard_is_not_removed_once_another_breaker_has_it() {
    let (_home, lock, _wait) = locked_home(Some("200"));
    let _clock = clock::follow_tokio(now_ms());
    let body = record(dead_pid(), now_ms());
    std::fs::write(&lock, &body).unwrap();
    let guard = PathBuf::from(format!("{}.steal", lock.display()));
    let dead_guard = dead_pid();
    std::fs::write(&guard, record(dead_guard, now_ms())).unwrap();
    let fresh = js::stringify(&json!({"pid": std::process::id(), "at": now_ms(), "token": "other-breaker"}));
    at_probe(dead_guard, {
        let (guard, fresh) = (guard.clone(), fresh.clone());
        move || std::fs::write(&guard, fresh).unwrap()
    });
    let printed = capture();
    save_config(&mut json!({"fresh": true})).await.unwrap();
    assert!(probe_reached());
    assert_gave_up_once(&printed, "is still held by another process");
    assert_eq!(std::fs::read_to_string(&guard).unwrap(), fresh);
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), body);
}

// js: config-lock-file.test.js:673
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_dangling_symlink_at_the_lock_path_is_waited_on() {
    let (home, lock, _wait) = locked_home(Some("100"));
    let _clock = clock::follow_tokio(now_ms());
    let target = home.dir.join("gone-target");
    std::os::unix::fs::symlink(&target, &lock).unwrap();
    let attempts = Rc::new(Cell::new(0));
    let count = attempts.clone();
    LINK.set(Some(Box::new(move |_, _| {
        count.set(count.get() + 1);
        assert!(count.get() < 50, "spinning");
        None
    })));
    let ticks = Rc::new(Cell::new(0));
    let tick = ticks.clone();
    let ticker = clock::set_interval(1.0, move || tick.set(tick.get() + 1));
    let printed = capture();
    save_config(&mut json!({"fresh": true})).await.unwrap();
    ticker.clear();
    assert!(attempts.get() > 1 && ticks.get() > 0);
    assert_gave_up_once(
        &printed,
        r"is still held by another process after \d+ms; writing the config without it \(no owner pid recorded in it\)$",
    );
    assert_eq!(home.read_config(), json!({"fresh": true}));
    assert_eq!(std::fs::read_link(&lock).unwrap(), target);
}

// js: config-lock-file.test.js:629
#[tokio::test(flavor = "local", start_paused = true)]
async fn an_updater_learns_whether_it_runs_under_the_lock() {
    let (_home, lock, _wait) = locked_home(Some("100"));
    let _clock = clock::follow_tokio(now_ms());
    let _printed = capture();
    let mut seen = Vec::new();
    for _ in 0..2 {
        atomic_config_update(|_, info| {
            seen.push(info.locked);
            Ok(())
        })
        .await
        .unwrap();
        std::fs::write(&lock, record(std::process::id(), now_ms())).unwrap();
    }
    assert_eq!(seen, [true, false]);
}

/// A directory nothing can be created in; writable again when dropped.
struct ReadOnly(PathBuf);

impl ReadOnly {
    fn new(dir: &Path) -> Self {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        Self(dir.to_path_buf())
    }
}

impl Drop for ReadOnly {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
    }
}

#[tokio::test(flavor = "local")]
async fn a_lock_that_cannot_be_created_is_done_without() {
    let (home, lock, _wait) = locked_home(None);
    let printed = capture();
    let read_only = ReadOnly::new(home.dir.path());
    if File::create(home.dir.join("probe")).is_ok() {
        return; // root ignores the mode
    }
    assert!(lock_config(&get_config_path()).await.unwrap().file.is_none());
    drop(read_only);
    assert_eq!(
        printed.lines(),
        [format!("[TeamRouter] Cannot create {} (EACCES); writing the config without it", lock.display())]
    );
}

// ── The state persister ──────────────────────────────────────

/// A save that records what it was given and ends when the test says so, with the test's result.
#[derive(Clone, Default)]
struct ScriptedSave {
    written: Rc<RefCell<Vec<Value>>>,
    gates: Rc<RefCell<Vec<oneshot::Sender<Result<()>>>>>,
}

impl ScriptedSave {
    fn function(&self) -> SaveFn {
        let this = self.clone();
        Rc::new(move |state| {
            this.written.borrow_mut().push(state);
            let (tx, rx) = oneshot::channel();
            this.gates.borrow_mut().push(tx);
            Box::pin(async move { rx.await.unwrap_or(Ok(())) })
        })
    }

    fn finish(&self, result: Result<()>) {
        let gate = self.gates.borrow_mut().remove(0);
        gate.send(result).unwrap();
    }
}

// js: affinity-persistence.test.js:614
#[tokio::test(flavor = "local")]
async fn the_state_persister_saves_one_at_a_time_and_the_latest_state() {
    let value = Rc::new(Cell::new(1));
    let save = ScriptedSave::default();
    let read = value.clone();
    let persister =
        StatePersister::with_save(move || json!({"value": read.get()}), save.function(), |err| panic!("{err}"));
    let first = persister.persist();
    value.set(2);
    let pending: Vec<_> = (0..20).map(|_| persister.persist()).collect();
    value.set(3);
    assert_eq!(*save.written.borrow(), [json!({"value": 1})]);
    save.finish(Ok(()));
    first.await;
    assert_eq!(*save.written.borrow(), [json!({"value": 1}), json!({"value": 3})]);
    let mut all = join_all(pending);
    assert!((&mut all).now_or_never().is_none());
    save.finish(Ok(()));
    all.await;
    assert_eq!(save.written.borrow().len(), 2);
}

// js: affinity-persistence.test.js:639
#[tokio::test(flavor = "local")]
async fn a_failed_state_save_is_said_once_and_harms_no_other() {
    let writes = Rc::new(Cell::new(0));
    let errors = Rc::new(RefCell::new(Vec::new()));
    let save = ScriptedSave::default();
    let (count, seen) = (writes.clone(), errors.clone());
    let read = move || {
        count.set(count.get() + 1);
        json!(count.get())
    };
    let persister =
        StatePersister::with_save(read, save.function(), move |err| seen.borrow_mut().push(err.message.clone()));
    let first = persister.persist();
    let second = persister.persist();
    save.finish(Err(Error::new("synthetic disk failure")));
    first.await;
    save.finish(Ok(()));
    second.await;
    let third = persister.persist();
    save.finish(Ok(()));
    third.await;
    assert_eq!(*errors.borrow(), ["synthetic disk failure"]);
    assert_eq!(*save.written.borrow(), [json!(1), json!(2), json!(3)]);
}

// ── The retrying writer ──────────────────────────────────────

fn options(log: &Rc<RefCell<Vec<String>>>) -> RetryOptions<&'static str> {
    let log = log.clone();
    RetryOptions {
        log: Rc::new(move |line| log.borrow_mut().push(line.to_string())),
        ..RetryOptions::new(|key: &&str| (*key).to_string())
    }
}

/// A pause that never ends by itself.
fn forever() -> Rc<dyn Fn(f64) -> LocalBoxFuture<'static, ()>> {
    Rc::new(|_| Box::pin(std::future::pending()))
}

// js: config-lock-file.test.js:467
#[tokio::test(flavor = "local")]
async fn a_failed_write_is_kept_and_lands_on_a_retry() {
    let (home, _, _wait) = locked_home(None);
    let _printed = capture();
    let read_only = Rc::new(RefCell::new(Some(ReadOnly::new(home.dir.path()))));
    if File::create(home.dir.join("probe")).is_ok() {
        return; // root ignores the mode
    }
    let log = Rc::new(RefCell::new(Vec::new()));
    let retries = Rc::new(Cell::new(0));
    let count = retries.clone();
    // The directory becomes writable at the first retry.
    let sleep: Rc<dyn Fn(f64) -> LocalBoxFuture<'static, ()>> = Rc::new(move |ms| {
        assert_eq!(ms, 1_000.0);
        count.set(count.get() + 1);
        read_only.borrow_mut().take();
        Box::pin(async {})
    });
    let writer = RetryingWriter::new(
        |key: &'static str, token: String| {
            Box::pin(async move {
                atomic_config_update(|config, _| {
                    config[key] = json!(token);
                    Ok(())
                })
                .await
                .map(|_| WriteOutcome::Committed)
            })
        },
        RetryOptions { sleep, ..options(&log) },
    );
    let write = writer.write_and_report("refreshToken", |_| "rt-2".into());
    assert_eq!(write.first.await, WriteOutcome::Pending);
    assert_eq!(write.last.await, WriteOutcome::Committed);
    assert_eq!(retries.get(), 1);
    assert_eq!(home.read_config()["refreshToken"], json!("rt-2"));
    let log = log.borrow();
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(log[0].starts_with("[TeamRouter] Could not save refreshToken yet (EACCES: permission denied, open '"));
    assert!(log[0].ends_with("); kept in memory, retrying"));
    assert_eq!(log[1], "[TeamRouter] Saved refreshToken after 1 failed attempt");
}

// js: config-lock-file.test.js:500
#[tokio::test(flavor = "local")]
async fn a_retried_token_write_lands_on_its_baseline_and_not_on_a_new_sign_in() {
    for relogin in [false, true] {
        let (home, _, _wait) = locked_home(None);
        let _printed = capture();
        let row = json!({"id": "acc", "name": "a", "type": "oauth", "accessToken": "at-0", "refreshToken": "rt-0", "expiresAt": 1});
        let mut config = initial();
        config["accounts"] = json!([row]);
        let path = home.write_config(&config);
        // What `teamrouter login` commits under the same id.
        config["accounts"][0]["accessToken"] = json!("at-new");
        config["accounts"][0]["refreshToken"] = json!("rt-relogin");
        let read_only = Rc::new(RefCell::new(Some(ReadOnly::new(home.dir.path()))));
        if File::create(home.dir.join("probe")).is_ok() {
            return; // root ignores the mode
        }
        let sleep: Rc<dyn Fn(f64) -> LocalBoxFuture<'static, ()>> = Rc::new(move |_| {
            read_only.borrow_mut().take();
            if relogin {
                std::fs::write(&path, js::stringify(&config)).unwrap();
            }
            Box::pin(async {})
        });
        let writer = RetryingWriter::new(
            |id: &'static str, pending: PendingRotation| {
                Box::pin(async move {
                    let mut outcome = WriteOutcome::Superseded;
                    atomic_config_update(|config, _| {
                        let rows = config["accounts"].as_array_mut().unwrap();
                        let row = rows.iter_mut().find(|r| r["id"] == json!(id)).unwrap();
                        if !apply_refreshed_tokens(row, &pending) {
                            return Ok(Update::Skip);
                        }
                        outcome = WriteOutcome::Committed;
                        Ok(Update::Write)
                    })
                    .await?;
                    Ok(outcome)
                })
            },
            RetryOptions { sleep, ..options(&Rc::default()) },
        );
        let rotation = PendingRotation {
            tokens: crate::refresh_token_expiry::Tokens {
                access_token: Some("at-1".into()),
                refresh_token: Some("rt-1".into()),
                expires_at: Some(2.0),
                refresh_token_expires_at: None,
            },
            accept: ["rt-0", "rt-1"].map(String::from).into(),
            no_inline: None::<SourceMode>,
        };
        writer.write("acc", |_| rotation).await;
        let on_disk = &home.read_config()["accounts"][0];
        let expected = if relogin { ("rt-relogin", "at-new") } else { ("rt-1", "at-1") };
        assert_eq!(
            (on_disk["refreshToken"].as_str(), on_disk["accessToken"].as_str()),
            (Some(expected.0), Some(expected.1))
        );
    }
}

// js: config-lock-file.test.js:559
#[tokio::test(flavor = "local")]
async fn a_pending_value_its_key_no_longer_wants_is_dropped() {
    let log = Rc::new(RefCell::new(Vec::new()));
    let wanted = Rc::new(Cell::new(true));
    let attempts = Rc::new(Cell::new(0));
    let (keep, unwanted, count) = (wanted.clone(), wanted.clone(), attempts.clone());
    let writer = RetryingWriter::new(
        move |_: &'static str, _: &'static str| {
            count.set(count.get() + 1);
            Box::pin(async { Err(Error::new("EIO")) })
        },
        RetryOptions {
            keep: Rc::new(move |_| keep.get()),
            sleep: Rc::new(move |_| {
                unwanted.set(false);
                Box::pin(async {})
            }),
            ..options(&log)
        },
    );
    assert_eq!(writer.write("acct", |_| "tokens").await, WriteOutcome::Superseded);
    assert_eq!(attempts.get(), 1);
    assert_eq!(log.borrow().last().unwrap(), "[TeamRouter] Dropped the unsaved acct: no longer configured");
    assert!(writer.flush(100.0).await.is_empty());
}

// js: config-lock-file.test.js:574
#[tokio::test(flavor = "local", start_paused = true)]
async fn flush_makes_one_attempt_now_and_names_what_is_left() {
    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        Fail,
        Ok,
        Hang,
    }
    let modes = Rc::new(Cell::new([Mode::Fail; 2]));
    let saved = Rc::new(RefCell::new(Vec::new()));
    let (mode, sink) = (modes.clone(), saved.clone());
    let writer = RetryingWriter::new(
        move |key: &'static str, _: i32| {
            let mode = mode.get()[usize::from(key == "b")];
            let sink = sink.clone();
            Box::pin(async move {
                match mode {
                    Mode::Fail => Err(Error::new("EIO")),
                    Mode::Hang => std::future::pending().await,
                    Mode::Ok => {
                        sink.borrow_mut().push(key);
                        Ok(WriteOutcome::Committed)
                    }
                }
            })
        },
        RetryOptions { sleep: forever(), ..options(&Rc::default()) },
    );
    drop(writer.write("a", |_| 1));
    drop(writer.write("b", |_| 2));
    modes.set([Mode::Ok, Mode::Hang]);
    assert_eq!(writer.flush(50.0).await, ["b"]);
    assert_eq!(*saved.borrow(), ["a"]);
    assert_eq!(writer.pending_keys(), ["b"]);
    assert!(clock::with_timeout(50.0, writer.idle()).await.is_none());
}

// js: config-lock-file.test.js:599
#[tokio::test(flavor = "local")]
async fn the_newest_value_is_written_last_whatever_arrives_mid_write() {
    let persisted = Rc::new(RefCell::new(Vec::new()));
    let gates: Rc<RefCell<Vec<Gate>>> = Rc::default();
    let fail_next = Rc::new(Cell::new(true));
    let (sink, waiting) = (persisted.clone(), gates.clone());
    let writer = RetryingWriter::new(
        move |_: &'static str, value: &'static str| {
            let gate = Gate::new();
            waiting.borrow_mut().push(gate.clone());
            let (sink, fail_next) = (sink.clone(), fail_next.clone());
            Box::pin(async move {
                gate.opened().await;
                if fail_next.replace(false) {
                    return Err(Error::new("busy"));
                }
                sink.borrow_mut().push(value);
                Ok(WriteOutcome::Committed)
            })
        },
        RetryOptions { sleep: Rc::new(|_| Box::pin(async {})), ..options(&Rc::default()) },
    );
    let first = writer.write("a", |pending| {
        assert_eq!(pending, None);
        "v1"
    });
    // During the first attempt, which fails; then during the retry.
    let second = writer.write("a", |pending| {
        assert_eq!(pending, Some(&"v1"));
        "v2"
    });
    gates.borrow()[0].open();
    eventually("a retry", || gates.borrow().len() == 2).await;
    let third = writer.write_and_report("a", |_| "v3");
    gates.borrow()[1].open();
    eventually("the write after it", || gates.borrow().len() == 3).await;
    gates.borrow()[2].open();
    assert_eq!(first.await, WriteOutcome::Coalesced);
    assert_eq!(second.await, WriteOutcome::Committed);
    assert_eq!((third.generation, third.last.await), (3, WriteOutcome::Committed));
    assert_eq!(*persisted.borrow(), ["v2", "v3"]);
    within("the writer to be idle", writer.idle()).await;
}

/// What a caller sees of a value replaced before its turn, and that a new one does not sit out the old one's pause.
#[tokio::test(flavor = "local")]
async fn a_value_replaced_during_a_pause_goes_out_at_once() {
    let ok = Rc::new(Cell::new(false));
    let works = ok.clone();
    let writer = RetryingWriter::new(
        move |_: &'static str, _: i32| {
            let works = works.get();
            Box::pin(async move { if works { Ok(WriteOutcome::CommittedUnlocked) } else { Err(Error::new("EIO")) } })
        },
        RetryOptions { sleep: forever(), ..options(&Rc::default()) },
    );
    let old = writer.write_and_report("a", |_| 1);
    assert_eq!(old.first.now_or_never(), Some(WriteOutcome::Pending), "the first attempt starts with the call");
    ok.set(true);
    let new = writer.write_and_report("a", |_| 2);
    assert_eq!(old.last.now_or_never(), Some(WriteOutcome::Coalesced));
    assert_eq!(within("the new write", new.first).await, WriteOutcome::CommittedUnlocked);
    assert!(writer.pending_keys().is_empty());
}

// js: token-persist-before-publish.test.js:262
#[tokio::test(flavor = "local")]
async fn a_superseded_write_is_not_reported_as_saved() {
    let log = Rc::new(RefCell::new(Vec::new()));
    let fail_first = Cell::new(true);
    let writer = RetryingWriter::new(
        move |_: &'static str, _: &'static str| {
            let failed = fail_first.replace(false);
            Box::pin(async move { if failed { Err(Error::new("EIO")) } else { Ok(WriteOutcome::Superseded) } })
        },
        RetryOptions { sleep: Rc::new(|_| Box::pin(async {})), ..options(&log) },
    );
    let write = writer.write_and_report("a", |_| "v");
    assert_eq!((write.first.await, write.last.await), (WriteOutcome::Pending, WriteOutcome::Superseded));
    assert_eq!(*log.borrow(), ["[TeamRouter] Could not save a yet (EIO); kept in memory, retrying"]);
}
