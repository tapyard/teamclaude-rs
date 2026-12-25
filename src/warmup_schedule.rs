//! When the keep-warm message goes out (`src/warmup-schedule.js`), so that the five-hour window it starts ends at the
//! time of day the operator chose. A `reset` schedule means that time every day; a `rolling` one goes on from an
//! anchor in steps of the window.
//!
//! Resolved schedules are JSON objects: status, quota and MCP answers carry them as they are.

use jiff::tz::{Offset, TimeZone};
use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::js::date::{self, Fields, fields_in, iso_string, offset_ms};
use crate::js::value::number;
use crate::js::{self, truthy};

const HOUR_MS: f64 = 60.0 * 60.0 * 1000.0;
/// Anthropic's.
const WINDOW_MS: f64 = 5.0 * HOUR_MS;
pub const ROLLING_NEAR_RESET_TOLERANCE_MS: f64 = 2.0 * 60.0 * 1000.0;
pub const ROLLING_POST_RESET_BUFFER_MS: f64 = 10.0 * 1000.0;
/// How far ahead a day is looked for on which the wanted time exists.
const DAYS_AHEAD: i64 = 370;

/// A time zone and the name it is shown by.
#[derive(Clone)]
struct Zone {
    name: String,
    zone: TimeZone,
}

/// `new Intl.DateTimeFormat('en-US', { timeZone }).resolvedOptions().timeZone`: IANA names in any case, and bare
/// offsets.
fn resolve_zone(name: &str) -> Option<Zone> {
    if let Some((shown, zone)) = parse_offset(name) {
        return Some(Zone { name: shown, zone });
    }
    let zone = TimeZone::get(name).ok()?;
    let name = zone.iana_name().unwrap_or(name);
    // The names Intl has for UTC.
    let bare = name.strip_prefix("Etc/").unwrap_or(name);
    let utc = ["UTC", "UCT", "GMT", "GMT0", "GMT+0", "GMT-0", "Greenwich", "Universal", "Zulu"].contains(&bare);
    Some(Zone { name: if utc { "UTC".into() } else { name.into() }, zone })
}

/// `+03:00`, `+0300` or `+03`.
fn parse_offset(text: &str) -> Option<(String, TimeZone)> {
    let (sign, digits) = match text.split_at_checked(1)? {
        ("+", rest) => (1, rest),
        ("-", rest) => (-1, rest),
        _ => return None,
    };
    let digits = match digits.split_once(':') {
        Some((h, m)) if h.len() == 2 && m.len() == 2 => format!("{h}{m}"),
        Some(_) => return None,
        None => digits.to_string(),
    };
    if !matches!(digits.len(), 2 | 4) || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hours: i32 = digits[..2].parse().ok().filter(|h| *h < 24)?;
    let minutes: i32 = if digits.len() == 4 { digits[2..].parse().ok().filter(|m| *m < 60)? } else { 0 };
    let seconds = sign * (hours * 3600 + minutes * 60);
    let shown = format!("{}{hours:02}:{minutes:02}", if seconds < 0 { '-' } else { '+' });
    Some((shown, TimeZone::fixed(Offset::from_seconds(seconds).ok()?)))
}

/// A schedule's settings, checked.
struct Schedule {
    /// `HH:MM`.
    reset_time: String,
    hour: u32,
    minute: u32,
    zone: Zone,
    rolling: bool,
}

fn normalize_schedule(schedule: &Value) -> Result<Schedule> {
    let text = schedule["resetTime"].as_str().unwrap_or("");
    let time = text.split_once(':').and_then(|(h, m)| {
        let two = |s: &str, limit: u32| {
            let digits = s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit());
            digits.then(|| s.parse::<u32>().ok()).flatten().filter(|n| *n < limit)
        };
        Some((two(h, 24)?, two(m, 60)?))
    });
    let Some((hour, minute)) = time else {
        return Err(Error::new("reset time must use HH:MM in the 00:00-23:59 range"));
    };
    if !truthy(&schedule["timezone"]) {
        return Err(Error::new("timezone is required"));
    }
    let name = js::string_of(&schedule["timezone"]);
    let zone = resolve_zone(&name).ok_or_else(|| Error::new(format!("invalid IANA timezone: {name}")))?;
    let mode = &schedule["mode"];
    if !mode.is_null() && mode != "rolling" {
        return Err(Error::new(format!("unknown warm-up schedule mode: {}", js::string_of(mode))));
    }
    Ok(Schedule { reset_time: text.into(), hour, minute, zone, rolling: mode == "rolling" })
}

