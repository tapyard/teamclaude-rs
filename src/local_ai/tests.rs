//! Local AI: the config block, the supervised process and the passthrough. The process is a fake oxinfer: a committed
//! shell script (`fake_oxinfer.sh`) that records what it was given and becomes this test binary running
//! `fake_oxinfer_process`.

use std::cell::RefCell;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use serde_json::{Value, json};

use super::*;
use crate::support::{TempDir, closed_port, eventually, post, send, within};
use crate::transport::Server;

mod forwarded;

const PNG_1X1: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

// ── The fake oxinfer ─────────────────────────────────────────

/// The server half of the fake: it runs in the process that `fake_oxinfer.sh` turns into, and does nothing in an
/// ordinary run. It binds a loopback port, prints the address line, answers `/health` without a key and requires its
/// key on everything else. Marker files in its directory steer it.
#[test]
fn fake_oxinfer_process() {
    let Some(dir) = std::env::var_os("FAKE_OXINFER_DIR").map(PathBuf::from) else { return };
    if dir.join("exit-before-ready").exists() {
        eprintln!("cannot load the model");
        std::process::exit(2);
    }
    if dir.join("silent").exists() {
        std::thread::park();
    }
    let key = std::env::var("OXINFER_API_KEY").unwrap_or_default();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    eprintln!("[platform: fake]\n[API: http://127.0.0.1:{port}/v1 (OpenAI-compatible), Authorization: Bearer KEY]");
    for stream in listener.incoming().flatten() {
        let (dir, key) = (dir.clone(), key.clone());
        std::thread::spawn(move || serve_fake(stream, &dir, &key));
    }
}

fn serve_fake(stream: std::net::TcpStream, dir: &Path, key: &str) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = line.split_whitespace();
    let (method, url) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
    let mut headers = serde_json::Map::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            headers.insert(name.to_ascii_lowercase(), value.trim().into());
        }
    }
    let length = headers.get("content-length").and_then(Value::as_str).and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let body = String::from_utf8_lossy(&body).into_owned();
    let mut stream = stream;
    if url == "/health" {
        let status = if dir.join("unhealthy").exists() { 500 } else { 200 };
        return reply(&mut stream, status, &[], "{\"status\":\"ok\"}");
    }
    let header = |name: &str| headers.get(name).and_then(Value::as_str).map(str::to_string);
    let bearer = header("authorization").map(|v| v.strip_prefix("Bearer ").map_or(v.clone(), str::to_string));
    let presented = header("x-api-key").or(bearer);
    let key_ok = presented.as_deref() == Some(key);
    let record = json!({"pid": std::process::id(), "url": url, "method": method, "headers": headers, "body": body,
        "keyOk": key_ok});
    let mut log = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("requests.jsonl")).unwrap();
    writeln!(log, "{record}").unwrap();
    if !key_ok {
        return reply(&mut stream, 401, &[], "{\"error\":{\"type\":\"authentication_error\",\"message\":\"bad key\"}}");
    }
    if dir.join("hang").exists() {
        // Until the connection is cut.
        let _ = std::io::copy(&mut reader, &mut std::io::sink());
        std::fs::write(dir.join("cut"), "").unwrap();
        return;
    }
    if url.starts_with("/v1/images/generations") {
        let count = js::parse(&body).ok().and_then(|b| b["n"].as_u64()).unwrap_or(1);
        let data: Vec<Value> = (0..count).map(|_| json!({"b64_json": PNG_1X1})).collect();
        if dir.join("refuse-images").exists() {
            return reply(&mut stream, 400, &[], "{\"error\":{\"message\":\"no such size\"}}");
        }
        reply(&mut stream, 200, &[], &json!({"created": 0, "data": data}).to_string());
    } else if url == "/v1/embeddings" {
        let answer = json!({"object": "list", "data": [{"object": "embedding", "index": 0, "embedding": [0.25]}]});
        reply(&mut stream, 200, &[("x-internal", "not for the client")], &answer.to_string());
    } else if url == "/v1/messages" {
        let answer =
            json!({"id": "msg_local", "type": "message", "content": [{"type": "text", "text": "hi from local"}]});
        reply(&mut stream, 200, &[], &answer.to_string());
    } else if url.starts_with("/v1/audio/voices") {
        reply(&mut stream, 200, &[], "{\"voices\":[]}");
    } else {
        reply(&mut stream, 404, &[], "{\"error\":{\"message\":\"no such route\"}}");
    }
    if dir.join("exit-after-reply").exists() {
        std::process::exit(0);
    }
    if dir.join("crash-after-reply").exists() {
        std::process::exit(3);
    }
}

fn reply(stream: &mut std::net::TcpStream, status: u16, headers: &[(&str, &str)], body: &str) {
    let mut head = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    let _ = stream.write_all(format!("{head}\r\n{body}").as_bytes());
    let _ = stream.flush();
}

