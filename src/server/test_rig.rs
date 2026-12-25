//! A proxy in this process for the tests of the control plane, the relays and the MITM listener.

use std::cell::RefCell;
use std::rc::Rc;

use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};

use super::{Hooks, ProxyContext, Reloaded, create_proxy_server};
use crate::account_manager::{AccountManager, ManagerOptions};
use crate::config::{LiveConfig, live};
use crate::error::Error;
use crate::js;
use crate::support::{RawClient, RawResponse, send};
use crate::transport::server::Protocol;
use crate::transport::{Server, SocketInfo};
use crate::upstream_proxy::{ResolvedProxy, set_upstream_proxy};

/// Nothing listens there: whatever is forwarded fails at once.
pub const NOWHERE: &str = "http://127.0.0.1:9";
pub const KEY: (&str, &str) = ("x-api-key", "tc-test");

pub struct Rig {
    pub manager: Rc<AccountManager>,
    pub config: LiveConfig,
    pub hooks: Rc<Hooks>,
    pub server: Server,
    pub port: u16,
}

pub async fn rig(accounts: Value, config: Value) -> Rig {
    rig_with(accounts, config, ManagerOptions::default(), |_| {}).await
}

pub async fn rig_with(
    accounts: Value,
    config: Value,
    options: ManagerOptions,
    change: impl FnOnce(&mut ProxyContext),
) -> Rig {
    set_upstream_proxy(ResolvedProxy::default());
    let manager = AccountManager::new(accounts.as_array().unwrap(), json!(0.98), options);
    let mut context = ProxyContext::new(manager.clone(), live(config));
    change(&mut context);
    let (config, hooks) = (context.config.clone(), context.hooks.clone());
    let server = create_proxy_server(context);
    let port = server.listen(0, "127.0.0.1").await.unwrap().port();
    Rig { manager, config, hooks, server, port }
}

/// API-key accounts with these names.
pub fn api_keys(names: &[&str]) -> Value {
    names.iter().map(|name| json!({"name": name, "type": "apikey", "apiKey": format!("sk-{name}")})).collect()
}

/// A proxy that needs `tc-test`, in front of `upstream`.
pub fn keyed(upstream: &str) -> Value {
    json!({"proxy": {"apiKey": "tc-test"}, "upstream": upstream})
}

impl Rig {
    pub async fn get(&self, path: &str, headers: &[(&str, &str)]) -> RawResponse {
        self.send("GET", path, headers, "").await
    }

    pub async fn post(&self, path: &str, headers: &[(&str, &str)], body: &Value) -> RawResponse {
        self.send("POST", path, headers, &js::stringify(body)).await
    }

    /// The path goes out as written.
    pub async fn send(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> RawResponse {
        let mut all = headers.to_vec();
        if !body.is_empty() && !headers.iter().any(|(name, _)| *name == "content-type") {
            all.push(("content-type", "application/json"));
        }
        send(self.port, method, path, &all, body.as_bytes()).await.expect("an answer")
    }

    /// A connection that seems to come from another machine.
    pub async fn remote(&self) -> RawClient {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = RawClient::connect(listener.local_addr().unwrap().port()).await;
        let (stream, _): (TcpStream, _) = listener.accept().await.unwrap();
        let info = SocketInfo {
            remote_address: Some("203.0.113.9".into()),
            ..SocketInfo::of(&stream, Some(self.server.info()))
        };
        self.server.serve(Box::new(stream), info, Protocol::Http1);
        client
    }

    pub fn current(&self) -> i64 {
        self.manager.current_index.get()
    }

    pub fn names(&self) -> Vec<String> {
        self.manager.list().iter().map(|a| a.name()).collect()
    }

    /// A reload that counts its calls and finds nothing.
    pub fn count_reloads(&self) -> Calls {
        let calls = Calls::default();
        let log = calls.clone();
        self.hooks.reload.set(Rc::new(move || {
            log.push("reload");
            Box::pin(async { Ok(Reloaded::default()) })
        }));
        calls
    }

    pub fn failing_reload(&self, message: &'static str) {
        self.hooks.reload.set(Rc::new(move || Box::pin(async move { Err(Error::new(message)) })));
    }
}

/// What a stub was called with.
#[derive(Clone, Default)]
pub struct Calls(Rc<RefCell<Vec<Value>>>);

impl Calls {
    pub fn push(&self, call: impl Into<Value>) {
        self.0.borrow_mut().push(call.into());
    }

    pub fn all(&self) -> Vec<Value> {
        self.0.borrow().clone()
    }

    pub fn len(&self) -> usize {
        self.0.borrow().len()
    }
}
