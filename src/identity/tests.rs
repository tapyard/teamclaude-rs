use super::*;
use crate::account_manager::{AccountManager, ManagerOptions};

fn list(rows: Value) -> Vec<Value> {
    rows.as_array().unwrap().clone()
}

/// `findUpsertTarget` as an index, -1 for a new entry.
fn target(accounts: &Value, incoming: &Value) -> i64 {
    find_upsert_target(accounts.as_array().unwrap(), incoming).map_or(-1, |i| i as i64)
}

// js: identity.test.js:18
#[test]
fn the_organization_is_its_uuid_else_its_name() {
    assert_eq!(org_key(&json!({"orgUuid": "u1", "orgName": "Acme"})), Some("u1"));
    assert_eq!(org_key(&json!({"orgName": "Acme"})), Some("Acme"));
    assert_eq!(org_key(&json!({})), None);
    assert_eq!(org_key(&json!(null)), None);
}

// js: identity.test.js:25
// js: identity.test.js:31
// js: identity.test.js:37
// js: identity.test.js:43
// js: identity.test.js:49
// js: identity.test.js:78
#[test]
fn an_identity_is_a_person_in_an_organization() {
    for (a, b, same) in [
        (json!({"accountUuid": "p1", "orgUuid": "o1"}), json!({"accountUuid": "p1", "orgUuid": "o1"}), true),
        (json!({"accountUuid": "p1", "orgUuid": "o1"}), json!({"accountUuid": "p1", "orgUuid": "o2"}), false),
        (json!({"accountUuid": "p1", "orgUuid": "o1"}), json!({"accountUuid": "p2", "orgUuid": "o1"}), false),
        // An entry that never stored its organization takes the one a login brings.
        (
            json!({"accountUuid": "p1", "name": "a@x.com"}),
            json!({"accountUuid": "p1", "orgUuid": "o1", "name": "a@x.com"}),
            true,
        ),
        (json!({"accountUuid": "p1", "orgName": "Acme"}), json!({"accountUuid": "p1", "orgName": "Personal"}), false),
        (json!({"accountUuid": "p1", "orgName": "Acme"}), json!({"accountUuid": "p1", "orgName": "Acme"}), true),
        // Without a UUID, the name.
        (json!({"name": "k1"}), json!({"name": "k1"}), true),
        (json!({"name": "k1"}), json!({"name": "k2"}), false),
    ] {
        assert_eq!(same_identity(&a, &b), same, "{a} {b}");
    }
}

// js: identity.test.js:60
#[test]
fn an_old_entry_and_two_organizations_added_in_turn_are_two_accounts() {
    let mut accounts = list(json!([{"accountUuid": "p1", "name": "a@x.com"}]));
    let first = json!({"accountUuid": "p1", "orgUuid": "o1", "name": "a@x.com"});
    assert!(same_identity(&accounts[0], &first));
    accounts[0]["orgUuid"] = json!("o1");
    let second = json!({"accountUuid": "p1", "orgUuid": "o2", "name": "a@x.com"});
    assert!(!accounts.iter().any(|a| same_identity(a, &second)));
}

// js: identity.test.js:83
#[test]
fn the_email_is_the_name_without_the_organization() {
    for (name, email) in [
        ("a@x.com (Acme)", "a@x.com"),
        ("a@x.com", "a@x.com"),
        ("a@x.com (A) (B)", "a@x.com"),
        ("a@x.com (A) b", "a@x.com (A) b"),
        ("(x)", "(x)"),
    ] {
        assert_eq!(email_of(&json!({"name": name})), email);
    }
    assert_eq!(email_of(&json!({})), "");
}

// js: identity.test.js:96
// js: identity.test.js:102
// js: identity.test.js:107
// js: identity.test.js:113
// js: identity.test.js:117
#[test]
fn a_query_is_a_name_or_an_email_narrowed_by_organization() {
    let accounts = list(json!([
        {"name": "a@x.com (Acme)", "accountUuid": "p1", "orgUuid": "o-acme", "orgName": "Acme"},
        {"name": "a@x.com (Personal)", "accountUuid": "p1", "orgUuid": "o-pers", "orgName": "Personal"},
        {"name": "b@y.com", "accountUuid": "p2", "orgUuid": "o-b", "orgName": "BizCo"},
    ]));
    let found = |query, org| -> Vec<&str> {
        match_accounts(&accounts, query, org).into_iter().filter_map(|a| a["orgName"].as_str()).collect()
    };
    assert_eq!(found("a@x.com (Acme)", None), ["Acme"]);
    assert_eq!(found("a@x.com", None), ["Acme", "Personal"]);
    assert_eq!(found("a@x.com", Some("Personal")), ["Personal"]);
    assert_eq!(found("a@x.com", Some("o-acme")), ["Acme"]);
    assert_eq!(found("a@x.com", Some("o-ac")), ["Acme"]);
    assert_eq!(found("b@y.com", None), ["BizCo"]);
    assert!(found("nobody@z.com", None).is_empty());
}

