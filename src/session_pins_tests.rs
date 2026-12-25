use super::*;

const HOUR: f64 = 3_600_000.0;
const SESSION: &str = "3f2a1b9c-0000-4000-8000-000000000001";
const OTHER: &str = "9d0e4c11-0000-4000-8000-000000000002";

// js: session-pin.test.js:203
#[test]
fn set_clear_expiry_by_idleness_and_the_cap() {
    let mut now = 1000.0;
    let mut pins = SessionPins::with_ttl(HOUR);
    assert!(!pins.set(SESSION, Some("b"), now));
    assert_eq!(pins.get(Some(SESSION), now).as_deref(), Some("b"));
    now += HOUR;
    assert_eq!(pins.get(Some(SESSION), now).as_deref(), Some("b"), "a hit counts as use");
    now += HOUR + 1.0;
    assert_eq!(pins.get(Some(SESSION), now), None, "idle past the window: forgotten");
    assert_eq!(pins.get(None, now), None);

    pins.set(SESSION, Some("b"), now);
    assert!(pins.set(SESSION, None, now));
    assert_eq!(pins.get(Some(SESSION), now), None);

    for i in 0..MAX_SESSION_PINS + 5 {
        pins.set(&format!("s{i}"), Some("a"), now);
    }
    assert_eq!(pins.pins.len(), MAX_SESSION_PINS);
    assert_eq!(pins.get(Some("s0"), now), None, "the least recently used went first");
    assert_eq!(pins.get(Some(&format!("s{}", MAX_SESSION_PINS + 4)), now).as_deref(), Some("a"));
}

// js: session-pin.test.js:235
#[test]
fn peek_reads_a_pin_without_extending_its_lifetime() {
    let mut now = 1000.0;
    let mut pins = SessionPins::with_ttl(HOUR);
    pins.set(SESSION, Some("b"), now);
    now += HOUR;
    assert_eq!(pins.peek(Some(SESSION), now).as_deref(), Some("b"));
    assert_eq!(pins.pins[SESSION].last_used, 1000.0, "a peek is not use");
    now += 1.0;
    assert_eq!(pins.peek(Some(SESSION), now), None);
    assert_eq!(pins.peek(None, now), None);
    assert_eq!(pins.peek(Some(OTHER), now), None);
}

#[test]
fn the_list_is_newest_first_and_shortens_ids_and_a_rename_follows() {
    let mut pins = SessionPins::new();
    pins.set(SESSION, Some("a"), 1.0);
    pins.set(OTHER, Some("b"), 2.0);
    pins.rename("a", "c");
    let text = |v: Vec<Value>| js::stringify(&Value::Array(v));
    assert_eq!(
        text(pins.list(false, 3.0)),
        r#"[{"session":"9d0e4c11","account":"b","since":2,"lastUsed":2},{"session":"3f2a1b9c","account":"c","since":1,"lastUsed":1}]"#
    );
    assert_eq!(pins.list(true, 3.0)[0]["id"], OTHER);
}
