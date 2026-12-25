//! A completion that the pool sends to the local instance.

use super::*;
use crate::account_manager::{AccountManager, ManagerOptions};
use crate::config::live;
use crate::server::{ProxyContext, create_proxy_server};
use crate::support::{FakeUpstream, RawResponse, Reply};
use crate::upstream_proxy::{ResolvedProxy, set_upstream_proxy};

struct Proxied {
    setup: Setup,
    anthropic: FakeUpstream,
    server: Server,
    port: u16,
}

impl Proxied {
    async fn start(setup: Setup) -> Self {
        set_upstream_proxy(ResolvedProxy::default());
        let anthropic = FakeUpstream::start(|_| Reply::json(200, &json!({"id": "msg_upstream"}))).await;
        let accounts = [
            json!({"name": "claude", "type": "apikey", "apiKey": "sk-claude"}),
            json!({"name": "local", "type": "apikey", "localAI": true, "priority": -10, "modelMap": {"local-qwen": "qwen"}}),
        ];
        let manager = AccountManager::new(&accounts, json!(0.98), ManagerOptions::default());
        let config = json!({"proxy": {"apiKey": "tc-key"}, "upstream": anthropic.url()});
        let context = ProxyContext::new(manager, live(config));
        context.hooks.local_ai.replace(Some(setup.local_ai.clone()));
        let server = create_proxy_server(context);
        let port = server.listen(0, "127.0.0.1").await.unwrap().port();
        Self { setup, anthropic, server, port }
    }

    async fn ask(&self, model: &str) -> RawResponse {
        let headers = [("x-api-key", "tc-key"), ("authorization", "Bearer client-oauth")];
        let body = json!({"model": model, "max_tokens": 5, "messages": []});
        within("the answer", post(self.port, "/v1/messages", &headers, &body)).await
    }

    /// A completion of the local model, which has to be served.
    async fn ask_local(&self) {
        let response = self.ask("local-qwen").await;
        assert_eq!((response.status, &response.json()["id"]), (200, &json!("msg_local")), "{}", response.text());
    }

    fn state(&self) -> Value {
        self.setup.local_ai.status()["state"].clone()
    }

    async fn stop(self) {
        within("stop", self.setup.local_ai.stop()).await;
        self.server.close();
    }
}

// js: local-ai-server.test.js:75
#[tokio::test(flavor = "local")]
async fn a_mapped_model_goes_to_the_instance_and_a_claude_model_never() {
    let p = Proxied::start(Setup::new().await).await;
    assert_eq!(p.ask("claude-sonnet-4-6").await.json()["id"], "msg_upstream");
    assert_eq!((p.state(), p.setup.requests().len()), (json!("stopped"), 0), "a Claude request does not start it");
    p.ask_local().await;
    assert_eq!(p.anthropic.requests().len(), 1, "nothing more went to Anthropic");

    let (argv, env) = p.setup.launches().remove(0);
    let key = &env["OXINFER_API_KEY"];
    assert!(key.len() >= 32 && !argv.contains(key), "a key per launch, never on the command line");
    assert!(argv.contains(&"--no-local-admin".into()) && argv.windows(2).any(|w| w == ["--idle-shutdown", "30"]));
    assert!(!env.contains_key("ANTHROPIC_API_KEY") && !env.contains_key("TEAMCLAUDE_CONFIG"));

    let request = p.setup.requests().remove(0);
    assert_eq!(request["keyOk"], true);
    assert_eq!(js::parse(request["body"].as_str().unwrap()).unwrap()["model"], "qwen");
    assert_ne!(request["headers"]["authorization"], "Bearer client-oauth");
    assert_ne!(request["headers"]["x-api-key"], "tc-key");
    assert_eq!(p.state(), "running");
    p.stop().await;
}

// js: local-ai-server.test.js:107
#[tokio::test(flavor = "local")]
async fn an_instance_that_went_idle_is_started_again_by_the_next_request() {
    let p = Proxied::start(Setup::new().await).await;
    p.setup.marker("exit-after-reply", true);
    p.ask_local().await;
    eventually("the idle exit", || p.state() == "stopped").await;
    let status = p.setup.local_ai.status();
    assert_eq!((&status["idle"], &status["error"], &status["restartAt"]), (&json!(true), &Value::Null, &Value::Null));
    p.setup.marker("exit-after-reply", false);
    p.ask_local().await;
    let pids: std::collections::HashSet<u64> = p.setup.requests().iter().map(|r| r["pid"].as_u64().unwrap()).collect();
    assert_eq!((p.setup.launches().len(), pids.len()), (2, 2));
    p.stop().await;
}

// js: local-ai-server.test.js:131
#[tokio::test(flavor = "local")]
async fn an_instance_that_crashed_waits_for_its_restart_until_it_is_stopped() {
    let p = Proxied::start(Setup::new().await).await;
    p.setup.marker("crash-after-reply", true);
    p.ask_local().await;
    eventually("the crash", || p.state() == "error").await;
    let status = p.setup.local_ai.status();
    assert!(
        status["error"].as_str().unwrap().contains("exited (code 3)") && !status["restartAt"].is_null(),
        "{status}"
    );
    within("stop", p.setup.local_ai.stop()).await;
    assert_eq!(p.setup.local_ai.status()["restartAt"], Value::Null);
    p.stop().await;
}

// js: local-ai-server.test.js:146
#[tokio::test(flavor = "local")]
async fn an_instance_that_cannot_start_is_a_503_and_no_forward() {
    let p = Proxied::start(Setup::with(json!({"binary": "/nonexistent/oxinfer"}), |_| {}).await).await;
    let response = p.ask("local-qwen").await;
    assert_eq!(response.status, 503);
    let message = response.json()["error"]["message"].as_str().unwrap().to_string();
    assert!(message.starts_with("Local AI ") && message.contains(" is not available"), "{message}");
    assert!(p.anthropic.requests().is_empty());
    p.stop().await;
}

// js: local-ai-server.test.js:223
#[tokio::test(flavor = "local")]
async fn switching_local_ai_off_stops_the_instance() {
    let p = Proxied::start(Setup::new().await).await;
    p.ask_local().await;
    let pid = p.setup.local_ai.status()["pid"].as_u64().unwrap();
    assert!(within("off", p.setup.local_ai.configure(&json!({"enabled": false}), true)).await);
    assert_eq!(p.state(), "disabled");
    assert!(!pid_alive(pid));
    p.stop().await;
}