/// The first instant at which the wall clock of `zone` shows this time, `None` when it never does (it is skipped by a
/// clock change).
fn local_instant(year: i64, month: u32, day: u32, hour: u32, minute: u32, zone: &TimeZone) -> Option<f64> {
    let naive = date::utc(year, i64::from(month), i64::from(day), i64::from(hour), i64::from(minute), 0, 0);
    let wanted = |f: Fields| (f.year, f.month, f.day, f.hour, f.minute) == (year, month, day, hour, minute);
    (-12..=12)
        .map(|step| naive - offset_ms(naive + f64::from(step) * 3.0 * HOUR_MS, zone))
        .filter(|at| fields_in(*at, zone).is_some_and(wanted))
        .reduce(f64::min)
}

/// The next reset at the wanted time of day whose window starts after `now`.
fn next_reset(schedule: &Schedule, now: f64) -> Option<f64> {
    let zone = &schedule.zone.zone;
    let today = fields_in(now, zone)?;
    (0..DAYS_AHEAD).find_map(|ahead| {
        let date =
            date::utc_fields(date::utc(today.year, i64::from(today.month), i64::from(today.day) + ahead, 0, 0, 0, 0))?;
        local_instant(date.year, date.month, date.day, schedule.hour, schedule.minute, zone)
            .filter(|reset_at| reset_at - WINDOW_MS > now)
    })
}

/// A rolling schedule to be stored, anchored to the next reset that can still be reached.
pub fn create_rolling_warmup_schedule(schedule: &Value, now: f64) -> Result<Value> {
    let schedule = normalize_schedule(schedule)?;
    let reset_at =
        next_reset(&schedule, now).ok_or_else(|| Error::new("could not resolve the rolling reset anchor"))?;
    Ok(json!({
        "mode": "rolling",
        "resetTime": schedule.reset_time,
        "timezone": schedule.zone.name,
        "anchorResetAt": iso_string(reset_at),
    }))
}

/// The next warm-up of a stored schedule, with what status shows of it. A run that was missed is not made up for.
pub fn resolve_warmup_schedule(schedule: &Value, now: f64) -> Result<Value> {
    let settings = normalize_schedule(schedule)?;
    let zone = &settings.zone;
    let seconds = |ms: f64| number(ms / 1000.0);
    if settings.rolling {
        let anchor = date::parse(schedule["anchorResetAt"].as_str().unwrap_or(""));
        let local = fields_in(anchor, &zone.zone)
            .filter(|_| anchor.is_finite())
            .ok_or_else(|| Error::new("rolling schedule requires a valid anchorResetAt"))?;
        if (local.hour, local.minute, local.second) != (settings.hour, settings.minute, 0) || anchor % 60_000.0 != 0.0 {
            return Err(Error::new(format!("anchorResetAt must match {} {}", settings.reset_time, zone.name)));
        }
        let first = anchor - WINDOW_MS;
        let elapsed = now - first;
        let steps = if elapsed < 0.0 { 0.0 } else { (elapsed / WINDOW_MS).floor() + 1.0 };
        let next = first + steps * WINDOW_MS;
        return Ok(json!({
            "enabled": true,
            "mode": "rolling",
            "timezone": zone.name,
            "resetTime": settings.reset_time,
            "anchorResetAt": iso_string(anchor),
            "cadenceSeconds": seconds(WINDOW_MS),
            "windowSeconds": seconds(WINDOW_MS),
            "nearResetToleranceSeconds": seconds(ROLLING_NEAR_RESET_TOLERANCE_MS),
            "postResetBufferSeconds": seconds(ROLLING_POST_RESET_BUFFER_MS),
            "nextWarmupAt": iso_string(next),
            "nextTargetResetAt": iso_string(next + WINDOW_MS),
            "missedRunPolicy": "skip",
        }));
    }
    let reset_at =
        next_reset(&settings, now).ok_or_else(|| Error::new("could not resolve the next warm-up occurrence"))?;
    let warmup_at = reset_at - WINDOW_MS;
    Ok(json!({
        "enabled": true,
        "mode": "reset",
        "timezone": zone.name,
        "resetTime": settings.reset_time,
        "warmupTime": format_time(warmup_at, &zone.zone),
        "windowSeconds": seconds(WINDOW_MS),
        "nextWarmupAt": iso_string(warmup_at),
        "nextTargetResetAt": iso_string(reset_at),
        "missedRunPolicy": "skip",
    }))
}

fn format_time(at: f64, zone: &TimeZone) -> String {
    fields_in(at, zone).map_or_else(String::new, |f| format!("{:02}:{:02}", f.hour, f.minute))
}

