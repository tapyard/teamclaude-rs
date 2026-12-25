//! Who may use the proxy (`src/server.js`, 594–917 and 1958–2028): the shared key, client keys and their scopes, the
//! loopback exemption, and the two checks against web pages.

use std::cell::RefCell;
use std::collections::HashSet;

use serde_json::{Value, json};

use crate::classification_path::classification_path;
use crate::console_error;
use crate::crypto::timing_safe_equal;
use crate::js::{self, truthy};
use crate::safe_text::safe_line;
use crate::transport::{Headers, Request};
use crate::usage::limits::{WeeklyLimit, weekly_limit_for};

/// What a presented key authenticates as.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClientAuth {
    pub ok: bool,
    /// The name of the client key; `None` for the shared key, and when no key is configured.
    pub client: Option<String>,
    /// A key for the model API only (`scope: "inference"`).
    pub inference_only: bool,
}

/// Constant-time comparison of keys; only their length can show.
pub fn safe_key_equal(presented: Option<&str>, key: Option<&str>) -> bool {
    matches!((presented, key), (Some(a), Some(b)) if timing_safe_equal(a.as_bytes(), b.as_bytes()))
}

pub fn is_loopback_addr(addr: Option<&str>) -> bool {
    matches!(addr, Some("127.0.0.1" | "::1" | "::ffff:127.0.0.1"))
}

/// Whether the request carries the mark of a forwarding proxy, whose peer address says nothing about the caller.
pub fn is_forwarded_request(headers: &Headers) -> bool {
    ["x-forwarded-for", "x-real-ip", "forwarded"].iter().any(|h| !headers.get_or_empty(h).is_empty())
}

/// Whether a caller without a key is admitted for being on this machine. All three gates (HTTP, CONNECT, upgrade)
/// ask this. Behind a reverse proxy every caller comes from loopback, so a forwarding header ends the exemption,
/// and `proxy.trustLoopback: false` switches it off.
pub fn loopback_exempt(headers: &Headers, remote_address: Option<&str>, proxy_config: &Value) -> bool {
    proxy_config["trustLoopback"] != Value::Bool(false)
        && is_loopback_addr(remote_address)
        && !is_forwarded_request(headers)
}

/// Why a proxy without any key refuses a caller, or `None` when it may be served. With a key configured the key gate
/// has decided already.
///
/// Without one that gate admits everybody, which is tolerable for forwarding on a private network and is not for
/// routes that remove accounts or spend resets. So the caller has to be on this machine, by the test of the loopback
/// exemption. The Host check alone does not say that: off-box, whatever is not a browser can send `Host: localhost`.
/// It is asked too, because a page whose name was rebound to 127.0.0.1 does arrive from loopback.
pub fn keyless_mcp_refusal(
    req: &Request,
    proxy_config: &Value,
    bound_host: Option<&str>,
    endpoint: &str,
) -> Option<String> {
    if !resolve_client_auth(proxy_config, None).ok {
        return None;
    }
    if !loopback_exempt(&req.headers, req.socket.remote_address.as_deref(), proxy_config) {
        return Some(format!(
            "request refused: with no proxy key configured {endpoint} serves only this machine; set proxy.apiKey to reach it from elsewhere"
        ));
    }
    let bound = bound_host.filter(|h| !h.is_empty()).or_else(|| proxy_config["host"].as_str());
    let named = is_local_host_header(req.headers.get("host").or(req.authority.as_deref()), bound);
    (!named).then(|| "request refused: the Host header does not name this proxy".into())
}

thread_local! {
    /// The `clientKeys` checked last, so that a malformed entry is reported once per list and not per request.
    static CHECKED_KEYS: RefCell<Value> = const { RefCell::new(Value::Null) };
}

fn known_scope(scope: Option<&Value>) -> bool {
    scope.is_none_or(|s| s == "full" || s == "inference")
}

/// A scope that is neither absent nor "full" narrows. A typo must not widen a key, and dropping the entry instead
/// could empty the list, which admits everyone.
fn inference_only_scope(scope: Option<&Value>) -> bool {
    scope.is_some_and(|s| s != "full")
}

