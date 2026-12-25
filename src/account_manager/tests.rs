use serde_json::json;

use super::*;
use crate::account_id::ensure_account_ids;
use crate::clock::now_ms;
use crate::transport::Headers;

mod activity;
mod decisions;
mod errors;
mod holds;
mod persist;
mod persist_before_publish;
mod ramp;
mod readings;
mod reloads;
mod routing;
mod selection;
mod settings;
mod shutdown;
mod sweep;
mod third_party;
mod thresholds;
mod tokens;

const HOUR: f64 = 3_600_000.0;
const DAY: f64 = 24.0 * HOUR;

fn manager(accounts: Value) -> Rc<AccountManager> {
    manager_with(accounts, json!(0.98), ManagerOptions::default())
}

fn manager_with(accounts: Value, threshold: Value, options: ManagerOptions) -> Rc<AccountManager> {
    AccountManager::new(accounts.as_array().unwrap(), threshold, options)
}

/// A Claude login that is not due for renewal, with `extra` over it.
fn oauth(name: &str, extra: Value) -> Value {
    let mut entry = json!({"name": name, "type": "oauth", "accessToken": format!("t-{name}"), "refreshToken": "r",
        "expiresAt": now_ms() + HOUR});
    for (key, value) in extra.as_object().unwrap() {
        entry[key] = value.clone();
    }
    entry
}

fn api_key(name: &str, extra: Value) -> Value {
    let mut entry = json!({"name": name, "type": "apikey", "apiKey": format!("sk-{name}")});
    for (key, value) in extra.as_object().unwrap() {
        entry[key] = value.clone();
    }
    entry
}

/// `Object.assign(account.quota, fields)`.
pub(crate) fn set_quota(account: &AccountRef, fields: Value) {
    account.update(|a| {
        for (key, v) in fields.as_object().unwrap() {
            set_quota_field(&mut a.quota, key, v);
        }
    });
}

fn set_quota_field(q: &mut Quota, key: &str, v: &Value) {
    let num = |v: &Value| v.as_f64();
    let (bucket, part) = if let Some(bucket) = key.strip_suffix("SeenAt") {
        (bucket, 2)
    } else if let Some(bucket) = key.strip_suffix("Reset") {
        (bucket, 1)
    } else {
        (key, 0)
    };
    if let Some(window) = q.window_mut(bucket) {
        *[window.utilization, window.reset_at, window.seen_at][part] = num(v);
        return;
    }
    match key {
        "unifiedStatus" => q.unified_status = v.as_str().map(str::to_string),
        "unifiedStatusSeenAt" => q.unified_status_seen_at = num(v),
        "resetsAt" => q.resets_at = v.as_str().map(str::to_string),
        "tokensLimit" => q.tokens_limit = num(v),
        "tokensRemaining" => q.tokens_remaining = num(v),
        "requestsLimit" => q.requests_limit = num(v),
        "requestsRemaining" => q.requests_remaining = num(v),
        "weeklyWindowStated" => q.weekly_window_stated = v.as_bool(),
        "sessionWindowStated" => q.session_window_stated = v.as_bool(),
        "scopedWeekly" => {
            let windows = v.as_object().unwrap().iter().map(|(family, w)| {
                (family.clone(), WindowReading { utilization: num(&w["utilization"]), reset_at: num(&w["resetAt"]) })
            });
            q.scoped_weekly = windows.collect();
        }
        other => panic!("no such quota field: {other}"),
    }
}

/// `quota.spend` of an account that can bill, in cents.
fn usd(used_minor: f64) -> Option<Spend> {
    Some(Spend {
        enabled: true,
        used_minor: Some(used_minor),
        limit_minor: Some(1_000_000.0),
        currency: Some("USD".into()),
        exponent: 2.0,
        ..Spend::default()
    })
}

/// The rate-limit headers with this prefix.
fn headers(prefix: &str, fields: &[(&str, String)]) -> Headers {
    let mut out = Headers::new();
    for (name, value) in fields {
        out.set(&format!("{prefix}{name}"), value.clone());
    }
    out
}

const UNIFIED: &str = "anthropic-ratelimit-unified-";

