use std::cell::Cell;
use std::rc::Rc;

use super::*;
use crate::clock;
use crate::support::{FakeUpstream, Received, Reply, TempHome, get};

const CLIENT: &str = "oaap-test00-aaaa-bbbb-cccc-dddddddd";
const HOUR: f64 = 3_600_000.0;

/// The platform's side: which access token it honours, which refresh token it takes, and the codes its approval page
/// has shown, each with the request that opened the page.
struct Platform {
    access: RefCell<String>,
    refresh: &'static str,
    renewals: Cell<u32>,
    codes: RefCell<HashMap<String, Vec<(String, String)>>>,
    shown: Cell<u32>,
    revoked: RefCell<Vec<Value>>,
    refuse_refresh: Cell<bool>,
    /// Requests to the token endpoint that are cut before an answer.
    unreachable: Cell<u32>,
    token_reply: Option<Value>,
}

fn pairs(query: &str) -> Vec<(String, String)> {
    url::form_urlencoded::parse(query.as_bytes()).into_owned().collect()
}

fn find<'a>(pairs: &'a [(String, String)], key: &str) -> &'a str {
    pairs.iter().find(|(k, _)| k == key).map_or("", |(_, v)| v)
}

impl Platform {
    fn oauth_error(name: &str, text: &str) -> Reply {
        Reply::json(400, &json!({"result": "error", "code": 400, "token": format!("error_{name}"), "error": text}))
    }

    fn answer(&self, req: &Received) -> Reply {
        let (path, query) = req.path.split_once('?').unwrap_or((&req.path, ""));
        if path == "/_rest/OAuth2:auth" {
            // The approval page, approved.
            let asked = pairs(query);
            if find(&asked, "client_id") != CLIENT {
                return Self::oauth_error("invalid_client_id", "Invalid value for client_id");
            }
            self.shown.set(self.shown.get() + 1);
            let code = format!("code-{}", self.shown.get());
            self.codes.borrow_mut().insert(code.clone(), asked);
            return Reply::full(200, &[("content-type", "text/plain")], code);
        }
        let auth = req.header("authorization");
        let honoured = auth == Some(&format!("Bearer {}", self.access.borrow()));
        match path.trim_start_matches(REST_PREFIX) {
            "OAuth2:token" => self.token(&pairs(&String::from_utf8_lossy(&req.body))),
            "OAuth2:me" if auth.is_none() => {
                Reply::json(403, &json!({"result": "redirect", "code": 403, "error": "Identification required"}))
            }
            "OAuth2:me" if !honoured => Reply::json(
                401,
                &json!({"result": "error", "code": 401, "token": "invalid_request_token", "extra": "token_expired", "error": "The access token has expired"}),
            ),
            "OAuth2:me" => Reply::json(
                200,
                &json!({"iss": "https://x", "sub": "oaur-1", "email": "someone@example.com", "name": "Some\u{1b}[2JOne"}),
            ),
            // This one, given a lapsed token, only denies access.
            "User/Credential/c1:lock" if honoured => {
                Reply::json(200, &json!({"result": "success", "data": {"User_Credential__": "c1"}}))
            }
            "User/Credential/c1:lock" | "User/@" => Reply::json(
                403,
                &json!({"result": "error", "code": 403, "token": "error_access_denied", "error": "Access denied"}),
            ),
            "OAuth2:revoke" => {
                self.revoked.borrow_mut().push(req.json()["token"].clone());
                Reply::json(200, &json!({"result": "success", "data": true}))
            }
            _ => Reply::json(
                404,
                &json!({"result": "error", "code": 404, "token": "error_not_found", "error": "Not Found"}),
            ),
        }
    }