// ── The test's side ──────────────────────────────────────────

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/local_ai/fake_oxinfer.sh");

/// Make `dir/oxinfer` the fake.
fn link_fake(dir: &Path) -> PathBuf {
    let binary = dir.join("oxinfer");
    std::os::unix::fs::symlink(SCRIPT, &binary).unwrap();
    std::fs::write(dir.join("test-binary"), std::env::current_exe().unwrap().to_str().unwrap()).unwrap();
    binary
}

struct Setup {
    local_ai: Rc<LocalAI>,
    fake: TempDir,
    home: TempDir,
    logs: Rc<RefCell<Vec<String>>>,
}

fn options(home: &Path, logs: &Rc<RefCell<Vec<String>>>) -> LocalAIOptions {
    let logged = logs.clone();
    LocalAIOptions {
        home: Some(home.to_path_buf()),
        log: Some(Rc::new(move |line| logged.borrow_mut().push(line.to_string()))),
        // A crash's restart is held back far past any test, so that nothing restarts by the clock.
        backoff_ms: Some(Rc::new(|_| 3_600_000.0)),
        ..LocalAIOptions::default()
    }
}

impl Setup {
    fn block(&self, extra: Value) -> Value {
        let mut block = json!({
            "enabled": true, "binary": self.fake.join("oxinfer"), "autoStart": false,
            "models": {"qwen": "Qwen/Qwen3-0.6B",
                "flux": {"source": "black-forest-labs/FLUX.1-schnell", "options": {"kind": "image"}}},
            "imageModel": "flux", "outputDir": self.home.join("out"),
        });
        for (key, value) in extra.as_object().into_iter().flatten() {
            block[key] = value.clone();
        }
        block
    }

    async fn with(extra: Value, adjust: impl FnOnce(&mut LocalAIOptions)) -> Self {
        let (fake, home) = (TempDir::new(), TempDir::new());
        link_fake(fake.path());
        let logs: Rc<RefCell<Vec<String>>> = Rc::default();
        let mut opts = options(home.path(), &logs);
        adjust(&mut opts);
        let setup = Self { local_ai: LocalAI::new(opts), fake, home, logs };
        setup.local_ai.configure(&setup.block(extra), true).await;
        setup
    }

    async fn new() -> Self {
        Self::with(json!({}), |_| {}).await
    }

    fn marker(&self, name: &str, on: bool) {
        if on {
            self.fake.write(name, "");
        } else {
            let _ = std::fs::remove_file(self.fake.join(name));
        }
    }

    async fn running(&self) -> Endpoint {
        within("oxinfer starting", self.local_ai.ensure_running()).await.expect("a running instance")
    }

    fn requests(&self) -> Vec<Value> {
        let text = std::fs::read_to_string(self.fake.join("requests.jsonl")).unwrap_or_default();
        text.lines().map(|l| js::parse(l).unwrap()).collect()
    }

    /// Each launch's argument list and environment.
    fn launches(&self) -> Vec<(Vec<String>, IndexMap<String, String>)> {
        let fields = |path: &Path| -> Vec<String> {
            let bytes = std::fs::read(path).unwrap();
            bytes.split(|b| *b == 0).filter(|f| !f.is_empty()).map(|f| String::from_utf8_lossy(f).into()).collect()
        };
        let mut launches = Vec::new();
        for entry in std::fs::read_dir(self.fake.path()).unwrap().flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "argv") {
                let env = fields(&path.with_extension("env"));
                let env = env.iter().filter_map(|v| v.split_once('=')).map(|(k, v)| (k.into(), v.into())).collect();
                launches.push((fields(&path), env));
            }
        }
        launches
    }

    /// A proxy port that serves the passthrough, as the server does once it has authenticated the request.
    async fn passthrough(&self) -> (Server, u16) {
        let local_ai = self.local_ai.clone();
        let server = Server::from_fn(move |req, res| serve_local_ai_passthrough(req, res, Some(local_ai.clone())));
        let port = server.listen(0, "127.0.0.1").await.unwrap().port();
        (server, port)
    }

    fn logged(&self, part: &str) -> bool {
        self.logs.borrow().iter().any(|l| l.contains(part))
    }
}

fn pid_alive(pid: u64) -> bool {
    let pid = i32::try_from(pid).ok().and_then(Pid::from_raw).unwrap();
    rustix::process::test_kill_process(pid).is_ok()
}

// ── The config block ─────────────────────────────────────────

const HOME: &str = "/home/me/.config/teamclaude-local-ai";

fn resolve(raw: Value) -> Result<Option<LocalAIConfig>> {
    resolve_local_ai_config(&raw, Path::new(HOME))
}

fn block(raw: Value) -> LocalAIConfig {
    resolve(raw).unwrap().unwrap()
}

