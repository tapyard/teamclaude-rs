use std::cell::RefCell;
use std::rc::Rc;

use futures_util::FutureExt;
use serde_json::{Value, json};

use super::*;
use crate::console;
use crate::support::{get, send};
use crate::transport::Server;

const MODERN: &str = "2026-07-28";

fn server_info() -> Value {
    json!({"name": "teamclaude", "version": "0.0.0-test"})
}

/// One `echo` tool; `broken` makes every call fail with what is not the caller's business.
#[derive(Default)]
struct Tools {
    broken: bool,
    called: Rc<RefCell<Vec<String>>>,
}

impl ToolSet for Tools {
    fn list(&self) -> Value {
        json!([{"name": "echo", "description": "Echo the arguments", "inputSchema": {"type": "object"}}])
    }

    fn call<'a>(&'a self, name: &'a str, args: &'a Value) -> LocalBoxFuture<'a, Result<Value, ToolError>> {
        self.called.borrow_mut().push(name.to_string());
        let result = if self.broken {
            Err(Error::new("secret path /home/op/.config").into())
        } else if name != "echo" {
            Err(McpError::new(INVALID_PARAMS, format!("Unknown tool: {name}")).into())
        } else {
            Ok(json!({"content": [{"type": "text", "text": js::stringify(args)}]}))
        };
        std::future::ready(result).boxed_local()
    }
}

fn headers_of(pairs: &[(&str, &str)]) -> Headers {
    let mut headers = Headers::new();
    for (name, value) in pairs {
        headers.set(name, *value);
    }
    headers
}

async fn answer(body: &str, headers: &[(&str, &str)], tools: &Tools) -> McpReply {
    let info = server_info();
    let server = McpServer { tools, server_info: &info, instructions: Some("test server") };
    handle_mcp_message(body, &headers_of(headers), &server).await
}

async fn send_message(message: &Value, headers: &[(&str, &str)]) -> McpReply {
    answer(&js::stringify(message), headers, &Tools::default()).await
}

fn body(reply: &McpReply) -> &Value {
    reply.body.as_ref().expect("a body")
}

fn modern_meta(version: &str) -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": version,
        "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

/// A request as a client on the stateless revision sends it: metadata in the body, mirrored into the headers.
/// `overrides` replace a header, `None` leaving it out.
async fn modern(method: &str, mut params: Value, overrides: &[(&str, Option<&str>)]) -> McpReply {
    let name = params["name"].as_str().map(str::to_string);
    let mut headers = vec![("mcp-protocol-version", Some(MODERN)), ("mcp-method", Some(method))];
    if let Some(name) = &name {
        headers.push(("mcp-name", Some(name.as_str())));
    }
    for (name, value) in overrides {
        headers.retain(|(n, _)| n != name);
        headers.push((*name, *value));
    }
    let headers: Vec<(&str, &str)> = headers.into_iter().filter_map(|(n, v)| v.map(|v| (n, v))).collect();
    params["_meta"] = modern_meta(MODERN);
    send_message(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}), &headers).await
}

fn initialize(id: Value, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": params})
}

// js: mcp-protocol.test.js:43
#[tokio::test(flavor = "local")]
async fn initialize_answers_in_a_known_revision_the_client_asked_for() {
    let params =
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "c", "version": "1"}});
    let reply = send_message(&initialize(json!(1), params), &[]).await;
    assert_eq!(reply.status, 200);
    assert_eq!(body(&reply)["id"], 1);
    let result = &body(&reply)["result"];
    assert_eq!(result["protocolVersion"], "2025-06-18");
    assert_eq!(result["capabilities"], json!({"tools": {}}));
    assert_eq!(result["serverInfo"], server_info());
    assert_eq!(result["instructions"], "test server");
}

// js: mcp-protocol.test.js:53
#[tokio::test(flavor = "local")]
async fn initialize_falls_back_to_the_newest_handshake_revision() {
    for params in [json!({"protocolVersion": "1999-01-01"}), json!({"protocolVersion": MODERN}), json!({})] {
        let reply = send_message(&initialize(json!("a"), params.clone()), &[]).await;
        assert_eq!(body(&reply)["result"]["protocolVersion"], "2025-11-25", "asked for {params}");
    }
}

