use std::cell::RefCell;

use super::*;
use crate::console::capture;
use crate::crypto::{base64url, sha256};
use crate::support::{RawClient, TempDir, get, within};

fn jwt(claims: &Value) -> String {
    let part = |value: &Value| base64url(js::stringify(value));
    format!("{}.{}.sig", part(&json!({"alg": "none"})), part(claims))
}

fn id_token(account: &str) -> String {
    jwt(&json!({
        "email": "user@example.com",
        "https://api.openai.com/auth": {"chatgpt_account_id": account, "chatgpt_plan_type": "pro", "user_id": "user-1"},
    }))
}

fn import(content: &Value) -> Value {
    let home = TempDir::new();
    home.write(".codex/auth.json", js::stringify(content));
    import_codex_credentials("~/.codex/auth.json", Some(home.path())).unwrap()
}

// js: codex-auth.test.js:18
// js: codex-auth.test.js:38
// js: codex-auth.test.js:46
// js: codex-auth.test.js:53
#[test]
fn the_cli_login_is_read_from_its_file() {
    let file = |id_token: Option<String>| {
        let mut tokens = json!({"access_token": "at", "refresh_token": "rt", "account_id": "acct-stored"});
        if let Some(id_token) = id_token {
            tokens["id_token"] = json!(id_token);
        }
        json!({"tokens": tokens})
    };
    // The claim is what the server issued, so it wins over the stored id.
    assert_eq!(
        import(&file(Some(id_token("acct-claim")))),
        json!({"accessToken": "at", "refreshToken": "rt", "accountId": "acct-claim", "email": "user@example.com", "planType": "pro", "userId": "user-1"})
    );
    let bare = json!({"accessToken": "at", "refreshToken": "rt", "accountId": "acct-stored"});
    assert_eq!(import(&file(None)), bare);
    assert_eq!(import(&file(Some("not-a-jwt".into()))), bare);
    assert_eq!(import(&file(Some("a.!!!.c".into()))), bare);
    assert_eq!(import(&json!({})).get("accessToken"), None);
    assert!(import_codex_credentials("/nonexistent/auth.json", None).unwrap_err().is("ENOENT"));
}

// js: codex-auth.test.js:63
#[test]
fn the_authorize_url_has_what_openai_requires() {
    let url = parse_url(&build_codex_auth_url("st", "cc")).unwrap();
    assert_eq!(origin_and_path(&url), "https://auth.openai.com/oauth/authorize");
    let params: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    let expected = [
        ("response_type", "code"),
        ("client_id", "app_EMoamEEZ73f0CkXaXp7hrann"),
        ("redirect_uri", "http://localhost:1455/auth/callback"),
        ("scope", "openid profile email offline_access"),
        ("code_challenge", "cc"),
        ("code_challenge_method", "S256"),
        ("state", "st"),
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
        ("originator", "codex_cli_rs"),
    ];
    assert_eq!(params, expected.map(|(k, v)| (k.to_string(), v.to_string())));
}

// js: codex-auth.test.js:82
// js: codex-auth.test.js:100
#[test]
fn a_token_answer_becomes_the_shape_of_an_import() {
    let answer =
        json!({"access_token": "at", "refresh_token": "rt", "expires_in": 600, "id_token": id_token("acct-1")});
    let mut creds = credentials_from_token_response(&answer).unwrap();
    assert!(creds["expiresAt"].take().as_f64().unwrap() > now_ms());
    assert_eq!(
        creds,
        json!({"accessToken": "at", "refreshToken": "rt", "expiresAt": null, "accountId": "acct-1", "email": "user@example.com", "planType": "pro", "userId": "user-1"})
    );
    let bare = credentials_from_token_response(&json!({"access_token": "at", "refresh_token": "rt"})).unwrap();
    assert_eq!((&bare["accessToken"], bare.get("accountId")), (&json!("at"), None));
}

// ── The pasted address ───────────────────────────────────────

fn callback(params: &[(&str, &str)]) -> String {
    url_with(REDIRECT_URI, params)
}

fn refusal(input: &str) -> String {
    parse_codex_callback(input, "st").unwrap_err().message.clone()
}

