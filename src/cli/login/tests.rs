//! The sign-ins and imports which need the Anthropic endpoints to answer: `fetch` is stood in for, as
//! `test-helpers/token-endpoint.js` does in the sample.

use std::cell::RefCell;
use std::rc::Rc;

use serde_json::{Value, json};

use super::super::Args;
use super::{import_command, login_oauth_command};
use crate::clock::now_ms;
use crate::console::{Capture, capture};
use crate::error::{Error, Result};
use crate::login_flow::PasteInput;
use crate::oauth::PROFILE_URL;
use crate::support::TempHome;
use crate::transport::fetch::{FetchGuard, FetchOptions, FetchResponse, override_fetch};

const TOKEN_ENDPOINT: &str = "https://platform.claude.com/v1/oauth/token";
const YEAR: f64 = 31_536_000.0;
const REFUSED: &str =
    "\"work\" already names an API-key account: sign in under another --name, or remove or rename that account first";

/// What the two Anthropic addresses answer, and which grants were sent. Every other fetch is refused.
struct Endpoints {
    grants: Rc<RefCell<Vec<String>>>,
    _fetch: FetchGuard,
}

impl Endpoints {
    fn start(token: Value, profile: Option<Value>) -> Self {
        let grants: Rc<RefCell<Vec<String>>> = Rc::default();
        let sent = grants.clone();
        let fetch = override_fetch(move |url, options: FetchOptions| {
            let answer = if url == TOKEN_ENDPOINT {
                let body = options.body.as_deref().and_then(|body| crate::js::parse_bytes(body).ok());
                let grant = body.and_then(|b| b["grant_type"].as_str().map(str::to_string)).unwrap_or_default();
                sent.borrow_mut().push(grant);
                Ok(FetchResponse::json_body(200, &token))
            } else if let Some(profile) = profile.as_ref().filter(|_| url == PROFILE_URL) {
                Ok(FetchResponse::json_body(200, profile))
            } else {
                Err(Error::new(format!("token-endpoint stub: no network for {url}")))
            };
            std::future::ready(answer)
        });
        Self { grants, _fetch: fetch }
    }

    fn grants(&self) -> Vec<String> {
        self.grants.borrow().clone()
    }
}

fn config_with(accounts: Value) -> Value {
    json!({"proxy": {"port": 1, "apiKey": "tc-test"}, "upstreamProxy": false, "accounts": accounts})
}

struct Run {
    home: TempHome,
    code: i32,
    said: String,
}

impl Run {
    fn saved(&self) -> Value {
        self.home.read_config()["accounts"].clone()
    }
}

fn outcome(result: Result<i32>) -> i32 {
    result.unwrap_or_else(|err| err.exit_code.unwrap_or_else(|| panic!("{}", err.stack())))
}

fn home_with(accounts: &Value) -> (TempHome, Capture) {
    let home = TempHome::new();
    home.write_config(&config_with(accounts.clone()));
    (home, capture())
}

async fn import(accounts: Value, args: &[&str], creds: &Value) -> Run {
    let (home, output) = home_with(&accounts);
    let creds = creds.to_string();
    let mut all = vec!["import", "--json", &creds];
    all.extend_from_slice(args);
    let code = outcome(import_command(&Args::new(all.iter().map(|a| a.to_string()))).await);
    Run { home, code, said: output.text() }
}

/// `teamrouter login --long-lived --name <name>` (or `--token`), with `code-1` pasted.
async fn paste_login(accounts: Value, name: &str, long_lived: bool) -> Run {
    let (home, output) = home_with(&accounts);
    let args = Args::new(["login", "--name", name].map(str::to_string));
    let input = PasteInput { reader: Box::new(&b"code-1\n"[..]), is_tty: false };
    let code = outcome(login_oauth_command(&args, true, long_lived, input).await.map(|()| 0));
    Run { home, code, said: output.text() }
}