// js: mcp-protocol.test.js:60
#[tokio::test(flavor = "local")]
async fn a_notification_is_accepted_without_a_body() {
    let reply = send_message(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}), &[]).await;
    assert_eq!(reply, McpReply { status: 202, body: None });
}

// js: mcp-protocol.test.js:65
#[tokio::test(flavor = "local")]
async fn ping_is_answered() {
    let reply = send_message(&json!({"jsonrpc": "2.0", "id": 7, "method": "ping"}), &[]).await;
    assert_eq!((reply.status, js::stringify(body(&reply))), (200, r#"{"jsonrpc":"2.0","id":7,"result":{}}"#.into()));
}

// js: mcp-protocol.test.js:70
#[tokio::test(flavor = "local")]
async fn a_handshake_era_client_lists_and_calls_tools_without_metadata() {
    let message = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
    let list = send_message(&message, &[("mcp-protocol-version", "2025-06-18")]).await;
    assert_eq!(list.status, 200);
    assert_eq!(body(&list)["result"], json!({"tools": Tools::default().list()}));
    let message = json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {"name": "echo", "arguments": {"a": 1}}});
    let call = send_message(&message, &[]).await;
    assert_eq!(body(&call)["result"], json!({"content": [{"type": "text", "text": "{\"a\":1}"}]}));
}

// js: mcp-protocol.test.js:79
#[tokio::test(flavor = "local")]
async fn a_stateless_request_is_answered_with_a_complete_result() {
    let list = modern("tools/list", json!({}), &[]).await;
    assert_eq!(list.status, 200);
    let result = &body(&list)["result"];
    assert_eq!(result["resultType"], "complete");
    assert_eq!(result["tools"], Tools::default().list());
    assert!(result["ttlMs"].as_u64().is_some(), "ttlMs");
    assert_eq!(result["cacheScope"], "public");
    let call = modern("tools/call", json!({"name": "echo", "arguments": {"b": 2}}), &[]).await;
    assert_eq!(body(&call)["result"]["resultType"], "complete");
    assert_eq!(body(&call)["result"]["content"], json!([{"type": "text", "text": "{\"b\":2}"}]));
    assert_eq!(body(&call)["result"].get("ttlMs"), None, "a call result is not cacheable");
    // With no session to remember it from, every result says who answered.
    for reply in [&list, &call] {
        assert_eq!(body(reply)["result"]["_meta"], json!({"io.modelcontextprotocol/serverInfo": server_info()}));
    }
}

// js: mcp-protocol.test.js:99
#[tokio::test(flavor = "local")]
async fn a_stateless_request_without_client_capabilities_is_malformed() {
    let meta = json!({"io.modelcontextprotocol/protocolVersion": MODERN});
    let message = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {"_meta": meta}});
    let reply = send_message(&message, &[("mcp-protocol-version", MODERN), ("mcp-method", "tools/list")]).await;
    assert_eq!(reply.status, 400);
    assert_eq!(body(&reply)["error"]["code"], -32602);
    assert!(body(&reply)["error"]["message"].as_str().unwrap().contains("clientCapabilities"));
}

// js: mcp-protocol.test.js:111
#[tokio::test(flavor = "local")]
async fn server_discover_names_the_revisions_capabilities_and_server() {
    let reply = modern("server/discover", json!({}), &[]).await;
    assert_eq!(reply.status, 200);
    let result = &body(&reply)["result"];
    assert_eq!(result["resultType"], "complete");
    assert_eq!(result["supportedVersions"], json!([MODERN, "2025-11-25", "2025-06-18", "2025-03-26"]));
    assert_eq!(result["capabilities"], json!({"tools": {}}));
    assert_eq!(result["_meta"], json!({"io.modelcontextprotocol/serverInfo": server_info()}));
    assert_eq!(result["instructions"], "test server");
    assert!(result["ttlMs"].as_u64().is_some(), "ttlMs");
    assert_eq!(result["cacheScope"], "public");
}

// js: mcp-protocol.test.js:124
#[tokio::test(flavor = "local")]
async fn a_tool_name_that_cannot_travel_as_a_header_arrives_base64_wrapped() {
    let encoded = format!("=?base64?{}?=", crate::crypto::base64("echo"));
    let params = json!({"name": "echo", "arguments": {}});
    let reply = modern("tools/call", params, &[("mcp-name", Some(&encoded))]).await;
    assert_eq!(reply.status, 200);
    assert_eq!(body(&reply)["result"]["resultType"], "complete");
}