// js: identity.test.js:127
// js: identity.test.js:135
// js: identity.test.js:145
// js: identity.test.js:150
// js: identity.test.js:157
// js: identity.test.js:265
// js: identity.test.js:273
// js: identity.test.js:280
// js: identity.test.js:315
// js: identity.test.js:329
// js: identity.test.js:337
#[test]
fn a_login_updates_the_entry_the_evidence_names() {
    for (accounts, incoming, expected) in [
        // One person's second organization is a new entry, though the name is the same.
        (
            json!([{"name": "a@x.com", "accountUuid": "u1", "orgUuid": "o-personal", "orgName": "Personal"}]),
            json!({"name": "a@x.com", "accountUuid": "u1", "orgUuid": "o-acme", "orgName": "Acme"}),
            -1,
        ),
        (
            json!([
                {"name": "a@x.com (Personal)", "accountUuid": "u1", "orgUuid": "o-personal"},
                {"name": "a@x.com (Acme)", "accountUuid": "u1", "orgUuid": "o-acme"},
            ]),
            json!({"name": "a@x.com", "accountUuid": "u1", "orgUuid": "o-acme"}),
            1,
        ),
        // An entry that never stored its organization is filled in, not doubled.
        (
            json!([{"name": "a@x.com", "accountUuid": "u1"}]),
            json!({"name": "a@x.com", "accountUuid": "u1", "orgUuid": "o-acme"}),
            0,
        ),
        (json!([{"name": "a@x.com"}]), json!({"name": "a@x.com", "accountUuid": null}), 0),
        (
            json!([{"name": "shared", "accountUuid": "u1", "orgUuid": "o1"}]),
            json!({"name": "shared", "accountUuid": "u2", "orgUuid": "o2"}),
            -1,
        ),
        // The UUID wins over an earlier namesake without one, which is taken only when nothing better is there.
        (
            json!([{"name": "a@x.com"}, {"name": "a@x.com", "accountUuid": "u1", "orgUuid": "o1"}]),
            json!({"name": "a@x.com", "accountUuid": "u1", "orgUuid": "o1"}),
            1,
        ),
        (json!([{"name": "a@x.com"}]), json!({"name": "a@x.com", "accountUuid": "u1", "orgUuid": "o1"}), 0),
        (
            json!([
                {"name": "a@x.com", "accountUuid": "u1", "orgUuid": "o-personal"},
                {"name": "a@x.com", "accountUuid": "u1", "orgUuid": "o-acme"},
            ]),
            json!({"name": "a@x.com", "accountUuid": "u1", "orgUuid": "o-acme"}),
            1,
        ),
        // And an organization that matches wins over an earlier entry that names none, by UUID or by name.
        (
            json!([{"name": "a@x.com", "accountUuid": "u1"}, {"name": "a@x.com", "accountUuid": "u1", "orgUuid": "o2"}]),
            json!({"name": "a@x.com", "accountUuid": "u1", "orgUuid": "o2"}),
            1,
        ),
        (
            json!([{"name": "a@x.com", "accountUuid": "u1"}, {"name": "a@x.com", "accountUuid": "u1", "orgName": "Acme"}]),
            json!({"name": "a@x.com", "accountUuid": "u1", "orgName": "Acme"}),
            1,
        ),
        (
            json!([
                {"name": "a@x.com", "accountUuid": "u1"},
                {"name": "a@x.com", "accountUuid": "u1", "orgUuid": "o-other"},
            ]),
            json!({"name": "a@x.com", "accountUuid": "u1", "orgUuid": "o2"}),
            0,
        ),
        (
            json!([{"name": "a@x.com", "accountUuid": "u1", "orgUuid": "o1"}]),
            json!({"name": "b@x.com", "accountUuid": "u2", "orgUuid": "o2"}),
            -1,
        ),
    ] {
        assert_eq!(target(&accounts, &incoming), expected, "{accounts} {incoming}");
    }
}

