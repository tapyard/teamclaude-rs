//! Expected values were printed by Node 26 (TZ=Europe/Moscow where local time matters).

use serde_json::json;

use super::*;
use crate::js::number::{to_exponential, to_locale_string};

#[test]
fn numbers_print_as_in_js() {
    for (x, expected) in [
        (1e21, "1e+21"),
        (1e20, "100000000000000000000"),
        (123_456_789_012_345_680_000.0, "123456789012345680000"),
        (1e-6, "0.000001"),
        (1e-7, "1e-7"),
        (0.1 + 0.2, "0.30000000000000004"),
        (5e-324, "5e-324"),
        (f64::MAX, "1.7976931348623157e+308"),
        (-0.0, "0"),
        (-1.5, "-1.5"),
        (100.0, "100"),
        (1.5e-9, "1.5e-9"),
        (123e-20, "1.23e-18"),
        (9_007_199_254_740_992.0, "9007199254740992"),
        (0.000_012_34, "0.00001234"),
        (f64::NAN, "NaN"),
        (f64::NEG_INFINITY, "-Infinity"),
    ] {
        assert_eq!(to_string(x), expected);
    }
}

#[test]
fn to_fixed_rounds_the_binary_value_and_ties_away_from_zero() {
    let all = |x: f64| [0, 1, 2].map(|d| to_fixed(x, d)).join("|");
    for (x, expected) in [
        (1.005, "1|1.0|1.00"),
        (2.5, "3|2.5|2.50"),
        (0.5, "1|0.5|0.50"),
        (-2.5, "-3|-2.5|-2.50"),
        (1e21, "1e+21|1e+21|1e+21"),
        (123.456, "123|123.5|123.46"),
        (0.000_001, "0|0.0|0.00"),
        (1.45, "1|1.4|1.45"),
        (8.345, "8|8.3|8.35"),
        (-0.0001, "-0|-0.0|-0.00"),
        (10.235, "10|10.2|10.23"),
        (9.5, "10|9.5|9.50"),
        (99.96, "100|100.0|99.96"),
        (-0.0, "0|0.0|0.00"),
    ] {
        assert_eq!(all(x), expected, "{x}");
    }
    assert_eq!(to_fixed(0.125, 2), "0.13");
}

#[test]
fn locale_numbers_group_and_round_the_shortest_form() {
    assert_eq!(to_locale_string(1_234_567.891, 2, 2), "1,234,567.89");
    assert_eq!(to_locale_string(1_234_567.0, 0, 3), "1,234,567");
    assert_eq!(to_locale_string(0.5, 0, 0), "1");
    assert_eq!(to_locale_string(2.5, 0, 0), "3");
    assert_eq!(to_locale_string(1.005, 2, 2), "1.01");
    assert_eq!(to_locale_string(-1234.5, 0, 3), "-1,234.5");
    assert_eq!(to_locale_string(999.999, 2, 2), "1,000.00");
    assert_eq!(to_locale_string(0.001, 0, 2), "0");
}

#[test]
fn exponential_form() {
    assert_eq!(to_exponential(12345.0, 2), "1.23e+4");
    assert_eq!(to_exponential(0.000_12, 2), "1.20e-4");
}

#[test]
fn number_reads_the_whole_string() {
    let inputs = [
        "",
        "  12 ",
        "0x1F",
        "1_0",
        "1e3",
        ".5",
        "5.",
        "+5",
        "-0x1",
        "Infinity",
        "-Infinity",
        "inf",
        "1e1000",
        "0b11",
        "0o17",
        "12px",
        "\u{feff}7",
        " ",
        "nan",
        ".",
        "1e",
    ];
    let read: Vec<String> = inputs.iter().map(|s| to_string(parse_number(s))).collect();
    assert_eq!(read.join(" "), "0 12 31 NaN 1000 0.5 5 5 NaN Infinity -Infinity NaN Infinity 3 15 NaN 7 0 NaN NaN NaN");
}

#[test]
fn parse_float_and_parse_int_read_a_prefix() {
    let floats: Vec<String> = ["12px", " -3.7e2x", ".5.", "abc", "-", "0x1F", "Infinityx", "3e+"]
        .iter()
        .map(|s| to_string(parse_float(s)))
        .collect();
    assert_eq!(floats.join(" "), "12 -370 0.5 NaN NaN 0 Infinity 3");
    let ints: Vec<String> = ["12px", "-7", "0x1F", "1e3", "", " 42", "99999999999999999999"]
        .iter()
        .map(|s| to_string(parse_int(s, 10)))
        .collect();
    assert_eq!(ints.join(" "), "12 -7 0 1 NaN 42 100000000000000000000");
    assert_eq!(parse_int("0x1f", 16), 31.0);
    assert_eq!(parse_int("0x1f", 0), 31.0);
}