async fn long_lived(accounts: Value, response: Value, name: &str) -> Run {
    let _endpoints = Endpoints::start(response, None);
    paste_login(accounts, name, true).await
}

fn year_grant(extra: Value) -> Value {
    let mut grant = json!({"access_token": "at-year", "refresh_token": "rt-not-kept", "expires_in": YEAR});
    for (key, value) in extra.as_object().into_iter().flatten() {
        grant[key] = value.clone();
    }
    grant
}

/// A whole number, so that it compares equal with what is read back from the file.
fn an_hour_on() -> u64 {
    now_ms() as u64 + 3_600_000
}

fn account_a() -> Value {
    json!({
        "id": "a-id", "name": "A", "type": "oauth", "accountUuid": "uuid-A", "orgUuid": "org-A", "orgName": "Org A",
        "hasClaudeMax": true, "rateLimitTier": "max_20x", "accessToken": "at-A", "refreshToken": "rt-A",
        "expiresAt": an_hour_on(),
    })
}

fn api_key_work() -> Value {
    json!({"id": "k-id", "name": "work", "type": "apikey", "apiKey": "sk-ant-api03-made-up", "priority": 100})
}

fn field<'a>(accounts: &'a Value, key: &str) -> Vec<&'a Value> {
    accounts.as_array().map_or_else(Vec::new, |all| all.iter().map(|a| &a[key]).collect())
}

// ── An import named after an API-key account ─────────────────

// js: cli-import-atomic.test.js:138
#[tokio::test(flavor = "local")]
async fn an_import_named_after_an_api_key_account_is_refused_before_its_token_is_renewed() {
    let endpoints = Endpoints::start(json!({"access_token": "at-new", "refresh_token": "rt-new"}), None);
    let creds = json!({"accessToken": "at-old", "refreshToken": "rt-old", "expiresAt": 1});
    let run = import(json!([api_key_work()]), &["--name", "work"], &creds).await;
    assert_eq!(run.code, 1, "{}", run.said);
    assert!(run.said.contains(REFUSED), "{}", run.said);
    assert_eq!(endpoints.grants(), Vec::<String>::new(), "the refresh token it came with was not spent");
    assert_eq!(run.saved(), json!([api_key_work()]));
}

// js: cli-import-atomic.test.js:146
#[tokio::test(flavor = "local")]
async fn an_import_is_refused_at_the_save_when_its_profile_names_another_account() {
    let work = json!({
        "id": "w-id", "name": "work", "type": "oauth", "accountUuid": "uuid-W", "orgUuid": "org-W", "orgName": "Org W",
        "accessToken": "at-W", "refreshToken": "rt-W", "expiresAt": an_hour_on(),
    });
    let profile = json!({
        "account": {"uuid": "uuid-Y", "email": "y@example.com"},
        "organization": {"uuid": "org-Y", "name": "Org Y"},
    });
    let _endpoints = Endpoints::start(json!({}), Some(profile));
    let accounts = json!([work, api_key_work()]);
    let creds = json!({"accessToken": "at-y", "refreshToken": "rt-y", "expiresAt": an_hour_on()});
    let run = import(accounts.clone(), &["--name", "work"], &creds).await;
    assert_eq!(run.code, 1, "{}", run.said);
    assert!(run.said.contains(REFUSED), "{}", run.said);
    assert_eq!(run.saved(), accounts);
}

// ── A credential the pool already holds ──────────────────────

fn pooled() -> Value {
    json!({
        "id": "p-id", "name": "work@example.com", "type": "oauth", "accessToken": "at-pool",
        "refreshToken": "rt-pool", "expiresAt": an_hour_on(),
    })
}