fn local_date_time(at: f64, zone: &TimeZone) -> String {
    let day = fields_in(at, zone).map_or_else(String::new, |f| format!("{}-{:02}-{:02}", f.year, f.month, f.day));
    format!("{day} {}", format_time(at, zone))
}

/// `UTC+03:00`.
fn zone_label(at: f64, zone: &TimeZone) -> String {
    let offset = (offset_ms(at, zone) / 1000.0) as i64;
    let (sign, s) = (if offset < 0 { '-' } else { '+' }, offset.abs());
    let odd = if s % 60 == 0 { String::new() } else { format!(":{:02}", s % 60) };
    format!("UTC{sign}{:02}:{:02}{odd}", s / 3600, s / 60 % 60)
}

/// What `teamclaude warmup` says of the schedule it saved, in its local time and, where clocks change, in absolute
/// time too.
pub fn format_warmup_schedule_confirmation(schedule: &Value, now: f64) -> Result<String> {
    let resolved = resolve_warmup_schedule(schedule, now)?;
    let Zone { name, zone } = normalize_schedule(schedule)?.zone;
    let at = |key: &str| date::parse(resolved[key].as_str().unwrap_or(""));
    let text = |key: &str| js::string_of(&resolved[key]);
    let (warmup_at, reset_at) = (at("nextWarmupAt"), at("nextTargetResetAt"));
    let lines = if resolved["mode"] == "rolling" {
        let instant =
            |at: f64| format!("{} {name} ({}; {})", local_date_time(at, &zone), zone_label(at, &zone), iso_string(at));
        vec![
            "Rolling warm-up schedule saved".to_string(),
            format!("Reset anchor:   {}", instant(at("anchorResetAt"))),
            "Cadence:        every 5 hours (Anthropic-defined)".into(),
            format!(
                "Near reset:     wait up to {} minutes; warm {}s after reset",
                ROLLING_NEAR_RESET_TOLERANCE_MS / 60_000.0,
                ROLLING_POST_RESET_BUFFER_MS / 1000.0
            ),
            format!("Next warm-up:   {}", instant(warmup_at)),
            format!("Expected reset: {}", instant(reset_at)),
        ]
    } else {
        vec![
            "Warm-up schedule saved".to_string(),
            format!("Target reset:   daily at {} {name} ({})", text("resetTime"), zone_label(reset_at, &zone)),
            format!(
                "Warm-up:        daily at {} {name} ({} UTC)",
                text("warmupTime"),
                format_time(warmup_at, &TimeZone::UTC)
            ),
            "Quota window:   5 hours (Anthropic-defined)".into(),
            format!("Next warm-up:   {} {name}", local_date_time(warmup_at, &zone)),
            format!("Expected reset: {} {name}", local_date_time(reset_at, &zone)),
        ]
    };
    Ok(format!("{}\nMissed runs:    skipped", lines.join("\n")))
}