// js: local-ai-config.test.js:15
#[test]
fn defaults_idle_shutdown_after_30_minutes_auto_start_on_images_under_the_config_dir() {
    let cfg = block(json!({"enabled": true, "models": {"qwen": "Qwen/Qwen3-0.6B"}}));
    assert!(cfg.enabled);
    assert_eq!(cfg.version, "latest");
    assert_eq!(cfg.binary, None);
    assert_eq!(cfg.idle_shutdown_minutes, 30.0);
    assert!(cfg.auto_start);
    assert_eq!(cfg.output_dir, format!("{HOME}/images"));
    assert_eq!(resolve(Value::Null).unwrap(), None);
    assert!(!block(json!({})).enabled);
    assert_eq!(
        local_ai_home(Path::new("/home/me/.config/teamclaude.json")),
        Path::new("/home/me/.config/teamclaude-local-ai")
    );
}

// js: local-ai-config.test.js:28
#[test]
fn the_command_line_is_loopback_without_tls_admin_or_updates_with_the_listed_models() {
    let cfg = block(json!({
        "enabled": true, "version": "v0.0.36",
        "models": {
            "qwen": "Qwen/Qwen3-0.6B",
            "flux": {"source": "black-forest-labs/FLUX.1-schnell:Q4_K_M",
                "options": {"kind": "image", "max_context": 4096, "think": true}},
            "mine": "/models/my model dir",
        },
        "imageModel": "flux", "memoryGb": 24, "parallel": 2, "idleShutdownMinutes": 15,
        "cacheDir": "/data/oxinfer-cache",
    }));
    assert_eq!(cfg.version, "0.0.36");
    assert_eq!(
        build_oxinfer_args(&cfg),
        [
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            "0",
            "--no-tls",
            "--no-local-admin",
            "--no-update-check",
            "--no-auto-models",
            "--no-cluster",
            "--quiet",
            "--idle-shutdown",
            "15",
            "--memory-gb",
            "24",
            "--parallel",
            "2",
            "--cache-dir",
            "/data/oxinfer-cache",
            "--model",
            "qwen=Qwen/Qwen3-0.6B",
            "--model",
            "flux=black-forest-labs/FLUX.1-schnell:Q4_K_M,kind=image,max_context=4096,think=1",
            "--model",
            "mine=/models/my model dir",
        ]
    );
}

// js: local-ai-config.test.js:64
#[test]
fn the_key_never_goes_on_the_command_line() {
    let cfg = block(json!({"enabled": true, "models": {"qwen": "Qwen/Qwen3-0.6B"}}));
    assert!(!build_oxinfer_args(&cfg).iter().any(|a| a.contains("api-key")));
}

fn refused_block(extra: Value) {
    let mut raw = json!({"enabled": true});
    for (key, value) in extra.as_object().unwrap() {
        raw[key] = value.clone();
    }
    let error = resolve(raw.clone()).expect_err(&raw.to_string());
    assert_eq!(error.name, LOCAL_AI_CONFIG_ERROR, "{raw}");
}

// js: local-ai-config.test.js:70
#[test]
fn injection_attempts_in_the_model_table_are_refused() {
    let tables = [
        json!({"a,kind=image": "Qwen/Qwen3"}),
        json!({"a=b": "Qwen/Qwen3"}),
        json!({"--preload": "Qwen/Qwen3"}),
        json!({"a b": "Qwen/Qwen3"}),
        json!({"a@profile": "Qwen/Qwen3"}),
        json!({"qwen": "Qwen/Qwen3,device=cpu"}),
        json!({"qwen": "Qwen/Qwen3=x"}),
        json!({"qwen": "--download"}),
        json!({"qwen": "relative/path/../x y"}),
        json!({"qwen": "models/sub/qwen.gguf"}),
        json!({"qwen": "/models/a,b"}),
        json!({"qwen": "/models/a\nb"}),
        json!({"qwen": 42}),
        json!({"qwen": {"source": "Qwen/Qwen3", "options": {"Bad-Key": "x"}}}),
        json!({"qwen": {"source": "Qwen/Qwen3", "options": {"device": "cpu,mmap=0"}}}),
        json!({"qwen": {"source": "Qwen/Qwen3", "options": {"system": "be nice"}}}),
        json!({"qwen": {"source": "Qwen/Qwen3", "options": {"device": "a=b"}}}),
        json!({"qwen": {"source": "Qwen/Qwen3", "options": {"device": null}}}),
        json!({"qwen": {"source": "Qwen/Qwen3", "extra": 1}}),
        json!([]),
    ];
    for models in tables {
        refused_block(json!({"models": models}));
    }
}

