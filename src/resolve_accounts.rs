//! From config entries to the accounts the manager is built from (`src/resolve-accounts.js`).

use serde_json::{Value, json};

use crate::codex_auth::{self, DEFAULT_CODEX_CREDENTIALS_PATH, import_codex_credentials};
use crate::error::Result;
use crate::js::{string_of, truthy};
use crate::oauth::{self, ImportOptions, import_credentials};
use crate::provider::{Provider, provider_of};
use crate::refresh_token_expiry::set_refresh_token_expiry;
use crate::{console_error, console_log};

/// Lay imported credentials over a row. They win even by what they do not have: a field of `fields` the file does not
/// state is taken off, so that a new token never keeps an old one's.
pub(crate) fn overlay_credentials(row: &mut Value, creds: &Value, fields: &[&str]) {
    let Some(map) = row.as_object_mut() else { return };
    for key in fields {
        match creds.get(key) {
            Some(value) => map.insert((*key).into(), value.clone()),
            None => map.shift_remove(*key),
        };
    }
}

/// The accounts that can serve: `importFrom` entries with the credentials read from their file, entries without a
/// usable credential dropped with a line. Everything else on an entry is carried through as it is; an import supplies
/// only the credentials.
pub async fn resolve_accounts(config: &Value) -> Vec<Value> {
    let mut accounts = Vec::new();
    for entry in config["accounts"].as_array().into_iter().flatten() {
        // The managed local instance has a key per launch, so its entry carries none, and is an API-key account to all.
        if entry["localAI"] == Value::Bool(true) {
            let mut account = entry.clone();
            account["type"] = json!("apikey");
            accounts.push(account);
            continue;
        }
        let name = string_of(&entry["name"]);
        match entry["type"].as_str() {
            Some("oauth") => {
                let codex = provider_of(entry) == Provider::Codex;
                let from = &entry["importFrom"];
                let has_token = truthy(&entry["accessToken"]);
                let from = if truthy(from) {
                    string_of(from)
                } else if has_token {
                    accounts.push(entry.clone());
                    continue;
                } else if codex {
                    // A default, not an override: that file holds one ChatGPT login, and over an account with a
                    // credential of its own it would turn every Codex row into that login.
                    DEFAULT_CODEX_CREDENTIALS_PATH.into()
                } else {
                    console_error!("No token for \"{name}\", skipping");
                    continue;
                };
                match import_row(entry, &from, codex).await {
                    Ok(Some(row)) => {
                        accounts.push(row);
                        console_log!("Imported \"{name}\" from {from}");
                    }
                    // As unusable as a missing file.
                    Ok(None) => console_error!("No token in {from} for \"{name}\", skipping"),
                    Err(err) => console_error!("Failed to import \"{name}\": {}", err.message),
                }
            }
            Some("apikey") if truthy(&entry["apiKey"]) => accounts.push(entry.clone()),
            _ => {}
        }
    }
    accounts
}