    fn token(&self, form: &[(String, String)]) -> Reply {
        if self.unreachable.get() > 0 {
            self.unreachable.set(self.unreachable.get() - 1);
            return Reply::default().reset();
        }
        if find(form, "client_id") != CLIENT {
            return Self::oauth_error("invalid_client_id", "Invalid value for client_id on field client_id");
        }
        let refused = |why| Self::oauth_error("invalid_grant", why);
        if find(form, "grant_type") == "authorization_code" {
            let Some(asked) = self.codes.borrow_mut().remove(find(form, "code")) else {
                return refused("Invalid grant");
            };
            if find(form, "redirect_uri") != "showcode:" || find(&asked, "redirect_uri") != "showcode:" {
                return refused("redirect_uri mismatch");
            }
            if find(&asked, "code_challenge_method") != "S256"
                || base64url(sha256(find(form, "code_verifier"))) != find(&asked, "code_challenge")
            {
                return refused("PKCE verification failed");
            }
            let access = self.access.borrow().clone();
            let issued = json!({"access_token": access, "refresh_token": self.refresh, "token_type": "Bearer", "expires_in": 3600});
            return Reply::json(200, self.token_reply.as_ref().unwrap_or(&issued));
        }
        if find(form, "refresh_token") != self.refresh || self.refuse_refresh.get() {
            return refused("Invalid grant");
        }
        self.renewals.set(self.renewals.get() + 1);
        let access = format!("at-{}", self.renewals.get() + 1);
        self.access.replace(access.clone());
        // The refresh token is not restated: the old one stays good.
        Reply::json(200, &json!({"access_token": access, "token_type": "Bearer", "expires_in": 3600}))
    }
}

struct Api {
    platform: Rc<Platform>,
    server: FakeUpstream,
    options: CallOptions,
}

impl Api {
    async fn new(access: &str) -> Self {
        Self::with_reply(access, None).await
    }

    async fn with_reply(access: &str, token_reply: Option<Value>) -> Self {
        let platform = Rc::new(Platform {
            access: RefCell::new(access.into()),
            refresh: "rt-1",
            renewals: Cell::new(0),
            codes: RefCell::default(),
            shown: Cell::new(0),
            revoked: RefCell::default(),
            refuse_refresh: Cell::new(false),
            unreachable: Cell::new(0),
            token_reply,
        });
        let answering = platform.clone();
        let server = FakeUpstream::start(move |req| answering.answer(req)).await;
        let options = CallOptions { base: Some(server.url()), ..CallOptions::default() };
        Self { platform, server, options }
    }

    /// The calls after the first `skip`: the path and who made them.
    fn seen(&self, skip: usize) -> Vec<(String, Option<String>)> {
        let of = |r: &Received| {
            let path = r.path.split('?').next().unwrap_or("").trim_start_matches(REST_PREFIX).to_string();
            (path, r.header("authorization").map(str::to_string))
        };
        self.server.requests().iter().skip(skip).map(of).collect()
    }

    async fn lock(&self) -> Result<Value> {
        callback_call("POST", "User/Credential/c1:lock", Some(&json!({})), &self.options).await
    }

    /// Sign in the way a user does, pasting what `paste` makes of the URL.
    async fn sign_in(&self, paste: impl AsyncFnOnce(String) -> String) -> Result<Value> {
        let url = RefCell::new(String::new());
        login_callback(
            Some(CLIENT),
            &self.options,
            |shown| {
                url.replace(shown.into());
            },
            || {
                let shown = url.borrow().clone();
                async { Ok(paste(shown).await) }
            },
        )
        .await
    }

    /// Open an approval URL and read the code it shows.
    async fn approve(&self, url: &str) -> String {
        let path = url.strip_prefix(&self.server.url()).unwrap();
        get(self.server.port, path, &[]).await.text()
    }
}

fn call(path: &str, auth: Option<&str>) -> (String, Option<String>) {
    (path.into(), auth.map(str::to_string))
}

const LOCK: &str = "User/Credential/c1:lock";
const RENEW: &str = "OAuth2:token";

fn stored(access: &str, extra: Value) -> Value {
    spread(&json!({"access_token": access, "refresh_token": "rt-1", "client_id": CLIENT}), extra)
}

// ── The pieces ───────────────────────────────────────────────

