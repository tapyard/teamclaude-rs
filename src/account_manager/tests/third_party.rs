//! Accounts of a third-party backend: the models they own, what they stand in for, and an advisor they cannot run.

use super::*;

/// Claude models are mapped to its own; it takes over last.
fn deepseek(extra: Value) -> Value {
    let mut entry = json!({"upstream": "https://api.deepseek.com/anthropic", "priority": 100,
        "modelMap": {"claude-haiku-4-5-20251001": "deepseek-v4-flash", "claude-sonnet-4-6": "deepseek-v4-pro[1m]"},
        "models": ["deepseek-v4-pro[1m]", "deepseek-v4-pro", "deepseek-v4-flash"]});
    for (key, value) in extra.as_object().unwrap() {
        entry[key] = value.clone();
    }
    oauth("deepseek", entry)
}

fn picks(m: &AccountManager, model: &str) -> Option<String> {
    m.select_next(select::Ask::of(Some(model))).map(|a| a.name())
}

fn available(m: &AccountManager, model: &str) -> Vec<bool> {
    m.list().iter().map(|a| m.is_available(a, Some(model), None)).collect()
}

const OWNED: &str = "deepseek-v4-pro[1m]";
const CLAUDE: &str = "claude-sonnet-4-6";

// js: third-party-backend.test.js:28
#[test]
fn an_account_carries_its_backend() {
    let m = manager(json!([deepseek(json!({})), oauth("claude", json!({}))]));
    let (backend, claude) = (m.account(0).unwrap(), m.account(1).unwrap());
    let a = backend.borrow();
    assert_eq!(a.upstream.as_deref(), Some("https://api.deepseek.com/anthropic"));
    assert_eq!(json!(a.models), json!(["deepseek-v4-pro[1m]", "deepseek-v4-pro", "deepseek-v4-flash"]));
    assert_eq!(a.model_map["claude-sonnet-4-6"], "deepseek-v4-pro[1m]");
    let a = claude.borrow();
    assert_eq!((&a.upstream, &a.model_map, json!(a.models)), (&None, &Value::Null, Value::Null));
}

// js: third-party-backend.test.js:42
// js: third-party-backend.test.js:49
// js: third-party-backend.test.js:58
// js: third-party-backend.test.js:65
// js: third-party-backend.test.js:82
#[test]
fn an_owned_model_goes_to_its_owners_and_every_other_to_all() {
    let nobody = manager(json!([oauth("a", json!({})), oauth("b", json!({}))]));
    assert_eq!((available(&nobody, CLAUDE), picks(&nobody, "anything-goes").as_deref()), (vec![true, true], Some("a")));

    let m = manager(json!([oauth("claude", json!({})), deepseek(json!({}))]));
    // Also without the suffix of the long context.
    for model in [OWNED, "deepseek-v4-pro"] {
        assert_eq!((available(&m, model), picks(&m, model).as_deref()), (vec![false, true], Some("deepseek")));
    }
    assert_eq!((available(&m, CLAUDE)[0], picks(&m, CLAUDE).as_deref()), (true, Some("claude")));

    let off = manager(json!([oauth("claude", json!({})), deepseek(json!({"disabled": true}))]));
    assert_eq!(picks(&off, OWNED), None);
}

// js: third-party-backend.test.js:73
// js: third-party-backend.test.js:88
#[test]
fn a_backend_stands_in_for_a_spent_login_and_owners_go_by_priority() {
    let m = manager(json!([oauth("claude", json!({"priority": 0})), deepseek(json!({}))]));
    assert_eq!(picks(&m, CLAUDE).as_deref(), Some("claude"));
    m.account(0).unwrap().update(|a| a.status = AccountStatus::Exhausted);
    assert_eq!(picks(&m, CLAUDE).as_deref(), Some("deepseek"));

    let owner = |name: &str, priority: i64| oauth(name, json!({"models": ["deepseek-v4-pro"], "priority": priority}));
    let m = manager(json!([owner("ds-a", 1), owner("ds-b", 2), oauth("claude", json!({}))]));
    assert_eq!(available(&m, "deepseek-v4-pro"), [true, true, false]);
    assert_eq!(picks(&m, "deepseek-v4-pro").as_deref(), Some("ds-a"));
}

const MAIN: &str = "claude-opus-5-5";
const ADVISOR: &str = "claude-fable-5-2";

fn bedrock(extra: Value) -> Value {
    let mut entry = json!({"upstream": "https://bedrock.example/anthropic",
        "stripRequestFields": ["metadata", "tools.advisor", "cache_control.scope"]});
    for (key, value) in extra.as_object().unwrap() {
        entry[key] = value.clone();
    }
    api_key("bedrock", entry)
}

fn active(m: &AccountManager, advisor: Option<&str>) -> Option<String> {
    let request = SelectionRequest {
        model: Some(MAIN.into()),
        advisor_model: advisor.map(str::to_string),
        ..SelectionRequest::default()
    };
    m.get_active_account(&request).map(|a| a.name())
}

// js: third-party-tools.test.js:53
// js: third-party-tools.test.js:62
#[test]
fn an_account_that_drops_the_advisor_takes_an_advisor_request_last() {
    let m = manager(json!([bedrock(json!({"priority": 1})), oauth("max", json!({"priority": 2}))]));
    let account = m.account(0).unwrap();
    assert_eq!(m.unavailable_reason(&account, Some(MAIN), Some(ADVISOR)), Some("advisor-stripped"));
    let named = AvailabilityQuery { named: true, ..AvailabilityQuery::default() };
    assert_eq!(m.unavailable_reason_for(&account, Some(MAIN), Some(ADVISOR), named), None);
    assert_eq!(m.unavailable_reason(&account, Some(MAIN), None), None);
    assert_eq!(active(&m, Some(ADVISOR)).as_deref(), Some("max"));
    assert_eq!(active(&m, None).as_deref(), Some("bedrock"));

    let m = manager(json!([oauth("max", json!({"priority": 1})), bedrock(json!({"priority": 2}))]));
    m.account(0).unwrap().update(|a| a.disabled = true);
    assert_eq!(active(&m, Some(ADVISOR)).as_deref(), Some("bedrock"), "on the main model alone");
}

// js: third-party-tools.test.js:68
#[test]
fn a_cap_on_the_advisors_family_is_nothing_to_an_account_that_never_runs_it() {
    for (strips, bars) in [(json!(["tools.advisor"]), false), (json!(["metadata"]), true)] {
        let m = manager(json!([bedrock(json!({"stripRequestFields": strips, "maxUsage": {"unified7dFable": 0.5}}))]));
        let account = m.account(0).unwrap();
        set_quota(&account, json!({"unified7dFable": 0.9, "unified7dFableReset": now_ms() + HOUR}));
        let query = CapQuery { pinned: true, ..CapQuery::default() };
        assert_eq!(m.cap_bars(&account, Some(MAIN), Some(ADVISOR), query).is_some(), bars);
    }
}