/// The header a case replaces, `None` leaving it out.
type Override = (&'static str, Option<&'static str>);

// js: mcp-protocol.test.js:131
#[tokio::test(flavor = "local")]
async fn headers_that_disagree_with_the_body_are_a_header_mismatch() {
    let call = json!({"name": "echo"});
    let cases: [(&str, &str, Value, Override); 6] = [
        ("a different method", "tools/list", json!({}), ("mcp-method", Some("tools/call"))),
        ("a different tool", "tools/call", call.clone(), ("mcp-name", Some("other"))),
        ("no tool header", "tools/call", call, ("mcp-name", None)),
        ("no method header", "tools/list", json!({}), ("mcp-method", None)),
        ("no version header", "tools/list", json!({}), ("mcp-protocol-version", None)),
        ("a different version", "tools/list", json!({}), ("mcp-protocol-version", Some("2025-06-18"))),
    ];
    for (what, method, params, header) in cases {
        let reply = modern(method, params, &[header]).await;
        assert_eq!(reply.status, 400, "{what}");
        assert_eq!(body(&reply)["error"]["code"], -32020, "{what}");
        assert_eq!(body(&reply)["id"], 1, "{what}");
    }
}

// js: mcp-protocol.test.js:148
#[tokio::test(flavor = "local")]
async fn a_stateless_version_header_without_body_metadata_is_a_mismatch() {
    let message = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let reply = send_message(&message, &[("mcp-protocol-version", MODERN), ("mcp-method", "tools/list")]).await;
    assert_eq!(reply.status, 400);
    assert_eq!(body(&reply)["error"]["code"], -32020);
}

// js: mcp-protocol.test.js:154
#[tokio::test(flavor = "local")]
async fn an_unsupported_revision_is_refused_with_the_supported_ones() {
    let message = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list",
        "params": {"_meta": modern_meta("2031-01-01")}});
    let reply = send_message(&message, &[("mcp-protocol-version", "2031-01-01"), ("mcp-method", "tools/list")]).await;
    assert_eq!(reply.status, 400);
    assert_eq!(body(&reply)["error"]["code"], -32022);
    assert_eq!(
        body(&reply)["error"]["data"],
        json!({"supported": [MODERN, "2025-11-25", "2025-06-18", "2025-03-26"], "requested": "2031-01-01"})
    );
}

// js: mcp-protocol.test.js:167
#[tokio::test(flavor = "local")]
async fn an_unknown_method_is_a_404_on_the_stateless_revision_and_a_plain_error_before() {
    let stateless = modern("resources/list", json!({}), &[]).await;
    assert_eq!(stateless.status, 404);
    assert_eq!(body(&stateless)["error"]["code"], -32601);
    let handshake = send_message(&json!({"jsonrpc": "2.0", "id": 9, "method": "resources/list"}), &[]).await;
    assert_eq!(handshake.status, 200);
    assert_eq!(body(&handshake)["error"]["code"], -32601);
    assert_eq!(body(&handshake)["id"], 9);
}

// js: mcp-protocol.test.js:178
#[tokio::test(flavor = "local")]
async fn the_handshake_does_not_exist_on_the_stateless_revision() {
    let reply = modern("initialize", json!({}), &[]).await;
    assert_eq!(reply.status, 404);
    assert_eq!(body(&reply)["error"]["code"], -32601);
}

// js: mcp-protocol.test.js:184
#[tokio::test(flavor = "local")]
async fn an_unknown_tool_and_malformed_parameters_are_protocol_errors() {
    let message = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "nope"}});
    let unknown = send_message(&message, &[]).await;
    assert_eq!(unknown.status, 200);
    assert_eq!(body(&unknown)["error"]["code"], -32602);
    assert!(body(&unknown)["error"]["message"].as_str().unwrap().contains("Unknown tool: nope"));
    let params = [
        None,
        Some(json!({})),
        Some(json!({"name": 5})),
        Some(json!({"name": "echo", "arguments": []})),
        Some(json!({"name": "echo", "arguments": "x"})),
    ];
    for params in params {
        let mut message = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call"});
        if let Some(params) = &params {
            message["params"] = params.clone();
        }
        let reply = send_message(&message, &[]).await;
        assert_eq!(body(&reply)["error"]["code"], -32602, "{params:?}");
    }
}

