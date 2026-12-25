use tokio::net::TcpStream;

use super::*;
use crate::console::capture;
use crate::support::{FakeUpstream, RawClient, Reply, eventually, get, pass_time, within};

const MANUAL: &str = "https://console.anthropic.com/oauth/code/callback";

fn code(input: &str) -> Result<Option<AuthCode>> {
    parse_auth_code(input, "st1")
}

fn refusal(input: &str) -> String {
    code(input).unwrap_err().message.clone()
}

// js: oauth-parse-code.test.js:9
// js: oauth-parse-code.test.js:23
// js: oauth-parse-code.test.js:28
// js: oauth-parse-code.test.js:44
// js: oauth-parse-code.test.js:55
#[test]
fn a_code_is_read_from_each_form() {
    for input in [
        "https://console.anthropic.com/oauth/code/callback?code=abc&state=st1",
        " abc#st1 ",
        "abc",
        "localhost:54321/callback?code=abc&state=st1",
        "127.0.0.1:54321/callback?code=abc&state=st1",
    ] {
        assert_eq!(code(input).unwrap(), Some(AuthCode { code: "abc".into(), state: "st1".into() }), "{input}");
    }
    assert_eq!(code("   ").unwrap(), None);
}

// js: oauth-parse-code.test.js:16
// js: oauth-parse-code.test.js:32
// js: oauth-parse-code.test.js:38
// js: oauth-parse-code.test.js:48
#[test]
fn a_wrong_paste_says_what_is_wrong_with_it() {
    let hostile = js::encode_uri_component("\u{1b}]52;c;YXR0YWNr\u{7}");
    for (input, expected) in [
        ("https://example.test/cb?code=abc&state=other", "OAuth state mismatch"),
        ("abc#other", "OAuth state mismatch"),
        ("https://example.test/cb?foo=1", "carries no code"),
        ("https://example.test/cb?code=abc", "no state"),
        ("abc#", "not the whole code"),
        ("#st1", "not the whole code"),
        (
            &format!("https://example.test/cb?error=denied&error_description={hostile}&state=other"),
            "OAuth state mismatch",
        ),
    ] {
        assert!(refusal(input).contains(expected), "{input}: {}", refusal(input));
    }
    let said = refusal(&format!("https://example.test/cb?error=denied&error_description={hostile}&state=st1"));
    assert!(
        said.starts_with("The sign-in was refused: denied") && !said.contains(|c: char| c.is_control()),
        "{said:?}"
    );
}

// ── The two redirects of a login ─────────────────────────────

type Exchanges = Rc<RefCell<Vec<CodeExchange>>>;

struct Flow {
    login: OAuthLogin,
    exchanges: Exchanges,
}

async fn start(loopback: bool, signal: Option<AbortSignal>) -> Flow {
    let exchanges = Exchanges::default();
    let seen = exchanges.clone();
    let exchange: ExchangeFn = Rc::new(move |args| {
        seen.borrow_mut().push(args);
        Box::pin(async { Ok(json!({"accessToken": "at", "refreshToken": "rt", "expiresAt": 1})) })
    });
    let options = OAuthLoginOptions {
        loopback,
        signal,
        timeout_ms: 0.0,
        exchange: Some(exchange),
        ..OAuthLoginOptions::default()
    };
    Flow { login: start_oauth_login(options).await.unwrap(), exchanges }
}

fn param(url: &str, name: &str) -> String {
    query_param(&parse_url(url).unwrap(), name).unwrap()
}

impl Flow {
    fn state(&self) -> String {
        param(&self.login.url, "state")
    }

    fn loopback(&self) -> (String, u16) {
        let redirect = param(self.login.browser_url.as_ref().unwrap(), "redirect_uri");
        let port = parse_url(&redirect).unwrap().port().unwrap();
        (redirect, port)
    }

    fn submit(&self, text: &str) -> Result<bool> {
        (self.login.submit)(text)
    }