// js: import-pooled-credential.test.js:49
#[tokio::test(flavor = "local")]
async fn an_import_of_a_pooled_credential_is_neither_renewed_nor_written() {
    for creds in [
        // An expired access token that would otherwise be renewed.
        json!({"accessToken": "at-stale", "refreshToken": "rt-pool", "expiresAt": 1}),
        json!({"accessToken": "at-pool", "refreshToken": "rt-other", "expiresAt": 1}),
    ] {
        let endpoints = Endpoints::start(json!({"access_token": "at-new", "refresh_token": "rt-new"}), None);
        let (home, output) = home_with(&json!([pooled()]));
        let before = home.dir.read("config.json");
        let text = creds.to_string();
        let args = Args::new(["import", "--json", &text].map(str::to_string));
        assert_eq!(outcome(import_command(&args).await), 0);
        assert!(output.text().contains("already in the pool as \"work@example.com\""), "{}", output.text());
        assert_eq!(endpoints.grants(), Vec::<String>::new());
        assert_eq!(home.dir.read("config.json"), before);
    }
}

// js: import-pooled-credential.test.js:58
#[tokio::test(flavor = "local")]
async fn an_import_of_a_credential_the_pool_does_not_hold_still_goes_on_to_renew_it() {
    let token = json!({"access_token": "at-new", "refresh_token": "rt-new", "expires_in": 3600});
    let endpoints = Endpoints::start(token, None);
    let creds = json!({"accessToken": "at-x", "refreshToken": "rt-x", "expiresAt": 1});
    let run = import(json!([pooled()]), &[], &creds).await;
    assert!(!run.said.contains("already in the pool"), "{}", run.said);
    assert_eq!(endpoints.grants(), ["refresh_token"]);
}

#[tokio::test(flavor = "local")]
async fn an_import_saves_the_renewed_tokens_and_names_the_account_by_its_profile() {
    let token = json!({"access_token": "at-new", "refresh_token": "rt-new", "expires_in": 3600});
    let profile = json!({
        "account": {"uuid": "u1", "email": "p@example.com", "has_claude_max": true},
        "organization": {"uuid": "o1", "name": "Org"},
    });
    let _endpoints = Endpoints::start(token, Some(profile));
    let creds = json!({"accessToken": "at-x", "refreshToken": "rt-x", "expiresAt": 1});
    let run = import(json!([]), &[], &creds).await;
    assert_eq!(run.code, 0, "{}", run.said);
    assert!(run.said.contains("Detected Claude Max account: p@example.com"), "{}", run.said);
    assert!(run.said.contains("Added account \"p@example.com\""), "{}", run.said);
    let account = &run.saved()[0];
    assert_eq!((&account["accessToken"], &account["refreshToken"]), (&json!("at-new"), &json!("rt-new")));
    let keys: Vec<&str> = account.as_object().map_or_else(Vec::new, |a| a.keys().map(String::as_str).collect());
    let expected = [
        "name",
        "type",
        "source",
        "accountUuid",
        "orgUuid",
        "orgName",
        "organizationType",
        "rateLimitTier",
        "seatTier",
        "hasClaudeMax",
        "hasClaudePro",
        "accessToken",
        "refreshToken",
        "expiresAt",
        "id",
    ];
    assert_eq!(keys, expected);
}

/// An import over a row takes off the credential fields it does not have, so that a new token never keeps an old
/// one's; and a second organization of one person gets both names qualified.
#[tokio::test(flavor = "local")]
async fn an_import_over_a_row_and_a_second_organization() {
    let profile = |org: &str| {
        json!({
            "account": {"uuid": "uuid-A", "email": "a@example.com"},
            "organization": {"uuid": org, "name": format!("Org {org}")},
        })
    };
    let row = json!({
        "id": "a-id", "name": "a@example.com", "type": "oauth", "accountUuid": "uuid-A", "orgUuid": "one",
        "orgName": "Org one", "accessToken": "at-A", "refreshToken": "rt-A", "expiresAt": an_hour_on(), "note": 1,
    });
    {
        let _endpoints = Endpoints::start(json!({}), Some(profile("one")));
        let run = import(json!([row]), &[], &json!({"accessToken": "at-2"})).await;
        assert!(run.said.contains("Updated account \"a@example.com\""), "{}", run.said);
        let saved = &run.saved()[0];
        assert!(saved.get("refreshToken").is_none() && saved.get("expiresAt").is_none(), "{saved}");
        assert_eq!((&saved["id"], &saved["note"]), (&json!("a-id"), &json!(1)));
    }
    let _endpoints = Endpoints::start(json!({}), Some(profile("two")));
    let run = import(json!([row]), &[], &json!({"accessToken": "at-2"})).await;
    assert!(run.said.contains("Added account \"a@example.com (Org two)\""), "{}", run.said);
    assert_eq!(field(&run.saved(), "name"), ["a@example.com (Org one)", "a@example.com (Org two)"]);
}