// js: identity.test.js:165
#[test]
fn an_oauth_login_never_lands_on_an_api_key_entry_of_its_name() {
    let mut accounts = json!([{"id": "k", "name": "work", "type": "apikey", "apiKey": "sk-ant-api03-made-up"}]);
    for incoming in [
        json!({"name": "work", "type": "oauth"}),
        json!({"name": "work", "type": "oauth", "accountUuid": "u1", "orgUuid": "o1"}),
        json!({"name": "work", "type": "oauth", "longLived": true}),
    ] {
        assert_eq!(target(&accounts, &incoming), -1, "{incoming}");
    }
    assert!(api_key_named(accounts.as_array().unwrap(), "work").is_some());
    accounts.as_array_mut().unwrap().push(json!({"id": "o", "name": "work", "type": "oauth"}));
    assert_eq!(target(&accounts, &json!({"name": "work", "type": "oauth"})), 1);
    assert!(api_key_named(accounts.as_array().unwrap(), "other").is_none());
}

// js: identity.test.js:175
#[test]
fn what_is_unknown_is_never_different() {
    let different = |a, b| distinct_accounts(&a, &b);
    assert!(!different(json!({"name": "a"}), json!({"name": "a", "accountUuid": "u1"})));
    assert!(!different(json!({"accountUuid": "u1"}), json!({"accountUuid": "u1", "orgUuid": "o1"})));
    assert!(different(json!({"accountUuid": "u1", "orgUuid": "o1"}), json!({"accountUuid": "u1", "orgUuid": "o2"})));
}

// js: identity.test.js:181
// js: identity.test.js:189
// js: identity.test.js:206
#[test]
fn an_account_is_saved_when_it_is_known_or_named_and_not_refused() {
    let error = |text: &str, status: Value| json!({"error": text, "status": status});
    for (profile, unnamed, named) in [
        (json!(null), false, true),
        (json!({"error": "expired token"}), false, true),
        (json!({"error": "offline"}), false, true),
        (json!({}), false, true),
        (json!({"email": "account@example.com"}), true, true),
        (json!({"accountUuid": "account-uuid"}), true, true),
        // Unreachable is not refused, and neither is the 403 of a region.
        (error("HTTP 503", json!(503)), false, true),
        (error("getaddrinfo ENOTFOUND", json!(null)), false, true),
        (error("HTTP 500", json!(500)), false, true),
        (error("HTTP 403: Request not allowed", json!(403)), false, true),
        // A token upstream has refused, whatever else the answer holds.
        (error("HTTP 401", json!(401)), false, false),
        (json!({"email": "a@example.com", "status": 401}), false, false),
    ] {
        assert_eq!(can_upsert_oauth_account(&profile, false), unnamed, "{profile}");
        assert_eq!(can_upsert_oauth_account(&profile, true), named, "{profile}");
    }
    assert!(is_token_rejection(&error("HTTP 401", json!(401))));
    for profile in [error("HTTP 403: Request not allowed", json!(403)), json!({"error": "HTTP 401"}), json!(null)] {
        assert!(!is_token_rejection(&profile), "{profile}");
    }
}

// js: identity.test.js:222
#[test]
fn fields_a_profile_lacks_do_not_erase_the_stored_ones() {
    assert!(oauth_identity_fields(&json!({"error": "offline", "accountUuid": "x"})).is_empty());
    assert!(oauth_identity_fields(&json!({"email": "account@example.com"})).is_empty());
    let full = json!({"accountUuid": "new-account", "orgUuid": "new-org", "orgName": "New Example"});
    assert_eq!(Value::Object(oauth_identity_fields(&full)), full);
}

// js: identity.test.js:244
// js: identity.test.js:257
#[test]
fn an_update_keeps_the_entrys_id_and_name() {
    let prev = json!({"id": "entry-0", "name": "chosen-name", "type": "oauth", "accessToken": "old", "importFrom": "~/creds.json"});
    let incoming = json!({"name": "profile@example.com", "type": "oauth", "accessToken": "fresh", "accountUuid": "u1"});
    assert_eq!(
        update_account_entry(&prev, &incoming),
        json!({"id": "entry-0", "name": "chosen-name", "type": "oauth", "accessToken": "fresh", "importFrom": "~/creds.json", "accountUuid": "u1"})
    );
    let merged =
        update_account_entry(&json!({"id": "entry-0", "name": "a"}), &json!({"id": "minted-elsewhere", "name": "a"}));
    assert_eq!(merged["id"], json!("entry-0"));
    assert_eq!(update_account_entry(&json!({"name": "a"}), &json!({"id": "x"})).get("id"), None);
}