/// Tell the operator about entries that do not do what they seem to.
fn check_client_keys(list: &Value) {
    if CHECKED_KEYS.with_borrow(|checked| checked == list) {
        return;
    }
    CHECKED_KEYS.set(list.clone());
    let mut seen = HashSet::new();
    for entry in list.as_array().into_iter().flatten() {
        let name = entry["name"].as_str().map_or("", js::trim);
        if name.is_empty() || !truthy(&entry["key"]) {
            console_error!(
                "[TeamClaude] proxy.clientKeys: an entry without a name and a key is ignored (usage is attributed by name)"
            );
        } else {
            if !known_scope(entry.get("scope")) {
                console_error!(
                    "[TeamClaude] proxy.clientKeys: \"{name}\" has an unrecognised scope and is treated as inference-only; use \"inference\", \"full\", or leave scope out"
                );
            }
            if weekly_limit_for(entry) == Some(WeeklyLimit::Invalid) {
                console_error!(
                    "[TeamClaude] proxy.clientKeys: \"{}\" has a weeklyUsd that is not a number of at least 0.01, so its requests to the pool are refused; set a number, or leave weeklyUsd out for no limit",
                    safe_line(name, 64)
                );
            }
            if seen.contains(name) {
                console_error!(
                    "[TeamClaude] proxy.clientKeys: duplicate name \"{name}\" — its keys share one usage counter"
                );
            }
        }
        seen.insert(name);
    }
}

/// The usable entries of `proxy.clientKeys`: trimmed name, key, entry.
fn client_keys(proxy_config: &Value) -> impl Iterator<Item = (&str, &str, &Value)> {
    let list = &proxy_config["clientKeys"];
    if list.is_array() {
        check_client_keys(list);
    }
    list.as_array().into_iter().flatten().filter_map(|entry| {
        let name = js::trim(entry["name"].as_str()?);
        // A key that is no string is usable in the sample's sense and matches nothing.
        let key = &entry["key"];
        (!name.is_empty() && truthy(key)).then(|| (name, key.as_str().unwrap_or(""), entry))
    })
}

/// Which identity a presented key is. Client keys come first, so one that repeats the shared key still has a
/// name. With no key configured the gate is open.
pub fn resolve_client_auth(proxy_config: &Value, presented: Option<&str>) -> ClientAuth {
    let shared = &proxy_config["apiKey"];
    if !truthy(shared) && client_keys(proxy_config).next().is_none() {
        return ClientAuth { ok: true, ..ClientAuth::default() };
    }
    for (name, key, entry) in client_keys(proxy_config) {
        if !key.is_empty() && safe_key_equal(presented, Some(key)) {
            let inference_only = inference_only_scope(entry.get("scope"));
            return ClientAuth { ok: true, client: Some(name.to_string()), inference_only };
        }
    }
    ClientAuth { ok: truthy(shared) && safe_key_equal(presented, shared.as_str()), ..ClientAuth::default() }
}

/// Take away an `Authorization: Bearer` that is one of this proxy's own keys, and say who it is. By its value, not
/// by who authenticated: a client that presents the key both ways would otherwise have it relayed upstream. With
/// no key configured every value is accepted, so nothing is ours and the client's bearer stays.
pub fn consume_proxy_key_bearer(headers: &mut Headers, proxy_config: &Value) -> ClientAuth {
    let authorization = headers.get_or_empty("authorization");
    let bearer = authorization
        .get(..6)
        .filter(|scheme| scheme.eq_ignore_ascii_case("bearer"))
        .map(|_| &authorization[6..])
        .filter(|rest| rest.starts_with(js::string::is_space))
        .map(|rest| rest.trim_start_matches(js::string::is_space))
        .filter(|token| !token.is_empty());
    let auth = resolve_client_auth(proxy_config, bearer);
    if bearer.is_some() && auth.ok && !resolve_client_auth(proxy_config, None).ok {
        headers.remove("authorization");
    }
    auth
}

/// The key of a base-URL client, as `x-api-key` or as a bearer.
pub fn authorize_base_url_client(headers: &mut Headers, proxy_config: &Value) -> ClientAuth {
    let bearer = consume_proxy_key_bearer(headers, proxy_config);
    let header = resolve_client_auth(proxy_config, headers.get("x-api-key"));
    if header.ok { header } else { bearer }
}