#[tokio::test(flavor = "local")]
async fn an_import_of_a_rejected_token_is_not_saved_under_any_name() {
    let _fetch = override_fetch(|_, _| {
        std::future::ready(Ok(FetchResponse::json_body(401, &json!({"error": {"message": "invalid bearer token"}}))))
    });
    let creds = json!({"accessToken": "dead", "expiresAt": an_hour_on()});
    let run = import(json!([]), &["--name", "n"], &creds).await;
    assert_eq!(run.code, 1);
    assert!(run.said.contains("Could not identify OAuth account — HTTP 401"), "{}", run.said);
    assert!(run.said.contains("Run `teamrouter login` to get a fresh one."), "{}", run.said);
    assert_eq!(run.saved(), json!([]));
}

// ── Long-lived logins ────────────────────────────────────────

fn identity(account: &str, org: &str, name: &str) -> Value {
    json!({"account": {"uuid": account}, "organization": {"uuid": org, "name": name}})
}

// js: oauth-long-lived.test.js:318
#[tokio::test(flavor = "local")]
async fn a_long_lived_login_as_another_account_is_added_beside_the_named_entry() {
    let before = account_a();
    let grant = year_grant(json!({
        "account": {"uuid": "uuid-B", "email_address": "b@example.com"},
        "organization": {"uuid": "org-B", "name": "Org B"},
    }));
    let run = long_lived(json!([before]), grant, "A").await;
    assert_eq!(run.code, 0, "{}", run.said);
    assert!(run.said.contains("Added account \"A\""), "{}", run.said);
    assert!(run.said.contains("A long-lived token serves inference only: saved as \"A\""), "{}", run.said);
    let saved = run.saved();
    assert_eq!(saved.as_array().map(Vec::len), Some(2));
    assert_eq!(saved[0], before, "the existing entry is untouched");
    let added = &saved[1];
    assert_eq!(added["name"], "A");
    assert_eq!(
        (&added["accountUuid"], &added["orgUuid"], &added["orgName"], &added["accessToken"], &added["longLived"]),
        (&json!("uuid-B"), &json!("org-B"), &json!("Org B"), &json!("at-year"), &json!(true))
    );
    assert!(added.get("refreshToken").is_none());
    assert!(added.get("hasClaudeMax").is_none(), "no plan: nothing read one");
}

// js: oauth-long-lived.test.js:343
#[tokio::test(flavor = "local")]
async fn a_long_lived_login_onto_its_own_entry_replaces_the_token_and_keeps_ids_and_plan() {
    for response in [
        year_grant(identity("uuid-A", "org-A", "Org A")),
        year_grant(json!({})),
        year_grant(json!({"organization": {"uuid": "org-B", "name": "Org B"}})),
        year_grant(json!({"account": {"uuid": 123}, "organization": {"uuid": "org-B", "name": "Org B"}})),
    ] {
        let run = long_lived(json!([account_a()]), response.clone(), "A").await;
        assert_eq!(run.code, 0, "{}", run.said);
        assert!(run.said.contains("Updated account \"A\""), "{response}: {}", run.said);
        let saved = run.saved();
        assert_eq!(saved.as_array().map(Vec::len), Some(1));
        let a = &saved[0];
        assert_eq!((&a["id"], &a["accessToken"], &a["longLived"]), (&json!("a-id"), &json!("at-year"), &json!(true)));
        assert!(a.get("refreshToken").is_none() && a.get("refreshTokenExpiresAt").is_none(), "{a}");
        assert_eq!(
            (&a["accountUuid"], &a["orgUuid"], &a["orgName"]),
            (&json!("uuid-A"), &json!("org-A"), &json!("Org A"))
        );
        assert_eq!((&a["hasClaudeMax"], &a["rateLimitTier"]), (&json!(true), &json!("max_20x")));
    }
}