// js: local-ai-config.test.js:98
#[test]
fn other_fields_are_validated_too() {
    let bad = [
        json!({"idleShutdownMinutes": 0}),
        json!({"idleShutdownMinutes": 1.5}),
        json!({"idleShutdownMinutes": "30"}),
        json!({"parallel": 0}),
        json!({"memoryGb": -1}),
        json!({"memoryGb": "8"}),
        json!({"version": "nightly"}),
        json!({"version": "1.2"}),
        json!({"binary": "oxinfer"}),
        json!({"binary": "./bin/oxinfer"}),
        json!({"binary": "/opt/ox,infer"}),
        json!({"outputDir": "images"}),
        json!({"cacheDir": "-rf"}),
        json!({"imageModel": "flux"}),
        json!({"enabled": "yes"}),
        json!({"autoStart": 1}),
        json!({"hfToken": "has space"}),
        json!({"extraArgs": ["--allow-plain-http"]}),
    ];
    for mut extra in bad {
        let fields = extra.as_object_mut().unwrap();
        fields.entry("models").or_insert_with(|| json!({"qwen": "Qwen/Qwen3-0.6B"}));
        refused_block(extra);
    }
    assert_eq!(block(json!({"idleShutdownMinutes": 1})).idle_shutdown_minutes, 1.0);
    let binary = block(json!({"binary": "/opt/oxinfer/oxinfer"})).binary;
    assert_eq!(binary.as_deref(), Some("/opt/oxinfer/oxinfer"));
}

// js: local-ai-config.test.js:126
#[test]
fn the_environment_is_an_allowlist_the_key_and_a_configured_token() {
    let parent = |name: &str| {
        let vars = [
            ("PATH", "/usr/bin"),
            ("HOME", "/home/me"),
            ("OXINFER_CACHE", "/cache"),
            ("TEAMCLAUDE_CONFIG", "/home/me/.config/teamclaude.json"),
            ("ANTHROPIC_API_KEY", "sk-ant-secret"),
            ("HF_TOKEN", "hf_from_the_shell"),
            ("OXINFER_API_KEY", "someone-elses-key"),
            ("HTTPS_PROXY", "http://proxy:3128"),
            ("LD_PRELOAD", "/tmp/evil.so"),
        ];
        vars.iter().find(|(k, _)| *k == name).map(|(_, v)| (*v).to_string())
    };
    let env = build_oxinfer_env(&block(json!({"enabled": true})), "per-launch-key", &parent);
    assert_eq!(
        Value::Object(env.into_iter().map(|(k, v)| (k, Value::String(v))).collect()),
        json!({"PATH": "/usr/bin", "HOME": "/home/me", "OXINFER_CACHE": "/cache",
            "OXINFER_API_KEY": "per-launch-key"})
    );
    let with_token =
        build_oxinfer_env(&block(json!({"enabled": true, "hfToken": "hf_configured_token"})), "k", &parent);
    assert_eq!(with_token.get("HF_TOKEN").map(String::as_str), Some("hf_configured_token"));
}

// js: local-ai-config.test.js:145
#[test]
fn the_address_line_oxinfer_prints_once_bound() {
    let api = "[API: http://127.0.0.1:41234/v1 (OpenAI-compatible), Authorization: Bearer KEY]";
    assert_eq!(parse_api_line(api), Some(41234));
    assert_eq!(parse_api_line("[API: http://127.0.0.1:8080/v1 (OpenAI-compatible)]"), Some(8080));
    assert_eq!(parse_api_line("[GUI: http://127.0.0.1:8080/]"), None);
    let remote = "[API: http://10.0.0.5:8080/v1 (OpenAI-compatible)]";
    assert_eq!(parse_api_line(remote), None, "never a non-loopback address");
    assert_eq!(parse_api_line("[API: http://127.0.0.1:0/v1 (OpenAI-compatible)]"), None);
    assert_eq!(parse_api_line("some model said [API: http://127.0.0.1:1/v1 ]"), None);
}

// js: local-ai-config.test.js:154
#[test]
fn the_passthrough_namespace() {
    for path in [
        "/v1/embeddings",
        "/v1/images/generations",
        "/v1/images/edits",
        "/v1/audio/speech",
        "/v1/audio/voices",
        "/v1/images/anything",
    ] {
        assert!(is_local_ai_path(path), "{path}");
    }
    for path in ["/v1/messages", "/v1/models", "/v1/imagesx", "/v1/audiox/y", "/api/oauth/usage"] {
        assert!(!is_local_ai_path(path), "{path}");
    }
}

// js: local-ai-config.test.js:163
#[test]
fn image_data_is_recognised_by_its_magic_number() {
    let png = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00];
    assert_eq!(image_kind(&png).map(|k| k.1), Some("image/png"));
    assert_eq!(image_kind(&[0xff, 0xd8, 0xff, 0xe0, 0x00]).map(|k| k.1), Some("image/jpeg"));
    assert_eq!(image_kind(b"<html>not an image</html>"), None);
}

