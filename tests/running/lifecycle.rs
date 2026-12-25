//! Starting and stopping: the port, the ids, the signals and the drain, the certificate chain, the crash log.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::support::spawn::{self, SpawnOptions};
use super::support::{FakeUpstream, Gate, RawClient, Reply, ServerProcess, TempDir, closed_port, get, post, within};
use super::{api_key, on_disk, said, serve, serve_in, status};

// js: server-listen-error.test.js:57
#[tokio::test(flavor = "local")]
async fn a_port_in_use_is_said_and_ends_the_program() {
    let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = occupied.local_addr().unwrap().port();
    let dir = TempDir::new();
    let config = json!({"proxy": {"port": port, "apiKey": "tc-test"}, "upstream": "https://api.anthropic.com",
        "switchThreshold": 0.98, "accounts": [api_key("api-test", "sk-ant-test")]});
    dir.write("config.json", config.to_string());
    let ended = spawn::run(&dir, &["server"]).await;
    assert_eq!(ended.status.code(), Some(1));
    assert!(ended.stderr.contains(&format!("Port {port} is already in use")), "{}", ended.stderr);
    assert!(ended.stderr.contains("teamrouter status"));
    assert!(!dir.join("config-crash.log").exists(), "it is no crash");
}

/// Node takes a random port for `proxy: {}`, which no client finds.
#[tokio::test(flavor = "local")]
async fn a_config_without_a_port_is_refused() {
    for proxy in [Value::Null, json!({}), json!({"port": null})] {
        let dir = TempDir::new();
        let config = json!({"proxy": proxy, "accounts": [api_key("api-test", "sk-ant-test")]});
        dir.write("config.json", config.to_string());
        let ended = spawn::run(&dir, &["server", "--headless"]).await;
        assert_eq!(ended.status.code(), Some(1), "{proxy}");
        assert!(ended.stderr.contains("Received null (proxy.port in "), "{proxy}: {}", ended.stderr);
    }
}

#[tokio::test(flavor = "local")]
async fn an_error_nobody_expects_is_left_in_the_crash_log() {
    let dir = TempDir::new();
    dir.write("config.json", "{ broken");
    let ended = spawn::run(&dir, &["server", "--headless"]).await;
    assert_eq!(ended.status.code(), Some(1));
    let log = dir.read("config-crash.log");
    assert_eq!(ended.stderr, log);
    let message = "SyntaxError: Expected property name or '}' in JSON at position 2 (line 1 column 3)";
    assert!(log.contains(" uncaughtException ===\n") && log.contains(message), "{log}");
}

fn ids(config: &Value) -> Vec<String> {
    let rows = config["accounts"].as_array().unwrap();
    rows.iter().map(|a| a["id"].as_str().unwrap_or_default().to_string()).collect()
}

/// Start a server and stop it again: its directory, the config file while it ran, and what it printed.
async fn started_once(dir: TempDir, config: Value) -> (TempDir, String, String) {
    let mut server = serve_in(dir, config, SpawnOptions::default()).await;
    let written = std::fs::read_to_string(&server.config_path).unwrap();
    server.stop().await;
    let dir = std::mem::take(&mut server.dir);
    (dir, written, server.output())
}

// js: server-persists-account-ids.test.js:28
// js: server-persists-account-ids.test.js:94
#[tokio::test(flavor = "local")]
async fn missing_ids_are_written_at_the_start_and_only_then() {
    let mut accounts = json!([api_key("a", "k1"), api_key("b", "k2"), api_key("c", "k3")]);
    accounts[1]["id"] = json!("dup");
    accounts[2]["id"] = json!("dup");
    let config = json!({"proxy": {"apiKey": "tc-test"}, "upstream": "https://api.anthropic.com", "accounts": accounts});
    let (dir, first, _) = started_once(TempDir::new(), config).await;
    let saved = teamrouter::js::parse(&first).unwrap();
    let minted = ids(&saved);
    assert!(minted.iter().all(|id| !id.is_empty()), "{minted:?}");
    assert!(minted[1] == "dup" && minted[0] != "dup" && minted[2] != "dup" && minted[0] != minted[2], "{minted:?}");
    let names: Vec<&Value> = saved["accounts"].as_array().unwrap().iter().map(|a| &a["name"]).collect();
    assert_eq!(names, ["a", "b", "c"]);

    // The file goes out compact and a save would indent it, so the same bytes mean that nothing was written. A lock
    // held by a live process, this one, would hold up a start that took it.
    let holder = json!({"pid": std::process::id(), "at": teamrouter::clock::now_ms(), "token": "held"}).to_string();
    dir.write("config.json.lock", &holder);
    let (dir, second, printed) = started_once(dir, saved.clone()).await;
    let mut written = saved;
    // The one field the harness changes between the two starts.
    written["proxy"]["port"] = teamrouter::js::parse(&second).unwrap()["proxy"]["port"].clone();
    assert_eq!(second, teamrouter::js::stringify(&written));
    assert_eq!(dir.read("config.json.lock"), holder);
    assert!(!printed.contains("still held"), "{printed}");
}