// js: oauth-long-lived.test.js:369
#[tokio::test(flavor = "local")]
async fn a_long_lived_login_renews_the_entry_which_holds_the_account_named() {
    let b = json!({
        "id": "b-id", "name": "b@example.com", "type": "oauth", "accountUuid": "uuid-B", "orgUuid": "org-B",
        "orgName": "Org B", "accessToken": "at-B", "refreshToken": "rt-B", "expiresAt": an_hour_on(),
    });
    let run = long_lived(json!([b]), year_grant(identity("uuid-B", "org-B", "Org B")), "ci").await;
    assert_eq!(run.code, 0, "{}", run.said);
    assert!(run.said.contains("Updated account \"b@example.com\""), "{}", run.said);
    assert!(run.said.contains("saved as \"b@example.com\""), "{}", run.said);
    assert!(!run.said.contains("\"ci\""), "{}", run.said);
    let saved = run.saved();
    assert_eq!(field(&saved, "name"), ["b@example.com"]);
    assert_eq!((&saved[0]["accessToken"], &saved[0]["longLived"]), (&json!("at-year"), &json!(true)));
    assert!(saved[0].get("refreshToken").is_none());
}

fn two_organizations() -> Value {
    let entry = |n: u8| {
        json!({
            "id": format!("p{n}"), "name": format!("p@example.com (Org {n})"), "type": "oauth",
            "accountUuid": "uuid-P", "orgUuid": format!("org-{n}"), "orgName": format!("Org {n}"),
            "accessToken": format!("at-{n}"), "refreshToken": format!("rt-{n}"), "expiresAt": 4_000_000_000_000_u64,
        })
    };
    json!([entry(1), entry(2)])
}

// js: oauth-long-lived.test.js:393
#[tokio::test(flavor = "local")]
async fn an_answer_which_names_the_account_but_not_its_organization_goes_by_the_name() {
    for response in [
        year_grant(json!({"account": {"uuid": "uuid-P"}})),
        year_grant(json!({"account": {"uuid": "uuid-P"}, "organization": {"uuid": 1, "name": "Org 1"}})),
    ] {
        let before = two_organizations();
        let run = long_lived(before.clone(), response.clone(), "ci").await;
        assert_eq!(run.code, 0, "{}", run.said);
        assert!(run.said.contains("Added account \"ci\""), "{response}: {}", run.said);
        let saved = run.saved();
        assert_eq!((&saved[0], &saved[1]), (&before[0], &before[1]));
        assert_eq!((&saved[2]["name"], &saved[2]["longLived"]), (&json!("ci"), &json!(true)));
        assert!(saved[2].get("accountUuid").is_none() && saved[2].get("orgUuid").is_none());
    }
}

// js: oauth-long-lived.test.js:407
#[tokio::test(flavor = "local")]
async fn an_answer_which_names_account_and_organization_renews_that_entry() {
    let before = two_organizations();
    let run = long_lived(before.clone(), year_grant(identity("uuid-P", "org-2", "Org 2")), "ci").await;
    assert_eq!(run.code, 0, "{}", run.said);
    assert!(run.said.contains("Updated account \"p@example.com (Org 2)\""), "{}", run.said);
    let saved = run.saved();
    assert_eq!(saved.as_array().map(Vec::len), Some(2));
    assert_eq!(saved[0], before[0]);
    assert_eq!((&saved[1]["accessToken"], &saved[1]["longLived"]), (&json!("at-year"), &json!(true)));
    assert!(saved[1].get("refreshToken").is_none());
}

