//! `Number`: conversion to and from strings, rounding.

use super::string::{trim, trim_start};

/// The largest integer `Number.isSafeInteger` accepts.
pub const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// Decimal digits of a positive finite number (shortest that round-trips) and `n`, the position of the
/// decimal point relative to the first digit, as in the specification of `Number::toString`.
fn shortest_digits(x: f64) -> (String, i32) {
    let formatted = format!("{x:e}");
    let (mantissa, exponent) = formatted.split_once('e').unwrap_or((&formatted, "0"));
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    (digits, exponent.parse::<i32>().unwrap_or(0) + 1)
}

fn zeros(n: i32) -> String {
    "0".repeat(usize::try_from(n).unwrap_or(0))
}

/// `String(x)`.
pub fn to_string(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x == 0.0 {
        return "0".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    let sign = if x < 0.0 { "-" } else { "" };
    let (digits, n) = shortest_digits(x.abs());
    let k = digits.len() as i32;
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", zeros(n - k))
    } else if 0 < n && n <= 21 {
        let (int, frac) = digits.split_at(n as usize);
        format!("{int}.{frac}")
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", zeros(-n))
    } else {
        let e = n - 1;
        let exp_sign = if e < 0 { '-' } else { '+' };
        let (first, rest) = digits.split_at(1);
        let dot = if rest.is_empty() { "" } else { "." };
        format!("{first}{dot}{rest}e{exp_sign}{}", e.abs())
    };
    format!("{sign}{body}")
}

/// Length in bytes of the longest prefix that is a decimal literal (`StrDecimalLiteral` without `Infinity`).
fn decimal_prefix(s: &str) -> usize {
    let b = s.as_bytes();
    let digits = |mut i: usize| {
        let start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        (i, i - start)
    };
    let mut i = usize::from(matches!(b.first(), Some(b'+' | b'-')));
    let (after_int, int_len) = digits(i);
    i = after_int;
    let mut frac_len = 0;
    if b.get(i) == Some(&b'.') {
        let (after_frac, n) = digits(i + 1);
        frac_len = n;
        if int_len > 0 || n > 0 {
            i = after_frac;
        }
    }
    if int_len + frac_len == 0 {
        return 0;
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(b.get(i + 1), Some(b'+' | b'-')));
        let (after_exp, n) = digits(i + 1 + sign);
        if n > 0 {
            i = after_exp;
        }
    }
    i
}

fn infinity_prefix(s: &str) -> Option<(f64, &str)> {
    let (sign, rest) = match s.as_bytes().first() {
        Some(b'-') => (-1.0, &s[1..]),
        Some(b'+') => (1.0, &s[1..]),
        _ => (1.0, s),
    };
    rest.strip_prefix("Infinity").map(|tail| (sign * f64::INFINITY, tail))
}

fn radix_digits(digits: &str, radix: u32) -> f64 {
    let mut value = 0.0;
    for c in digits.chars() {
        match c.to_digit(radix) {
            Some(d) => value = value * f64::from(radix) + f64::from(d),
            None => return f64::NAN,
        }
    }
    value
}

/// `Number(string)`: the whole string has to be a number; an empty or blank one is 0.
pub fn parse_number(s: &str) -> f64 {
    let t = trim(s);
    if t.is_empty() {
        return 0.0;
    }
    if t.len() > 2 {
        let radix = match &t.as_bytes()[..2] {
            b"0x" | b"0X" => Some(16),
            b"0o" | b"0O" => Some(8),
            b"0b" | b"0B" => Some(2),
            _ => None,
        };
        if let Some(radix) = radix {
            return radix_digits(&t[2..], radix);
        }
    }
    if let Some((value, "")) = infinity_prefix(t) {
        return value;
    }
    if decimal_prefix(t) == t.len() { t.parse().unwrap_or(f64::NAN) } else { f64::NAN }
}

/// `parseFloat(string)`.
pub fn parse_float(s: &str) -> f64 {
    let t = trim_start(s);
    if let Some((value, _)) = infinity_prefix(t) {
        return value;
    }
    match decimal_prefix(t) {
        0 => f64::NAN,
        n => t[..n].parse().unwrap_or(f64::NAN),
    }
}

/// `parseInt(string, radix)`; radix 0 stands for "not given" and then accepts `0x`, as radix 16 does.
pub fn parse_int(s: &str, radix: u32) -> f64 {
    let t = trim_start(s);
    let (sign, mut t) = match t.as_bytes().first() {
        Some(b'-') => (-1.0, &t[1..]),
        Some(b'+') => (1.0, &t[1..]),
        _ => (1.0, t),
    };
    let mut radix = radix;
    if (radix == 0 || radix == 16)
        && let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X"))
    {
        t = hex;
        radix = 16;
    }
    if radix == 0 {
        radix = 10;
    }
    let end = t.find(|c: char| !c.is_digit(radix)).unwrap_or(t.len());
    if end == 0 {
        return f64::NAN;
    }
    // Decimal digits go through the correctly rounded parser; accumulating them would drift past 2^53.
    let value = if radix == 10 { t[..end].parse().unwrap_or(f64::NAN) } else { radix_digits(&t[..end], radix) };
    sign * value
}