// js: local-ai-routing.test.js:107
#[tokio::test(flavor = "local")]
async fn resolve_accounts_keeps_a_local_ai_entry_which_carries_no_key() {
    let config = json!({"accounts": [
        {"name": "a", "type": "apikey", "apiKey": "sk-a"},
        {"id": "x1", "name": "local", "localAI": true, "modelMap": {"m": "n"}},
    ]});
    let resolved = crate::resolve_accounts::resolve_accounts(&config).await;
    assert_eq!(resolved.len(), 2);
    assert_eq!(resolved[1]["type"], "apikey");
    assert_eq!(resolved[1]["id"], "x1");
}

// ── The process ──────────────────────────────────────────────

#[tokio::test(flavor = "local")]
async fn a_launch_has_the_key_in_the_environment_only_and_nothing_of_ours() {
    let _env = env::scoped(&[
        ("ANTHROPIC_API_KEY", Some("sk-ant-secret")),
        ("TEAMCLAUDE_CONFIG", Some("/nowhere/config.json")),
    ]);
    let s = Setup::new().await;
    assert_eq!(s.local_ai.state(), State::Stopped);
    // Two requests at once are one launch.
    let (first, second) = tokio::join!(s.running(), s.running());
    assert_eq!(first, second);
    let launches = s.launches();
    assert_eq!(launches.len(), 1);
    let (argv, env) = &launches[0];
    let key = &env["OXINFER_API_KEY"];
    assert!(key.len() >= 32 && *key == first.key, "a per-launch key in the environment");
    assert!(!argv.contains(key), "and never on the command line");
    assert_eq!(*argv, build_oxinfer_args(&s.local_ai.config().unwrap()));
    assert!(!env.contains_key("ANTHROPIC_API_KEY") && !env.contains_key("TEAMCLAUDE_CONFIG"));
    let status = s.local_ai.status();
    assert_eq!(status["state"], "running");
    assert_eq!(status["port"], json!(first.port));
    assert!(!status.to_string().contains(key), "status never holds the key");
    let line = format!("[TeamClaude] Local AI: oxinfer running (pid {}, port {})", status["pid"], first.port);
    assert!(s.logged(&line), "{:?}", s.logs.borrow());
    within("stop", s.local_ai.stop()).await;
}

#[tokio::test(flavor = "local")]
async fn an_idle_exit_is_not_a_crash_and_the_next_request_starts_it_again() {
    let s = Setup::new().await;
    s.marker("exit-after-reply", true);
    let (_server, port) = s.passthrough().await;
    let answer = post(port, "/v1/embeddings", &[], &json!({"model": "qwen", "input": "x"})).await;
    assert_eq!(answer.status, 200);
    eventually("the idle exit", || s.local_ai.state() == State::Stopped).await;
    let idle = s.local_ai.status();
    assert_eq!((&idle["idle"], &idle["error"], &idle["restartAt"]), (&json!(true), &Value::Null, &Value::Null));
    assert_eq!(s.local_ai.failures(), 0);
    assert!(s.logged("stopped after 30 idle minutes; the next local request starts it again"));
    s.marker("exit-after-reply", false);
    let answer = post(port, "/v1/embeddings", &[], &json!({"model": "qwen", "input": "x"})).await;
    assert_eq!(answer.status, 200);
    assert_eq!(s.launches().len(), 2, "a second launch served the second request");
    let pids: Vec<u64> = s.requests().iter().map(|r| r["pid"].as_u64().unwrap()).collect();
    assert_ne!(pids[0], pids[1]);
    within("stop", s.local_ai.stop()).await;
}

#[tokio::test(flavor = "local")]
async fn a_crash_is_an_error_with_a_backoff_and_stop_cancels_the_restart() {
    let s = Setup::new().await;
    s.marker("crash-after-reply", true);
    let (_server, port) = s.passthrough().await;
    assert_eq!(post(port, "/v1/embeddings", &[], &json!({})).await.status, 200);
    eventually("the crash", || s.local_ai.state() == State::Error).await;
    let status = s.local_ai.status();
    assert!(status["error"].as_str().unwrap().contains("exited (code 3)"), "{status}");
    assert!(status["restartAt"].is_string(), "a restart is scheduled");
    assert!(s.local_ai.restart_pending());
    assert!(s.logged("; restarting in 3600s"));
    let held = s.local_ai.ensure_running().await.unwrap_err();
    assert_eq!(held.name, LOCAL_AI_UNAVAILABLE);
    assert!(held.message.starts_with("oxinfer is not running (oxinfer exited (code 3)"), "{}", held.message);
    within("stop", s.local_ai.stop()).await;
    assert_eq!(s.local_ai.status()["restartAt"], Value::Null);
    assert!(!s.local_ai.restart_pending());
}