// js: mcp-protocol.test.js:196
#[tokio::test(flavor = "local")]
async fn a_tool_that_fails_unexpectedly_is_an_internal_error_with_no_detail() {
    let log = console::capture();
    let broken = Tools { broken: true, ..Tools::default() };
    let message = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "echo"}});
    let reply = answer(&js::stringify(&message), &[], &broken).await;
    assert_eq!(body(&reply)["error"]["code"], -32603);
    assert!(!js::stringify(body(&reply)).contains("secret path"));
    assert!(log.lines().iter().any(|l| l.contains("MCP request failed: secret path")), "the reason is logged");
}

// js: mcp-protocol.test.js:208
#[tokio::test(flavor = "local")]
async fn text_that_is_not_json_is_a_parse_error() {
    let reply = answer("{not json", &[], &Tools::default()).await;
    assert_eq!(reply.status, 400);
    assert_eq!(
        body(&reply),
        &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}})
    );
}

// js: mcp-protocol.test.js:214
#[tokio::test(flavor = "local")]
async fn a_batch_a_non_object_and_a_message_without_a_method_are_invalid_requests() {
    let messages = [
        r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#,
        "null",
        "5",
        r#"{"jsonrpc":"2.0","id":1}"#,
        r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":5}"#,
    ];
    for message in messages {
        let reply = answer(message, &[], &Tools::default()).await;
        assert_eq!(reply.status, 400, "{message}");
        assert_eq!(body(&reply)["error"]["code"], -32600, "{message}");
    }
}

// ── Over HTTP ────────────────────────────────────────────────

/// A body reader with a cap of 1024 bytes.
async fn read_capped(req: &mut Request) -> Result<String> {
    let bytes = req.read_body().await?;
    if bytes.len() > 1024 {
        return Err(Error::new("body too large"));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

async fn mcp_server() -> (Server, u16) {
    let server = Server::from_fn(|req, res| async {
        let (tools, info) = (Tools::default(), server_info());
        let mcp = McpServer { tools: &tools, server_info: &info, instructions: None };
        serve_mcp(req, res, read_capped, mcp).await;
    });
    let port = server.listen(0, "127.0.0.1").await.unwrap().port();
    (server, port)
}

// js: mcp-protocol.test.js:248
#[tokio::test(flavor = "local")]
async fn only_post_is_served() {
    let (_server, port) = mcp_server().await;
    let answers = [get(port, "/", &[]).await, send(port, "DELETE", "/", &[], b"").await.unwrap()];
    for answer in answers {
        assert_eq!(answer.status, 405);
        assert_eq!(answer.header("allow").as_deref(), Some("POST"));
    }
}

// js: mcp-protocol.test.js:259
#[tokio::test(flavor = "local")]
async fn a_request_is_answered_as_json_and_a_notification_with_an_empty_202() {
    let (_server, port) = mcp_server().await;
    let ping = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    let answer = send(port, "POST", "/", &[], ping).await.unwrap();
    assert_eq!(answer.status, 200);
    assert!(answer.header("content-type").unwrap().starts_with("application/json"));
    assert_eq!(js::parse_bytes(&answer.body).unwrap(), json!({"jsonrpc": "2.0", "id": 1, "result": {}}));
    let note = br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
    let note = send(port, "POST", "/", &[], note).await.unwrap();
    assert_eq!((note.status, note.body.len()), (202, 0));
}

// js: mcp-protocol.test.js:272
#[tokio::test(flavor = "local")]
async fn a_body_past_the_cap_is_refused_before_it_is_parsed() {
    let (_server, port) = mcp_server().await;
    let message = json!({"jsonrpc": "2.0", "id": 1, "method": "ping", "params": {"pad": "x".repeat(4096)}});
    let answer = send(port, "POST", "/", &[], js::stringify(&message).as_bytes()).await.unwrap();
    assert_eq!(answer.status, 413);
    assert_eq!(js::parse_bytes(&answer.body).unwrap()["error"]["code"], -32600);
}
