//! The MITM chain `teamrouter env` hands a client is the one the running proxy presents.

#![allow(clippy::expect_used, clippy::unwrap_used, reason = "a failure here is a failed test")]

mod support;

use serde_json::{Value, json};
use support::spawn::{Finished, command};
use support::{SpawnOptions, TempDir, closed_port, send, spawn_server, within};
use teamrouter::transport::tls::{TlsOptions, connect};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

async fn run_env(dir: &TempDir) -> (Finished, String) {
    let mut command = command(dir);
    command.args(["env", "--mitm"]);
    let output = within("env to exit", command.output()).await.expect("run the program");
    let run = Finished {
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    };
    let ca = run
        .stdout
        .lines()
        .find_map(|l| l.strip_prefix("export NODE_EXTRA_CA_CERTS='")?.strip_suffix('\''))
        .unwrap_or_else(|| panic!("no CA exported:\n{}", run.stdout))
        .to_string();
    (run, ca)
}

/// GET the proxy's test host through a CONNECT tunnel, trusting only `ca`.
async fn fetch_test_host(port: u16, ca: &str) -> String {
    let mut socket = TcpStream::connect(("127.0.0.1", port)).await.expect("reach the proxy");
    socket
        .write_all(b"CONNECT www.example.org:443 HTTP/1.1\r\nHost: www.example.org:443\r\n\r\n")
        .await
        .expect("send CONNECT");
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(within("the CONNECT answer", socket.read_u8()).await.expect("read the CONNECT answer"));
    }
    let options = TlsOptions { ca: Some(ca.to_string()) };
    let mut tunnel = within("the handshake", connect(Box::new(socket), "www.example.org", &options))
        .await
        .expect("a certificate the CA signed");
    tunnel
        .write_all(b"GET / HTTP/1.1\r\nHost: www.example.org\r\nConnection: close\r\n\r\n")
        .await
        .expect("send the request");
    let mut body = Vec::new();
    // The server may close without a TLS goodbye.
    let _ = within("the response", tunnel.read_to_end(&mut body)).await;
    String::from_utf8_lossy(&body).into_owned()
}

// js: mitm-served-ca.test.js:77
#[tokio::test(flavor = "local")]
async fn env_keeps_the_ca_the_running_proxy_presents_when_the_host_list_grows() {
    let dead = closed_port().await;
    let claude = json!({"name": "claude-a", "type": "apikey", "apiKey": "k1"});
    let codex = json!({"name": "codex-c", "type": "apikey", "apiKey": "k2", "provider": "codex"});
    let first_config = {
        let claude = claude.clone();
        move |_| json!({"upstream": format!("http://127.0.0.1:{dead}"), "upstreamProxy": false, "accounts": [claude]})
    };
    let mut server = spawn_server(first_config, SpawnOptions::default()).await;

    let (first, ca_path) = run_env(&server.dir).await;
    assert_eq!(first.status.code(), Some(0), "{}", first.stderr);
    let ca = std::fs::read_to_string(&ca_path).expect("read the CA");
    // The proxy reads the chain here and presents it from now on.
    let answer = fetch_test_host(server.port, &ca).await;
    assert!(answer.contains("mitm-proxy-ok"), "{answer}");

    // `teamrouter login --codex` writes the account and reloads the server.
    let mut config: Value = teamrouter::js::parse(&server.dir.read("config.json")).expect("the config");
    config["accounts"] = json!([config["accounts"][0].clone(), codex]);
    server.dir.write("config.json", teamrouter::js::stringify(&config));
    let reload = send(server.port, "POST", "/teamrouter/reload", &[], b"").await.expect("an answer");
    assert_eq!(reload.status, 200, "{}", reload.text());

    let (second, ca_path) = run_env(&server.dir).await;
    assert_eq!(second.status.code(), Some(0), "{}", second.stderr);
    let handed = std::fs::read_to_string(&ca_path).expect("read the CA");
    assert_eq!(handed, ca, "env replaced the CA that the running proxy's leaf is signed by");
    let warned = second
        .stderr
        .lines()
        .any(|line| line.contains("MITM certificate does not name chatgpt.com") && line.contains("restart the proxy"));
    assert!(warned, "{}", second.stderr);
    let answer = fetch_test_host(server.port, &handed).await;
    assert!(answer.contains("mitm-proxy-ok"), "{answer}");
    server.stop().await;
}