// js: codex-login-paste.test.js:17
// js: codex-login-paste.test.js:23
// js: codex-login-paste.test.js:28
// js: codex-login-paste.test.js:47
#[test]
fn the_address_a_browser_was_left_on_gives_the_code() {
    let good = callback(&[("code", "ac_123"), ("scope", "openid"), ("state", "st")]);
    for input in [good.as_str(), " localhost:1455/auth/callback?code=ac_123&state=st \n"] {
        assert_eq!(parse_codex_callback(input, "st").unwrap().as_deref(), Some("ac_123"));
    }
    assert_eq!(parse_codex_callback("   ", "st").unwrap(), None);
    for (input, why) in [
        (callback(&[("code", "ac"), ("state", "other")]), "different sign-in attempt"),
        (callback(&[("code", "ac")]), "no state"),
        ("ac_123".into(), "Paste the whole address"),
        (callback(&[("state", "st")]), "Paste the whole address"),
        ("https://auth.openai.com/oauth/authorize?response_type=code&state=st".into(), "sign-in link itself"),
        (
            callback(&[("error", "access_denied"), ("error_description", "nope"), ("state", "st")]),
            "refused the sign-in: access_denied (nope)",
        ),
    ] {
        assert!(refusal(&input).contains(why), "{input}: {}", refusal(&input));
    }
}

// js: codex-login-paste.test.js:36
#[test]
fn an_error_is_reported_under_the_right_state_as_plain_text() {
    let hostile = [("error", "denied"), ("error_description", "\u{1b}]52;c;YXR0YWNr\u{7}\u{9b}2J")];
    let with = |state: Option<&'static str>| {
        let params: Vec<_> = hostile.into_iter().chain(state.map(|state| ("state", state))).collect();
        refusal(&callback(&params))
    };
    assert!(with(Some("other")).contains("different sign-in attempt"));
    assert!(with(None).contains("no state"));
    let said = with(Some("st"));
    assert!(said.contains("refused the sign-in: denied") && !said.contains(|c: char| c.is_control()), "{said:?}");
}

// ── The whole flow ───────────────────────────────────────────

type Exchanges = Rc<RefCell<Vec<CodexExchange>>>;

async fn start(port: u16, signal: Option<AbortSignal>) -> (CodexLogin, Exchanges) {
    let exchanges = Exchanges::default();
    let seen = exchanges.clone();
    let exchange: CodexExchangeFn = Rc::new(move |args| {
        seen.borrow_mut().push(args);
        Box::pin(async { Ok(json!({"accessToken": "at", "refreshToken": "rt", "accountId": "acct"})) })
    });
    let options =
        CodexLoginOptions { port, signal, timeout_ms: 0.0, exchange: Some(exchange), ..CodexLoginOptions::default() };
    (start_codex_login(options).await, exchanges)
}

fn param(login: &CodexLogin, name: &str) -> String {
    query_param(&parse_url(&login.url).unwrap(), name).unwrap()
}

// js: codex-login-paste.test.js:58
#[tokio::test(flavor = "local")]
async fn a_paste_completes_the_login_with_its_own_verifier() {
    let (login, exchanges) = start(0, None).await;
    assert!(login.listening && login.listen_error.is_none());
    assert_eq!(param(&login, "redirect_uri"), "http://localhost:1455/auth/callback");
    let stale = (login.submit)(&callback(&[("code", "ac"), ("state", "stale")]));
    assert!(stale.unwrap_err().message.contains("different sign-in attempt"));
    let state = param(&login, "state");
    assert!((login.submit)(&callback(&[("code", "ac_123"), ("state", &state)])).unwrap());
    let creds = within("the credentials", login.credentials.clone()).await.unwrap();
    assert_eq!(creds, json!({"accessToken": "at", "refreshToken": "rt", "accountId": "acct"}));
    let exchanges = exchanges.borrow();
    assert_eq!((exchanges.len(), exchanges[0].code.as_str()), (1, "ac_123"));
    assert_eq!(base64url(sha256(&exchanges[0].code_verifier)), param(&login, "code_challenge"));
}

// js: codex-login-paste.test.js:75
#[tokio::test(flavor = "local")]
async fn a_taken_port_leaves_the_paste() {
    let squatter = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = squatter.local_addr().unwrap().port();
    let (login, exchanges) = start(port, None).await;
    assert!(!login.listening);
    let why = login.listen_error.as_ref().unwrap().message.clone();
    assert_eq!(why, format!("Port {port} is in use (a running `codex login` holds it)"));
    let state = param(&login, "state");
    assert!((login.submit)(&callback(&[("code", "ac_123"), ("state", &state)])).unwrap());
    within("the credentials", login.credentials).await.unwrap();
    assert_eq!(exchanges.borrow()[0].code, "ac_123");
}