// js: server-persists-account-ids.test.js:60
#[tokio::test(flavor = "local")]
async fn a_save_that_lands_between_the_read_and_the_lock_is_kept() {
    let dir = TempDir::new();
    let rows = [("a", "k1"), ("b", "k2")];
    let without: Value = rows.iter().map(|(name, key)| api_key(name, key)).collect();
    let port = closed_port().await;
    let base = json!({"proxy": {"apiKey": "tc-test", "port": port}, "upstream": "https://api.anthropic.com", "upstreamProxy": false});
    let with = |accounts: Value| {
        let mut config = base.clone();
        config["accounts"] = accounts;
        config.to_string()
    };
    let path = dir.write("config.json", with(without));
    // The start finds the lock held, after a first read that saw no ids; what the holder saves meanwhile is what it
    // must read under the lock.
    let holder = json!({"pid": std::process::id(), "at": teamrouter::clock::now_ms(), "token": "held"}).to_string();
    let lock = dir.write("config.json.lock", &holder);
    let mut child = spawn::command(&dir).args(["server", "--headless"]).spawn().unwrap();
    // It polls the lock with files of its own beside it: the first one shows that it waits.
    let waits = || {
        std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .any(|f| f.file_name().to_string_lossy().starts_with("config.json.lock."))
    };
    super::eventually("the server waits for the lock", waits).await;
    let mut login: Vec<Value> = rows.iter().map(|(name, key)| api_key(name, key)).collect();
    login.push(api_key("c", "k3"));
    for row in &mut login {
        row["id"] = json!(format!("{}-id", row["name"].as_str().unwrap()));
    }
    std::fs::write(&path, with(login.into())).unwrap();
    std::fs::remove_file(lock).unwrap();
    let up = async {
        while tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            assert_eq!(child.try_wait().unwrap(), None, "the server is gone");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    within("the port opens", up).await;
    let answer = get(port, "/teamrouter/status", &[("x-api-key", "tc-test")]).await.json();
    let names: Vec<&Value> = answer["accounts"].as_array().unwrap().iter().map(|a| &a["name"]).collect();
    assert_eq!(names, ["a", "b", "c"]);
    assert_eq!(ids(&teamrouter::js::parse(&dir.read("config.json")).unwrap()), ["a-id", "b-id", "c-id"]);
    child.kill().await.unwrap();
}

/// A stream the upstream holds open until the gate opens; the server, and the client that has read its first event.
async fn streaming(proxy: Value) -> (FakeUpstream, Gate, ServerProcess, RawClient) {
    let gate = Gate::new();
    let rest = gate.clone();
    let upstream = FakeUpstream::start(move |_| {
        Reply::sse().event(&json!({"type": "message_start"})).wait(&rest).event(&json!({"type": "message_stop"})).end()
    })
    .await;
    let mut config = json!({"proxy": {"apiKey": "tc-test"}, "upstream": upstream.url(), "autoUpdate": false,
        "switchThreshold": 0.98, "accounts": [api_key("test", "sk-test")]});
    config["proxy"].as_object_mut().unwrap().extend(proxy.as_object().unwrap().clone());
    let server = serve(config).await;
    let mut client = RawClient::connect(server.port).await;
    let body = br#"{"model":"claude-test","stream":true,"messages":[]}"#;
    client.request("POST", "/v1/messages", &[("content-type", "application/json")], body).await;
    assert!(client.read_until("message_start").await.starts_with("HTTP/1.1 200 "));
    (upstream, gate, server, client)
}

const DRAINING: &str = "[TeamRouter] Draining";

async fn exit_code(server: &mut ServerProcess) -> Option<i32> {
    within("the server ends", server.exited()).await.code()
}

// js: server-drain-shutdown.test.js:86
#[tokio::test(flavor = "local")]
async fn a_drain_lets_a_stream_finish_before_the_end() {
    let (_upstream, gate, mut server, mut client) = streaming(json!({"drainTimeoutSeconds": 30})).await;
    server.signal("TERM");
    said(&server, DRAINING).await;
    gate.open();
    assert!(client.read_until("0\r\n\r\n").await.contains("message_stop"));
    assert_eq!(exit_code(&mut server).await, Some(0));
}

// js: server-drain-shutdown.test.js:118
#[tokio::test(flavor = "local")]
async fn without_a_drain_a_stream_is_cut() {
    let (_upstream, _gate, mut server, mut client) = streaming(json!({})).await;
    server.signal("TERM");
    let rest = String::from_utf8(client.read_to_end().await).unwrap();
    assert!(!rest.contains("message_stop") && !rest.contains("0\r\n\r\n"), "{rest}");
    assert_eq!(exit_code(&mut server).await, Some(0));
    assert!(!server.output().contains(DRAINING));
}

// js: server-drain-shutdown.test.js:147
#[tokio::test(flavor = "local")]
async fn a_second_signal_ends_a_drain() {
    let (_upstream, _gate, mut server, mut client) = streaming(json!({"drainTimeoutSeconds": 600})).await;
    server.signal("TERM");
    said(&server, DRAINING).await;
    server.signal("TERM");
    assert_eq!(exit_code(&mut server).await, Some(0));
    assert!(!String::from_utf8(client.read_to_end().await).unwrap().contains("message_stop"));
}

// js: status-server-version.test.js:17
#[tokio::test(flavor = "local")]
async fn status_says_which_program_answers() {
    let config =
        json!({"proxy": {"apiKey": "tc-test"}, "upstream": "http://127.0.0.1:9", "accounts": [api_key("a", "k1")]});
    let server = serve(config).await;
    let shown = status(&server).await["server"].clone();
    // Clients decide by it what a server can do, so it is the version of the original.
    assert_eq!(shown["version"], "1.1.34");
    assert_eq!(shown["implementation"], json!({"name": "teamrouter-rs", "version": env!("CARGO_PKG_VERSION")}));
    assert_eq!(shown["pid"], server.pid);
    assert!(shown["startedAt"].is_string() && shown["updateAvailable"].is_boolean(), "{shown}");
    assert!(shown["versionLabel"].as_str().is_some_and(|label| !label.trim().is_empty()), "{shown}");
}

// js: mitm-served-ca.test.js:109
#[tokio::test(flavor = "local")]
async fn a_chain_that_ends_soon_is_renewed_before_the_port_opens() {
    let hosts: Vec<String> = ["127.0.0.1", "api.anthropic.com", "www.example.org"].map(String::from).into();
    let stale = teamrouter::x509::generate_cert_chain_for(&hosts, 3650.0, 10.0).unwrap();
    let dir = TempDir::new();
    dir.write("teamclaude-ca.pem", &stale.ca_cert_pem);
    dir.write("teamclaude-leaf.pem", &stale.leaf_cert_pem);
    dir.write("teamclaude-leaf.key", &stale.leaf_key_pem);
    let config = json!({"upstream": "http://127.0.0.1:9", "accounts": [api_key("claude-a", "k1")]});
    let server = serve_in(dir, config, SpawnOptions::default()).await;
    let ca = server.dir.read("teamclaude-ca.pem");
    assert_ne!(ca, stale.ca_cert_pem);

    // What a client is given now is what the proxy presents.
    let env = within("env", spawn::run(&server.dir, &["env", "--mitm"])).await;
    assert_eq!(env.status.code(), Some(0), "{}", env.stderr);
    assert!(!env.stderr.contains("MITM certificate"), "{}", env.stderr);
    let exported = env.stdout.lines().find_map(|l| l.strip_prefix("export NODE_EXTRA_CA_CERTS='")?.strip_suffix('\''));
    let handed =
        std::fs::read_to_string(exported.unwrap_or_else(|| panic!("no CA exported:\n{}", env.stdout))).unwrap();
    assert_eq!(handed, ca);
    assert!(through_the_test_host(server.port, &handed).await.contains("mitm-proxy-ok"));
}

/// The program started with a soft limit of 512 open files, below what the test's own process may open.
fn frugal(dir: &TempDir, args: &[&str]) -> tokio::process::Command {
    let program = spawn::command(dir);
    let mut shell = tokio::process::Command::new("/bin/sh");
    shell.args(["-c", "ulimit -Sn 512; exec \"$0\" \"$@\""]).arg(spawn::program()).args(args).env_clear();
    shell.envs(program.as_std().get_envs().filter_map(|(name, value)| Some((name, value?))));
    shell.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    shell.kill_on_drop(true);
    shell
}

/// Node raises its soft limit when it starts, and what it starts inherits that.
#[tokio::test(flavor = "local")]
async fn the_server_and_what_is_started_may_open_as_many_files_as_the_hard_limit_says() {
    use std::os::unix::fs::PermissionsExt;
    let hard = rustix::process::getrlimit(rustix::process::Resource::Nofile).maximum.expect("a hard limit");
    assert!(hard > 512, "this test needs room above 512 open files");
    let dir = TempDir::new();
    let port = closed_port().await;
    let config =
        json!({"proxy": {"port": port, "apiKey": "tc-test"}, "upstreamProxy": false, "accounts": [api_key("a", "k1")]});
    dir.write("config.json", config.to_string());

    let mut server = frugal(&dir, &["server", "--headless"]).spawn().unwrap();
    let up = async {
        while tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            assert_eq!(server.try_wait().unwrap(), None, "the server is gone");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    within("the port opens", up).await;
    let limits = std::fs::read_to_string(format!("/proc/{}/limits", server.id().unwrap())).unwrap();
    let files = limits.lines().find_map(|l| l.strip_prefix("Max open files")).unwrap();
    assert_eq!(files.split_whitespace().next(), Some(hard.to_string().as_str()));

    let claude = dir.write("bin/claude", "#!/bin/sh\nulimit -Sn\n");
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    super::support::runnable(&claude);
    let path = format!("{}:{}", claude.parent().unwrap().display(), std::env::var("PATH").unwrap());
    let ran = within("run", frugal(&dir, &["run", "--no-mitm"]).env("PATH", path).output()).await.unwrap();
    let said = String::from_utf8_lossy(&ran.stdout);
    assert!(said.lines().any(|l| l == hard.to_string()), "{said}{}", String::from_utf8_lossy(&ran.stderr));
}

/// The sample ends in the middle of its work here.
#[tokio::test(flavor = "local")]
async fn a_bad_proxy_in_the_file_neither_ends_the_server_nor_keeps_it_from_saving() {
    let config = json!({"upstream": "http://127.0.0.1:9", "accounts": [{"name": "a", "type": "apikey", "apiKey": "k1", "priority": 1}]});
    let server = serve(config).await;
    super::edit(&server, |config| config["upstreamProxy"] = json!("socks5://user:secret@x:1"));
    let changed = post(server.port, "/teamrouter/priority", &[], &json!({"account": "a", "priority": 3})).await;
    assert_eq!(changed.status, 200, "{}", changed.text());
    assert_eq!(on_disk(&server)["accounts"][0]["priority"], 3);
    super::reload(&server).await;
    let why = "keeping the current one: unsupported proxy protocol \"socks5\" (only http): socks5://user:***@x:1";
    said(&server, why).await;
    assert!(!server.output().contains("secret"));
}

/// What the proxy's own test host answers inside a tunnel to a client that trusts only `ca`.
async fn through_the_test_host(port: u16, ca: &str) -> String {
    use teamrouter::transport::tls::{TlsOptions, connect};
    let mut client = RawClient::connect(port).await;
    client.send("CONNECT www.example.org:443 HTTP/1.1\r\nHost: www.example.org:443\r\n\r\n").await;
    assert!(client.read_head().await.unwrap().starts_with("HTTP/1.1 200 "));
    let options = TlsOptions { ca: Some(ca.into()) };
    let mut inside = RawClient::over(connect(Box::new(client.stream), "www.example.org", &options).await.unwrap());
    inside.request("GET", "/", &[("connection", "close")], b"").await;
    inside.read_response().await.unwrap().text()
}