// js: oauth-long-lived.test.js:229
// js: oauth-long-lived.test.js:239
#[test]
fn the_long_lived_mark_follows_the_token() {
    let file = "~/.claude/.credentials.json";
    let prev = json!({"id": "e", "name": "a@example.com", "type": "oauth", "importFrom": file, "accessToken": "at-old", "refreshToken": "rt-old"});
    let merged = update_account_entry(
        &prev,
        &json!({"type": "oauth", "accessToken": "at-long", "expiresAt": 1, "longLived": true}),
    );
    assert_eq!(merged.get("importFrom"), None);
    assert_eq!((&merged["longLived"], &merged["accessToken"]), (&json!(true), &json!("at-long")));

    let prev = json!({"id": "e", "name": "a@example.com", "type": "oauth", "importFrom": file, "accessToken": "at-long", "longLived": true});
    let merged = update_account_entry(
        &prev,
        &json!({"type": "oauth", "accessToken": "at-new", "refreshToken": "rt-new", "expiresAt": 1}),
    );
    assert_eq!(merged.get("longLived"), None);
    assert_eq!(merged["importFrom"], json!(file));
}

// js: identity.test.js:293
// js: identity.test.js:301
#[test]
fn an_organization_is_compared_by_uuid_when_both_have_one_else_by_name() {
    for (a, b, same) in [
        (json!({"orgUuid": "O", "orgName": "Acme"}), json!({"orgUuid": "O", "orgName": "Acme Renamed"}), Some(true)),
        (json!({"orgUuid": "O1", "orgName": "Acme"}), json!({"orgUuid": "O2", "orgName": "Acme"}), Some(false)),
        (json!({"orgUuid": "O", "orgName": "Acme"}), json!({"orgName": "Acme"}), Some(true)),
        (json!({"orgUuid": "O", "orgName": "Acme"}), json!({"orgName": "Other"}), Some(false)),
        (json!({}), json!({"orgUuid": "O"}), None),
        (json!(null), json!(null), None),
    ] {
        assert_eq!(same_org(&a, &b), same, "{a} {b}");
    }
    let by_uuid = json!({"accountUuid": "u1", "orgUuid": "O"});
    let by_name = json!({"accountUuid": "u1", "orgName": "Acme"});
    assert_eq!(same_org(&by_uuid, &by_name), None);
    assert!(same_identity(&by_uuid, &by_name) && !distinct_accounts(&by_uuid, &by_name));
}

// js: identity.test.js:347
#[test]
fn an_account_names_its_own_row_among_one_persons_two() {
    let rows = list(json!([
        {"id": "i-personal", "name": "a@x.com", "type": "oauth", "accountUuid": "u1", "orgUuid": "o-personal", "accessToken": "p"},
        {"id": "i-acme", "name": "a@x.com", "type": "oauth", "accountUuid": "u1", "orgUuid": "o-acme", "accessToken": "a"},
    ]));
    let manager = AccountManager::new(&rows, json!(0.98), ManagerOptions::default());
    let acme = manager.list().into_iter().find(|a| a.borrow().org_uuid.as_deref() == Some("o-acme")).unwrap();
    assert_eq!(acme.borrow().id.as_deref(), Some("i-acme"));
    assert_eq!(rows.iter().position(|r| AccountRecord::id(r) == acme.borrow().id.as_deref()), Some(1));
}

// js: identity.test.js:362
// js: identity.test.js:371
// js: identity.test.js:377
// js: identity.test.js:385
// js: identity.test.js:395
#[test]
fn a_sign_in_renews_an_entry_it_would_land_on_or_cannot_be_told_from() {
    let matches =
        |accounts: Value, index, incoming: Value| sign_in_matches_entry(accounts.as_array().unwrap(), index, &incoming);
    let sign_in = |name: &str, person: &str, org: &str| json!({"name": name, "type": "oauth", "accountUuid": person, "orgUuid": org});
    let two = json!([
        {"name": "home", "type": "oauth", "accountUuid": "p1", "orgUuid": "o1"},
        {"name": "work", "type": "oauth", "accountUuid": "p1", "orgUuid": "o2"},
    ]);
    assert!(matches(two.clone(), 1, sign_in("a@x.com", "p1", "o2")));
    assert!(matches(two, 0, sign_in("a@x.com", "p1", "o1")));
    let one = json!([{"name": "work", "type": "oauth", "accountUuid": "p1", "orgUuid": "o1"}]);
    assert!(!matches(one.clone(), 0, sign_in("e@x.com", "p2", "o1")));
    assert!(!matches(one, 0, sign_in("a@x.com", "p1", "o9")));
    let held = json!([
        {"name": "legacy", "type": "oauth"},
        {"name": "other", "type": "oauth", "accountUuid": "p2", "orgUuid": "o2"},
    ]);
    assert!(!matches(held, 0, sign_in("e@x.com", "p2", "o2")));
    let vague = json!([
        {"name": "legacy", "type": "oauth"},
        {"name": "old-org", "type": "oauth", "accountUuid": "p3", "orgName": "Acme"},
    ]);
    assert!(matches(vague.clone(), 0, sign_in("n@x.com", "p9", "o9")));
    assert!(matches(vague, 1, sign_in("m@x.com", "p3", "o3")));
    let others = json!([
        {"name": "key", "type": "apikey", "apiKey": "k"},
        {"name": "cx", "type": "oauth", "provider": "codex", "accountId": "c1"},
    ]);
    for index in 0..3 {
        assert!(!matches(others.clone(), index, sign_in("key", "p1", "o1")), "{index}");
    }
}

