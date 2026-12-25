//! Backend providers (`src/provider.js`): which host, how the credential is presented, which paths are whose.
//!
//! Not a translation layer: the client speaks the provider's own protocol and the body passes untouched. Only the
//! credential and the destination change.

use std::fmt;

use serde_json::Value;

use crate::account_manager::Account;
use crate::classification_path::classification_path;
use crate::js;
use crate::transport::net::unbracket;
use crate::transport::{Headers, parse_url};

/// A provider with subscriptions of its own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Provider {
    #[default]
    Anthropic,
    /// A ChatGPT subscription through the Codex backend.
    Codex,
}

pub const DEFAULT_PROVIDER: Provider = Provider::Anthropic;

#[cfg(test)]
thread_local! {
    /// A stand-in for the ChatGPT backend on this thread, for accounts without an upstream of their own.
    pub(crate) static CODEX_UPSTREAM: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

impl Provider {
    pub const ALL: [Provider; 2] = [Provider::Anthropic, Provider::Codex];

    /// The value of an account's `provider` field.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::Codex => "codex",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == id)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Anthropic => "Anthropic",
            Self::Codex => "Codex",
        }
    }

    pub fn upstream(self) -> &'static str {
        #[cfg(test)]
        if let Some(stub) = CODEX_UPSTREAM.get().filter(|_| self == Self::Codex) {
            return stub;
        }
        match self {
            Self::Anthropic => "https://api.anthropic.com",
            // A ChatGPT token is refused by api.openai.com.
            Self::Codex => "https://chatgpt.com",
        }
    }

    /// Anthropic names the account inside the request body, OpenAI in a header.
    pub fn rewrites_body(self) -> bool {
        self == Self::Anthropic
    }

    /// How long to wait for a response head, when the provider has an opinion. The ChatGPT backend holds the head
    /// back while the model reasons; cut short, the client asks again and pays for the reasoning twice.
    pub fn headers_timeout_ms(self) -> Option<f64> {
        match self {
            Self::Anthropic => None,
            Self::Codex => Some(300_000.0),
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What the functions here read of an account: a running one, or a row of the config or of a status reply.
pub trait AccountLike {
    fn provider(&self) -> Provider;
    /// `type`: `oauth` or `apikey`.
    fn kind(&self) -> &str;
    fn upstream(&self) -> Option<&str>;
    fn local_ai(&self) -> bool;
    fn credential(&self) -> &str;
    /// Codex scopes a token to one ChatGPT account by this id.
    fn account_id(&self) -> Option<&str>;
}

impl AccountLike for Value {
    fn provider(&self) -> Provider {
        self["provider"].as_str().and_then(Provider::from_id).unwrap_or_default()
    }

    fn kind(&self) -> &str {
        self["type"].as_str().unwrap_or("")
    }

    fn upstream(&self) -> Option<&str> {
        self["upstream"].as_str().filter(|u| !u.is_empty())
    }

    fn local_ai(&self) -> bool {
        js::truthy(&self["localAI"])
    }

    fn credential(&self) -> &str {
        self["credential"].as_str().unwrap_or("")
    }

    fn account_id(&self) -> Option<&str> {
        self["accountId"].as_str().filter(|id| !id.is_empty())
    }
}

impl AccountLike for Account {
    fn provider(&self) -> Provider {
        self.provider
    }

    fn kind(&self) -> &str {
        &self.kind
    }

    fn upstream(&self) -> Option<&str> {
        self.upstream.as_deref()
    }

    fn local_ai(&self) -> bool {
        self.local_ai
    }

    fn credential(&self) -> &str {
        &self.credential
    }

    fn account_id(&self) -> Option<&str> {
        self.account_id.as_deref()
    }
}

/// The provider an account belongs to; one written before providers existed is Anthropic's.
pub fn provider_of(account: &(impl AccountLike + ?Sized)) -> Provider {
    account.provider()
}

/// Whether an account is a subscription, tied to the app whose plan it is. An API key is metered capacity: it
/// says nothing about which app may spend it, so it stays eligible for any caller.
pub fn is_subscription_account(account: &(impl AccountLike + ?Sized)) -> bool {
    account.kind() == "oauth"
}

/// Whether `account` is a candidate for a request on `provider`'s path.
pub fn can_serve_provider(account: &(impl AccountLike + ?Sized), provider: Provider) -> bool {
    account.provider() == provider || !is_subscription_account(account)
}

/// The hosts MITM intercepts, and whose they are.
const PROVIDER_HOSTS: [(&str, Provider); 2] =
    [("api.anthropic.com", Provider::Anthropic), ("chatgpt.com", Provider::Codex)];

/// OpenAI's telemetry host: no inference, nothing to rewrite, so nothing to read either.
const NEVER_INTERCEPT: [&str; 1] = ["ab.chatgpt.com"];

/// The provider reached on `host`; exact, since a subdomain is another service.
pub fn provider_for_host(host: &str) -> Option<Provider> {
    if is_never_intercepted(host) {
        return None;
    }
    PROVIDER_HOSTS.iter().find(|(h, _)| *h == host).map(|(_, p)| *p)
}

pub fn is_never_intercepted(host: &str) -> bool {
    NEVER_INTERCEPT.contains(&host)
}

/// The hosts to intercept for the accounts of a config: Anthropic's always, another provider's once an account
/// uses it.
pub fn intercept_hosts_for(accounts: &Value) -> Vec<&'static str> {
    let used = |provider: Provider| accounts.as_array().is_some_and(|a| a.iter().any(|a| provider_of(a) == provider));
    PROVIDER_HOSTS.iter().filter(|(_, p)| *p == DEFAULT_PROVIDER || used(*p)).map(|(host, _)| *host).collect()
}

pub fn is_known_provider(id: &str) -> bool {
    Provider::from_id(id).is_some()
}

/// The path prefix a Codex CLI uses when its base URL is `<proxy>/backend-api/codex`.
const CODEX_PATHS: [&str; 1] = ["/backend-api/codex"];

/// Which provider's accounts serve a request path; this is what lets one port serve both CLIs.
pub fn provider_for_path(url: &str) -> Provider {
    let path = classification_path(url);
    let codex =
        CODEX_PATHS.iter().any(|p| path.strip_prefix(p).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')));
    if codex { Provider::Codex } else { DEFAULT_PROVIDER }
}

/// Put the account's credential on an outgoing request.
pub fn apply_auth_headers(headers: &mut Headers, account: &(impl AccountLike + ?Sized)) {
    let bearer = format!("Bearer {}", account.credential());
    match account.provider() {
        Provider::Codex => {
            headers.set("authorization", bearer);
            if let Some(id) = account.account_id() {
                headers.set("chatgpt-account-id", id);
            }
        }
        Provider::Anthropic if account.kind() == "oauth" => headers.set("authorization", bearer),
        Provider::Anthropic => headers.set("x-api-key", account.credential()),
    }
}

/// Where a local-AI account lives, for the questions asked of its upstream before a request is sent.
pub const LOCAL_AI_UPSTREAM: &str = "http://127.0.0.1";

/// The base URL for an account: its own, else its provider's. The configured `upstream` means where Anthropic
/// lives and applies to Anthropic only.
pub fn upstream_for(account: &(impl AccountLike + ?Sized), configured: Option<&str>) -> String {
    if account.local_ai() {
        return LOCAL_AI_UPSTREAM.into();
    }
    if let Some(own) = account.upstream() {
        return own.into();
    }
    match (account.provider(), configured.filter(|u| !u.is_empty())) {
        (DEFAULT_PROVIDER, Some(upstream)) => upstream.into(),
        (provider, _) => provider.upstream().into(),
    }
}

/// Whether the Anthropic-only body rewrites apply to this account.
pub fn rewrites_body(account: &(impl AccountLike + ?Sized)) -> bool {
    account.provider().rewrites_body()
}

/// How long this account's upstream may take to send a response head, when it has an opinion.
pub fn default_headers_timeout_for(account: &(impl AccountLike + ?Sized)) -> Option<f64> {
    account.provider().headers_timeout_ms()
}

/// Whether the account is served by a process on this machine: its upstream is loopback.
pub fn is_local_upstream(account: &(impl AccountLike + ?Sized)) -> bool {
    if account.local_ai() {
        return true;
    }
    let Some(url) = account.upstream().and_then(|u| parse_url(u).ok()) else { return false };
    let host = unbracket(url.host_str().unwrap_or("")).to_lowercase();
    host == "localhost" || host == "::1" || host.starts_with("127.")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    // js: provider.test.js:10
    #[test]
    fn an_account_with_no_provider_is_anthropics() {
        for account in [json!({"name": "legacy", "type": "oauth"}), json!({}), json!(null)] {
            assert_eq!(provider_of(&account), Provider::Anthropic);
        }
        assert_eq!(DEFAULT_PROVIDER.as_str(), "anthropic");
    }

    // js: provider.test.js:17
    #[test]
    fn an_unknown_provider_falls_back() {
        assert_eq!(provider_of(&json!({"provider": "not-a-provider"})), Provider::Anthropic);
        assert!(is_known_provider("codex") && !is_known_provider("nope"));
    }

    // js: provider.test.js:25
    // js: provider.test.js:45
    // js: provider.test.js:55
    // js: provider.test.js:65
    #[test]
    fn the_request_path_selects_the_provider() {
        for path in [
            "/v1/messages",
            "/v1/messages/count_tokens",
            // Not the API platform's paths: a ChatGPT token is refused there.
            "/v1/responses",
            "/v1/complete",
            "",
            // One decode deep.
            "/backend-api%252fcodex/responses",
            "/backend-api/codex%252fresponses",
            "/backend-api/%/responses",
            "/backend-api%255ccodex/responses",
        ] {
            assert_eq!(provider_for_path(path), Provider::Anthropic, "{path}");
        }
        for path in [
            "/backend-api/codex/responses",
            "/backend-api/codex/models",
            "/backend-api/codex/models?client_version=0.150.1",
            "/backend-api%2fcodex/responses",
            "/backend-api/codex%2fresponses",
            "/backend-api/codex%2Fmodels?client_version=0.150.1",
            "/%62ackend-api/codex/responses",
            "/backend-api\\codex/responses",
            "/backend-api/codex\\responses",
            "/backend-api\\codex",
            "/backend-api%5ccodex/responses",
            "/backend-api/codex/%/responses",
        ] {
            assert_eq!(provider_for_path(path), Provider::Codex, "{path}");
        }
    }

    // js: provider.test.js:73
    // js: provider.test.js:85
    // js: provider.test.js:91
    #[test]
    fn the_credential_is_presented_the_providers_way() {
        let sent = |account: Value| {
            let mut headers = Headers::new();
            apply_auth_headers(&mut headers, &account);
            headers
        };
        assert_eq!(
            sent(json!({"type": "oauth", "credential": "tok"})),
            Headers::from([("authorization", "Bearer tok")])
        );
        assert_eq!(sent(json!({"type": "apikey", "credential": "sk-ant"})), Headers::from([("x-api-key", "sk-ant")]));
        assert_eq!(
            sent(json!({"provider": "codex", "type": "oauth", "credential": "tok", "accountId": "acct-1"})),
            Headers::from([("authorization", "Bearer tok"), ("chatgpt-account-id", "acct-1")])
        );
        assert_eq!(
            sent(json!({"provider": "codex", "type": "oauth", "credential": "tok"})),
            Headers::from([("authorization", "Bearer tok")])
        );
    }

    // js: provider.test.js:98
    // js: provider.test.js:104
    #[test]
    fn the_upstream_is_the_accounts_own_then_the_providers() {
        let anthropic = Some("https://api.anthropic.com");
        assert_eq!(upstream_for(&json!({"upstream": "https://glm.example"}), anthropic), "https://glm.example");
        let configured = Some("https://anthropic.internal");
        assert_eq!(upstream_for(&json!({"name": "a"}), configured), "https://anthropic.internal");
        assert_eq!(upstream_for(&json!({"provider": "codex"}), configured), "https://chatgpt.com");
        assert_eq!(upstream_for(&json!({}), None), "https://api.anthropic.com");
    }

    // js: provider.test.js:110
    #[test]
    fn body_rewrites_are_anthropics_only() {
        assert!(rewrites_body(&json!({"type": "oauth"})) && !rewrites_body(&json!({"provider": "codex"})));
    }

    // js: provider.test.js:120
    #[test]
    fn codex_waits_longer_for_the_head() {
        assert_eq!(default_headers_timeout_for(&json!({"provider": "codex"})), Some(300_000.0));
        for account in [json!({"provider": "anthropic"}), json!({"type": "oauth"}), json!(null)] {
            assert_eq!(default_headers_timeout_for(&account), None);
        }
    }

    #[test]
    fn hosts_and_local_upstreams() {
        assert_eq!(provider_for_host("chatgpt.com"), Some(Provider::Codex));
        assert_eq!(provider_for_host("ab.chatgpt.com"), None);
        assert_eq!(intercept_hosts_for(&json!([{}])), ["api.anthropic.com"]);
        assert_eq!(intercept_hosts_for(&json!([{"provider": "codex"}])), ["api.anthropic.com", "chatgpt.com"]);
        for (upstream, local) in [("http://127.0.0.1:1", true), ("http://[::1]:1", true), ("https://x.test", false)] {
            assert_eq!(is_local_upstream(&json!({"upstream": upstream})), local);
        }
    }
}
