use serde_json::json;

use super::*;
use crate::account_manager::Account;

fn account() -> AccountRef {
    AccountRef::new(Account::default())
}

#[test]
fn readings_belong_to_the_live_account_and_a_failed_read_keeps_the_grants() {
    let (a, b) = (account(), account());
    assert_eq!(reset_reading(&a), None);
    remember_reset_reading(&a, Provider::Anthropic, &json!({"reset": {"available": 1}}), 10.0);
    let first = reset_reading(&a).unwrap();
    assert_eq!((first.seen_at, first.read_at, first.error.as_deref()), (Some(10.0), Some(10.0), None));
    assert_eq!(first.reset, Some(json!({"available": 1})));
    assert_eq!(reset_reading(&b), None);

    remember_reset_reading(&a, Provider::Anthropic, &json!({}), 20.0);
    let failed = reset_reading(&a).unwrap();
    assert_eq!(failed.error.as_deref(), Some("could not read reset status"));
    assert_eq!((failed.reset, failed.read_at, failed.retry_at), (first.reset.clone(), Some(10.0), None));

    remember_reset_reading(
        &a,
        Provider::Anthropic,
        &json!({"error": "slow\ndown", "status": 429, "retryAt": 90}),
        30.0,
    );
    let limited = reset_reading(&a).unwrap();
    assert_eq!((limited.read_at, limited.retry_at, limited.seen_at), (Some(30.0), Some(90.0), Some(10.0)));
    assert_eq!(limited.error.as_deref(), Some("slow down"));

    remember_reset_reading(&b, Provider::Codex, &json!({}), 40.0);
    assert_eq!(reset_reading(&b).unwrap().error.as_deref(), Some("could not read reset credits"));
    remember_reset_reading(&b, Provider::Codex, &json!({"credits": []}), 50.0);
    assert_eq!(reset_reading(&b).unwrap().credits, Some(json!([])));
}

#[test]
fn both_retry_after_forms_are_read() {
    let with = |value: &str| {
        let mut headers = Headers::new();
        headers.set("retry-after", value);
        reset_retry_at(&headers, 1_000_000.0)
    };
    assert_eq!(with("30"), Some(1_030_000.0));
    assert_eq!(with("-5"), Some(1_000_000.0));
    assert_eq!(with("Thu, 01 Jan 1970 00:20:00 GMT"), Some(1_200_000.0));
    assert_eq!(with("Thu, 01 Jan 1970 00:00:01 GMT"), Some(1_000_000.0), "never before now");
    assert_eq!(with("soon"), None);
    assert_eq!(with("  "), None);
    assert_eq!(reset_retry_at(&Headers::new(), 0.0), None);
}
