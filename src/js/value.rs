//! Type conversions on JSON values.
//!
//! `value["a"]["b"]` on a `serde_json::Value` already behaves like `value?.a?.b` with a missing key read as
//! `Null`; use `.get()` where the sample tells `undefined` from `null`.

use serde_json::Value;

use super::number;

/// `!!value`.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `!!value` where a missing key is `undefined`.
pub fn truthy_opt(v: Option<&Value>) -> bool {
    v.is_some_and(truthy)
}

/// `typeof v === 'object' && v !== null` (arrays included).
pub fn is_object(v: &Value) -> bool {
    matches!(v, Value::Array(_) | Value::Object(_))
}

/// `Number(value)`; for `undefined` use `f64::NAN`.
pub fn number_of(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => number::parse_number(s),
        Value::Array(_) => number::parse_number(&string_of(v)),
        Value::Object(_) => f64::NAN,
    }
}

/// `String(value)`; for `undefined` use `"undefined"`.
pub fn string_of(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => number::to_string(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            items.iter().map(|i| if i.is_null() { String::new() } else { string_of(i) }).collect::<Vec<_>>().join(",")
        }
        Value::Object(_) => "[object Object]".into(),
    }
}

/// A finite number as a JSON value; anything else is `null`, as `JSON.stringify` has it.
pub fn number(x: f64) -> Value {
    serde_json::Number::from_f64(x).map_or(Value::Null, Value::Number)
}

/// `value` as a JS number, only when it is one (`typeof v === 'number'`).
pub fn as_number(v: &Value) -> Option<f64> {
    v.as_f64()
}

/// Whether two JSON values are the same to JS: `1` and `1.0` are, though `Value`'s own `==` tells them apart, and
/// the order of keys does not count.
pub fn deep_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| deep_equal(a, b)),
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(key, a)| b.get(key).is_some_and(|b| deep_equal(a, b)))
        }
        _ => a == b,
    }
}