    async fn tokens(&self) -> Result<Value> {
        within("the sign-in", self.login.tokens.clone()).await
    }

    /// The codes exchanged, each with the redirect it was exchanged under.
    fn exchanged(&self) -> Vec<(String, String)> {
        self.exchanges.borrow().iter().map(|e| (e.code.clone(), e.redirect_uri.clone())).collect()
    }
}

/// Wait until nothing takes connections on `port`: the listener closes with the race, its socket a moment later.
async fn assert_closed(port: u16) {
    within("the listener to close", async {
        while TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await;
}

// js: oauth-login-flow.test.js:45
#[tokio::test(flavor = "local")]
async fn a_remote_login_has_the_code_page_only() {
    let _printed = capture();
    let flow = start(false, None).await;
    assert_eq!(flow.login.browser_url, None);
    assert_eq!(param(&flow.login.url, "redirect_uri"), MANUAL);
    assert!(param(&flow.login.url, "scope").contains("user:sessions:claude_code"));
    assert!(flow.submit(&format!("ac_123#{}", flow.state())).unwrap());
    flow.tokens().await.unwrap();
    assert_eq!(flow.exchanged(), [("ac_123".to_string(), MANUAL.to_string())]);
    let exchange = flow.exchanges.borrow()[0].clone();
    assert_eq!(exchange.state, flow.state());
    assert_eq!(base64url(sha256(&exchange.code_verifier)), param(&flow.login.url, "code_challenge"));
}

// js: oauth-login-flow.test.js:61
#[tokio::test(flavor = "local")]
async fn the_browsers_redirect_wins_under_the_loopback() {
    let _printed = capture();
    let flow = start(true, None).await;
    let (loopback, port) = flow.loopback();
    assert_eq!(loopback, format!("http://localhost:{port}/callback"));
    let browser = flow.login.browser_url.clone().unwrap();
    assert_eq!(param(&flow.login.url, "redirect_uri"), MANUAL);
    for shared in ["state", "code_challenge"] {
        assert_eq!(param(&browser, shared), param(&flow.login.url, shared));
    }
    let res = get(port, &format!("/callback?code=ac_cb&state={}", flow.state()), &[]).await;
    assert_eq!(res.status, 302);
    assert_eq!(
        res.header("location").as_deref(),
        Some("https://platform.claude.com/oauth/code/success?app=claude-code")
    );
    flow.tokens().await.unwrap();
    assert_eq!(flow.exchanged(), [("ac_cb".to_string(), loopback)]);
    assert!(!flow.submit("ac_late").unwrap());
    assert_closed(port).await;
}

// js: oauth-login-flow.test.js:79
// js: oauth-login-flow.test.js:90
// js: oauth-login-flow.test.js:99
#[tokio::test(flavor = "local")]
async fn a_paste_is_exchanged_under_the_redirect_it_came_from() {
    let _printed = capture();
    for form in ["code", "address", "bare"] {
        let flow = start(true, None).await;
        let (loopback, port) = flow.loopback();
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_ok());
        let address = format!("{loopback}?code=ac_1&state={}", flow.state());
        let (paste, redirect) = match form {
            "code" => (format!("ac_1#{}", flow.state()), MANUAL.to_string()),
            "address" => (address, loopback),
            _ => (address.replace("http://", ""), loopback),
        };
        assert!(flow.submit(&paste).unwrap());
        flow.tokens().await.unwrap();
        assert_eq!(flow.exchanged(), [("ac_1".to_string(), redirect)], "{form}");
        assert_closed(port).await;
    }
}

// js: oauth-login-flow.test.js:108
// js: oauth-login-flow.test.js:119
#[tokio::test(flavor = "local")]
async fn a_wrong_paste_leaves_the_login_waiting() {
    let _printed = capture();
    let flow = start(true, None).await;
    let link = flow.login.url.clone();
    for (paste, why) in [
        ("ac_123#".to_string(), "not the whole code"),
        (format!("{}?code=ac_123", flow.loopback().0), "no state"),
        // It carries `code=true`.
        (link, "sign-in link itself"),
        ("ac#another-state".into(), "different sign-in attempt"),
    ] {
        let err = flow.submit(&paste).unwrap_err();
        assert!(err.message.contains(why), "{paste}: {}", err.message);
    }
    assert!(!flow.submit("  ").unwrap());
    assert!(flow.exchanged().is_empty());
    assert!(flow.submit(&format!("ac_ok#{}", flow.state())).unwrap());
    flow.tokens().await.unwrap();
    assert_eq!(flow.exchanged(), [("ac_ok".to_string(), MANUAL.to_string())]);
}

// js: oauth-login-flow.test.js:132
#[tokio::test(flavor = "local")]
async fn a_cancelled_login_exchanges_nothing() {
    let _printed = capture();
    let controller = AbortController::new();
    let flow = start(true, Some(controller.signal())).await;
    let port = flow.loopback().1;
    controller.abort();
    assert_eq!(flow.tokens().await.unwrap_err().name, "AbortError");
    assert!(flow.exchanged().is_empty());
    assert_closed(port).await;
}

// ── The listener ─────────────────────────────────────────────

/// Whether the code is still being waited for.
fn waiting(code: &mut LocalBoxFuture<'static, Result<String>>) -> bool {
    code.now_or_never().is_none()
}

// js: oauth-callback.test.js:21
// js: oauth-callback.test.js:30
// js: oauth-login-flow.test.js:154
#[tokio::test(flavor = "local")]
async fn a_stray_request_does_not_settle_the_login() {
    let CallbackServer { port, mut code, server } = start_callback_server("st").await.unwrap();
    assert_eq!(server.address().unwrap().ip().to_string(), "127.0.0.1");
    for query in ["error=access_denied", "error=access_denied&state=other", "code=abc&state=other", "code=abc"] {
        let res = get(port, &format!("/callback?{query}"), &[]).await;
        assert_eq!((res.status, res.header("content-type").as_deref()), (400, Some("text/html")), "{query}");
    }
    assert_eq!(get(port, "/callback?state=st", &[]).await.status, 404);
    assert_eq!(get(port, "/elsewhere?code=abc&state=st", &[]).await.status, 404);
    let mut client = RawClient::connect(port).await;
    client.send("GET http://[::1 HTTP/1.0\r\n\r\n").await;
    assert!(client.read_head().await.unwrap().contains(" 400 "));
    assert!(waiting(&mut code));
    assert_eq!(get(port, "/callback?code=abc&state=st", &[]).await.status, 302);
    assert_eq!(within("the code", code).await.unwrap(), "abc");
    server.close();
}

// js: oauth-callback.test.js:55
#[tokio::test(flavor = "local")]
async fn an_error_with_the_right_state_ends_the_login_in_plain_text() {
    for (description, expected) in [("nope", "OAuth error: access_denied - nope"), ("%1b%5d52;c;YXR0YWNr%07", "")] {
        let CallbackServer { port, code, server } = start_callback_server("st").await.unwrap();
        let path = format!("/callback?error=access_denied&error_description={description}&state=st");
        assert_eq!(get(port, &path, &[]).await.status, 200);
        let said = within("the code", code).await.unwrap_err().message.clone();
        assert!(said.starts_with("OAuth error: access_denied - ") && !said.contains(|c: char| c.is_control()));
        assert!(expected.is_empty() || said == expected);
        server.close();
    }
}

#[tokio::test(flavor = "local")]
async fn a_login_nobody_finishes_times_out() {
    let _printed = capture();
    let flow = start_oauth_login(OAuthLoginOptions { loopback: false, ..OAuthLoginOptions::default() }).await.unwrap();
    pass_time(LOGIN_TIMEOUT_MS + 10.0).await;
    assert_eq!(within("the login", flow.tokens).await.unwrap_err().message, "Login timed out after 2 minutes");
}

// ── A whole pasted sign-in ───────────────────────────────────

const YEAR: f64 = 31_536_000.0;
const DAY: f64 = 86_400.0;

struct SignIn {
    outcome: Result<Value>,
    /// The body of the exchange.
    sent: Value,
    url: Url,
    printed: Vec<String>,
}

/// Paste `code-1` into a login whose token endpoint answers with `grant`; the requested lifetime when that is `None`.
async fn sign_in(long_lived: bool, grant: Option<Value>) -> SignIn {
    let server = FakeUpstream::start(move |req| {
        let asked = req.json()["expires_in"].as_f64().unwrap_or(28_800.0);
        let mut answer = json!({"access_token": "at-granted", "refresh_token": "rt-granted"});
        for (key, value) in grant.clone().unwrap_or(json!({"expires_in": asked})).as_object().unwrap() {
            answer[key] = value.clone();
        }
        Reply::json(200, &answer)
    })
    .await;
    let printed = capture();
    let input = PasteInput { reader: Box::new(&b"code-1\n"[..]), is_tty: false };
    let endpoint = Some(format!("{}/v1/oauth/token", server.url()));
    let outcome = within("the sign-in", login_oauth_with_pasted_code(None, input, long_lived, endpoint)).await;
    let printed = printed.lines();
    let url = parse_url(printed[1].trim()).unwrap();
    SignIn { outcome, sent: server.requests()[0].json(), url, printed }
}

// js: oauth-long-lived.test.js:114
// js: oauth-long-lived.test.js:140
#[tokio::test(flavor = "local")]
async fn a_long_lived_login_asks_for_a_year_and_keeps_no_refresh_token() {
    let before = now_ms();
    let year = sign_in(true, None).await;
    assert_eq!(query_param(&year.url, "scope").as_deref(), Some("user:inference"));
    assert_eq!(query_param(&year.url, "redirect_uri").as_deref(), Some(MANUAL));
    assert_eq!(year.sent["expires_in"].as_f64(), Some(YEAR));
    assert_eq!((&year.sent["redirect_uri"], &year.sent["code"]), (&json!(MANUAL), &json!("code-1")));
    let creds = year.outcome.unwrap();
    let keys: Vec<&String> = creds.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["accessToken", "expiresAt", "longLived"]);
    assert_eq!((&creds["accessToken"], &creds["longLived"]), (&json!("at-granted"), &json!(true)));
    assert!(creds["expiresAt"].as_f64().unwrap() >= before + YEAR * 1000.0);
    assert_eq!(year.printed[0], "Authorization URL:");
    assert_eq!(year.printed.last().unwrap(), "Exchanging authorization code for tokens...");

    let ordinary = sign_in(false, None).await;
    assert!(query_param(&ordinary.url, "scope").unwrap().contains("user:sessions:claude_code"));
    assert_eq!(query_param(&ordinary.url, "redirect_uri").as_deref(), Some(MANUAL));
    assert_eq!(ordinary.sent.get("expires_in"), None);
    let creds = ordinary.outcome.unwrap();
    assert_eq!(creds["refreshToken"], json!("rt-granted"));
    assert_eq!(creds.get("longLived"), None);
}