/// `entry` with the credentials of a file; `None` when that has no token.
async fn import_row(entry: &Value, from: &str, codex: bool) -> Result<Option<Value>> {
    let (creds, fields) = if codex {
        (import_codex_credentials(from, None)?, &codex_auth::IMPORTED_FIELDS)
    } else {
        (import_credentials(from, &ImportOptions::default()).await?, &oauth::IMPORTED_FIELDS)
    };
    if !truthy(&creds["accessToken"]) {
        return Ok(None);
    }
    let mut row = entry.clone();
    overlay_credentials(&mut row, &creds, fields);
    // The date is the file's too: one kept from an earlier token says nothing of these.
    set_refresh_token_expiry(&mut row, creds["refreshTokenExpiresAt"].as_f64());
    Ok(Some(row))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::capture;
    use crate::support::{TempDir, TempHome};

    fn names(accounts: &[Value]) -> Vec<&str> {
        accounts.iter().map(|a| a["name"].as_str().unwrap()).collect()
    }

    /// A Claude Code credentials file and its path.
    fn creds_file(dir: &TempDir, data: Value) -> String {
        let text = crate::js::stringify(&json!({"claudeAiOauth": data}));
        dir.write("creds.json", text).to_string_lossy().into_owned()
    }

    async fn resolve(accounts: Value) -> Vec<Value> {
        resolve_accounts(&json!({"accounts": accounts})).await
    }

    // js: resolve-accounts.test.js:30
    #[tokio::test(flavor = "local")]
    async fn an_import_keeps_every_field_that_is_no_credential() {
        let dir = TempDir::new();
        let path = creds_file(&dir, json!({"accessToken": "tok", "refreshToken": "ref", "expiresAt": 1.9e12}));
        let entry = json!({
            "name": "work", "type": "oauth", "importFrom": path, "disabled": true, "priority": 3,
            "upstream": "https://api.deepseek.com/anthropic",
            "modelMap": {"claude-sonnet-4-6": "deepseek-v4-pro"}, "models": ["deepseek-v4-pro"], "orgUuid": "org-1",
        });
        let printed = capture();
        let accounts = resolve(json!([entry])).await;
        let mut expected = entry;
        expected["accessToken"] = json!("tok");
        expected["refreshToken"] = json!("ref");
        expected["expiresAt"] = json!(1_900_000_000_000_i64);
        assert_eq!(accounts, [expected]);
        assert_eq!(printed.lines(), [format!("Imported \"work\" from {path}")]);
    }

    // js: resolve-accounts.test.js:67
    #[tokio::test(flavor = "local")]
    async fn imported_credentials_win_over_the_entrys_own() {
        let dir = TempDir::new();
        let _printed = capture();
        let path = creds_file(&dir, json!({"accessToken": "new", "refreshToken": "new-ref", "expiresAt": 2}));
        let old = json!({"name": "a", "type": "oauth", "importFrom": path, "accessToken": "old", "refreshToken": "old-ref", "expiresAt": 1, "refreshTokenExpiresAt": 1.8e12});
        let accounts = resolve(json!([old])).await;
        assert_eq!(
            accounts,
            [
                json!({"name": "a", "type": "oauth", "importFrom": path, "accessToken": "new", "refreshToken": "new-ref", "expiresAt": 2})
            ]
        );
        // Also by what they lack: the old refresh token is not the new access token's.
        let path = creds_file(&dir, json!({"accessToken": "bare"}));
        let accounts = resolve(json!([old])).await;
        assert_eq!(accounts, [json!({"name": "a", "type": "oauth", "importFrom": path, "accessToken": "bare"})]);
    }

    // js: resolve-accounts.test.js:85
    // js: resolve-accounts.test.js:101
    #[tokio::test(flavor = "local")]
    async fn a_file_without_a_token_or_none_at_all_drops_only_its_account() {
        let dir = TempDir::new();
        let path = creds_file(&dir, json!({"refreshToken": "r"}));
        let printed = capture();
        let accounts = resolve(json!([
            {"name": "broken", "type": "oauth", "importFrom": path},
            {"name": "gone", "type": "oauth", "importFrom": "/nonexistent/creds.json"},
            {"name": "fine", "type": "apikey", "apiKey": "sk-1"},
            {"name": "direct", "type": "oauth", "accessToken": "tok"},
        ]))
        .await;
        assert_eq!(names(&accounts), ["fine", "direct"]);
        assert_eq!(
            printed.lines(),
            [
                format!("No token in {path} for \"broken\", skipping"),
                "Failed to import \"gone\": ENOENT: no such file or directory, open '/nonexistent/creds.json'".into(),
            ]
        );
    }

    // js: resolve-accounts.test.js:113
    #[tokio::test(flavor = "local")]
    async fn accounts_with_their_own_credential_pass_as_they_are() {
        let printed = capture();
        let oauth = json!({"name": "oauth", "type": "oauth", "accessToken": "tok", "disabled": true, "priority": 2});
        let key = json!({"name": "key", "type": "apikey", "apiKey": "sk-1", "models": ["glm-4"]});
        let accounts = resolve(json!([
            oauth, key, {"name": "no-token", "type": "oauth"}, {"name": "no-key", "type": "apikey"},
            {"name": "local", "localAI": true},
        ]))
        .await;
        assert_eq!(accounts, [oauth, key, json!({"name": "local", "localAI": true, "type": "apikey"})]);
        assert_eq!(printed.lines(), ["No token for \"no-token\", skipping"]);
    }

    // js: resolve-accounts.test.js:141
    // js: resolve-accounts.test.js:164
    #[tokio::test(flavor = "local")]
    async fn a_codex_account_takes_the_cli_login_only_without_one_of_its_own() {
        let home = TempHome::new();
        let printed = capture();
        let own = json!({"name": "second@example.com", "type": "oauth", "provider": "codex", "accessToken": "own-access", "refreshToken": "own-refresh", "accountId": "own-account-id", "expiresAt": 1.9e12});
        assert_eq!(resolve(json!([own])).await, [own]);

        let tokens = r#"{"tokens": {"access_token": "cli-access", "refresh_token": "cli-refresh", "account_id": "cli-account-id"}}"#;
        let elsewhere = home.dir.write("auth.json", tokens).to_string_lossy().into_owned();
        home.dir.write(".codex/auth.json", tokens.replace("cli-", "home-"));
        let accounts = resolve(json!([
            {"name": "first@example.com", "type": "oauth", "provider": "codex", "importFrom": elsewhere},
            {"name": "bare", "type": "oauth", "provider": "codex"},
        ]))
        .await;
        for (account, prefix) in accounts.iter().zip(["cli", "home"]) {
            for (key, suffix) in [("accessToken", "access"), ("refreshToken", "refresh"), ("accountId", "account-id")] {
                assert_eq!(account[key], json!(format!("{prefix}-{suffix}")));
            }
        }
        assert_eq!(printed.lines()[1], "Imported \"bare\" from ~/.codex/auth.json");
    }

    // js: account-id.test.js:70
    // js: account-id.test.js:84
    #[tokio::test(flavor = "local")]
    async fn an_entrys_id_reaches_the_account_built_from_it() {
        use crate::account_manager::{AccountManager, ManagerOptions};
        let dir = TempDir::new();
        let _printed = capture();
        let path = creds_file(&dir, json!({"accessToken": "at", "refreshToken": "rt", "expiresAt": 9000}));
        let mut entries = json!([
            {"name": "a", "type": "apikey", "apiKey": "k-a"},
            {"name": "delegated", "type": "oauth", "importFrom": path},
        ]);
        crate::account_id::ensure_account_ids(&mut entries);
        let resolved = resolve(entries.clone()).await;
        assert_eq!(resolved[1]["accessToken"], json!("at"));
        let manager = AccountManager::new(&resolved, json!(0.98), ManagerOptions::default());
        for (i, account) in manager.list().iter().enumerate() {
            assert_eq!(account.borrow().id.as_deref(), entries[i]["id"].as_str());
        }
    }
}