/// `x.toFixed(digits)`.
pub fn to_fixed(x: f64, digits: usize) -> String {
    if !x.is_finite() || x.abs() >= 1e21 {
        return to_string(x);
    }
    if x < 0.0 {
        return format!("-{}", to_fixed(-x, digits));
    }
    // Rust rounds the exact binary value, as JS does, but takes an exact tie to the even digit where JS takes
    // the larger one. A tie at this digit means x * 2^(digits+1) is an integer, and then one more digit is exact.
    if (x * 2f64.powi(digits as i32 + 1)).fract() == 0.0 {
        let exact = format!("{x:.*}", digits + 1);
        if exact.ends_with('5') {
            return round_up(&exact[..exact.len() - 1]);
        }
    }
    format!("{:.*}", digits, x.abs())
}

/// Add one unit in the last place of a plain decimal; a trailing `.` is dropped.
fn round_up(decimal: &str) -> String {
    let mut out: Vec<u8> = decimal.strip_suffix('.').unwrap_or(decimal).bytes().collect();
    for c in out.iter_mut().rev() {
        match *c {
            b'.' => {}
            b'9' => *c = b'0',
            _ => {
                *c += 1;
                return String::from_utf8_lossy(&out).into_owned();
            }
        }
    }
    format!("1{}", String::from_utf8_lossy(&out))
}

/// `x.toExponential(digits)` for a finite number.
pub fn to_exponential(x: f64, digits: usize) -> String {
    if !x.is_finite() {
        return to_string(x);
    }
    let formatted = exponential_tie(x, digits).unwrap_or_else(|| format!("{x:.digits$e}"));
    match formatted.split_once('e') {
        Some((mantissa, exp)) if !exp.starts_with('-') => format!("{mantissa}e+{exp}"),
        _ => formatted,
    }
}

/// Rust takes an exact tie to the even digit, JS to the larger magnitude: the latter, when `x` is such a tie.
fn exponential_tie(x: f64, digits: usize) -> Option<String> {
    // One digit more than asked ends in 5 for every tie, and for few other numbers.
    let longer = format!("{:.*e}", digits + 1, x.abs());
    if !longer.split_once('e')?.0.ends_with('5') {
        return None;
    }
    // No double has more than 767 significant digits, so this is the exact value.
    let exact = format!("{:.800e}", x.abs());
    let (mantissa, exp) = exact.split_once('e')?;
    let all: String = mantissa.chars().filter(|c| *c != '.').collect();
    let (kept, rest) = all.split_at_checked(digits + 1)?;
    if rest.trim_end_matches('0') != "5" {
        return None;
    }
    let mut kept = round_up(kept);
    let mut exp = exp.parse::<i32>().ok()?;
    if kept.len() > digits + 1 {
        kept.pop();
        exp += 1;
    }
    if digits > 0 {
        kept.insert(1, '.');
    }
    let sign = if x < 0.0 { "-" } else { "" };
    Some(format!("{sign}{kept}e{exp}"))
}

/// `x.toLocaleString('en-US', { minimumFractionDigits, maximumFractionDigits })`: grouped by thousands, and
/// rounded half away from zero on the shortest decimal form (ICU reads 1.005 as 1.005, unlike `toFixed`).
pub fn to_locale_string(x: f64, min_fraction: usize, max_fraction: usize) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    let sign = if x.is_sign_negative() { "-" } else { "" };
    if x.is_infinite() {
        return format!("{sign}\u{221e}");
    }
    let (digits, n) = if x == 0.0 { ("0".to_string(), 1) } else { shortest_digits(x.abs()) };
    // Integer and fraction digits written out, then cut to max_fraction.
    let (int, frac) = if n <= 0 {
        ("0".to_string(), format!("{}{digits}", zeros(-n)))
    } else if digits.len() as i32 <= n {
        (format!("{digits}{}", zeros(n - digits.len() as i32)), String::new())
    } else {
        (digits[..n as usize].to_string(), digits[n as usize..].to_string())
    };
    let (mut int, mut frac) = if frac.len() <= max_fraction {
        (int, frac)
    } else {
        let kept = format!("{int}.{}", &frac[..max_fraction]);
        let rounded = if frac.as_bytes()[max_fraction] >= b'5' { round_up(&kept) } else { kept };
        let (i, f) = rounded.split_once('.').unwrap_or((&rounded, ""));
        (i.to_string(), f.to_string())
    };
    while frac.len() > min_fraction && frac.ends_with('0') {
        frac.pop();
    }
    while frac.len() < min_fraction {
        frac.push('0');
    }
    let mut i = int.len();
    while i > 3 {
        i -= 3;
        int.insert(i, ',');
    }
    if frac.is_empty() { format!("{sign}{int}") } else { format!("{sign}{int}.{frac}") }
}

/// `Math.round`: ties go towards positive infinity.
pub fn round(x: f64) -> f64 {
    let floor = x.floor();
    let r = if x - floor >= 0.5 { floor + 1.0 } else { floor };
    if r == 0.0 && x.is_sign_negative() { -0.0 } else { r }
}

/// `Number.isInteger`.
pub fn is_integer(x: f64) -> bool {
    x.is_finite() && x.fract() == 0.0
}

/// `Number.isSafeInteger`.
pub fn is_safe_integer(x: f64) -> bool {
    is_integer(x) && x.abs() <= MAX_SAFE_INTEGER
}