// js: callback-auth.test.js:138
#[test]
fn the_approval_url_is_the_apis_own() {
    let base = "https://www.callback.net";
    let PkcePair { verifier, challenge } = pkce_pair();
    assert!(verifier.len() == 43 && verifier.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
    // RFC 7636, appendix B.
    assert_eq!(
        pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
    assert_eq!(pkce_challenge(&verifier), challenge);
    assert_ne!(pkce_pair().verifier, verifier);

    let url = parse_url(&approval_url(base, CLIENT, &challenge)).unwrap();
    assert_eq!((url.origin().ascii_serialization().as_str(), url.path()), (base, "/_rest/OAuth2:auth"));
    let expected: Vec<(String, String)> = [
        ("response_type", "code"),
        ("client_id", CLIENT),
        ("redirect_uri", "showcode:"),
        ("scope", "profile user_credentials"),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .into();
    assert_eq!(pairs(url.query().unwrap()), expected);
}

// js: callback-auth.test.js:156
#[test]
fn the_origin_is_https_or_this_machine() {
    let of = |vars: &[(&str, &str)]| {
        callback_base_in(&|name| vars.iter().find(|(n, _)| *n == name).map(|(_, v)| (*v).to_string()))
    };
    let at = |value| of(&[("TEAMCLAUDE_CALLBACK_API_BASE", value)]);
    assert_eq!(of(&[]).unwrap(), "https://www.callback.net");
    assert_eq!(at("https://staging.example.net/").unwrap(), "https://staging.example.net");
    assert_eq!(at("http://127.0.0.1:8080").unwrap(), "http://127.0.0.1:8080");
    assert_eq!(at("http://[::1]:8080/x").unwrap(), "http://[::1]:8080");
    let refused = at("http://staging.example.net").unwrap_err().message.clone();
    assert!(refused.contains("CALLBACK_API_BASE=\"http://staging.example.net\" must be https"), "{refused}");
    assert!(at("not a url").unwrap_err().message.contains("CALLBACK_API_BASE"));
    let both =
        [("TEAMROUTER_CALLBACK_API_BASE", "https://a.example"), ("TEAMCLAUDE_CALLBACK_API_BASE", "https://b.example")];
    assert_eq!(of(&both).unwrap(), "https://a.example");
}

// js: callback-auth.test.js:169
#[test]
fn the_client_id_is_built_in_unless_the_environment_names_one() {
    assert_eq!(callback_client_id(), CALLBACK_CLIENT_ID);
    assert!(CALLBACK_CLIENT_ID.starts_with("oaap-"));
    let get = |name: &str| (name == "TEAMCLAUDE_CALLBACK_CLIENT_ID").then(|| " oaap-other ".to_string());
    assert_eq!(callback_client_id_in(&get), "oaap-other");
}

// js: callback-auth.test.js:489
#[tokio::test(flavor = "local")]
async fn an_unacceptable_origin_sends_nothing_anywhere() {
    let _env = env::scoped(&[("TEAMROUTER_CALLBACK_API_BASE", Some("http://store.example.net"))]);
    let sent = Rc::new(Cell::new(0));
    let count = sent.clone();
    let _fetch = crate::transport::fetch::override_fetch(move |_, _| {
        count.set(count.get() + 1);
        std::future::ready(Err(Error::type_error("fetch failed")))
    });
    let options = CallOptions::default();
    let err = callback_api("GET", "User/Credential", None, Some("our-token"), &options).await.unwrap_err();
    assert!(err.message.contains("CALLBACK_API_BASE"));
    assert_eq!(sent.get(), 0);
}

// ── Signing in ───────────────────────────────────────────────

// js: callback-auth.test.js:177
#[tokio::test(flavor = "local")]
async fn a_pasted_code_and_the_verifier_buy_a_token() {
    let api = Api::new("at-1").await;
    let _clock = clock::freeze(1_000_000.0);
    let shown = RefCell::new(String::new());
    // Pasted with the blanks a terminal brings along.
    let token = api.sign_in(async |url| {
        shown.replace(url.clone());
        format!("  {}\n", api.approve(&url).await)
    });
    assert_eq!(
        crate::js::stringify(&token.await.unwrap()),
        crate::js::stringify(&json!({
            "access_token": "at-1", "refresh_token": "rt-1", "token_type": "Bearer", "expires_in": 3600,
            "client_id": CLIENT, "obtained_at": 1_000_000, "signed_in_at": 1_000_000,
        }))
    );
    let requests = api.server.requests();
    assert_eq!(api.seen(1), [call(RENEW, None)]);
    let exchange = &requests[1];
    assert_eq!(exchange.header("content-type"), Some("application/x-www-form-urlencoded"));
    let form = pairs(&String::from_utf8_lossy(&exchange.body));
    let names: Vec<&str> = form.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(names, ["client_id", "grant_type", "code", "redirect_uri", "code_verifier"]);
    assert_eq!((find(&form, "code"), find(&form, "redirect_uri")), ("code-1", "showcode:"));
    let asked = parse_url(&shown.borrow()).unwrap();
    assert_eq!(pkce_challenge(find(&form, "code_verifier")), find(&pairs(asked.query().unwrap()), "code_challenge"));
}

// js: callback-auth.test.js:205
#[tokio::test(flavor = "local")]
async fn a_code_of_someone_elses_sign_in_is_refused() {
    let api = Api::new("at-1").await;
    // The phisher's URL, approved by the victim, and the code it showed.
    let theirs = approval_url(&api.server.url(), CLIENT, &pkce_pair().challenge);
    let stolen = api.approve(&theirs).await;
    let err = api.sign_in(async |_| stolen).await.unwrap_err();
    assert_eq!(
        (api_error_token(&err), err.message.as_str()),
        (Some("error_invalid_grant"), "PKCE verification failed")
    );
    // And so is an exchange without the verifier.
    let code = api.approve(&approval_url(&api.server.url(), CLIENT, &pkce_pair().challenge)).await;
    let form = [
        ("client_id", CLIENT),
        ("grant_type", "authorization_code"),
        ("code", &code),
        ("redirect_uri", SHOWCODE_REDIRECT),
    ];
    let err = token_request(&form, &api.options).await.unwrap_err();
    assert_eq!(
        (api_error_token(&err), err.message.as_str()),
        (Some("error_invalid_grant"), "PKCE verification failed")
    );
}

// js: callback-auth.test.js:227
// js: callback-auth.test.js:235
#[tokio::test(flavor = "local")]
async fn a_sign_in_that_comes_to_nothing_is_an_error() {
    let api = Api::with_reply("at-1", Some(json!({"token_type": "Bearer"}))).await;
    for pasted in ["", "   \n"] {
        let err = api.sign_in(async |_| pasted.to_string()).await.unwrap_err();
        assert_eq!(err.message, "no authorization code was entered");
    }
    assert!(api.server.requests().is_empty());
    let err = api.sign_in(async |url| api.approve(&url).await).await.unwrap_err();
    assert_eq!(err.message, "callback.net answered the token request without an access token");

    let login = async |client: &'static str| {
        let code = || async { Ok("code-1".to_string()) };
        login_callback(Some(client), &api.options, |_| {}, code).await.unwrap_err()
    };
    let err = login("oaap-nope").await;
    assert_eq!((api_error_token(&err), api_error_code(&err)), (Some("error_invalid_client_id"), Some(400.0)));
    assert!(login("").await.message.contains("no callback.net client id"));
}

// ── The stored token ─────────────────────────────────────────

// js: callback-auth.test.js:252
#[tokio::test(flavor = "local")]
async fn the_token_is_kept_beside_the_config_and_private() {
    use std::os::unix::fs::PermissionsExt;
    let home = TempHome::new();
    let path = get_callback_auth_path();
    assert_eq!(path, home.dir.join("config.callback.json"));
    assert_eq!(load_callback_token().unwrap(), None);
    assert_eq!(callback_session_of(None), None);
    let token = stored("at-1", json!({"obtained_at": 1}));
    save_callback_token(&token).await.unwrap();
    assert_eq!(load_callback_token().unwrap(), Some(token.clone()));
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(callback_session_of(Some(&token)).as_deref(), Some(""));
    assert_eq!(callback_session_of(Some(&json!({"signed_in_at": 17}))).as_deref(), Some("17"));
    for damaged in ["", "{not json", "[]", "{\"access_token\":\"\"}", "{\"refresh_token\":\"rt-1\"}"] {
        std::fs::write(&path, damaged).unwrap();
        assert_eq!(load_callback_token().unwrap(), None, "{damaged}");
    }
    clear_callback_token().unwrap();
    clear_callback_token().unwrap();
    assert!(!path.exists());
}

// js: callback-auth.test.js:358
#[test]
fn a_token_without_a_lifetime_never_lapses() {
    let lapsed = |token: Value, at, margin| callback_token_lapsed(&token, at, margin);
    assert!(!lapsed(json!({"obtained_at": 0}), 1e15, 0.0));
    assert!(!lapsed(json!({"expires_in": 3600}), 1e15, 0.0));
    let whole = || json!({"expires_in": 3600, "obtained_at": 0});
    assert!(!lapsed(whole(), 3_599_999.0, 0.0));
    assert!(lapsed(whole(), 3_600_000.0, 0.0));
    assert!(lapsed(whole(), 3_480_000.0, 120_000.0));
}

// ── Using it ─────────────────────────────────────────────────

// js: callback-auth.test.js:273
#[tokio::test(flavor = "local")]
async fn an_expired_token_is_renewed_once_and_the_call_repeated() {
    let _home = TempHome::new();
    let api = Api::new("at-current").await;
    save_callback_token(&stored("at-stale", json!({"obtained_at": 1, "signed_in_at": 1}))).await.unwrap();
    let _clock = clock::freeze(5.0);
    let me = callback_whoami(&api.options).await.unwrap();
    let some = |s: &str| Some(s.to_string());
    // The name carried a terminal escape.
    let expected = CallbackUser { id: some("oaur-1"), email: some("someone@example.com"), name: some("Some One") };
    assert_eq!(me, expected);
    assert_eq!(
        api.seen(0),
        [call("OAuth2:me", Some("Bearer at-stale")), call(RENEW, None), call("OAuth2:me", Some("Bearer at-2")),]
    );
    // The refresh token was not restated and is kept, and so is the sign-in.
    let expected = json!({"access_token": "at-2", "refresh_token": "rt-1", "client_id": CLIENT, "obtained_at": 5, "signed_in_at": 1, "token_type": "Bearer", "expires_in": 3600});
    assert_eq!(load_callback_token().unwrap(), Some(expected));
}

// js: callback-auth.test.js:291
#[tokio::test(flavor = "local")]
async fn a_token_near_its_end_is_renewed_before_the_call() {
    let _home = TempHome::new();
    let api = Api::new("at-1").await;
    save_callback_token(&stored("at-1", json!({"expires_in": 3600, "obtained_at": 0}))).await.unwrap();
    let time = clock::freeze(HOUR - 60_000.0);
    api.lock().await.unwrap();
    assert_eq!(api.seen(0), [call(RENEW, None), call(LOCK, Some("Bearer at-2"))]);
    assert_eq!(load_callback_token().unwrap().unwrap()["obtained_at"].as_f64(), Some(HOUR - 60_000.0));
    // Well inside its lifetime.
    time.set(HOUR);
    assert_eq!(api.lock().await.unwrap(), json!({"User_Credential__": "c1"}));
    assert_eq!(api.seen(2), [call(LOCK, Some("Bearer at-2"))]);
}

// js: callback-auth.test.js:310
#[tokio::test(flavor = "local")]
async fn a_refusal_within_the_lifetime_is_a_refusal() {
    let _home = TempHome::new();
    let api = Api::new("at-current").await;
    save_callback_token(&stored("at-other", json!({"expires_in": 3600, "obtained_at": 0}))).await.unwrap();
    let _clock = clock::freeze(1000.0);
    let err = api.lock().await.unwrap_err();
    assert!(api_error_token(&err) == Some("error_access_denied") && !login_required(&err));
    assert_eq!(api.seen(0).len(), 1);
}

// js: callback-auth.test.js:321
#[tokio::test(flavor = "local")]
async fn a_renewal_that_is_not_reached_is_tried_again_after_the_refusal() {
    let _home = TempHome::new();
    let api = Api::new("at-current").await;
    let stale = stored("at-stale", json!({"expires_in": 3600, "obtained_at": 0}));
    save_callback_token(&stale).await.unwrap();
    let _clock = clock::freeze(HOUR + 1.0);
    api.platform.unreachable.set(1);
    api.lock().await.unwrap();
    assert_eq!(
        api.seen(0),
        [
            call(RENEW, None), // cut
            call(LOCK, Some("Bearer at-stale")),
            call(RENEW, None),
            call(LOCK, Some("Bearer at-2")),
        ]
    );
    assert_eq!(load_callback_token().unwrap().unwrap()["access_token"], json!("at-2"));
    // Refused ahead: the session is over, and the call is not made.
    api.platform.refuse_refresh.set(true);
    save_callback_token(&stale).await.unwrap();
    assert!(login_required(&api.lock().await.unwrap_err()));
    assert_eq!(api.seen(4), [call(RENEW, None)]);
}

// js: callback-auth.test.js:348
#[tokio::test(flavor = "local")]
async fn calls_together_share_one_renewal() {
    let _home = TempHome::new();
    let api = Api::new("at-1").await;
    save_callback_token(&stored("at-1", json!({"expires_in": 3600, "obtained_at": 0}))).await.unwrap();
    let _clock = clock::freeze(HOUR);
    let (a, b, c) = tokio::join!(api.lock(), api.lock(), api.lock());
    assert!(a.is_ok() && b.is_ok() && c.is_ok());
    let seen = api.seen(0);
    assert_eq!(seen[0], call(RENEW, None));
    assert_eq!(seen[1..], [(); 3].map(|()| call(LOCK, Some("Bearer at-2"))));
}

/// Whoever asked for the renewal may be gone when its answer arrives.
#[tokio::test(flavor = "local")]
async fn a_renewal_is_saved_though_its_caller_left() {
    let _home = TempHome::new();
    let api = Api::new("at-1").await;
    save_callback_token(&stored("at-1", json!({"expires_in": 3600, "obtained_at": 0}))).await.unwrap();
    let _clock = clock::freeze(HOUR);
    tokio::select! {
        biased;
        () = api.server.received(1) => {}
        _ = api.lock() => panic!("the call was over before the renewal was sent"),
    }
    let saved = || load_callback_token().unwrap().unwrap()["access_token"] == json!("at-2");
    crate::support::eventually("the renewed token to be saved", saved).await;
    crate::support::eventually("the renewal to be over", || RENEWING.with_borrow(HashMap::is_empty)).await;
    assert_eq!(api.seen(0), [call(RENEW, None)]);
}

// js: callback-auth.test.js:366
#[tokio::test(flavor = "local")]
async fn a_session_that_cannot_be_renewed_asks_for_a_sign_in() {
    let _home = TempHome::new();
    let api = Api::new("at-1").await;
    api.platform.refuse_refresh.set(true);
    let me = async || callback_call("GET", "OAuth2:me", None, &api.options).await.unwrap_err();
    let err = me().await;
    assert!(login_required(&err) && err.message == "not signed in to callback.net");
    let stale = stored("at-stale", json!({"obtained_at": 1}));
    save_callback_token(&stale).await.unwrap();
    let err = me().await;
    assert!(login_required(&err) && api_error_token(&err) == Some("error_invalid_grant"));
    // Refusing is the server's word, deleting is the user's.
    assert_eq!(load_callback_token().unwrap(), Some(stale));
    save_callback_token(&json!({"access_token": "at-stale", "client_id": CLIENT, "obtained_at": 1})).await.unwrap();
    assert!(me().await.message.contains("expired and cannot be renewed"));
    // An endpoint the grant does not cover is a plain refusal.
    save_callback_token(&stored("at-1", json!({"obtained_at": 1}))).await.unwrap();
    let err = callback_call("GET", "User/@", None, &api.options).await.unwrap_err();
    assert!(api_error_token(&err) == Some("error_access_denied") && !login_required(&err));
    let wrong = json!({"access_token": "a", "refresh_token": "wrong", "client_id": CLIENT, "obtained_at": 1});
    let err = refresh_callback_token(&wrong, &api.options).await.unwrap_err();
    assert_eq!(api_error_code(&err), Some(400.0));
}

// js: callback-auth.test.js:385
#[tokio::test(flavor = "local")]
async fn signing_out_forgets_the_token_whether_or_not_the_server_hears_of_it() {
    let _home = TempHome::new();
    let api = Api::new("at-1").await;
    let out = |was_signed_in, revoked| SignedOut { was_signed_in, revoked };
    assert_eq!(logout_callback(&api.options).await.unwrap(), out(false, false));
    let token = stored("at-1", json!({"obtained_at": 1}));
    save_callback_token(&token).await.unwrap();
    assert_eq!(logout_callback(&api.options).await.unwrap(), out(true, true));
    assert_eq!(*api.platform.revoked.borrow(), [json!("rt-1")]);
    assert_eq!(load_callback_token().unwrap(), None);
    save_callback_token(&token).await.unwrap();
    let closed = crate::support::closed_port().await;
    let dead = CallOptions { base: Some(format!("http://127.0.0.1:{closed}")), ..CallOptions::default() };
    assert_eq!(logout_callback(&dead).await.unwrap(), out(true, false));
    assert_eq!(load_callback_token().unwrap(), None);
}

#[tokio::test(flavor = "local")]
async fn a_call_carries_its_parameters_where_the_platform_reads_them() {
    let server = FakeUpstream::start(|req| match req.path.as_str() {
        "/_special/rest/bad" => Reply::full(502, &[], "<html>"),
        path if path.starts_with("/_special/rest/large") => {
            Reply::raw("HTTP/1.1 200 OK\r\ncontent-length: 2000000\r\n\r\n")
        }
        "/_special/rest/elsewhere" => Reply::full(302, &[("location", "/")], ""),
        _ => Reply::json(200, &json!({"result": "success", "data": [1], "paging": {"count": 1}})),
    })
    .await;
    let options = CallOptions { base: Some(server.url()), envelope: true, ..CallOptions::default() };
    let params = json!({"results_per_page": 100, "Key": "a b", "page_no": 2});
    let whole = callback_api("GET", "User/Credential", Some(&params), Some("t"), &options).await.unwrap();
    assert_eq!(whole["paging"], json!({"count": 1}));
    callback_api("PATCH", "User/Credential/c1", Some(&params), None, &options).await.unwrap();
    let requests = server.requests();
    assert_eq!(
        requests[0].path,
        "/_special/rest/User/Credential?results_per_page=100&page_no=2&_=%7B%22Key%22%3A%22a+b%22%7D"
    );
    assert_eq!(requests[0].header("sec-rest-http"), Some("false"));
    assert_eq!((requests[1].method.as_str(), requests[1].json()), ("PATCH", params));

    let failed = async |path: &str| callback_api("GET", path, None, None, &options).await.unwrap_err();
    assert_eq!(failed("bad").await.message, "callback.net answered HTTP 502 with something that is not JSON");
    assert_eq!(failed("large").await.message, "callback.net reply too large");
    // A redirect would take the token along.
    assert_eq!(failed("elsewhere").await.message, "fetch failed");
}
