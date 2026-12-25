//! An edit on disk has to survive the next save, which writes the entry in memory over the row, and the reload of that.

use super::*;

fn entry(extra: Value) -> Value {
    with(&json!({"id": "x", "name": "x@example.com", "type": "apikey", "apiKey": "k"}), extra)
}

/// A login, paired by its account uuid and so across a rename. `None` for a row without a name.
fn oauth(name: Option<&str>, extra: Value) -> Value {
    let row = json!({"id": "x", "name": name, "type": "oauth", "accountUuid": "ux", "orgUuid": "ox", "accessToken": "at",
        "refreshToken": "rt", "expiresAt": now_ms() + HOUR});
    let row = if name.is_none() { without(&row, "name") } else { row };
    with(&row, extra)
}

fn save(config: &Live, am: &AccountManager, disk: &Value) -> Value {
    merge_accounts_for_save(&config.borrow()["accounts"], &am.list(), disk, &HashSet::new())
}

/// Reload `disk` into a server started from `startup`, save, and reload what the save wrote: the row and the account.
/// With `readmit` the entry had no account at the start.
async fn round_trip(startup: Value, disk: Value, readmit: bool) -> (Value, AccountRef) {
    let _quiet = capture();
    let am = manager(&if readmit { json!([]) } else { json!([startup]) });
    let config = live(json!({"accounts": [startup]}));
    let disk = json!([disk]);
    reload(&disk, &config, &am).await;
    let written = save(&config, &am, &disk);
    reload(&written, &config, &am).await;
    (written[0].clone(), am.account(0).unwrap())
}

// js: reload-then-save.test.js:43
// js: reload-then-save.test.js:49
#[tokio::test(flavor = "local")]
async fn enabling_and_disabling_stay() {
    let (written, account) = round_trip(entry(json!({"disabled": true})), entry(json!({})), false).await;
    assert_ne!(written["disabled"], true);
    assert!(!account.borrow().disabled);
    let (written, account) =
        round_trip(entry(json!({"disabled": false})), entry(json!({"disabled": true})), false).await;
    assert_eq!(written["disabled"], true);
    assert!(account.borrow().disabled);
}

// js: reload-then-save.test.js:55
// js: reload-then-save.test.js:61
// js: reload-then-save.test.js:70
// js: reload-then-save.test.js:76
#[tokio::test(flavor = "local")]
async fn numbers_changed_or_removed_stay_so() {
    let (written, account) = round_trip(entry(json!({"priority": 5})), entry(json!({"priority": 1})), false).await;
    assert_eq!((&written["priority"], account.borrow().priority), (&json!(1), 1.0));
    let (written, _) = round_trip(entry(json!({"priority": 5})), entry(json!({})), false).await;
    assert_eq!(written.get("priority"), None);
    let (written, account) =
        round_trip(entry(json!({"displayOrder": 3})), entry(json!({"displayOrder": 0})), false).await;
    assert_eq!((&written["displayOrder"], account.borrow().display_order), (&json!(0), Some(0.0)));
    let (written, account) = round_trip(entry(json!({"displayOrder": 3})), entry(json!({})), false).await;
    assert_eq!((written.get("displayOrder"), account.borrow().display_order), (None, None));
}

// js: reload-then-save.test.js:87
// js: reload-then-save.test.js:96
// js: reload-then-save.test.js:121
// js: reload-then-save.test.js:135
#[tokio::test(flavor = "local")]
async fn a_rename_stays_and_a_missing_name_is_not_one() {
    let old = || oauth(Some("x@example.com"), json!({}));
    for readmit in [false, true] {
        let (written, account) = round_trip(old(), oauth(Some("X1"), json!({})), readmit).await;
        assert_eq!((&written["name"], account.name().as_str()), (&json!("X1"), "X1"));
        let (written, account) = round_trip(old(), oauth(None, json!({})), readmit).await;
        assert_eq!(written["name"], "x@example.com");
        assert!(readmit || account.name() == "x@example.com");
    }
}

// js: reload-then-save.test.js:107
#[tokio::test(flavor = "local")]
async fn a_name_given_in_memory_outlasts_a_reload_of_the_old_file() {
    let disk = json!([oauth(Some("x@example.com"), json!({}))]);
    let (config, am) = running(disk.clone());
    config.borrow_mut()["accounts"][0]["name"] = json!("x@example.com (Org1)");
    reload(&disk, &config, &am).await;
    assert_eq!(entry_names(&config), ["x@example.com (Org1)"]);
    assert_eq!(save(&config, &am, &disk)[0]["name"], "x@example.com (Org1)");
}

// js: reload-then-save.test.js:127
#[tokio::test(flavor = "local")]
async fn settings_stay_when_the_reload_readmits_the_account() {
    let was = oauth(Some("x@example.com"), json!({"priority": 2, "disabled": true}));
    let (written, account) = round_trip(was, oauth(Some("x@example.com"), json!({"priority": 5})), true).await;
    assert_eq!((&written["priority"], written.get("disabled")), (&json!(5), None));
    assert_eq!((account.borrow().priority, account.borrow().disabled), (5.0, false));
}

// js: reload-then-save.test.js:147
#[tokio::test(flavor = "local")]
async fn a_row_paired_by_identity_alone_gives_the_entry_no_settings() {
    let _quiet = capture();
    // One person in two organizations; the second entry has no credential, and names no organization.
    let e1 = json!({"id": "e1", "name": "x@example.com (O1)", "type": "oauth", "accountUuid": "u", "orgUuid": "o1",
        "orgName": "O1", "accessToken": "at1", "refreshToken": "rt1", "expiresAt": now_ms() + HOUR, "priority": 1,
        "routing": "http://127.0.0.1:1111"});
    let e2 = json!({"id": "e2", "name": "x@example.com", "type": "oauth", "accountUuid": "u", "priority": 9});
    let (config, am) = (live(json!({"accounts": [e1, e2]})), manager(&json!([e1])));
    let disk = json!([e2, e1]);
    reload(&disk, &config, &am).await;
    let written = save(&config, &am, &disk);
    let row = |id: &str| written.as_array().unwrap().iter().find(|a| a["id"] == id).unwrap();
    assert_eq!(row("e1")["name"], "x@example.com (O1)");
    assert_eq!((&row("e2")["name"], &row("e2")["priority"]), (&json!("x@example.com"), &json!(9)));
    assert_eq!(row("e2").get("routing"), None);
}