#[test]
fn round_takes_ties_up() {
    assert_eq!(round(-2.5), -2.0);
    assert_eq!(round(2.5), 3.0);
    assert_eq!(round(0.499_999_999_999_999_94), 0.0);
    assert!(round(-0.2).is_sign_negative());
}

#[test]
fn stringify_matches_js() {
    let v = json!({"b": 1.0, "2": 1, "1": 1e21, "a": " \u{7f}\u{8}\u{1}é\"\\\n", "01": -0.0});
    assert_eq!(stringify(&v), "{\"1\":1e+21,\"2\":1,\"b\":1,\"a\":\" \u{7f}\\b\\u0001é\\\"\\\\\\n\",\"01\":0}");
    let nested = json!([[], {}, [1, {"a": []}]]);
    assert_eq!(stringify_indent(&nested, 2), "[\n  [],\n  {},\n  [\n    1,\n    {\n      \"a\": []\n    }\n  ]\n]");
    // An integer past 2^53 went through a double in JS.
    assert_eq!(stringify(&parse("12345678901234567890").unwrap()), "12345678901234567000");
    assert_eq!(stringify(&parse("9007199254740993").unwrap()), "9007199254740992");
    assert_eq!(stringify(&parse("0.1").unwrap()), "0.1");
}

#[test]
fn parse_reports_like_v8_and_takes_lone_surrogates() {
    assert_eq!(parse("").unwrap_err().message, "Unexpected end of JSON input");
    assert_eq!(parse("nul").unwrap_err().name, "SyntaxError");
    assert_eq!(parse("[1,]").unwrap_err().message, "Unexpected token ']', \"[1,]\" is not valid JSON");
    assert_eq!(parse(r#"{"a":"\ud83d x 😀"}"#).unwrap()["a"], "\u{fffd} x 😀");
    assert_eq!(parse(r#""\\ud83d""#).unwrap(), "\\ud83d");
    assert_eq!(parse(r#"{"a":1,"b":2,"a":3}"#).unwrap(), json!({"a": 3, "b": 2}));
}

#[test]
fn iso_and_utc_strings() {
    use super::date::{iso, utc_string};
    assert_eq!(iso(8.64e15).unwrap(), "+275760-09-13T00:00:00.000Z");
    assert_eq!(iso(-1.0).unwrap(), "1969-12-31T23:59:59.999Z");
    assert_eq!(iso(-62_198_755_200_000.0).unwrap(), "-000001-01-01T00:00:00.000Z");
    assert_eq!(iso(8.64e15 + 1.0), None);
    assert_eq!(utc_string(0.0), "Thu, 01 Jan 1970 00:00:00 GMT");
}

#[test]
fn date_parse_accepts_what_v8_accepts() {
    let _env = crate::env::scoped(&[("TZ", Some("Europe/Moscow"))]);
    for (s, expected) in [
        ("2026-12-25", 1_798_156_800_000.0),
        ("2026-12", 1_796_083_200_000.0),
        ("2026", 1_767_225_600_000.0),
        ("2026-12-25T10:00", 1_798_182_000_000.0),
        ("2026-12-25T10:00Z", 1_798_192_800_000.0),
        ("2026-12-25T10:00:01.5+03:00", 1_798_182_001_500.0),
        ("2026-12-25 10:00", 1_798_182_000_000.0),
        ("2026-12-25 10:00Z", 1_798_192_800_000.0),
        ("Dec 25, 2026", 1_798_146_000_000.0),
        ("25 Dec 2026 10:11:12 GMT", 1_798_193_472_000.0),
        ("Fri, 25 Dec 2026 10:11:12 GMT", 1_798_193_472_000.0),
        ("12/25/2026", 1_798_146_000_000.0),
        ("12/25/26 1:02 PM", 1_798_192_920_000.0),
        ("2026/12/25", 1_798_146_000_000.0),
        ("Dec 25 10:00:00 2026 GMT", 1_798_192_800_000.0),
        ("2026-02-30", 1_772_409_600_000.0),
        ("2026-12-25T24:00:00Z", 1_798_243_200_000.0),
        ("Fri Dec 25 2026 10:11:12 GMT+0300 (MSK)", 1_798_182_672_000.0),
        ("2026-12-25T10:00:00.123456789Z", 1_798_192_800_123.0),
        ("+002026-12-25T00:00:00Z", 1_798_156_800_000.0),
        ("2026-12-25T10:00:00+0300", 1_798_182_000_000.0),
        ("Thu Jan  1 1970 00:00:00 GMT", 0.0),
        ("12 25 2026", 1_798_146_000_000.0),
        ("1", 978_296_400_000.0),
        ("99", 915_138_000_000.0),
        ("2026-1-5", 1_767_560_400_000.0),
        ("25 december 2026 5:06:07.8 pm", 1_798_207_567_800.0),
        ("Sunday, 06-Nov-94 08:49:37 GMT", 784_111_777_000.0),
        ("Sun Nov  6 08:49:37 1994", 784_100_977_000.0),
    ] {
        assert_eq!(super::date::parse(s), expected, "{s}");
    }
    for s in ["2026-13-01", "2026-12-25T24:00:01Z", "x", "", "2026-12-25T10", "13"] {
        assert!(super::date::parse(s).is_nan(), "{s}");
    }
}

#[test]
fn local_time_follows_tz_and_its_clock_changes() {
    use super::date::{local, local_fields, local_time_24h};
    let _env = crate::env::scoped(&[("TZ", Some("Europe/Berlin"))]);
    // 02:30 does not exist on 29 March 2026 and happens twice on 25 October.
    assert_eq!(super::date::iso_string(local(2026, 3, 29, 2, 30, 0, 0)), "2026-03-29T01:30:00.000Z");
    assert_eq!(super::date::iso_string(local(2026, 10, 25, 2, 30, 0, 0)), "2026-10-25T00:30:00.000Z");
    assert_eq!(local_time_24h(super::date::parse("2026-01-01T00:05:06")), "00:05:06");
    let f = local_fields(super::date::parse("2026-12-25T23:30:00Z")).unwrap();
    assert_eq!((f.day, f.hour, f.weekday), (26, 0, 6));
}

#[test]
fn uri_components() {
    assert_eq!(encode_uri_component("a b/ü'()*!~é😀&=%"), "a%20b%2F%C3%BC'()*!~%C3%A9%F0%9F%98%80%26%3D%25");
    assert_eq!(decode_uri_component("a%20%C3%BC%2f").unwrap(), "a ü/");
    for bad in ["%", "%zz", "%C3", "%ff", "a%2"] {
        assert_eq!(decode_uri_component(bad).unwrap_err().message, "URI malformed", "{bad}");
    }
}

#[test]
fn utf16_lengths_and_slices() {
    assert_eq!(utf16_len("aé😀"), 4);
    assert_eq!(utf16_slice("aé😀b", 1, 4), "é😀");
    assert_eq!(utf16_slice("😀", 0, 1), "\u{fffd}");
    assert_eq!(utf16_slice("abc", 1, 99), "bc");
    assert_eq!(utf16_slice("abc", 5, 99), "");
    assert_eq!(trim("\u{feff} a\u{85} "), "a\u{85}");
}

#[test]
fn lenient_base64_reads_both_alphabets() {
    use super::string::base64_decode_lenient as decode;
    assert_eq!(decode("dXNlcjpwYXNz"), b"user:pass");
    assert_eq!(decode("dXNl\ncjpw YXNz=="), b"user:pass");
    assert_eq!(decode("-_8"), [0xfb, 0xff]);
    assert_eq!(decode("QQ==QQ"), b"A");
}

#[test]
fn values_convert_as_in_js() {
    for v in [json!(null), json!(false), json!(0), json!(-0.0), json!("")] {
        assert!(!truthy(&v), "{v}");
    }
    for v in [json!([]), json!({}), json!("0"), json!(0.1)] {
        assert!(truthy(&v), "{v}");
    }
    assert_eq!(number_of(&json!([])), 0.0);
    assert_eq!(number_of(&json!(["7"])), 7.0);
    assert!(number_of(&json!([1, 2])).is_nan());
    assert!(number_of(&json!({})).is_nan());
    assert_eq!(string_of(&json!([1.0, null, "a", [2]])), "1,,a,2");
    assert!(value::deep_equal(&json!({"a": [1.0, "x"], "b": null}), &json!({"b": null, "a": [1, "x"]})));
    assert!(!value::deep_equal(&json!({"a": null}), &json!({"b": null})));
}

/// The words of V8 are for the texts whose reader shows them, not for a request body of many megabytes.
#[test]
fn a_large_text_that_does_not_parse_is_not_explained() {
    let broken = |bytes: usize| format!("[{}", "1,".repeat(bytes / 2));
    assert_eq!(parse(&broken(1000)).unwrap_err().message, "Unexpected end of JSON input");
    let large = parse(&broken(2 << 20)).unwrap_err();
    assert_eq!(large.name, "SyntaxError");
    assert!(large.message.starts_with("cannot read this JSON: EOF"), "{}", large.message);
}