// ── Two providers ────────────────────────────────────────────

fn claude() -> Value {
    json!({"name": "me@example.com", "type": "oauth", "accountUuid": "uuid-1", "orgUuid": "org-1", "orgName": "Acme"})
}

fn codex(account: &str, user: Option<&str>, name: &str) -> Value {
    let mut row = json!({"name": name, "type": "oauth", "provider": "codex", "accountId": account});
    if let Some(user) = user {
        row["userId"] = json!(user);
    }
    row
}

const ME: &str = "me@example.com";

// js: identity-provider.test.js:13
// js: identity-provider.test.js:19
// js: identity-provider.test.js:26
#[test]
fn providers_workspaces_and_their_members_are_told_apart() {
    let own = codex("chatgpt-1", None, ME);
    assert!(!same_identity(&claude(), &own) && !same_identity(&own, &claude()) && distinct_accounts(&claude(), &own));
    let other = codex("chatgpt-2", None, ME);
    assert!(same_identity(&own, &own) && !same_identity(&own, &other) && distinct_accounts(&own, &other));
    let member1 = codex("chatgpt-1", Some("user-1"), ME);
    let member2 = codex("chatgpt-1", Some("user-2"), "you@example.com");
    assert!(!same_identity(&member1, &member2) && distinct_accounts(&member1, &member2));
    assert!(same_identity(&member1, &member1));
    // An entry from before user ids were stored still matches.
    assert!(same_identity(&own, &member1));
}

// js: identity-provider.test.js:36
#[test]
fn a_codex_login_does_not_update_the_claude_entry_of_its_name() {
    let own = codex("chatgpt-1", None, ME);
    assert_eq!(target(&json!([claude()]), &own), -1);
    assert_eq!(target(&json!([claude(), own]), &own), 1);
}

fn login(accounts: Value, incoming: &Value, plan: Option<&str>) -> (Option<usize>, String) {
    let found = codex_login_target(accounts.as_array().unwrap(), incoming, false, plan);
    (found.index, found.name)
}

// js: identity-provider.test.js:87
// js: identity-provider.test.js:91
// js: identity-provider.test.js:97
// js: identity-provider.test.js:102
#[test]
fn a_codex_login_finds_its_workspace_or_a_free_name() {
    let business = codex("ws-business", Some("user-1"), ME);
    let personal = codex("ws-personal", Some("user-1"), ME);
    let plus = "me@example.com (plus)";
    assert_eq!(login(json!([business]), &personal, Some("plus")), (None, plus.into()));

    let accounts = json!([business, codex("ws-personal", Some("user-1"), plus)]);
    assert_eq!(login(accounts.clone(), &personal, Some("plus")), (Some(1), plus.into()));
    assert_eq!(login(accounts, &business, Some("team")), (Some(0), ME.into()));

    let imported = json!([{"name": ME, "type": "oauth", "provider": "codex"}]);
    assert_eq!(login(imported, &personal, None), (Some(0), ME.into()));

    assert_eq!(login(json!([claude()]), &personal, Some("plus")).1, ME);
    let two = json!([business, codex("ws-other", Some("user-1"), plus)]);
    assert_eq!(login(two, &personal, Some("plus")).1, "me@example.com (2)");
    assert_eq!(login(json!([business]), &personal, None).1, "me@example.com (2)");
    assert_eq!(login(json!([business]), &personal, Some("pro\u{1b}[2J")).1, "me@example.com (2)");
    let named = codex_login_target(&[business], &personal, true, Some("plus"));
    assert_eq!(named.name, ME);
}
