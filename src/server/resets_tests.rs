//! The routes of the banked resets, over the real reset actions with the network stated by the test.

use std::cell::{Cell, RefCell};

use super::super::test_rig::{KEY, NOWHERE, Rig, rig};
use super::*;
use crate::claude_resets::{ClaimVerdict, ClaudeRedeemerOptions, ClaudeResetRedeemer, StatusRead, parse_reset_status};
use crate::clock::{self, ClockGuard};
use crate::codex_reset_credits::{CodexRedeemerOptions, ResetCreditRedeemer};
use crate::console;
use crate::reset_actions::create_reset_actions;
use crate::support::RawResponse;

const CLIENT: (&str, &str) = ("x-api-key", "tc-client");
const AT: f64 = 1_790_000_000_000.0;
const HOUR: f64 = 3_600_000.0;
const ALICE: &str = "alice@example.com";

struct Resets {
    rig: Rig,
    reads: Rc<Cell<usize>>,
    claims: Rc<RefCell<Vec<(String, String)>>>,
    /// What a claim answers; `None` is an answer that was lost.
    verdict: Rc<Cell<Option<&'static str>>>,
    clock: ClockGuard,
}

async fn resets(proxy: Value) -> Resets {
    let clock = clock::freeze(AT);
    let far = AT + 365.0 * 24.0 * HOUR;
    let accounts = json!([
        {"name": ALICE, "type": "oauth", "accessToken": "a", "refreshToken": "ra", "expiresAt": far, "orgUuid": "org-a"},
        {"name": "bob@example.com", "type": "apikey", "apiKey": "k2"},
        {"name": "carol@example.com", "type": "oauth", "provider": "codex", "accessToken": "c", "refreshToken": "rc",
            "expiresAt": far, "accountId": "acct-c"},
    ]);
    let rig = rig(accounts, json!({"proxy": proxy, "upstream": NOWHERE})).await;
    let (reads, claims) = (Rc::new(Cell::new(0)), Rc::new(RefCell::new(Vec::new())));
    let verdict = Rc::new(Cell::new(Some("reset")));
    let status = json!({"eligible": true, "at_limit": true, "exhausted": ["seven_day"], "next_grant_id": "g-weekly", "grants": [
        {"id": "g-weekly", "label": "Weekly reset", "resets_total": 1, "resets_left": 1, "usable_now": true, "paused": false,
            "clears": ["five_hour", "seven_day"], "ends_at": crate::js::date::iso_string(AT + 24.0 * HOUR)}]});
    let (count, claimed, answer) = (reads.clone(), claims.clone(), verdict.clone());
    let quiet: crate::claude_resets::LogFn = Rc::new(|_| {});
    let claude = ClaudeResetRedeemer::new(
        rig.manager.clone(),
        ClaudeRedeemerOptions {
            status_fn: Some(Rc::new(move |_, _| {
                count.set(count.get() + 1);
                let read = StatusRead { reset: parse_reset_status(&status), usage: None };
                Box::pin(async { Ok(read) })
            })),
            claim_fn: Some(Rc::new(move |account, grant, _, _| {
                claimed.borrow_mut().push((account.name(), grant.to_string()));
                let result = answer.get().map(|result| ClaimVerdict {
                    result: Some(result.into()),
                    resets_left: Some(0),
                    cleared: vec!["seven_day".into()],
                    ..ClaimVerdict::default()
                });
                Box::pin(async move { result.ok_or_else(|| Error::new("timeout")) })
            })),
            log: Some(quiet.clone()),
            ..ClaudeRedeemerOptions::default()
        },
    );
    let codex = ResetCreditRedeemer::new(
        rig.manager.clone(),
        CodexRedeemerOptions { log: Some(quiet), ..CodexRedeemerOptions::default() },
    );
    rig.hooks.reset_actions.replace(Some(create_reset_actions(rig.manager.clone(), claude, codex, None)));
    Resets { rig, reads, claims, verdict, clock }
}

fn keys() -> Value {
    json!({"apiKey": "tc-test", "clientKeys": [{"name": "ci", "key": "tc-client"}]})
}