/// The control routes a client key is refused, and what it is told. Such a key names a tenant of the proxy, not its
/// operator: it may spend quota, read the status and nudge the running fleet (switch, reload), but not change what the
/// config says, take another tenant's session or spend a reset.
pub const CLIENT_KEY_REFUSED_PATHS: [(&str, &str); 12] = [
    ("/teamclaude/threshold", "a client key cannot change settings"),
    ("/teamclaude/priority", "a client key cannot change accounts"),
    ("/teamclaude/disable", "a client key cannot change accounts"),
    ("/teamclaude/account-cordon", "a client key cannot change accounts"),
    ("/teamclaude/account-remove", "a client key cannot remove accounts"),
    // Moves every conversation on the account.
    ("/teamclaude/account-release", "a client key cannot release pins"),
    // Moves a session, maybe another tenant's.
    ("/teamclaude/session-pin", "a client key cannot pin sessions"),
    ("/teamclaude/session-advice/decline", "a client key cannot decline session advice"),
    // Stops new traffic for everybody.
    ("/teamclaude/drain", "a client key cannot drain the proxy"),
    ("/teamclaude/undrain", "a client key cannot drain the proxy"),
    // A read spends the account's usage-request budget, a claim spends a reset.
    ("/teamclaude/resets/read", "a client key cannot read resets"),
    ("/teamclaude/resets/redeem", "a client key cannot spend resets"),
];

/// What a key of scope `inference` is refused: the whole control plane but the quota read (`is_quota_read`).
const INFERENCE_REFUSED_PATHS: [&str; 1] = ["/teamclaude/*"];

/// Why a client key may not POST to `url`.
pub fn client_key_refusal(url: &str) -> Option<&'static str> {
    CLIENT_KEY_REFUSED_PATHS.iter().find(|(path, _)| *path == url).map(|(_, why)| *why)
}

