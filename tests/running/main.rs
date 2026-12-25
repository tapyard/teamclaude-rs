//! `teamclaude server` as a process: what a reload changes, what is kept over a restart, how it starts and stops, and
//! the services behind it. One program, so that the library is linked once.
#![allow(clippy::expect_used, clippy::unwrap_used, reason = "a failure here is a failed test")]

#[path = "../support/mod.rs"]
mod support;

mod lifecycle;
mod screen;
mod services;
mod settings;
mod state;

use serde_json::{Value, json};
use support::{RawResponse, ServerProcess, SpawnOptions, TempDir, eventually, get, post, spawn_server};
use teamclaude::js;

/// A server with this config; `upstreamProxy` is off, so that nothing of the machine's is used.
async fn serve(config: Value) -> ServerProcess {
    serve_with(config, SpawnOptions::default()).await
}

fn grounded(mut config: Value) -> Value {
    config["upstreamProxy"] = json!(false);
    config
}

async fn serve_with(config: Value, options: SpawnOptions) -> ServerProcess {
    let config = grounded(config);
    spawn_server(move |_| config.clone(), options).await
}

/// The same in a given directory.
async fn serve_in(dir: TempDir, config: Value, options: SpawnOptions) -> ServerProcess {
    let config = grounded(config);
    support::spawn::spawn_server_in(dir, move |_| config.clone(), options).await
}

fn api_key(name: &str, key: &str) -> Value {
    json!({"name": name, "type": "apikey", "apiKey": key})
}

/// A Claude login that is not due for renewal; its token is `t-<name>`.
fn oauth(name: &str) -> Value {
    json!({"name": name, "type": "oauth", "accessToken": format!("t-{name}"), "refreshToken": "r",
        "expiresAt": teamclaude::clock::now_ms() + 3_600_000.0})
}

/// The config file as it is now.
fn on_disk(server: &ServerProcess) -> Value {
    js::parse(&std::fs::read_to_string(&server.config_path).unwrap()).unwrap()
}

/// Change the file the way another writer does.
fn edit(server: &ServerProcess, change: impl FnOnce(&mut Value)) {
    let mut config = on_disk(server);
    change(&mut config);
    std::fs::write(&server.config_path, js::stringify(&config)).unwrap();
}

async fn reload(server: &ServerProcess) -> Value {
    let answer = post(server.port, "/teamclaude/reload", &[], &json!({})).await;
    assert_eq!(answer.status, 200, "{}", answer.text());
    answer.json()
}

async fn edit_and_reload(server: &ServerProcess, change: impl FnOnce(&mut Value)) {
    edit(server, change);
    reload(server).await;
}

async fn status(server: &ServerProcess) -> Value {
    let answer = get(server.port, "/teamclaude/status", &[]).await;
    assert_eq!(answer.status, 200);
    answer.json()
}

/// A completion for `model`.
async fn ask(server: &ServerProcess, model: &str) -> RawResponse {
    post(server.port, "/v1/messages", &[], &json!({"model": model, "max_tokens": 1, "messages": []})).await
}

/// Wait until the server has printed `text`.
async fn said(server: &ServerProcess, text: &str) {
    eventually(&format!("the server says {text:?}"), || server.output().contains(text)).await;
}

fn remove(config: &mut Value, key: &str) {
    config.as_object_mut().unwrap().shift_remove(key);
}