impl Resets {
    async fn list(&self, headers: &[(&str, &str)]) -> RawResponse {
        self.rig.get("/teamclaude/resets", headers).await
    }

    async fn read(&self, headers: &[(&str, &str)]) -> RawResponse {
        self.rig.post("/teamclaude/resets/read", headers, &json!({"account": ALICE})).await
    }

    async fn redeem(&self, grant: &str, force: Value) -> RawResponse {
        let body = json!({"account": ALICE, "grantId": grant, "force": force});
        self.rig.post("/teamclaude/resets/redeem", &[KEY], &body).await
    }

    fn spent(&self) -> (usize, usize) {
        (self.reads.get(), self.claims.borrow().len())
    }
}

// js: server-resets.test.js:76
#[tokio::test(flavor = "local")]
async fn without_reset_actions_every_route_is_a_501() {
    let r = resets(keys()).await;
    r.rig.hooks.reset_actions.replace(None);
    for response in [r.list(&[KEY]).await, r.read(&[KEY]).await, r.redeem("g", Value::Null).await] {
        assert_eq!((response.status, &response.json()["error"]), (501, &json!("resets not supported")));
    }
}

// js: server-resets.test.js:84
// js: server-resets.test.js:104
// js: server-resets.test.js:116
#[tokio::test(flavor = "local")]
async fn the_list_reads_nothing_and_a_read_starts_the_floor() {
    let r = resets(keys()).await;
    let unread = |account: &str, provider: &str| json!({"account": account, "provider": provider, "details": null, "readableAt": null});
    let listed = r.list(&[KEY]).await;
    let both = json!([unread(ALICE, "claude"), unread("carol@example.com", "codex")]);
    assert_eq!((listed.status, listed.json()), (200, json!({"ok": true, "accounts": both})));
    assert_eq!(r.reads.get(), 0);

    let read = r.read(&[KEY]).await.json();
    let floor = AT + crate::reset_readings::RESET_READ_FLOOR_MS;
    assert_eq!(
        (&read["read"], &read["account"], read["readableAt"].as_f64()),
        (&json!(true), &json!(ALICE), Some(floor))
    );
    assert_eq!((&read["details"]["provider"], read["details"]["seenAt"].as_f64()), (&json!("claude"), Some(AT)));
    let again = r.read(&[KEY]).await.json();
    assert_eq!(
        (&again["read"], &again["details"], again["readableAt"].as_f64()),
        (&json!(false), &read["details"], Some(floor))
    );
    assert_eq!(r.reads.get(), 1, "inside the floor the cache answers");
    let listed = r.list(&[KEY]).await.json();
    assert_eq!(
        (&listed["accounts"][0]["details"], listed["accounts"][0]["readableAt"].as_f64()),
        (&read["details"], Some(floor))
    );
    r.clock.advance(crate::reset_readings::RESET_READ_FLOOR_MS + 1.0);
    assert_eq!(r.read(&[KEY]).await.json()["read"], true);
}

// js: server-resets.test.js:127
// js: server-resets.test.js:236
// js: server-resets.test.js:249
#[tokio::test(flavor = "local")]
async fn a_redemption_spends_the_chosen_grant_once_unless_forced() {
    let r = resets(keys()).await;
    r.read(&[KEY]).await;
    let details = r.list(&[KEY]).await.json()["accounts"][0]["details"].clone();
    let grant = &details["grants"][0];
    assert_eq!((&grant["id"], &grant["kind"], &grant["blocked"]), (&json!("g-weekly"), &json!("weekly"), &Value::Null));
    let printed = console::capture();
    let spent = r.redeem("g-weekly", Value::Null).await;
    let message = "Manually redeemed a claude reset on \"alice@example.com\" (reset)";
    let expected = json!({"ok": true, "account": ALICE, "redeemed": true, "uncertain": false, "result": "reset",
        "resetsLeft": 0, "cleared": ["seven_day"], "message": message});
    assert_eq!((spent.status, spent.text()), (200, js::stringify(&expected)));
    assert!(printed.lines().contains(&format!("[TeamClaude] {message}")));
    let once = [(ALICE.to_string(), "g-weekly".to_string())];
    assert_eq!(*r.claims.borrow(), once);
    // What a caller that lost the answer would send again.
    for force in [Value::Null, json!("yes")] {
        let refused = r.redeem("g-weekly", force).await;
        assert_eq!(refused.status, 409);
        assert!(refused.json()["error"].as_str().unwrap().contains("\"force\": true"));
    }
    assert_eq!(*r.claims.borrow(), once);
    r.redeem("g-weekly", json!(true)).await;
    assert_eq!(r.claims.borrow().len(), 2, "forced");
}

