//! A Model Context Protocol server over Streamable HTTP, tools only, answering every request with a single JSON
//! object (`src/mcp.js`).
//!
//! It speaks two eras of the protocol on one endpoint: the stateless revision, where each request carries its version
//! and client identity in `params._meta`, mirrored into headers the server checks against the body; and the handshake
//! revisions before it, which open with `initialize`. A request that carries the body metadata (or the stateless
//! version header) is held to the stateless rules. No session id is issued in either.

use futures_util::future::LocalBoxFuture;
use serde_json::{Map, Value, json};

use crate::console_error;
use crate::error::{Error, Result};
use crate::js;
use crate::transport::{Headers, Request, Response};

const STATELESS_VERSION: &str = "2026-07-28";
const HANDSHAKE_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];
const SUPPORTED_VERSIONS: [&str; 4] = [STATELESS_VERSION, "2025-11-25", "2025-06-18", "2025-03-26"];

const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
pub const HEADER_MISMATCH: i64 = -32020;
pub const UNSUPPORTED_VERSION: i64 = -32022;

/// A JSON-RPC error to send back as is. The message reaches the client.
#[derive(Clone, Debug, PartialEq)]
pub struct McpError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
    /// The HTTP status, where the protocol names one that the code alone does not imply.
    pub status: Option<u16>,
}

impl McpError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), data: None, status: None }
    }
}

/// Why a tool call gave no result.
#[derive(Debug)]
pub enum ToolError {
    /// A refusal of the protocol: unknown tool, arguments that do not fit the schema. A tool that ran and failed
    /// returns a result with `isError: true` instead.
    Protocol(McpError),
    /// Ours, not the caller's: the reason goes to the log.
    Failed(Error),
}

impl From<McpError> for ToolError {
    fn from(err: McpError) -> Self {
        Self::Protocol(err)
    }
}

impl From<Error> for ToolError {
    fn from(err: Error) -> Self {
        Self::Failed(err)
    }
}

/// The tools of the server.
pub trait ToolSet {
    /// An array of tool descriptions.
    fn list(&self) -> Value;

    fn call<'a>(&'a self, name: &'a str, args: &'a Value) -> LocalBoxFuture<'a, Result<Value, ToolError>>;
}

/// What a server is.
pub struct McpServer<'a> {
    pub tools: &'a dyn ToolSet,
    /// `{ name, version }`.
    pub server_info: &'a Value,
    pub instructions: Option<&'a str>,
}

#[derive(Debug, PartialEq)]
pub struct McpReply {
    pub status: u16,
    /// `None` for a notification.
    pub body: Option<Value>,
}

/// A mirrored header value, with the base64 wrapping a client uses for a value that is not plain ASCII undone.
fn mirrored(value: &str) -> String {
    match value.strip_prefix("=?base64?").and_then(|rest| rest.strip_suffix("?=")) {
        Some(wrapped) if !wrapped.contains(['\n', '\r']) => {
            String::from_utf8_lossy(&js::string::base64_decode_lenient(wrapped)).into_owned()
        }
        _ => value.to_string(),
    }
}

/// The HTTP status a JSON-RPC error travels with. The stateless revision maps three of them onto 4xx so that a client
/// can tell this server from an older one before reading the body; the handshake era reports errors in a 200.
fn status_for(code: i64, stateless: bool) -> u16 {
    match code {
        PARSE_ERROR | INVALID_REQUEST | HEADER_MISMATCH | UNSUPPORTED_VERSION => 400,
        METHOD_NOT_FOUND if stateless => 404,
        _ => 200,
    }
}