/// Whichever warm-up the config asks for: a schedule, an interval or none.
pub fn resolve_warmup_config(config: &Value, now: f64) -> Result<Value> {
    if truthy(&config["warmupSchedule"]) {
        return resolve_warmup_schedule(&config["warmupSchedule"], now);
    }
    let interval = js::number_of(&config["warmupSeconds"]);
    Ok(if interval > 0.0 {
        json!({"enabled": true, "mode": "interval", "intervalSeconds": number(interval)})
    } else {
        json!({"enabled": false, "mode": "off"})
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::js::value::deep_equal;

    fn moscow() -> Value {
        json!({"resetTime": "15:30", "timezone": "Europe/Moscow"})
    }

    fn at(iso: &str) -> f64 {
        date::parse(iso)
    }

    fn assert_same(actual: &Value, expected: &Value) {
        assert!(deep_equal(actual, expected), "{actual}\n{expected}");
    }

    // js: warmup-schedule.test.js:6
    #[test]
    fn today_is_chosen_while_its_warm_up_is_ahead() {
        assert_same(
            &resolve_warmup_schedule(&moscow(), at("2026-09-01T06:00:00.000Z")).unwrap(),
            &json!({
                "enabled": true,
                "mode": "reset",
                "timezone": "Europe/Moscow",
                "resetTime": "15:30",
                "warmupTime": "10:30",
                "windowSeconds": 18_000,
                "nextWarmupAt": "2026-09-01T07:30:00.000Z",
                "nextTargetResetAt": "2026-09-01T12:30:00.000Z",
                "missedRunPolicy": "skip",
            }),
        );
    }

    // js: warmup-schedule.test.js:26
    // js: warmup-schedule.test.js:37
    #[test]
    fn a_missed_warm_up_is_skipped_also_when_it_is_due_this_instant() {
        for now in ["2026-09-01T08:00:00.000Z", "2026-09-01T07:30:00.000Z"] {
            let next = resolve_warmup_schedule(&moscow(), at(now)).unwrap();
            assert_eq!(next["nextWarmupAt"], "2026-09-02T07:30:00.000Z");
            assert_eq!(next["nextTargetResetAt"], "2026-09-02T12:30:00.000Z");
        }
    }

    // js: warmup-schedule.test.js:47
    #[test]
    fn a_rolling_schedule_goes_on_from_its_anchor() {
        let mut schedule = moscow();
        schedule["mode"] = json!("rolling");
        schedule["anchorResetAt"] = json!("2026-09-01T12:30:00.000Z");
        assert_same(
            &resolve_warmup_schedule(&schedule, at("2026-09-02T08:00:00.000Z")).unwrap(),
            &json!({
                "enabled": true,
                "mode": "rolling",
                "timezone": "Europe/Moscow",
                "resetTime": "15:30",
                "anchorResetAt": "2026-09-01T12:30:00.000Z",
                "cadenceSeconds": 18_000,
                "windowSeconds": 18_000,
                "nearResetToleranceSeconds": 120,
                "postResetBufferSeconds": 10,
                "nextWarmupAt": "2026-09-02T08:30:00.000Z",
                "nextTargetResetAt": "2026-09-02T13:30:00.000Z",
                "missedRunPolicy": "skip",
            }),
        );
    }

    // js: warmup-schedule.test.js:75
    // js: warmup-schedule.test.js:93
    #[test]
    fn a_new_rolling_schedule_is_anchored_to_the_next_reset_within_reach() {
        let now = at("2026-09-03T08:00:00.000Z");
        let schedule = create_rolling_warmup_schedule(&moscow(), now).unwrap();
        assert_eq!(
            schedule,
            json!({"mode": "rolling", "resetTime": "15:30", "timezone": "Europe/Moscow", "anchorResetAt": "2026-09-04T12:30:00.000Z"})
        );
        let resolved = resolve_warmup_schedule(&schedule, now).unwrap();
        assert_eq!(resolved["nextWarmupAt"], "2026-09-04T07:30:00.000Z");
        assert_eq!(resolved["nextTargetResetAt"], "2026-09-04T12:30:00.000Z");
        let edge = create_rolling_warmup_schedule(&moscow(), at("2026-09-03T07:30:00.000Z")).unwrap();
        assert_eq!(edge["anchorResetAt"], "2026-09-04T12:30:00.000Z");
    }

    // js: warmup-schedule.test.js:103
    #[test]
    fn the_confirmation_is_clear_across_clock_changes() {
        let said = |anchor: &str, now: &str| {
            let schedule = json!({"mode": "rolling", "resetTime": "06:30", "timezone": "America/New_York", "anchorResetAt": anchor});
            format_warmup_schedule_confirmation(&schedule, at(now)).unwrap()
        };
        assert_eq!(
            said("2026-11-01T11:30:00.000Z", "2026-11-01T04:00:00.000Z"),
            "Rolling warm-up schedule saved\n\
             Reset anchor:   2026-11-01 06:30 America/New_York (UTC-05:00; 2026-11-01T11:30:00.000Z)\n\
             Cadence:        every 5 hours (Anthropic-defined)\n\
             Near reset:     wait up to 2 minutes; warm 10s after reset\n\
             Next warm-up:   2026-11-01 01:30 America/New_York (UTC-05:00; 2026-11-01T06:30:00.000Z)\n\
             Expected reset: 2026-11-01 06:30 America/New_York (UTC-05:00; 2026-11-01T11:30:00.000Z)\n\
             Missed runs:    skipped"
        );
        let spring = said("2026-03-08T10:30:00.000Z", "2026-03-08T04:00:00.000Z");
        for line in [
            "Next warm-up:   2026-03-08 00:30 America/New_York (UTC-05:00; 2026-03-08T05:30:00.000Z)",
            "Expected reset: 2026-03-08 06:30 America/New_York (UTC-04:00; 2026-03-08T10:30:00.000Z)",
        ] {
            assert!(spring.contains(line), "{spring}");
        }
    }

    #[test]
    fn a_daily_schedule_is_confirmed_in_its_own_time() {
        assert_eq!(
            format_warmup_schedule_confirmation(&moscow(), at("2026-09-01T06:00:00.000Z")).unwrap(),
            "Warm-up schedule saved\n\
             Target reset:   daily at 15:30 Europe/Moscow (UTC+03:00)\n\
             Warm-up:        daily at 10:30 Europe/Moscow (07:30 UTC)\n\
             Quota window:   5 hours (Anthropic-defined)\n\
             Next warm-up:   2026-09-01 10:30 Europe/Moscow\n\
             Expected reset: 2026-09-01 15:30 Europe/Moscow\n\
             Missed runs:    skipped"
        );
    }

    // js: warmup-schedule.test.js:124
    #[test]
    fn the_window_is_five_real_hours_across_a_clock_change() {
        let schedule = json!({"resetTime": "06:30", "timezone": "America/New_York"});
        let next = resolve_warmup_schedule(&schedule, at("2026-03-08T04:00:00.000Z")).unwrap();
        assert_eq!(next["warmupTime"], "00:30");
        assert_eq!(next["nextWarmupAt"], "2026-03-08T05:30:00.000Z");
        assert_eq!(next["nextTargetResetAt"], "2026-03-08T10:30:00.000Z");
        // A time the clock skips that day does not exist; one it repeats is the first.
        let target = |time: &str, now: &str| {
            let schedule = json!({"resetTime": time, "timezone": "America/New_York"});
            resolve_warmup_schedule(&schedule, at(now)).unwrap()["nextTargetResetAt"].clone()
        };
        assert_eq!(target("02:30", "2026-03-07T20:00:00.000Z"), "2026-03-09T06:30:00.000Z");
        assert_eq!(target("01:30", "2026-10-31T20:00:00.000Z"), "2026-11-01T05:30:00.000Z");
    }

    fn refusal(schedule: Value) -> String {
        resolve_warmup_schedule(&schedule, 0.0).unwrap_err().message.clone()
    }

    // js: warmup-schedule.test.js:136
    // js: warmup-schedule.test.js:149
    #[test]
    fn a_schedule_that_makes_no_sense_is_refused() {
        for time in ["25:00", "12:60", "1:30", "12:3", "12:30 ", ""] {
            assert_eq!(
                refusal(json!({"resetTime": time, "timezone": "Europe/Moscow"})),
                "reset time must use HH:MM in the 00:00-23:59 range"
            );
        }
        assert_eq!(refusal(json!({"resetTime": "15:30", "timezone": "Moscow"})), "invalid IANA timezone: Moscow");
        assert_eq!(refusal(json!({"resetTime": "15:30"})), "timezone is required");
        let rolling = |anchor: Value| {
            let mut schedule = moscow();
            schedule["mode"] = json!("rolling");
            schedule["anchorResetAt"] = anchor;
            refusal(schedule)
        };
        for anchor in ["2026-09-01T12:30:00.999Z", "2026-09-01T12:00:00.000Z"] {
            assert_eq!(rolling(json!(anchor)), "anchorResetAt must match 15:30 Europe/Moscow");
        }
        assert_eq!(rolling(json!(null)), "rolling schedule requires a valid anchorResetAt");
        let mut unknown = moscow();
        unknown["mode"] = json!("typo");
        assert_eq!(refusal(unknown), "unknown warm-up schedule mode: typo");
    }

    #[test]
    fn a_zone_is_an_iana_name_or_an_offset() {
        for (given, shown, label) in [
            ("europe/moscow", "Europe/Moscow", "UTC+03:00"),
            ("Etc/UTC", "UTC", "UTC+00:00"),
            ("GMT", "UTC", "UTC+00:00"),
            ("+03:00", "+03:00", "UTC+03:00"),
            ("-0330", "-03:30", "UTC-03:30"),
            ("Asia/Kolkata", "Asia/Kolkata", "UTC+05:30"),
        ] {
            let zone = resolve_zone(given).unwrap();
            assert_eq!((zone.name.as_str(), zone_label(0.0, &zone.zone).as_str()), (shown, label));
        }
        for bad in ["+24:00", "+3", "+03:0", "Nowhere/City", "+"] {
            assert!(resolve_zone(bad).is_none(), "{bad}");
        }
    }

    // js: warmup-schedule.test.js:180
    #[test]
    fn the_config_asks_for_a_schedule_an_interval_or_nothing() {
        let now = at("2026-09-01T06:00:00.000Z");
        let config = |config: Value| resolve_warmup_config(&config, now).unwrap();
        assert_eq!(config(json!({"warmupSchedule": moscow()}))["nextWarmupAt"], "2026-09-01T07:30:00.000Z");
        assert_same(
            &config(json!({"warmupSeconds": 300})),
            &json!({"enabled": true, "mode": "interval", "intervalSeconds": 300}),
        );
        assert_eq!(config(json!({})), json!({"enabled": false, "mode": "off"}));
        assert_eq!(config(json!({"warmupSeconds": "soon"})), json!({"enabled": false, "mode": "off"}));
    }
}
