//! The id a config entry carries (`src/account-id.js`).
//!
//! The config's list and the running accounts are not aligned by position, and two entries can agree on name,
//! organization and credential. So each entry gets an id of its own before anything reads one, never rewritten,
//! and copied onto the account built from it.

use std::collections::HashSet;

use serde_json::Value;

use crate::crypto::random_uuid;

pub fn mint_account_id() -> String {
    random_uuid()
}

/// Give every entry an id no other entry of the list holds. The later one of two duplicates gets a new one: a
/// section copied by hand brings its id along.
pub fn ensure_account_ids(accounts: &mut Value) {
    let mut seen = HashSet::new();
    for account in accounts.as_array_mut().into_iter().flatten() {
        let Some(entry) = account.as_object_mut() else { continue };
        let id = entry.get("id").and_then(Value::as_str).filter(|id| !id.is_empty() && !seen.contains(*id));
        let id = match id {
            Some(id) => id.to_string(),
            None => {
                let minted = mint_account_id();
                entry.insert("id".into(), minted.clone().into());
                minted
            }
        };
        seen.insert(id);
    }
}

/// Whether `ensure_account_ids` would change nothing. A missing list is complete.
pub fn account_ids_complete(accounts: &Value) -> bool {
    let Some(accounts) = accounts.as_array() else { return true };
    let mut seen = HashSet::new();
    accounts
        .iter()
        .filter(|a| crate::js::truthy(a))
        .all(|a| a["id"].as_str().is_some_and(|id| !id.is_empty() && seen.insert(id)))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn ids(accounts: &Value) -> Vec<String> {
        accounts.as_array().unwrap().iter().map(|a| a["id"].as_str().unwrap().to_string()).collect()
    }

    fn with_ids(mut accounts: Value) -> Value {
        ensure_account_ids(&mut accounts);
        accounts
    }

    // js: account-id.test.js:16
    // js: account-id.test.js:23
    #[test]
    fn an_entry_gets_an_id_once() {
        let accounts = with_ids(json!([
            {"name": "a", "type": "apikey", "apiKey": "k"},
            {"id": "kept", "name": "a", "type": "apikey", "apiKey": "k"},
        ]));
        assert!(!ids(&accounts)[0].is_empty());
        assert_eq!(ids(&accounts)[1], "kept");
        assert_eq!(with_ids(accounts.clone()), accounts);
    }

    // js: account-id.test.js:29
    #[test]
    fn a_duplicated_id_is_minted_anew_on_the_later_entry() {
        let accounts = with_ids(json!([
            {"id": "shared", "name": "a", "type": "apikey", "apiKey": "k-a"},
            {"id": "shared", "name": "a", "type": "apikey", "apiKey": "k-b"},
        ]));
        assert_eq!(ids(&accounts)[0], "shared");
        assert_ne!(ids(&accounts)[1], "shared");
    }

    // js: account-id.test.js:40
    #[test]
    fn an_id_that_is_not_a_usable_string_is_replaced() {
        let accounts = with_ids(json!([
            {"id": "", "name": "a", "type": "apikey", "apiKey": "k"},
            {"id": 42, "name": "b", "type": "apikey", "apiKey": "k"},
            {"id": null, "name": "c", "type": "apikey", "apiKey": "k"},
        ]));
        assert_eq!(ids(&accounts).into_iter().collect::<HashSet<_>>().len(), 3);
    }

    // js: account-id.test.js:51
    #[test]
    fn entries_without_ids_come_out_distinct() {
        let accounts = with_ids(json!(vec![json!({"name": "same", "type": "apikey", "apiKey": "k"}); 8]));
        assert_eq!(ids(&accounts).into_iter().collect::<HashSet<_>>().len(), 8);
    }

    // js: account-id.test.js:57
    #[test]
    fn a_missing_or_empty_list_is_not_an_error() {
        for accounts in [json!(null), json!([]), json!([null])] {
            assert_eq!(with_ids(accounts.clone()), accounts);
            assert!(account_ids_complete(&accounts));
        }
    }

    // js: account-id.test.js:63
    #[test]
    fn minted_ids_do_not_repeat() {
        assert_eq!((0..500).map(|_| mint_account_id()).collect::<HashSet<_>>().len(), 500);
    }

    #[test]
    fn completeness_is_what_ensuring_would_not_change() {
        assert!(account_ids_complete(&json!([{"id": "a"}, {"id": "b"}])));
        for accounts in [json!([{"id": "a"}, {"id": "a"}]), json!([{}]), json!([{"id": ""}])] {
            assert!(!account_ids_complete(&accounts), "{accounts}");
        }
    }
}