// js: oauth-long-lived.test.js:426
#[tokio::test(flavor = "local")]
async fn a_login_named_after_an_api_key_account_is_refused_before_its_sign_in_link() {
    for long in [true, false] {
        let endpoints = Endpoints::start(year_grant(json!({})), None);
        let run = paste_login(json!([api_key_work()]), "work", long).await;
        assert_eq!(run.code, 1, "{}", run.said);
        assert!(!run.said.contains("https://claude.ai/oauth/authorize"), "{}", run.said);
        assert!(run.said.contains(REFUSED), "{}", run.said);
        assert_eq!(endpoints.grants(), Vec::<String>::new());
        assert_eq!(run.home.read_config(), config_with(json!([api_key_work()])));
    }
}

// js: oauth-long-lived.test.js:447
#[tokio::test(flavor = "local")]
async fn a_codex_account_of_that_name_is_no_reason_to_go_ahead() {
    let codex = json!({
        "id": "c-id", "name": "work", "type": "oauth", "provider": "codex", "accountId": "acct-w",
        "accessToken": "at-c", "refreshToken": "rt-c", "expiresAt": an_hour_on(),
    });
    let endpoints = Endpoints::start(year_grant(json!({})), None);
    let accounts = json!([codex, api_key_work()]);
    let run = paste_login(accounts.clone(), "work", true).await;
    assert_eq!(run.code, 1, "{}", run.said);
    assert!(!run.said.contains("https://claude.ai/oauth/authorize"), "{}", run.said);
    assert!(run.said.contains(REFUSED), "{}", run.said);
    assert_eq!(endpoints.grants(), Vec::<String>::new());
    assert_eq!(run.home.read_config(), config_with(accounts));
}

fn work_twice() -> Value {
    let work = json!({
        "id": "w-id", "name": "work", "type": "oauth", "accountUuid": "uuid-W", "orgUuid": "org-W", "orgName": "Org W",
        "accessToken": "at-W", "refreshToken": "rt-W", "expiresAt": 4_000_000_000_000_u64,
    });
    json!([work, api_key_work()])
}

// js: oauth-long-lived.test.js:474
#[tokio::test(flavor = "local")]
async fn with_an_oauth_account_of_that_name_too_the_login_renews_it_or_is_refused() {
    let own = long_lived(work_twice(), year_grant(json!({})), "work").await;
    assert_eq!(own.code, 0, "{}", own.said);
    assert!(own.said.contains("Updated account \"work\""), "{}", own.said);
    let saved = own.saved();
    assert_eq!((&saved[0]["type"], &saved[0]["accessToken"]), (&json!("oauth"), &json!("at-year")));
    assert_eq!((&saved[1]["type"], &saved[1]["apiKey"]), (&json!("apikey"), &json!("sk-ant-api03-made-up")));

    let before = work_twice();
    let other = long_lived(before.clone(), year_grant(identity("uuid-Y", "org-Y", "Org Y")), "work").await;
    assert_eq!(other.code, 1, "{}", other.said);
    assert!(other.said.contains(REFUSED), "{}", other.said);
    for never in ["Added account", "Updated account", "Saved to"] {
        assert!(!other.said.contains(never), "{}", other.said);
    }
    assert_eq!(other.saved(), before);
}

// js: oauth-long-lived.test.js:491
#[tokio::test(flavor = "local")]
async fn a_login_named_after_an_entry_with_no_type_is_not_refused() {
    let entry = json!([{"id": "u-id", "name": "work", "accessToken": "at-hand"}]);
    let run = long_lived(entry, year_grant(json!({})), "work").await;
    assert_eq!(run.code, 0, "{}", run.said);
    assert!(!run.said.contains("already names"), "{}", run.said);
}