#[tokio::test(flavor = "local")]
async fn a_reload_that_turns_local_ai_off_stops_the_instance() {
    let s = Setup::new().await;
    s.running().await;
    let pid = s.local_ai.status()["pid"].as_u64().unwrap();
    assert!(!within("same block", s.local_ai.configure(&s.block(json!({})), true)).await);
    assert!(s.local_ai.has_process(), "an unchanged block leaves it running");
    assert!(within("reload", s.local_ai.configure(&json!({"enabled": false}), true)).await);
    assert_eq!(s.local_ai.state(), State::Disabled);
    assert!(!s.local_ai.has_process());
    assert!(!pid_alive(pid));
    let refused = s.local_ai.ensure_running().await.unwrap_err();
    assert_eq!(refused.message, "local AI is not enabled (set localAI.enabled in the config)");
}

#[tokio::test(flavor = "local")]
async fn a_bad_block_turns_local_ai_off_once() {
    let s = Setup::new().await;
    s.running().await;
    assert!(within("reload", s.local_ai.configure(&json!({"enabled": 1}), true)).await);
    assert!(!within("reload", s.local_ai.configure(&json!({"enabled": 1}), true)).await);
    assert_eq!(s.local_ai.state(), State::Error);
    assert!(!s.local_ai.has_process());
    let off = "[TeamClaude] Local AI is off: localAI.enabled must be true or false";
    assert_eq!(s.logs.borrow().iter().filter(|l| *l == off).count(), 1);
    let refused = s.local_ai.ensure_running().await.unwrap_err();
    assert_eq!(refused.message, "local AI is off: localAI.enabled must be true or false");
}

#[tokio::test(flavor = "local")]
async fn auto_start_launches_with_the_config_unless_the_server_is_not_up() {
    let s = Setup::with(json!({"enabled": false}), |_| {}).await;
    assert!(within("configure", s.local_ai.configure(&s.block(json!({"autoStart": true})), false)).await);
    assert!(!s.local_ai.has_process(), "no launch while the server is not up");
    assert!(within("configure", s.local_ai.configure(&json!({"enabled": false}), true)).await);
    assert!(within("configure", s.local_ai.configure(&s.block(json!({"autoStart": true})), true)).await);
    eventually("the auto start", || s.local_ai.state() == State::Running).await;
    s.local_ai.kill_now();
    eventually("the exit", || !s.local_ai.has_process()).await;
    within("stop", s.local_ai.stop()).await;
}

#[tokio::test(flavor = "local")]
async fn a_start_that_fails_says_why_and_is_held_back() {
    let s = Setup::new().await;
    s.marker("exit-before-ready", true);
    let failed = within("start", s.local_ai.ensure_running()).await.unwrap_err();
    assert_eq!(failed.name, LOCAL_AI_UNAVAILABLE);
    assert_eq!(
        failed.message,
        "oxinfer could not be started: oxinfer exited (code 2) before it was ready: cannot load the model"
    );
    assert!(s.logged("; retrying in 3600s"));
    assert!(!s.local_ai.restart_pending(), "a failed start is retried by the next request, not by a timer");
    assert!(s.local_ai.ensure_running().await.unwrap_err().message.contains("retrying in"));
    assert_eq!(s.launches().len(), 1);

    let missing = Setup::with(json!({"binary": "/nonexistent/oxinfer"}), |_| {}).await;
    let failed = missing.local_ai.ensure_running().await.unwrap_err();
    assert_eq!(failed.message, "localAI.binary /nonexistent/oxinfer is not a file");
    let flat = TempDir::new();
    let file = flat.write("oxinfer", "#!/bin/sh\n");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let plain = Setup::with(json!({"binary": file}), |_| {}).await;
    let failed = plain.local_ai.ensure_running().await.unwrap_err();
    assert!(failed.message.ends_with("is not executable"), "{}", failed.message);
}

#[tokio::test(flavor = "local")]
async fn a_start_gives_up_on_a_silent_or_unhealthy_instance() {
    let s = Setup::with(json!({}), |o| o.startup_timeout_ms = Some(300.0)).await;
    s.marker("silent", true);
    let failed = within("start", s.local_ai.ensure_running()).await.unwrap_err();
    assert!(failed.message.ends_with("did not report its address within 0s"), "{}", failed.message);
    assert!(!s.local_ai.has_process());

    let s = Setup::new().await;
    s.marker("unhealthy", true);
    let failed = within("start", s.local_ai.ensure_running()).await.unwrap_err();
    assert_eq!(failed.message, "oxinfer could not be started: oxinfer is not healthy: /health answered 500");
    assert!(!s.local_ai.has_process());
}

#[tokio::test(flavor = "local")]
async fn a_stop_while_starting_fails_the_start_and_leaves_no_process() {
    let s = Setup::new().await;
    s.marker("silent", true);
    let starting = s.local_ai.ensure_running();
    eventually("the launch", || s.launches().len() == 1).await;
    let pid = s.local_ai.status()["pid"].as_u64().unwrap();
    within("stop", s.local_ai.stop()).await;
    let failed = within("start", starting).await.unwrap_err();
    assert_eq!(failed.message, "oxinfer could not be started: stopped");
    assert_eq!(s.local_ai.state(), State::Stopped);
    assert!(!s.local_ai.has_process() && !pid_alive(pid));
}