// js: oauth-long-lived.test.js:157
// js: oauth-long-lived.test.js:179
#[tokio::test(flavor = "local")]
async fn an_ordinary_sign_in_is_dated_unless_its_answer_says_otherwise() {
    let past = (now_ms() / 1000.0).floor() - 2.0 * DAY;
    for (extra, days) in [
        (json!({}), Some(30.0)),
        (json!({"refresh_token_expires_in": null}), Some(30.0)),
        (json!({"refresh_token_expires_at": null}), Some(30.0)),
        (json!({"refresh_token_expires_in": 7.0 * DAY}), Some(7.0)),
        // It did say something, and it was not 30 days.
        (json!({"refresh_token_expires_in": 20.0 * 365.0 * DAY}), None),
        (json!({"refresh_token_expires_in": 0}), None),
        (json!({"refresh_token_expires_at": past}), None),
    ] {
        let mut grant = extra.clone();
        grant["expires_in"] = json!(28_800);
        let before = now_ms();
        let creds = sign_in(false, Some(grant)).await.outcome.unwrap();
        let after = now_ms();
        assert_eq!(creds["refreshToken"], json!("rt-granted"));
        let dated = creds.get("refreshTokenExpiresAt").and_then(Value::as_f64);
        match days {
            None => assert_eq!(dated, None, "{extra}"),
            Some(days) => {
                let ms = days * DAY * 1000.0;
                assert!((before + ms..=after + ms).contains(&dated.unwrap()), "{extra}: {dated:?}");
            }
        }
    }
}