/// Hold a stateless-revision request to its headers: a gateway may route on them, so a body that says something else
/// must not be executed.
fn check_mirrored_headers(headers: &Headers, method: &str, params: &Value) -> Result<(), McpError> {
    let meta = &params["_meta"];
    let body_version = meta.get(META_VERSION);
    let header_version = headers.get("mcp-protocol-version");
    if header_version.is_none() || header_version != body_version.and_then(Value::as_str) {
        return Err(McpError::new(
            HEADER_MISMATCH,
            "Header mismatch: MCP-Protocol-Version does not match the protocol version in the request body",
        ));
    }
    if header_version != Some(STATELESS_VERSION) {
        let data = json!({"supported": SUPPORTED_VERSIONS, "requested": header_version});
        return Err(McpError {
            data: Some(data),
            ..McpError::new(UNSUPPORTED_VERSION, "Unsupported protocol version")
        });
    }
    if !meta[META_CLIENT_CAPABILITIES].is_object() {
        return Err(McpError {
            status: Some(400),
            ..McpError::new(INVALID_PARAMS, format!("Malformed request: _meta is missing {META_CLIENT_CAPABILITIES}"))
        });
    }
    if headers.get("mcp-method") != Some(method) {
        return Err(McpError::new(
            HEADER_MISMATCH,
            "Header mismatch: Mcp-Method does not match the method in the request body",
        ));
    }
    if method == "tools/call" {
        let named = headers.get("mcp-name").map(mirrored);
        let matches = match (&named, params.get("name")) {
            (None, None) => true,
            (Some(named), Some(Value::String(name))) => named == name,
            _ => false,
        };
        if !matches {
            return Err(McpError::new(
                HEADER_MISMATCH,
                "Header mismatch: Mcp-Name does not match the tool name in the request body",
            ));
        }
    }
    Ok(())
}

async fn dispatch(method: &str, params: &Value, stateless: bool, server: &McpServer<'_>) -> Result<Value, ToolError> {
    // The stateless revision requires caching hints on a list or discover result. Public: neither holds anything about
    // the caller. The tool list is short-lived because the mode that decides it can change on a reload.
    let cacheable = |result: &mut Map<String, Value>, ttl_ms: u32| {
        if stateless {
            result.insert("ttlMs".into(), ttl_ms.into());
            result.insert("cacheScope".into(), "public".into());
        }
    };
    let instructions = server.instructions.filter(|i| !i.is_empty());
    let mut result = Map::new();
    match method {
        "ping" => {}
        "tools/list" => {
            result.insert("tools".into(), server.tools.list());
            cacheable(&mut result, 60_000);
        }
        "tools/call" => {
            let empty = json!({});
            let args = params.get("arguments").filter(|a| !a.is_null()).unwrap_or(&empty);
            let Some(name) = params["name"].as_str().filter(|_| args.is_object()) else {
                return Err(McpError::new(
                    INVALID_PARAMS,
                    "tools/call needs a tool name and, when given, an object of arguments",
                )
                .into());
            };
            return server.tools.call(name, args).await;
        }
        "server/discover" => {
            result.insert("supportedVersions".into(), json!(SUPPORTED_VERSIONS));
            result.insert("capabilities".into(), json!({"tools": {}}));
            if let Some(instructions) = instructions {
                result.insert("instructions".into(), instructions.into());
            }
            cacheable(&mut result, 3_600_000);
        }
        "initialize" if !stateless => {
            let asked = params["protocolVersion"].as_str().filter(|v| HANDSHAKE_VERSIONS.contains(v));
            result.insert("protocolVersion".into(), asked.unwrap_or(HANDSHAKE_VERSIONS[0]).into());
            result.insert("capabilities".into(), json!({"tools": {}}));
            result.insert("serverInfo".into(), server.server_info.clone());
            if let Some(instructions) = instructions {
                result.insert("instructions".into(), instructions.into());
            }
        }
        _ => return Err(McpError::new(METHOD_NOT_FOUND, format!("Method not found: {method}")).into()),
    }
    Ok(Value::Object(result))
}