// js: codex-login-paste.test.js:93
#[tokio::test(flavor = "local")]
async fn a_cancelled_login_exchanges_nothing() {
    let controller = AbortController::new();
    let (login, exchanges) = start(0, Some(controller.signal())).await;
    controller.abort();
    assert_eq!(within("the credentials", login.credentials.clone()).await.unwrap_err().name, "AbortError");
    let state = param(&login, "state");
    assert!(!(login.submit)(&callback(&[("code", "ac"), ("state", &state)])).unwrap());
    assert!(exchanges.borrow().is_empty());
}

/// Nothing binds 1455 here: a listener on another port has the same handler.
async fn listener() -> (u16, LocalBoxFuture<'static, Result<String>>, Server) {
    let CodexListener { server, code, .. } = listen_for_callback(0, "st").await;
    let server = server.unwrap();
    (server.port(), code.unwrap(), server)
}

// js: oauth-callback.test.js:79
// js: codex-login-paste.test.js:114
#[tokio::test(flavor = "local")]
async fn a_stray_request_does_not_settle_the_login() {
    use futures_util::FutureExt;
    let (res, mut sent) = Response::detached();
    let req = Request::detached("GET", "http://[::1", Headers::new(), crate::transport::ByteStream::empty());
    answer_codex_callback(&req, &res, "st", &CodeSettle::new().0);
    assert_eq!(sent.head().await.unwrap().0, 400);

    let (port, mut code, server) = listener().await;
    for query in ["error=access_denied", "error=access_denied&state=other", "code=abc&state=other", "code=abc"] {
        assert_eq!(get(port, &format!("/auth/callback?{query}"), &[]).await.status, 400, "{query}");
    }
    assert_eq!(get(port, "/callback?code=abc&state=st", &[]).await.status, 404);
    let mut client = RawClient::connect(port).await;
    client.send("GET http://[::1 HTTP/1.0\r\n\r\n").await;
    assert!(client.read_head().await.unwrap().contains(" 400 "));
    assert!((&mut code).now_or_never().is_none());
    let res = get(port, "/auth/callback?code=abc&state=st", &[]).await;
    assert!(res.status == 200 && res.text().contains("Signed in"));
    assert_eq!(within("the code", code).await.unwrap(), "abc");
    server.close();
}

// js: oauth-callback.test.js:96
#[tokio::test(flavor = "local")]
async fn an_error_or_a_missing_code_with_the_right_state_ends_the_login() {
    for (query, expected) in
        [("error=access_denied&state=st", "OAuth error: access_denied"), ("state=st", "OAuth callback carried no code")]
    {
        let (port, code, server) = listener().await;
        let res = get(port, &format!("/auth/callback?{query}"), &[]).await;
        assert!(res.status == 200 && res.text().contains("Authentication failed"));
        assert_eq!(within("the code", code).await.unwrap_err().message, expected);
        server.close();
    }
}

#[tokio::test(flavor = "local")]
async fn an_exchange_names_the_registered_redirect_and_its_failure_is_said() {
    use crate::transport::fetch::{FetchOptions, FetchResponse, override_fetch};
    let sent = Rc::new(RefCell::new(Vec::new()));
    let seen = sent.clone();
    let _fetch = override_fetch(move |url, options: FetchOptions| {
        let first = seen.borrow().is_empty();
        seen.borrow_mut().push((url, js::parse_bytes(options.body.as_ref().unwrap()).unwrap()));
        let answer = if first { (200, json!({"access_token": "at"})) } else { (400, json!({"error": "no"})) };
        std::future::ready(Ok(FetchResponse::json_body(answer.0, &answer.1)))
    });
    let _printed = capture();
    let args = CodexExchange { code: "ac".into(), code_verifier: "cv".into(), routing: None };
    assert_eq!(exchange_codex_code(args.clone()).await.unwrap()["accessToken"], json!("at"));
    let err = exchange_codex_code(args).await.unwrap_err();
    assert_eq!(err.message, "Codex token exchange failed (400): {\"error\":\"no\"}");
    let expected = json!({"grant_type": "authorization_code", "code": "ac", "client_id": CLIENT_ID, "redirect_uri": REDIRECT_URI, "code_verifier": "cv"});
    assert_eq!(sent.borrow()[0], (TOKEN_ENDPOINT.to_string(), expected));
}