/// Whether a classified path is the control plane's, under either prefix.
pub fn is_control_path(path: &str) -> bool {
    ["/teamclaude", "/teamrouter"]
        .iter()
        .any(|p| path.strip_prefix(p).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')))
}

/// The one control route an inference-scoped key may use: a GET of the pool's quota, answered with the aggregate only.
/// The gate and the route both ask this, so that they agree on every spelling.
pub fn is_quota_read(req: &Request) -> bool {
    req.method == "GET" && matches!(classification_path(&req.url).as_str(), "/teamclaude/quota" | "/teamrouter/quota")
}

/// The caller as `/teamclaude/status` shows it, with the routes it would be refused; read from the same table as the
/// gate. A caller without a client key is the operator.
pub fn caller_view(auth: &ClientAuth) -> Value {
    let Some(client) = auth.client.as_deref() else {
        return json!({"kind": "operator", "client": null, "refused": []});
    };
    if auth.inference_only {
        return json!({"kind": "client", "client": client, "scope": "inference", "refused": INFERENCE_REFUSED_PATHS});
    }
    let refused: Vec<&str> = CLIENT_KEY_REFUSED_PATHS.iter().map(|(path, _)| *path).collect();
    json!({"kind": "client", "client": client, "refused": refused})
}

/// The `caller` a usage row is booked against: the client key's name, else why there is none. The parentheses keep
/// those apart from a key that is called `local`.
pub fn usage_caller_label(client: Option<&str>, is_local: bool, proxy_config: &Value) -> String {
    let has_key = || {
        truthy(&proxy_config["apiKey"])
            || proxy_config["clientKeys"].as_array().is_some_and(|keys| keys.iter().any(|e| truthy(&e["key"])))
    };
    match client.filter(|c| !c.is_empty()) {
        Some(client) => client.into(),
        None if !has_key() => "(open)".into(),
        None if is_local => "(local)".into(),
        None => "(shared)".into(),
    }
}

/// Whether a request did not come from a web page of another origin. Browsers set both headers and page scripts
/// cannot forge them; curl, the CLI and Node send neither.
pub fn is_same_origin_control_request(headers: &Headers) -> bool {
    match headers.get("sec-fetch-site").filter(|site| !site.is_empty()) {
        Some(site) => site == "same-origin" || site == "none",
        None => headers.get_or_empty("origin").is_empty(),
    }
}

/// The host of a Host header or a bind address: no port, no brackets, lower case.
fn hostname_of(host: &str) -> Option<String> {
    let h = js::trim(host).to_lowercase();
    if let Some(rest) = h.strip_prefix('[') {
        return rest.split_once(']').map(|(host, _)| host.to_string());
    }
    // A bare IPv6 address has several colons and no port.
    match h.split_once(':') {
        Some((host, port)) if !port.contains(':') => Some(host.to_string()),
        _ => Some(h),
    }
}

/// Whether the Host header names this proxy: the check against DNS rebinding on requests admitted for being
/// local. A missing one passes; only an HTTP/1.0 client can leave it out, and no browser is one.
pub fn is_local_host_header(host: Option<&str>, bind_host: Option<&str>) -> bool {
    let Some(host) = host.filter(|h| !h.is_empty()) else { return true };
    let Some(name) = hostname_of(host) else { return false };
    if matches!(name.as_str(), "localhost" | "127.0.0.1" | "::1" | "::ffff:127.0.0.1") {
        return true;
    }
    bind_host
        .and_then(hostname_of)
        .is_some_and(|bound| !matches!(bound.as_str(), "0.0.0.0" | "::" | "") && bound == name)
}

/// The authority a request was addressed to, as the client wrote it: `:authority` under HTTP/2, else Host.
pub fn request_authority(req: &Request) -> Option<&str> {
    req.authority.as_deref().or_else(|| req.headers.get("host"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn known(ok: bool, client: Option<&str>, inference_only: bool) -> ClientAuth {
        ClientAuth { ok, client: client.map(str::to_string), inference_only }
    }

    // js: client-usage.test.js:72
    // js: client-usage.test.js:85
    // js: client-key-scope.test.js:184
    // js: client-key-scope.test.js:233
    #[test]
    fn keys_resolve_to_identities_and_scopes() {
        let config = json!({"apiKey": "shared", "clientKeys": [
            {"name": "alice", "key": "alice-key"}, {"name": "agent", "key": "agent-key", "scope": "inference"},
            {"name": "explicit", "key": "explicit-key", "scope": "full"}, {"name": "twin", "key": "shared"}]});
        for (key, expected) in [
            (Some("alice-key"), known(true, Some("alice"), false)),
            (Some("agent-key"), known(true, Some("agent"), true)),
            (Some("explicit-key"), known(true, Some("explicit"), false)),
            // A client key that repeats the shared one still has a name.
            (Some("shared"), known(true, Some("twin"), false)),
            (Some("wrong"), known(false, None, false)),
            (None, known(false, None, false)),
        ] {
            assert_eq!(resolve_client_auth(&config, key), expected, "{key:?}");
        }
        assert_eq!(resolve_client_auth(&json!({"apiKey": "k"}), Some("k")), known(true, None, false));
        assert_eq!(resolve_client_auth(&json!({}), None), known(true, None, false), "no keys: open");
        assert_eq!(resolve_client_auth(&json!({"clientKeys": []}), Some("x")), known(true, None, false));
        let _printed = crate::console::capture();
        let typo = json!({"clientKeys": [{"name": "typo", "key": "typo-key", "scope": "inferance"}]});
        assert_eq!(resolve_client_auth(&typo, Some("anything")), known(false, None, false));
        assert_eq!(resolve_client_auth(&typo, None), known(false, None, false));
        assert_eq!(resolve_client_auth(&typo, Some("typo-key")), known(true, Some("typo"), true));
    }

    // js: client-key-scope.test.js:210
    // js: client-usage.test.js:198
    #[test]
    fn a_malformed_entry_is_reported_once_and_never_with_its_key() {
        let printed = crate::console::capture();
        let config = json!({"clientKeys": [
            {"name": "typo", "key": "typo-key", "scope": "inferance"},
            {"name": "nul", "key": "nul-key", "scope": null},
            {"name": "ok", "key": "ok-key"},
            {"key": "nameless-key"}, {"name": "keyless"}, null,
            {"name": "ok", "key": "ok-2", "weeklyUsd": "ten"}]});
        for (key, expected) in [
            ("typo-key", known(true, Some("typo"), true)),
            ("nul-key", known(true, Some("nul"), true)),
            ("ok-key", known(true, Some("ok"), false)),
            ("nameless-key", known(false, None, false)),
            ("wrong", known(false, None, false)),
        ] {
            assert_eq!(resolve_client_auth(&config, Some(key)), expected, "{key}");
        }
        let count = |part: &str| printed.lines().iter().filter(|l| l.contains(part)).count();
        for (part, times) in [
            ("\"typo\" has an unrecognised scope and is treated as inference-only", 1),
            ("\"nul\" has an unrecognised scope", 1),
            ("an entry without a name and a key is ignored", 3),
            ("\"ok\" has a weeklyUsd that is not a number", 1),
            ("duplicate name \"ok\"", 1),
            ("-key", 0),
        ] {
            assert_eq!(count(part), times, "{part}");
        }
        resolve_client_auth(&json!({"clientKeys": [{"name": "", "key": "x"}]}), None);
        assert_eq!(count("an entry without a name and a key is ignored"), 4, "a new list is looked at again");
    }

    // js: client-key-scope.test.js:199
    // js: server-account-controls.test.js:258
    #[test]
    fn a_caller_is_told_what_it_would_be_refused() {
        let operator = json!({"kind": "operator", "client": null, "refused": []});
        assert_eq!(caller_view(&known(true, None, false)), operator);
        assert_eq!(caller_view(&known(true, None, true)), operator);
        let agent = json!({"kind": "client", "client": "agent", "scope": "inference", "refused": ["/teamclaude/*"]});
        assert_eq!(caller_view(&known(true, Some("agent"), true)), agent);
        let laptop = caller_view(&known(true, Some("laptop"), false));
        assert_eq!((&laptop["kind"], laptop.get("scope")), (&json!("client"), None));
        assert_eq!(laptop["refused"].as_array().unwrap().len(), CLIENT_KEY_REFUSED_PATHS.len());
    }

    #[test]
    fn unnamed_usage_is_labelled_by_why_it_has_no_name() {
        let keyed = json!({"clientKeys": [{"name": "a", "key": "k"}]});
        assert_eq!(usage_caller_label(Some("ci"), true, &keyed), "ci");
        assert_eq!(usage_caller_label(None, true, &keyed), "(local)");
        assert_eq!(usage_caller_label(None, false, &json!({"apiKey": "k"})), "(shared)");
        assert_eq!(usage_caller_label(None, true, &json!({"clientKeys": [{"name": "a"}]})), "(open)");
    }

    // js: connect-auth.test.js:42
    // js: connect-auth.test.js:50
    #[test]
    fn keys_compare_by_value_and_three_addresses_are_loopback() {
        for (a, b, same) in [
            (Some("secret"), Some("secret"), true),
            (Some("secret"), Some("secreT"), false),
            (Some("secret"), Some("secret-longer"), false),
            (Some("secret"), None, false),
            (None, None, false),
        ] {
            assert_eq!(safe_key_equal(a, b), same, "{a:?} {b:?}");
        }
        for (addr, local) in [
            (Some("127.0.0.1"), true),
            (Some("::1"), true),
            (Some("::ffff:127.0.0.1"), true),
            (Some("10.0.0.1"), false),
            (Some("203.0.113.5"), false),
            (None, false),
        ] {
            assert_eq!(is_loopback_addr(addr), local, "{addr:?}");
        }
    }

    // js: reverse-proxy-loopback.test.js:27
    // js: reverse-proxy-loopback.test.js:41
    #[test]
    fn a_forwarded_request_is_not_local() {
        let proxy = json!({"apiKey": "k"});
        let local = Some("127.0.0.1");
        let exempt = |headers: &[(&str, &str)], remote, proxy: &Value| {
            loopback_exempt(&headers.iter().copied().collect(), remote, proxy)
        };
        assert!(exempt(&[], local, &proxy) && exempt(&[("host", "127.0.0.1:8484")], local, &proxy));
        for name in ["x-forwarded-for", "x-real-ip", "forwarded"] {
            assert!(!exempt(&[(name, "203.0.113.7")], local, &proxy), "{name}");
        }
        for (setting, expected) in [(json!(false), false), (json!("false"), true), (Value::Null, true)] {
            assert_eq!(exempt(&[], local, &json!({"apiKey": "k", "trustLoopback": setting})), expected);
        }
        assert!(!exempt(&[], local, &json!({"trustLoopback": false})), "without keys the setting stands too");
        assert!(!exempt(&[], Some("203.0.113.7"), &proxy));
        for (header, forwarded) in [
            (("x-forwarded-for", ""), false),
            (("x-forwarded-for", "203.0.113.7, 10.0.0.1"), true),
            (("forwarded", "for=203.0.113.7"), true),
        ] {
            assert_eq!(is_forwarded_request(&Headers::from([header])), forwarded, "{header:?}");
        }
    }

    // js: control-csrf.test.js:226
    // js: dns-rebinding.test.js:97
    #[test]
    fn fetch_metadata_wins_over_origin_and_names_are_exact() {
        let evil = ("origin", "https://evil.example");
        for (headers, own) in [
            (vec![("sec-fetch-site", "same-origin")], true),
            (vec![("sec-fetch-site", "none")], true),
            (vec![("sec-fetch-site", "cross-site")], false),
            (vec![("sec-fetch-site", "same-site")], false),
            (vec![("sec-fetch-site", "same-origin"), evil], true),
            (vec![evil], false),
            (vec![], true),
        ] {
            assert_eq!(is_same_origin_control_request(&headers.iter().copied().collect()), own, "{headers:?}");
        }
        for (host, bind, local) in [
            (Some("localhost"), None, true),
            (Some("localhost:3456"), None, true),
            (Some("127.0.0.1:3456"), None, true),
            (Some("[::1]:3456"), None, true),
            (Some("::1"), None, true),
            (None, None, true),
            (Some("attacker.example"), None, false),
            (Some("127.0.0.1.attacker.example"), None, false),
            (Some("localhost.attacker.example"), None, false),
            (Some("[::1"), None, false),
            (Some("192.0.2.10:1"), Some("192.0.2.10"), true),
            (Some("[fe80::1]:1"), Some("fe80::1"), true),
            (Some("0.0.0.0"), Some("0.0.0.0"), false),
            (Some("::"), Some("::"), false),
        ] {
            assert_eq!(is_local_host_header(host, bind), local, "{host:?} on {bind:?}");
        }
    }

    #[test]
    fn keys_resolve_to_their_owners() {
        let proxy = json!({"apiKey": "shared", "clientKeys": [
            {"name": " ci ", "key": "c1"}, {"name": "friend", "key": "c2", "scope": "inference"},
            {"name": "typo", "key": "c3", "scope": "inferrence"}, {"key": "nameless"}]});
        let resolve = |key: Option<&str>| {
            let auth = resolve_client_auth(&proxy, key);
            (auth.ok, auth.client, auth.inference_only)
        };
        assert_eq!(resolve(Some("shared")), (true, None, false));
        assert_eq!(resolve(Some("c1")), (true, Some("ci".into()), false));
        assert_eq!(resolve(Some("c2")), (true, Some("friend".into()), true));
        assert_eq!(resolve(Some("c3")), (true, Some("typo".into()), true));
        for wrong in [Some("nameless"), Some("share"), Some(""), None] {
            assert_eq!(resolve(wrong), (false, None, false), "{wrong:?}");
        }
        assert!(resolve_client_auth(&json!({}), None).ok, "no key configured, the gate is open");
    }

    #[test]
    fn our_own_bearer_is_consumed_and_a_foreign_one_kept() {
        let proxy = json!({"apiKey": "ours"});
        let mut headers = Headers::from([("authorization", "bearer  ours")]);
        assert!(authorize_base_url_client(&mut headers, &proxy).ok);
        assert!(headers.is_empty());
        let mut headers = Headers::from([("authorization", "Bearer theirs"), ("x-api-key", "ours")]);
        assert!(authorize_base_url_client(&mut headers, &proxy).ok);
        assert_eq!(headers.get("authorization"), Some("Bearer theirs"));
        let mut headers = Headers::from([("authorization", "Bearer x")]);
        assert!(authorize_base_url_client(&mut headers, &json!({})).ok);
        assert!(headers.contains("authorization"), "without a key nothing is ours");
    }

    #[test]
    fn the_loopback_exemption_ends_behind_a_proxy_or_by_setting() {
        let plain = Headers::new();
        assert!(loopback_exempt(&plain, Some("127.0.0.1"), &json!({})));
        assert!(!loopback_exempt(&plain, Some("10.0.0.1"), &json!({})));
        assert!(!loopback_exempt(&plain, Some("127.0.0.1"), &json!({"trustLoopback": false})));
        let forwarded = Headers::from([("x-forwarded-for", "1.2.3.4")]);
        assert!(!loopback_exempt(&forwarded, Some("127.0.0.1"), &json!({})));
    }

    #[test]
    fn a_page_is_told_from_a_tool() {
        for (headers, same) in [
            (Headers::new(), true),
            (Headers::from([("origin", "http://evil.example")]), false),
            (Headers::from([("sec-fetch-site", "same-origin"), ("origin", "http://localhost")]), true),
            (Headers::from([("sec-fetch-site", "cross-site")]), false),
        ] {
            assert_eq!(is_same_origin_control_request(&headers), same, "{headers:?}");
        }
        for (host, bind, local) in [
            (None, None, true),
            (Some("LOCALHOST:3456"), None, true),
            (Some("[::1]:3456"), None, true),
            (Some("evil.example"), None, false),
            (Some("[::1"), None, false),
            (Some("proxy.lan:1"), Some("proxy.lan"), true),
            (Some("0.0.0.0:1"), Some("0.0.0.0"), false),
            (Some("[fd00::1]:1"), Some("fd00::1"), true),
        ] {
            assert_eq!(is_local_host_header(host, bind), local, "{host:?} on {bind:?}");
        }
    }
}
