//! `Date`: parsing, UTC and local fields, the output forms the sample uses.
//!
//! Times are epoch milliseconds in an `f64`, like the value inside a JS `Date`; NaN is an invalid date.

use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;

use super::string::pad_start;

const MS_PER_DAY: f64 = 86_400_000.0;
/// The largest time a `Date` holds, 8.64e15 ms either way of the epoch.
const MAX_TIME: f64 = 8.64e15;

pub const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
pub const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

/// The calendar fields of a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fields {
    pub year: i64,
    /// 1 to 12; `getMonth() + 1`.
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub ms: u32,
    /// 0 is Sunday; `getDay()`.
    pub weekday: usize,
}

/// Days from the epoch to a proleptic Gregorian date.
fn days_from_civil(year: i64, month: u32, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = i64::from((month + 9) % 12);
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// `Date.UTC(year, month - 1, day, hour, minute, second, ms)`; fields may overflow their range, as in JS, and
/// a year from 0 to 99 is taken as written.
pub fn utc(year: i64, month: i64, day: i64, hour: i64, minute: i64, second: i64, ms: i64) -> f64 {
    let months = year * 12 + (month - 1);
    let days = days_from_civil(months.div_euclid(12), months.rem_euclid(12) as u32 + 1, 1) + (day - 1);
    let time = ((hour * 60 + minute) * 60 + second) * 1000 + ms;
    time_clip(days as f64 * MS_PER_DAY + time as f64)
}

fn time_clip(t: f64) -> f64 {
    if t.is_finite() && t.abs() <= MAX_TIME { t.trunc() + 0.0 } else { f64::NAN }
}

/// The UTC fields of `t`, or `None` for an invalid date.
pub fn utc_fields(t: f64) -> Option<Fields> {
    let t = time_clip(t);
    if t.is_nan() {
        return None;
    }
    let days = (t / MS_PER_DAY).floor();
    let rest = (t - days * MS_PER_DAY) as u32;
    let (year, month, day) = civil_from_days(days as i64);
    Some(Fields {
        year,
        month,
        day,
        hour: rest / 3_600_000,
        minute: rest / 60_000 % 60,
        second: rest / 1000 % 60,
        ms: rest % 1000,
        weekday: (days as i64 + 4).rem_euclid(7) as usize,
    })
}

/// The process's time zone: `TZ`, else the system's; UTC when neither can be read.
pub fn local_zone() -> TimeZone {
    match crate::env::var("TZ") {
        Some(tz) if !tz.is_empty() => {
            let name = tz.strip_prefix(':').unwrap_or(&tz);
            TimeZone::get(name).or_else(|_| TimeZone::posix(name)).unwrap_or(TimeZone::UTC)
        }
        _ => TimeZone::try_system().unwrap_or(TimeZone::UTC),
    }
}

/// How far `zone` is ahead of UTC at `t`, in ms.
pub fn offset_ms(t: f64, zone: &TimeZone) -> f64 {
    match Timestamp::from_millisecond(t as i64) {
        Ok(ts) => f64::from(zone.to_offset(ts).seconds()) * 1000.0,
        Err(_) => 0.0,
    }
}

/// The fields of `t` in `zone`.
pub fn fields_in(t: f64, zone: &TimeZone) -> Option<Fields> {
    utc_fields(t + offset_ms(t, zone))
}

/// The local fields of `t`: `getFullYear()`, `getHours()` and the rest.
pub fn local_fields(t: f64) -> Option<Fields> {
    fields_in(t, &local_zone())
}

/// A wall-clock time (as `utc` gives it) in `zone` as epoch ms. A time a clock change repeats is the first of
/// the two, one it skips is moved forward, as in JS.
pub fn zone_to_utc(wall: f64, zone: &TimeZone) -> f64 {
    let Some(f) = utc_fields(wall) else { return f64::NAN };
    let civil = i16::try_from(f.year).ok().and_then(|year| {
        DateTime::new(
            year,
            f.month as i8,
            f.day as i8,
            f.hour as i8,
            f.minute as i8,
            f.second as i8,
            f.ms as i32 * 1_000_000,
        )
        .ok()
    });
    match civil.and_then(|dt| zone.to_ambiguous_timestamp(dt).compatible().ok()) {
        Some(ts) => ts.as_millisecond() as f64,
        None => wall,
    }
}

/// `new Date(year, month - 1, day, hour, minute, second, ms).getTime()` for a year of three digits or more.
pub fn local(year: i64, month: i64, day: i64, hour: i64, minute: i64, second: i64, ms: i64) -> f64 {
    zone_to_utc(utc(year, month, day, hour, minute, second, ms), &local_zone())
}

/// `new Date(t).toISOString()`, or `None` where JS throws a RangeError.
pub fn iso(t: f64) -> Option<String> {
    let f = utc_fields(t)?;
    let year = if (0..=9999).contains(&f.year) {
        format!("{:04}", f.year)
    } else {
        format!("{}{:06}", if f.year < 0 { '-' } else { '+' }, f.year.abs())
    };
    Some(format!("{year}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z", f.month, f.day, f.hour, f.minute, f.second, f.ms))
}

/// `new Date(t).toISOString()` for a time known to be valid; an invalid one reads "Invalid Date".
pub fn iso_string(t: f64) -> String {
    iso(t).unwrap_or_else(|| "Invalid Date".into())
}

/// `new Date(t).toUTCString()`, the form of the HTTP `Date` header.
pub fn utc_string(t: f64) -> String {
    match utc_fields(t) {
        Some(f) => format!(
            "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
            WEEKDAYS[f.weekday],
            f.day,
            MONTHS[f.month as usize - 1],
            f.year,
            f.hour,
            f.minute,
            f.second
        ),
        None => "Invalid Date".into(),
    }
}

/// `new Date(t).toLocaleTimeString('en-US', { hour12: false })`: `HH:MM:SS`, local time.
pub fn local_time_24h(t: f64) -> String {
    match local_fields(t) {
        Some(f) => format!("{:02}:{:02}:{:02}", f.hour, f.minute, f.second),
        None => "Invalid Date".into(),
    }
}

/// `Date.parse(s)`: the ISO forms, then the looser ones V8 accepts (HTTP dates, `Dec 25, 2026`, `12/25/2026`).
pub fn parse(s: &str) -> f64 {
    parse_in(s, &local_zone())
}

fn parse_in(s: &str, zone: &TimeZone) -> f64 {
    if let Some(t) = parse_iso(s, zone) {
        return t;
    }
    parse_legacy(s, zone).unwrap_or(f64::NAN)
}

/// Exactly `n` digits at the start of `s`.
fn take_digits(s: &str, n: usize) -> Option<(i64, &str)> {
    let head = s.get(..n)?;
    if !head.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((head.parse().ok()?, &s[n..]))
}

fn parse_iso(s: &str, zone: &TimeZone) -> Option<f64> {
    let (year, mut rest) = match s.as_bytes().first()? {
        sign @ (b'+' | b'-') => {
            let (y, rest) = take_digits(&s[1..], 6)?;
            if *sign == b'-' {
                if y == 0 {
                    return None;
                }
                (-y, rest)
            } else {
                (y, rest)
            }
        }
        _ => take_digits(s, 4)?,
    };
    let mut month = 1;
    let mut day = 1;
    if let Some(r) = rest.strip_prefix('-') {
        (month, rest) = take_digits(r, 2)?;
        if let Some(r) = rest.strip_prefix('-') {
            (day, rest) = take_digits(r, 2)?;
        }
    }
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if rest.is_empty() {
        return Some(utc(year, month, day, 0, 0, 0, 0));
    }
    let r = rest.strip_prefix('T').or_else(|| rest.strip_prefix('t'))?;
    let (hour, r) = take_digits(r, 2)?;
    let (minute, mut r) = take_digits(r.strip_prefix(':')?, 2)?;
    let mut second = 0;
    let mut ms = 0;
    if let Some(tail) = r.strip_prefix(':') {
        (second, r) = take_digits(tail, 2)?;
        if let Some(tail) = r.strip_prefix('.') {
            let end = tail.find(|c: char| !c.is_ascii_digit()).unwrap_or(tail.len());
            if end == 0 {
                return None;
            }
            // Digits past the milliseconds are dropped, not rounded.
            ms = format!("{:0<3}", &tail[..end]).get(..3)?.parse().ok()?;
            r = &tail[end..];
        }
    }
    let day_end = hour == 24 && minute == 0 && second == 0 && ms == 0;
    if !(hour < 24 || day_end) || minute > 59 || second > 59 {
        return None;
    }
    let wall = utc(year, month, day, hour, minute, second, ms);
    if r.is_empty() {
        return Some(zone_to_utc(wall, zone));
    }
    if r == "Z" || r == "z" {
        return Some(wall);
    }
    let sign = match r.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let (oh, r) = take_digits(&r[1..], 2)?;
    let (om, r) = take_digits(r.strip_prefix(':').unwrap_or(r), 2)?;
    if !r.is_empty() || oh > 23 || om > 59 {
        return None;
    }
    Some(time_clip(wall - (sign * (oh * 60 + om) * 60_000) as f64))
}

/// V8's fallback parser, for the shapes it is actually given: a date in words or numbers, a time, a zone.
fn parse_legacy(s: &str, zone: &TimeZone) -> Option<f64> {
    let b = s.as_bytes();
    let mut i = 0;
    let mut numbers: Vec<(i64, usize)> = Vec::new();
    let mut named_month: Option<i64> = None;
    let mut time: Vec<i64> = Vec::new();
    let mut ms = 0;
    let mut pm: Option<bool> = None;
    let mut offset: Option<i64> = None;
    let mut depth = 0usize;
    while let Some(&c) = b.get(i) {
        if c == b'(' {
            depth += 1;
            i += 1;
            continue;
        }
        if depth > 0 {
            depth -= usize::from(c == b')');
            i += 1;
            continue;
        }
        if c.is_ascii_digit() {
            let start = i;
            while b.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
            let value = s[start..i].parse::<i64>().ok()?;
            let in_time = !time.is_empty() && start > 0 && b[start - 1] == b':';
            if b.get(i) == Some(&b':') && time.len() < 3 {
                time.push(value);
                i += 1;
            } else if in_time {
                time.push(value);
                if time.len() == 3 && b.get(i) == Some(&b'.') {
                    let from = i + 1;
                    i = from;
                    while b.get(i).is_some_and(u8::is_ascii_digit) {
                        i += 1;
                    }
                    ms = format!("{:0<3}", &s[from..i]).get(..3)?.parse().ok()?;
                }
            } else {
                numbers.push((value, i - start));
            }
            continue;
        }
        if c.is_ascii_alphabetic() {
            let start = i;
            while b.get(i).is_some_and(u8::is_ascii_alphabetic) {
                i += 1;
            }
            let word = s[start..i].to_ascii_lowercase();
            let head = word.get(..3).unwrap_or(&word);
            if let Some(m) = MONTHS.iter().position(|m| m.eq_ignore_ascii_case(head)) {
                named_month = Some(m as i64 + 1);
            } else {
                match word.as_str() {
                    "am" => pm = Some(false),
                    "pm" => pm = Some(true),
                    "z" | "ut" | "utc" | "gmt" => offset = Some(0),
                    "est" => offset = Some(-5 * 60),
                    "edt" => offset = Some(-4 * 60),
                    "cst" => offset = Some(-6 * 60),
                    "cdt" => offset = Some(-5 * 60),
                    "mst" => offset = Some(-7 * 60),
                    "mdt" => offset = Some(-6 * 60),
                    "pst" => offset = Some(-8 * 60),
                    "pdt" => offset = Some(-7 * 60),
                    "t" if !numbers.is_empty() => {}
                    // V8 ignores unknown words only before the first number.
                    _ if numbers.is_empty() && time.is_empty() => {}
                    _ => return None,
                }
            }
            continue;
        }
        if (c == b'+' || c == b'-') && (offset.is_some() || !time.is_empty()) {
            let start = i + 1;
            i = start;
            while b.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
            let digits = &s[start..i];
            let value = digits.parse::<i64>().ok()?;
            let (hours, minutes) = if b.get(i) == Some(&b':') {
                let (m, _) = take_digits(&s[i + 1..], 2)?;
                i += 3;
                (value, m)
            } else if digits.len() <= 2 {
                (value, 0)
            } else {
                (value / 100, value % 100)
            };
            let sign = if c == b'-' { -1 } else { 1 };
            offset = Some(sign * (hours * 60 + minutes));
            continue;
        }
        i += 1;
    }

    let four_digit = |(_, len): (i64, usize)| len >= 3;
    let (year, month, day) = match (named_month, numbers.as_slice()) {
        (Some(m), [d]) => (None, m, *d),
        (Some(m), [a, b]) => {
            if a.0 > 31 || four_digit(*a) {
                (Some(*a), m, *b)
            } else {
                (Some(*b), m, *a)
            }
        }
        (None, [m]) => (None, m.0, (1, 1)),
        (None, [m, d]) => (None, m.0, *d),
        (None, [a, b, c]) => {
            if a.0 > 31 || four_digit(*a) {
                (Some(*a), b.0, *c)
            } else {
                (Some(*c), a.0, *b)
            }
        }
        _ => return None,
    };
    let (year, month, day) = match (year, named_month, numbers.as_slice()) {
        // A lone number is a month, or a year when it cannot be one.
        (None, None, [n]) if n.0 > 31 => (Some(*n), 1, 1),
        _ => (year, month, day.0),
    };
    let year = match year {
        None => 2001,
        Some((y, len)) if len <= 2 && y < 50 => 2000 + y,
        Some((y, len)) if len <= 2 => 1900 + y,
        Some((y, _)) => y,
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut hour = time.first().copied().unwrap_or(0);
    let minute = time.get(1).copied().unwrap_or(0);
    let second = time.get(2).copied().unwrap_or(0);
    if let Some(pm) = pm {
        if !(1..=12).contains(&hour) {
            return None;
        }
        hour = hour % 12 + if pm { 12 } else { 0 };
    }
    if minute > 59 || second > 59 || hour > 24 || (hour == 24 && (minute, second, ms) != (0, 0, 0)) {
        return None;
    }
    let wall = utc(year, month, day, hour, minute, second, ms);
    Some(match offset {
        Some(minutes) => time_clip(wall - (minutes * 60_000) as f64),
        None => zone_to_utc(wall, zone),
    })
}

/// `String(n).padStart(width, '0')`.
pub fn pad(n: u32, width: usize) -> String {
    pad_start(&n.to_string(), width, '0')
}