/// `anthropic-ratelimit-unified-*` headers.
fn unified(fields: &[(&str, &str)]) -> Headers {
    headers(UNIFIED, &fields.iter().map(|(name, value)| (*name, (*value).to_string())).collect::<Vec<_>>())
}

/// Epoch seconds, as a reset header states them.
fn seconds(ms: f64) -> String {
    crate::js::to_string((ms / 1000.0).floor())
}

const OPUS: Option<&str> = Some("claude-opus-4-8");
const SONNET: Option<&str> = Some("claude-sonnet-5");
const FABLE: Option<&str> = Some("claude-fable-5");

// js: account-id.test.js:77
#[test]
fn an_account_built_from_an_entry_without_an_id_has_none() {
    assert_eq!(manager(json!([{"name": "a", "type": "apikey", "apiKey": "k"}])).account(0).unwrap().borrow().id, None);
}

#[test]
fn an_account_carries_its_entrys_fields() {
    let mut entries = json!([{"name": "a", "type": "oauth", "accessToken": "at", "refreshToken": "rt", "expiresAt": 9000,
        "priority": 2, "cordoned": 1, "routing": "socks5h://u:p@proxy:1", "modelMap": {"x": "y"}}]);
    ensure_account_ids(&mut entries);
    let account = manager(entries.clone()).account(0).unwrap();
    let a = account.borrow();
    assert_eq!(a.id.as_deref(), entries[0]["id"].as_str());
    assert_eq!((a.credential.as_str(), a.refresh_token.as_deref(), a.expires_at), ("at", Some("rt"), Some(9000.0)));
    assert_eq!((a.priority, a.cordoned, a.auto_redeem_reset, a.probing), (2.0, true, true, true));
    assert_eq!(a.routing.as_ref().unwrap().host, "proxy");
    assert_eq!(a.model_map, json!({"x": "y"}));
    assert!(!format!("{a:?}").contains("at\""), "a credential never shows in debug output");
}

#[test]
fn a_routing_that_cannot_be_used_is_dropped_with_a_line() {
    let printed = crate::console::capture();
    let own = ListenAddress { host: "127.0.0.1".into(), port: 3456 };
    let entries = [
        json!({"name": "loop", "type": "apikey", "apiKey": "k", "routing": "http://localhost:3456"}),
        json!({"name": "typo", "type": "apikey", "apiKey": "k", "routing": "ftp://u:secret@x"}),
    ];
    let am =
        AccountManager::new(&entries, json!(0.98), ManagerOptions { listener: Some(own), ..ManagerOptions::default() });
    assert!(am.list().iter().all(|a| a.borrow().routing.is_none()));
    assert!(printed.lines()[0].contains("that address is this server"));
    assert!(printed.lines()[1].contains("unsupported routing protocol") && !printed.text().contains("secret"));
}

#[test]
fn accounts_compare_by_identity() {
    let twin = json!({"name": "same", "type": "apikey", "apiKey": "k"});
    let am = manager(json!([twin, twin]));
    let (a, b) = (am.account(0).unwrap(), am.account(1).unwrap());
    assert_ne!(a, b);
    let mut tried = AccountSet::default();
    tried.insert(&a);
    tried.insert(&a);
    a.update(|a| a.index = -1);
    assert!(tried.contains(&a) && !tried.contains(&b));
    assert_eq!((tried.len(), tried.indices()), (1, [-1].into()));
    assert_eq!(am.account(-1), None);
}

#[test]
fn a_subscription_serves_its_own_provider_only() {
    let am = manager(json!([
        {"name": "off", "type": "oauth", "accessToken": "x", "disabled": true},
        {"name": "claude", "type": "oauth", "accessToken": "x"},
        {"name": "codex", "type": "oauth", "provider": "codex", "accessToken": "x"},
    ]));
    let pick = |provider, exclude: &[i64]| {
        let request = SelectionRequest { provider, exclude: exclude.iter().copied().collect(), ..Default::default() };
        am.get_active_account(&request).map(|a| a.name())
    };
    assert_eq!(pick(Provider::Anthropic, &[]).as_deref(), Some("claude"));
    assert_eq!(pick(Provider::Codex, &[]).as_deref(), Some("codex"));
    assert_eq!(pick(Provider::Anthropic, &[1]), None);
}