// js: server-resets.test.js:141
#[tokio::test(flavor = "local")]
async fn a_declined_redemption_is_a_409_and_a_lost_verdict_a_502() {
    let r = resets(keys()).await;
    let printed = console::capture();
    let declined = r.redeem("gone", Value::Null).await;
    let error = "Manual reset on \"alice@example.com\": chosen reset is no longer listed";
    let expected = json!({"ok": false, "account": ALICE, "redeemed": false, "uncertain": false, "error": error});
    assert_eq!((declined.status, declined.json()), (409, expected));
    r.verdict.set(None);
    let lost = r.redeem("g-weekly", Value::Null).await;
    assert_eq!((lost.status, &lost.json()["uncertain"]), (502, &json!(true)));
    assert_eq!(printed.lines().iter().filter(|l| l.contains("Manual reset on")).count(), 2, "{}", printed.text());
}

// js: server-resets.test.js:161
// js: server-resets.test.js:187
// js: server-resets.test.js:199
#[tokio::test(flavor = "local")]
async fn bad_input_a_client_key_and_a_page_spend_nothing() {
    let r = resets(keys()).await;
    for (route, body, status) in [
        ("read", "{", 400),
        ("read", "{}", 400),
        ("read", r#"{"account":"nobody@example.com"}"#, 404),
        ("read", r#"{"account":"bob@example.com"}"#, 400),
        ("redeem", r#"{"account":"alice@example.com"}"#, 400),
        ("redeem", r#"{"account":"alice@example.com","grantId":7}"#, 400),
        ("redeem", r#"{"grantId":"g-weekly"}"#, 400),
        ("redeem", r#"{"account":"nobody@example.com","grantId":"g-weekly"}"#, 404),
        ("redeem", r#"{"account":"bob@example.com","grantId":"g-weekly"}"#, 400),
    ] {
        let refused = r.rig.send("POST", &format!("/teamclaude/resets/{route}"), &[KEY], body).await;
        assert_eq!((refused.status, &refused.json()["ok"]), (status, &json!(false)), "{route} {body}");
    }
    let whole = json!({"account": ALICE, "grantId": "g-weekly"});
    assert_eq!(r.list(&[CLIENT]).await.status, 403);
    assert_eq!(r.read(&[CLIENT]).await.status, 403);
    assert_eq!(r.rig.post("/teamclaude/resets/redeem", &[CLIENT], &whole).await.status, 403);
    let page = [KEY, ("sec-fetch-site", "cross-site"), ("origin", "https://evil.example")];
    assert_eq!(r.rig.post("/teamclaude/resets/redeem", &page, &whole).await.status, 403);
    assert_eq!(r.spent(), (0, 0));
    assert_eq!(r.list(&[KEY]).await.status, 200);
}

// js: server-resets.test.js:212
#[tokio::test(flavor = "local")]
async fn without_a_proxy_key_only_this_machine_has_the_resets() {
    let r = resets(json!({})).await;
    let whole = json!({"account": ALICE, "grantId": "g-weekly"});
    for header in [("host", "attacker.example"), ("x-forwarded-for", "203.0.113.9")] {
        assert_eq!(r.rig.post("/teamclaude/resets/redeem", &[header], &whole).await.status, 403);
        assert_eq!(r.list(&[header]).await.status, 403);
    }
    assert_eq!(r.spent(), (0, 0));
    assert_eq!(r.rig.post("/teamclaude/resets/redeem", &[], &whole).await.status, 200);
    assert_eq!(r.claims.borrow().len(), 1);
}
