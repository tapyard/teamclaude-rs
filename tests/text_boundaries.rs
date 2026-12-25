//! Text from a config, a client or an upstream is UTF-8 and may hold any character next to the ones the program looks
//! for. Code that adds to a byte position has to land on a character again; a slice that does not panics.

use serde_json::{Value, json};
use teamrouter::account_refusal::{account_refusal, anthropic_link, credits_required_refusal};
use teamrouter::account_routing::{mask_routing_url, parse_routing_url};
use teamrouter::anthropic_pricing::price_key;
use teamrouter::classification_path::classification_path;
use teamrouter::client_usage::sanitize_usage_dimension_value;
use teamrouter::cliproxy_api::presented_management_key;
use teamrouter::ends_at::parse_ends_at;
use teamrouter::identity::{email_of, match_accounts};
use teamrouter::js;
use teamrouter::local_ai::parse_api_line;
use teamrouter::mitm::parse_connect_authority;
use teamrouter::model::{model_glob_matches, model_label};
use teamrouter::oauth::{oauth_error_summary, parse_auth_code, parse_retry_after_ms};
use teamrouter::osc::{clipboard_sequence, hyperlink};
use teamrouter::safe_text::{safe_line, sanitize_text, shell_word};
use teamrouter::server::auth::{consume_proxy_key_bearer, is_local_host_header};
use teamrouter::service::launchd_pid;
use teamrouter::transport::Headers;
use teamrouter::tui::{columns, text};
use teamrouter::upstream_proxy::{bypasses_proxy, parse_proxy_url};
use teamrouter::warmup_schedule::resolve_warmup_schedule;

/// What the code searches for or steps over, and characters of two, three and four bytes, the line separators and a
/// combining one among them.
const PIECES: [&str; 34] = [
    "a",
    "7",
    " ",
    " (",
    ")",
    "\n",
    "\r",
    "\u{2028}",
    "\u{2029}",
    "\u{85}",
    "é",
    "я",
    "€",
    "\u{1F600}",
    "\u{301}",
    "\u{feff}",
    "://",
    "https://claude.ai",
    "@",
    ":",
    "/",
    "\\",
    "?",
    "#",
    "%",
    "%d0",
    "[",
    "]",
    "-",
    "+",
    "\u{1b}[",
    "\u{1b}]",
    "bearer ",
    "pid = ",
];

fn read_everywhere(s: &str) {
    let named = json!({"name": s});
    let email = email_of(&named);
    assert!(s.starts_with(email));
    let _ = match_accounts(std::slice::from_ref(&named), s, Some(s));
    let _ = (mask_routing_url(s), parse_routing_url(s), parse_proxy_url(s), bypasses_proxy(s, Some(s)));
    let _ = (price_key(Some(s)), classification_path(s), sanitize_usage_dimension_value(s), parse_ends_at(&json!(s)));
    let _ = (parse_api_line(&format!("[API: http://127.0.0.1:{s}")), parse_connect_authority(s), launchd_pid(s));
    let _ = (model_glob_matches(s, s), model_label(Some(s), Some(s)), parse_retry_after_ms(Some(s), 0.0));
    let _ = (oauth_error_summary(s), parse_auth_code(s, "state"), anthropic_link(s));
    let _ = (hyperlink(s, s, Some(s)), clipboard_sequence(s, true), shell_word(s));
    let _ =
        (sanitize_text(s), safe_line(s, 1), safe_line(s, 2), safe_line(s, 3), is_local_host_header(Some(s), Some(s)));
    let _ = (js::date::parse(s), js::date::parse(&format!("2026-01-01T00:00{s}")));
    let _ = (js::parse_number(s), js::parse_float(s), js::parse_int(s, 0), js::decode_uri_component(s));
    let _ = (js::utf16_slice(s, 0, 1), js::utf16_slice(s, 1, 3), js::parse(s), js::parse(&format!("\"\\ud83d{s}\"")));
    let _ = (js::string::latin1_encode(s), js::json::quote(s));
    let refusal = json!({"type": "error", "error": {"type": "permission_error", "message": s}});
    let refusal = js::stringify(&refusal);
    let _ = (account_refusal(403, Some(refusal.as_bytes())), account_refusal(400, Some(s.as_bytes())));
    let _ = credits_required_refusal(429, Some(refusal.as_bytes()));
    let _ = resolve_warmup_schedule(&json!({"resetTime": "09:00", "timezone": s}), 0.0);
    let headers = Headers::from([("authorization", s)]);
    let _ = presented_management_key(&headers);
    consume_proxy_key_bearer(&mut Headers::from([("authorization", s)]), &json!({"apiKey": "k"}));
    let _ = (text::strip(s), text::scrub_line(s), text::truncate(s, 2), text::short_sid(s), text::split_csv(s));
    let _ = (columns::fit_line(s, 2), columns::pane_title(s, 3), columns::mask_key(s), columns::wrap_words(s, 2));
    let _ = (columns::tail_text(s, 2), columns::marker_tail(s, &columns::PASTE_MARKERS), columns::field_text(s));
    let _ = columns::clean_request_info(&json!({"path": s, "model": s, "sessionId": s}));
}

#[test]
fn no_mix_of_characters_makes_a_reader_cut_inside_one() {
    let mut texts = vec![String::new()];
    let mut last = texts.clone();
    for _ in 0..3 {
        last = last.iter().flat_map(|head| PIECES.iter().map(move |piece| format!("{head}{piece}"))).collect();
        texts.extend_from_slice(&last);
    }
    let caught: Vec<&String> =
        texts.iter().filter(|s| std::panic::catch_unwind(|| read_everywhere(s)).is_err()).collect();
    assert!(caught.is_empty(), "{} of {}: {:?}", caught.len(), texts.len(), &caught[..caught.len().min(20)]);
}

/// ` \(.*\)$` of the sample, whose `.` crosses none of the four line ends.
#[test]
fn the_email_of_a_name_ends_at_the_last_line() {
    let cases = [
        ("me@example.com (Org)", "me@example.com"),
        ("me@example.com (Org) (2)", "me@example.com"),
        ("me (a)\u{2028}Ж (Org)", "me (a)\u{2028}Ж"),
        ("me (a)\u{2029}(Org)", "me (a)\u{2029}(Org)"),
        ("me (a)\r\nyou (Орг)", "me (a)\r\nyou"),
        ("я (O\u{2028}rg)", "я (O\u{2028}rg)"),
        ("me (Org", "me (Org"),
    ];
    for (name, email) in cases {
        assert_eq!(email_of(&json!({"name": name})), email, "{name:?}");
    }
    let accounts: [Value; 1] = [json!({"name": "a (x)\u{2028}b (y)"})];
    assert_eq!(match_accounts(&accounts, "a (x)\u{2028}b", None).len(), 1);
}