#[tokio::test(flavor = "local")]
async fn a_process_that_ignores_sigterm_is_killed() {
    let s = Setup::new().await;
    s.marker("stubborn", true);
    s.running().await;
    let pid = s.local_ai.status()["pid"].as_u64().unwrap();
    // Paused, the five seconds before SIGKILL go by as soon as nothing else is left to do.
    tokio::time::pause();
    s.local_ai.stop().await;
    tokio::time::resume();
    assert!(!pid_alive(pid));
    assert_eq!(s.local_ai.state(), State::Stopped);
}

// ── An installed release ─────────────────────────────────────

fn offline() -> InstallFn {
    Rc::new(|_, _| std::future::ready(Err(Error::new("fetch failed"))).boxed_local())
}

#[tokio::test(flavor = "local")]
async fn without_a_release_check_the_installed_binary_runs_only_while_it_matches_its_record() {
    let (fake, home) = (TempDir::new(), TempDir::new());
    let logs: Rc<RefCell<Vec<String>>> = Rc::default();
    let dir = home.join("oxinfer/0.0.36");
    std::fs::create_dir_all(&dir).unwrap();
    let binary = link_fake(&dir);
    let record = |hash: &str| {
        let record = json!({"version": "0.0.36", "digest": "d", "asset": "a", "binaryName": "oxinfer",
            "binarySha256": hash, "installedAt": "2026-01-01T00:00:00.000Z"});
        std::fs::write(dir.join("install.json"), js::stringify(&record)).unwrap();
    };
    record(&crypto::sha256_hex(std::fs::read(&binary).unwrap()));
    let mut opts = options(home.path(), &logs);
    opts.install = Some(offline());
    let local_ai = LocalAI::new(opts);
    local_ai.configure(&json!({"enabled": true, "autoStart": false}), true).await;
    within("start", local_ai.ensure_running()).await.unwrap();
    assert_eq!(local_ai.status()["version"], "0.0.36");
    assert!(logs.borrow().iter().any(|l| l.contains("using installed 0.0.36")));
    within("stop", local_ai.stop()).await;
    record(&"0".repeat(64));
    let refused = local_ai.ensure_running().await.unwrap_err();
    assert!(refused.message.contains("no longer matches its recorded SHA-256"), "{}", refused.message);
    assert!(!local_ai.has_process());
    drop(fake);
}

// ── The passthrough and the image tool ───────────────────────

#[tokio::test(flavor = "local")]
async fn the_passthrough_forwards_the_body_under_the_instances_key_without_the_clients_credentials() {
    let s = Setup::new().await;
    let (_server, port) = s.passthrough().await;
    let client = [
        ("authorization", "Bearer client-oauth"),
        ("x-api-key", "tc-key"),
        ("cookie", "session=secret"),
        ("x-custom", "nope"),
    ];
    let answer = post(port, "/v1/embeddings", &client, &json!({"model": "qwen", "input": "x"})).await;
    assert_eq!(answer.status, 200);
    assert_eq!(js::parse_bytes(&answer.body).unwrap()["data"][0]["embedding"], json!([0.25]));
    assert_eq!(answer.header("x-internal"), None, "only the headers that describe the body come back");
    let request = s.requests().remove(0);
    let key = s.launches()[0].1["OXINFER_API_KEY"].clone();
    assert_eq!(request["url"], "/v1/embeddings");
    assert_eq!(request["keyOk"], true);
    assert_eq!(request["headers"]["authorization"], json!(format!("Bearer {key}")));
    for name in ["x-api-key", "cookie", "x-custom"] {
        assert_eq!(request["headers"].get(name), None, "{name}");
    }
    assert_eq!(js::parse(request["body"].as_str().unwrap()).unwrap()["input"], "x");
    // The one GET, with its query.
    let voices = send(port, "GET", "/v1/audio/voices?lang=fr", &[], b"").await.unwrap();
    assert_eq!(voices.status, 200);
    assert_eq!(s.requests()[1]["url"], "/v1/audio/voices?lang=fr");
    within("stop", s.local_ai.stop()).await;
}

fn message(body: &[u8]) -> (String, String) {
    let body = js::parse_bytes(body).unwrap();
    let text = |key: &str| body["error"][key].as_str().unwrap_or_default().to_string();
    (text("type"), text("message"))
}