// js: oauth-long-lived.test.js:197
// js: oauth-long-lived.test.js:215
#[tokio::test(flavor = "local")]
async fn a_long_lived_login_must_be_granted_its_year() {
    for (grant, said) in [
        (json!({"expires_in": 28_800}), "granted a token for 28800s,"),
        (json!({"expires_in": YEAR - 2.0 * DAY}), "granted a token for 31363200s,"),
        (json!({}), "granted no usable expiry,"),
        (json!({"expires_at": "not-a-time"}), "granted no usable expiry,"),
    ] {
        let message = sign_in(true, Some(grant)).await.outcome.unwrap_err().message.clone();
        assert!(message.contains(said) && message.ends_with("short of the 31536000s requested"), "{message}");
    }
    let next_year = (now_ms() / 1000.0).floor() + YEAR + 60.0;
    for grant in [json!({"expires_at": next_year}), json!({"expires_in": YEAR - 3600.0})] {
        assert_eq!(sign_in(true, Some(grant)).await.outcome.unwrap().get("refreshToken"), None);
    }
}

/// The year's token cannot read its profile, so the answer has to say whose it is, and wholly.
#[tokio::test(flavor = "local")]
async fn a_long_lived_login_carries_the_account_its_answer_names() {
    let (person, org) = (json!({"uuid": "uuid-B"}), json!({"uuid": "org-B", "name": "Org B"}));
    let year = |account: Value, organization: Value| json!({"expires_in": YEAR, "account": account, "organization": organization});
    let creds = sign_in(true, Some(year(person.clone(), org.clone()))).await.outcome.unwrap();
    assert_eq!(
        (&creds["accountUuid"], &creds["orgUuid"], &creds["orgName"]),
        (&json!("uuid-B"), &json!("org-B"), &json!("Org B"))
    );
    for grant in [year(person.clone(), json!(null)), year(json!({"uuid": 123}), org), year(person, json!({"uuid": 1}))]
    {
        let creds = sign_in(true, Some(grant)).await.outcome.unwrap();
        assert!(creds.get("accountUuid").is_none() && creds.get("orgName").is_none(), "{creds}");
    }
}

#[tokio::test(flavor = "local")]
async fn a_login_whose_input_ends_is_over() {
    let _printed = capture();
    let input = PasteInput { reader: Box::new(tokio::io::empty()), is_tty: false };
    let ended = within("the login", login_oauth_with_pasted_code(None, input, false, None)).await;
    assert_eq!(ended.unwrap_err().message, "No authorization code provided");
}

/// Whoever started the exchange may be gone before its answer.
#[tokio::test(flavor = "local")]
async fn an_exchange_goes_on_without_anyone_waiting() {
    let _printed = capture();
    let flow = start(false, None).await;
    assert!(flow.submit(&format!("ac_1#{}", flow.state())).unwrap());
    let Flow { login, exchanges } = flow;
    drop(login);
    eventually("the exchange", || exchanges.borrow().len() == 1).await;
}
