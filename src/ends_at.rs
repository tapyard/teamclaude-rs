//! An account's end time, `accounts[].endsAt` (`src/ends-at.js`): the moment the operator knows the account stops
//! being usable, which no usage answer states. One parser, so that the loader, the reload and `teamrouter ends` read
//! one text as one instant.

use serde_json::Value;

use crate::js::{self, date};

/// The last instant a `Date` can hold.
const MAX_DATE_MS: f64 = 8.64e15;

/// An end time as epoch ms, `None` when the value is not one: a positive number of ms (or a string of digits), or an
/// ISO 8601 text. A bare date is the start of that day in local time, as is a time without an offset. Anything looser
/// is refused, not guessed at.
pub fn parse_ends_at(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64().filter(|ms| *ms > 0.0 && *ms <= MAX_DATE_MS).map(f64::trunc),
        Value::String(text) => parse_text(js::trim(text)),
        _ => None,
    }
}

fn parse_text(text: &str) -> Option<f64> {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if digits(text) && text.len() <= 16 {
        return Some(js::parse_number(text)).filter(|ms| *ms > 0.0);
    }
    if is_date(text) {
        let part = |range| text.get(range).and_then(|s: &str| s.parse::<i64>().ok());
        let (year, month, day) = (part(0..4)?, part(5..7)?, part(8..10)?);
        let start = date::local(year, month, day, 0, 0, 0, 0);
        // An impossible day rolls over into the next month (Feb 31 is Mar 3): a day nobody wrote.
        let fields = date::local_fields(start)?;
        let same = (fields.year, i64::from(fields.month), i64::from(fields.day)) == (year, month, day);
        return same.then_some(start);
    }
    if !is_date_time(text) {
        return None;
    }
    let ms = date::parse(&text.replacen(' ', "T", 1));
    (ms.is_finite() && ms > 0.0).then_some(ms)
}

/// `YYYY-MM-DD`.
fn is_date(text: &str) -> bool {
    text.len() == 10 && matches_shape(text, "0000-00-00")
}

/// `YYYY-MM-DD`, `T` or a blank, `HH:MM`, then optionally seconds, a fraction of up to nine digits, and an offset.
fn is_date_time(text: &str) -> bool {
    let Some((head, rest)) = text.split_at_checked(16) else { return false };
    let head = head.replacen(['T', 't', ' '], "T", 1);
    if !matches_shape(&head, "0000-00-00T00:00") {
        return false;
    }
    let mut rest = rest;
    if let Some((seconds, after)) = rest.split_at_checked(3)
        && matches_shape(seconds, ":00")
    {
        rest = after;
        if let Some(fraction) = rest.strip_prefix('.') {
            let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
            if !(1..=9).contains(&digits) {
                return false;
            }
            rest = &fraction[digits..];
        }
    }
    rest.is_empty() || rest.eq_ignore_ascii_case("z") || matches_shape(&rest.replacen('-', "+", 1), "+00:00")
}

/// `0` in `shape` stands for a digit, anything else for itself.
fn matches_shape(text: &str, shape: &str) -> bool {
    text.len() == shape.len()
        && text.bytes().zip(shape.bytes()).all(|(t, s)| if s == b'0' { t.is_ascii_digit() } else { t == s })
}

const MINUTE_MS: f64 = 60_000.0;
const HOUR_MS: f64 = 60.0 * MINUTE_MS;
const DAY_MS: f64 = 24.0 * HOUR_MS;