#[tokio::test(flavor = "local")]
async fn the_passthrough_answers_what_it_does_not_forward() {
    let s = Setup::new().await;
    let (_server, port) = s.passthrough().await;
    let odd = post(port, "/v1/images/whatever", &[], &json!({})).await;
    assert_eq!(odd.status, 404);
    assert_eq!(message(&odd.body).1, "/v1/images/whatever is not a local AI endpoint");
    let get = send(port, "GET", "/v1/embeddings", &[], b"").await.unwrap();
    assert_eq!((get.status, message(&get.body).1), (405, "/v1/embeddings takes POST".into()));
    let big = send(port, "POST", "/v1/embeddings", &[("content-length", "67108865")], b"").await.unwrap();
    assert_eq!((big.status, message(&big.body).0), (413, "request_too_large".into()));
    assert!(!s.local_ai.has_process(), "nothing of this started the instance");

    s.local_ai.configure(&json!({"enabled": false}), true).await;
    let off = post(port, "/v1/images/generations", &[], &json!({"prompt": "a cat"})).await;
    assert_eq!(off.status, 503);
    assert!(message(&off.body).1.contains("not enabled"));

    let broken = Setup::with(json!({"binary": "/nonexistent/oxinfer"}), |_| {}).await;
    let (_server, port) = broken.passthrough().await;
    let down = post(port, "/v1/embeddings", &[], &json!({})).await;
    assert_eq!(down.status, 503);
    assert_eq!(message(&down.body).1, "local AI is not available: localAI.binary /nonexistent/oxinfer is not a file");
}

#[tokio::test(flavor = "local")]
async fn a_client_that_leaves_cuts_the_connection_to_the_instance() {
    let s = Setup::new().await;
    s.marker("hang", true);
    let (_server, port) = s.passthrough().await;
    let mut client = crate::support::RawClient::connect(port).await;
    client.request("POST", "/v1/embeddings", &[], b"{}").await;
    eventually("the request arrives", || !s.requests().is_empty()).await;
    drop(client);
    eventually("the connection is cut", || s.fake.join("cut").exists()).await;
    within("stop", s.local_ai.stop()).await;
}

#[tokio::test(flavor = "local")]
async fn an_instance_that_stopped_listening_is_a_502() {
    let s = Setup::new().await;
    s.running().await;
    let (_server, port) = s.passthrough().await;
    let dead = closed_port().await;
    if let Some(endpoint) = &mut s.local_ai.inner.borrow_mut().endpoint {
        endpoint.port = dead;
    }
    let answer = post(port, "/v1/embeddings", &[], &json!({})).await;
    assert_eq!(answer.status, 502);
    let said = message(&answer.body).1;
    assert!(said.starts_with("local AI did not answer: connect ECONNREFUSED"), "{said}");
    within("stop", s.local_ai.stop()).await;
}

#[tokio::test(flavor = "local")]
async fn generated_images_are_saved_for_the_owner_alone_and_handed_back() {
    let s = Setup::new().await;
    let args = json!({"prompt": "a red square", "size": "512x512", "n": 2, "seed": 7, "steps": 4});
    let generated = within("images", s.local_ai.generate_image(&args)).await.unwrap();
    assert_eq!(generated.model, "flux");
    assert_eq!(generated.images.len(), 2);
    for image in &generated.images {
        assert_eq!((image.mime_type, image.data.as_str()), ("image/png", PNG_1X1));
        assert!(image.path.starts_with(s.home.join("out")), "{}", image.path.display());
        assert_eq!(std::fs::read(&image.path).unwrap(), js::string::base64_decode_lenient(PNG_1X1));
        assert_eq!(std::fs::metadata(&image.path).unwrap().permissions().mode() & 0o077, 0);
    }
    let sent = s.requests().remove(0);
    assert_eq!(
        sent["body"],
        json!(js::stringify(&json!({"model": "flux", "prompt": "a red square", "response_format": "b64_json",
            "n": 2, "size": "512x512", "seed": 7, "steps": 4})))
    );
    s.marker("refuse-images", true);
    let refused = s.local_ai.generate_image(&json!({"prompt": "x"})).await.unwrap_err();
    assert_eq!(refused.message, "oxinfer refused the image request: no such size");
    within("stop", s.local_ai.stop()).await;
}

mod server;

#[test]
fn oxinfer_downloads_only_when_asked_and_finds_its_caches() {
    let models = json!({"qwen": "Qwen/Qwen3-0.6B"});
    let flagged = |download: Value| {
        let cfg = block(json!({"enabled": true, "models": models, "download": download}));
        build_oxinfer_args(&cfg).contains(&"--download".to_string())
    };
    assert_eq!((flagged(json!(true)), flagged(json!(false))), (true, false));
    refused_block(json!({"models": models, "download": "yes"}));

    let parent = |name: &str| Some(format!("/at/{name}"));
    let env = build_oxinfer_env(&block(json!({"enabled": true})), "key", &parent);
    for name in ["HF_HOME", "OXINFER_CACHE", "XDG_CACHE_HOME"] {
        assert_eq!(env.get(name), Some(&format!("/at/{name}")), "{name}");
    }
    assert!(!env.contains_key("HF_TOKEN"), "the shell's token is not passed on");
}