/// Answer one JSON-RPC message.
pub async fn handle_mcp_message(body_text: &str, headers: &Headers, server: &McpServer<'_>) -> McpReply {
    let failure = |id: &Value, error: McpError, stateless: bool| {
        let mut body = json!({"code": error.code, "message": error.message});
        if let Some(data) = error.data.filter(js::truthy) {
            body["data"] = data;
        }
        McpReply {
            status: error.status.unwrap_or_else(|| status_for(error.code, stateless)),
            body: Some(json!({"jsonrpc": "2.0", "id": id, "error": body})),
        }
    };
    let Ok(message) = js::parse(body_text) else {
        return failure(&Value::Null, McpError::new(PARSE_ERROR, "Parse error"), false);
    };
    // Batching left the protocol in 2025-06-18; an array is not a request.
    let method = message["method"].as_str().filter(|_| message["jsonrpc"] == "2.0");
    let Some(method) = method else {
        return failure(&message["id"], McpError::new(INVALID_REQUEST, "Invalid Request"), false);
    };
    let id = &message["id"];
    if id.is_null() {
        return McpReply { status: 202, body: None };
    }
    let empty = json!({});
    let params = Some(&message["params"]).filter(|p| p.is_object()).unwrap_or(&empty);
    let stateless =
        params["_meta"].get(META_VERSION).is_some() || headers.get("mcp-protocol-version") == Some(STATELESS_VERSION);

    let checked = if stateless { check_mirrored_headers(headers, method, params) } else { Ok(()) };
    let answered = match checked {
        Ok(()) => dispatch(method, params, stateless, server).await,
        Err(refusal) => Err(refusal.into()),
    };
    match answered {
        Ok(result) if !stateless => {
            McpReply { status: 200, body: Some(json!({"jsonrpc": "2.0", "id": id, "result": result})) }
        }
        Ok(result) => {
            // With no session to have learned it from, every result names the server.
            let mut meta = result["_meta"].as_object().cloned().unwrap_or_default();
            meta.insert(META_SERVER_INFO.into(), server.server_info.clone());
            let mut complete = Map::new();
            complete.insert("resultType".into(), "complete".into());
            if let Value::Object(fields) = result {
                complete.extend(fields);
            }
            complete.insert("_meta".into(), Value::Object(meta));
            McpReply { status: 200, body: Some(json!({"jsonrpc": "2.0", "id": id, "result": complete})) }
        }
        Err(ToolError::Protocol(error)) => failure(id, error, stateless),
        Err(ToolError::Failed(error)) => {
            console_error!("[TeamRouter] MCP request failed: {}", error.message);
            failure(id, McpError::new(INTERNAL_ERROR, "Internal error; see the proxy log"), stateless)
        }
    }
}

/// Serve the MCP endpoint for one HTTP request. `read_body` fails with the message `body too large` past its cap.
pub async fn serve_mcp(
    mut req: Request,
    res: Response,
    read_body: impl AsyncFnOnce(&mut Request) -> Result<String>,
    server: McpServer<'_>,
) {
    let reply = |status: u16, body: Option<&Value>| match body {
        Some(body) => res.send_json(status, body),
        None => {
            res.write_head(status, Headers::new());
            res.end();
        }
    };
    let invalid =
        |message: &str| json!({"jsonrpc": "2.0", "id": null, "error": {"code": INVALID_REQUEST, "message": message}});

    // The stateless revision has no GET stream and no session to DELETE, and the handshake revisions let a server
    // decline both the same way.
    if req.method != "POST" {
        res.set_header("allow", "POST");
        return reply(405, Some(&invalid("Method not allowed: the MCP endpoint takes POST only")));
    }
    let body_text = match read_body(&mut req).await {
        Ok(text) => text,
        Err(err) => {
            let too_large = err.message == "body too large";
            if too_large {
                // What was not read of the body ends the connection.
                res.set_header("connection", "close");
            }
            let message = if too_large { "Request body too large" } else { "Invalid request body" };
            return reply(if too_large { 413 } else { 400 }, Some(&invalid(message)));
        }
    };
    let answer = handle_mcp_message(&body_text, &req.headers, &server).await;
    reply(answer.status, answer.body.as_ref());
}

#[cfg(test)]
mod tests;