/// An end time for a status row: the local date, the time when it is not midnight, and how far off it is:
/// `2026-12-01 (in 6 days)`, or `2026-12-01 (ended)`.
pub fn describe_ends_at(ends_at: f64, now: f64) -> String {
    let when = match date::local_fields(ends_at) {
        None => "NaN-NaN-NaN NaN:NaN".into(),
        Some(d) => {
            let day = format!("{}-{:02}-{:02}", d.year, d.month, d.day);
            if d.hour == 0 && d.minute == 0 { day } else { format!("{day} {:02}:{:02}", d.hour, d.minute) }
        }
    };
    let left = ends_at - now;
    if left <= 0.0 {
        return format!("{when} (ended)");
    }
    let count = |unit_ms: f64, unit: &str| {
        let n = (left / unit_ms).floor();
        format!("{n} {unit}{}", if n == 1.0 { "" } else { "s" })
    };
    let span = if left >= DAY_MS {
        count(DAY_MS, "day")
    } else if left >= HOUR_MS {
        count(HOUR_MS, "hour")
    } else if left >= MINUTE_MS {
        count(MINUTE_MS, "minute")
    } else {
        "under a minute".into()
    };
    format!("{when} (in {span})")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::env;

    const START: f64 = 1_899_374_400_000.0;

    fn zone(name: &str) -> env::Scope {
        env::scoped(&[("TZ", Some(name))])
    }

    fn local(day: i64, hour: i64, minute: i64) -> f64 {
        date::local(2030, 12, day, hour, minute, 0, 0)
    }

    // js: account-ends-at.test.js:49
    #[test]
    fn epoch_milliseconds_and_iso_8601_and_nothing_else() {
        let _tz = zone("Asia/Yekaterinburg");
        assert_eq!(START, date::parse("2030-03-10T12:00:00Z"));
        for value in [
            json!(START),
            json!("1899374400000"),
            json!("2030-03-10T12:00:00Z"),
            json!("2030-03-10T21:00:00+09:00"),
            json!(" 2030-03-10T12:00:00.000Z "),
        ] {
            assert_eq!(parse_ends_at(&value), Some(START), "{value}");
        }
        let half_past_eight = date::local(2030, 3, 10, 8, 30, 0, 0);
        assert_eq!(half_past_eight, date::parse("2030-03-10T03:30:00Z"));
        for text in ["2030-03-10T08:30", "2030-03-10 08:30"] {
            assert_eq!(parse_ends_at(&json!(text)), Some(half_past_eight));
        }
        for bad in [
            json!(null),
            json!(""),
            json!("soon"),
            json!("Dec 1 2030"),
            json!("2030-13-01"),
            json!("2030-02-31"),
            json!("2030-03-10T25:00:00Z"),
            json!(-1),
            json!(0),
            json!(true),
            json!({}),
            json!([]),
            json!("12:00"),
            json!("2030-03-10T12:00:00."),
            json!("2030-03-10T12:00:00.1234567890"),
            json!("2030-03-10T12:00+0900"),
            json!("2030-03-10T12:0\u{663}"),
        ] {
            assert_eq!(parse_ends_at(&bad), None, "{bad}");
        }
    }

    // js: account-ends-at.test.js:65
    #[test]
    fn a_bare_date_is_the_start_of_that_local_day() {
        let _tz = zone("America/New_York");
        assert_eq!(parse_ends_at(&json!("2030-12-01")), Some(date::parse("2030-12-01T05:00:00Z")));
    }

    // js: account-ends-at.test.js:69
    #[test]
    fn a_status_row_says_the_date_and_how_far_off_it_is() {
        let _tz = zone("Asia/Yekaterinburg");
        let end = local(1, 0, 0);
        for (now, expected) in [
            (end - 6.0 * DAY_MS - HOUR_MS, "2030-12-01 (in 6 days)"),
            (end - DAY_MS, "2030-12-01 (in 1 day)"),
            (end - 5.0 * HOUR_MS, "2030-12-01 (in 5 hours)"),
            (end - 90_000.0, "2030-12-01 (in 1 minute)"),
            (end - 1000.0, "2030-12-01 (in under a minute)"),
            (end, "2030-12-01 (ended)"),
            (end + DAY_MS, "2030-12-01 (ended)"),
        ] {
            assert_eq!(describe_ends_at(end, now), expected);
        }
        assert_eq!(describe_ends_at(local(1, 9, 5), end - DAY_MS), "2030-12-01 09:05 (in 1 day)");
    }

    // js: account-ends-at.test.js:486
    #[test]
    fn a_number_no_date_can_hold_is_not_an_end_time() {
        assert_eq!(parse_ends_at(&json!(1e300)), None);
        assert_eq!(parse_ends_at(&json!(8.64e15)), Some(8.64e15));
    }
}
