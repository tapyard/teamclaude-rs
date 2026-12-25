//! Local AI behind the proxy: its key gate, the passthrough's place in the routes, and the image tool.

use super::*;
use crate::account_manager::{AccountManager, ManagerOptions};
use crate::config::live;
use crate::mcp::ToolSet;
use crate::mcp_tools::{Mode, ToolContext, create_tool_set};
use crate::server::Hooks;
use crate::server::test_rig::{Rig, rig};
use crate::support::{FakeUpstream, Reply};

fn accounts() -> Value {
    json!([
        {"name": "claude", "type": "apikey", "apiKey": "sk-claude"},
        {"name": "local", "type": "apikey", "localAI": true, "priority": -10, "modelMap": {"local-qwen": "qwen"}},
    ])
}

async fn proxied(s: &Setup) -> (Rig, FakeUpstream) {
    let anthropic = FakeUpstream::start(|_| Reply::json(200, &json!({"id": "msg_upstream"}))).await;
    let proxy = json!({"apiKey": "tc-key", "trustLoopback": false});
    let rig = rig(accounts(), json!({"proxy": proxy, "upstream": anthropic.url()})).await;
    rig.hooks.local_ai.replace(Some(s.local_ai.clone()));
    (rig, anthropic)
}

const KEY: (&str, &str) = ("x-api-key", "tc-key");

// js: local-ai-server.test.js:155
#[tokio::test(flavor = "local")]
async fn the_passthrough_is_behind_the_proxys_key_and_takes_no_credential_along() {
    let s = Setup::new().await;
    let (rig, anthropic) = proxied(&s).await;
    let body = json!({"model": "qwen", "input": "x"});
    assert_eq!(rig.post("/v1/embeddings", &[], &body).await.status, 401);
    assert!(s.requests().is_empty());
    let headers = [KEY, ("authorization", "Bearer client-oauth"), ("cookie", "session=secret"), ("x-custom", "nope")];
    let answer = rig.post("/v1/embeddings", &headers, &body).await;
    assert_eq!((answer.status, &answer.json()["data"][0]["embedding"]), (200, &json!([0.25])));
    assert_eq!(answer.header("x-internal"), None);
    let request = s.requests().remove(0);
    let key = s.launches()[0].1["OXINFER_API_KEY"].clone();
    assert_eq!((&request["url"], &request["keyOk"]), (&json!("/v1/embeddings"), &json!(true)));
    assert_eq!(request["headers"]["authorization"], json!(format!("Bearer {key}")));
    for name in ["x-api-key", "cookie", "x-custom"] {
        assert_eq!(request["headers"].get(name), None, "{name}");
    }
    assert_eq!(js::parse(request["body"].as_str().unwrap()).unwrap()["input"], "x");
    // The whole namespace is answered here, in every spelling.
    for path in ["/v1/images/whatever", "/v1/%69mages/generations"] {
        assert_eq!(rig.post(path, &[KEY], &json!({})).await.status, 404, "{path}");
    }
    assert!(anthropic.requests().is_empty());
    within("stop", s.local_ai.stop()).await;
}

// js: local-ai-server.test.js:184
#[tokio::test(flavor = "local")]
async fn the_passthrough_is_a_503_and_no_forward_while_local_ai_is_off() {
    let s = Setup::with(json!({"enabled": false}), |_| {}).await;
    let (rig, anthropic) = proxied(&s).await;
    for with_instance in [true, false] {
        if !with_instance {
            rig.hooks.local_ai.replace(None);
        }
        let refused = rig.post("/v1/images/generations", &[KEY], &json!({"prompt": "a cat"})).await;
        assert_eq!(refused.status, 503);
        assert!(message(&refused.body).1.contains("not enabled"));
    }
    assert!(anthropic.requests().is_empty());
}

fn tools(s: &Setup, mode: Mode) -> impl ToolSet {
    let hooks = Rc::new(Hooks::default());
    hooks.local_ai.replace(Some(s.local_ai.clone()));
    let manager = AccountManager::new(accounts().as_array().unwrap(), json!(0.98), ManagerOptions::default());
    create_tool_set(mode, ToolContext { manager, config: live(json!({})), hooks, client: Some("ci".into()) })
}

fn listed(tools: &impl ToolSet) -> bool {
    tools.list().as_array().unwrap().iter().any(|t| t["name"] == "generate_image")
}

// js: local-ai-server.test.js:192
// js: local-ai-server.test.js:217
#[tokio::test(flavor = "local")]
async fn the_image_tool_returns_its_images_and_where_they_are() {
    let s = Setup::new().await;
    let on = tools(&s, Mode::Read);
    assert!(listed(&on));
    let args = json!({"prompt": "a red square", "size": "512x512", "n": 2, "seed": 7, "steps": 4});
    let result = within("the images", on.call("generate_image", &args)).await.unwrap();
    assert_eq!(result.get("isError"), None, "{result}");
    let content = result["content"].as_array().unwrap();
    assert_eq!(content.len(), 3);
    for image in &content[..2] {
        assert_eq!(
            (&image["type"], &image["mimeType"], &image["data"]),
            (&json!("image"), &json!("image/png"), &json!(PNG_1X1))
        );
    }
    let saved = result["structuredContent"]["saved"].as_array().unwrap();
    assert_eq!((saved.len(), &result["structuredContent"]["model"]), (2, &json!("flux")));
    assert!(content[2]["text"].as_str().unwrap().starts_with("Generated 2 image(s) with flux; saved to: "));
    for path in saved {
        let path = Path::new(path.as_str().unwrap());
        assert!(path.starts_with(s.home.join("out")));
        assert_eq!(std::fs::read(path).unwrap(), js::string::base64_decode_lenient(PNG_1X1));
        assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o077, 0);
    }
    let sent = js::parse(s.requests()[0]["body"].as_str().unwrap()).unwrap();
    let expected = json!({"model": "flux", "prompt": "a red square", "response_format": "b64_json", "n": 2,
        "size": "512x512", "seed": 7, "steps": 4});
    assert_eq!(js::stringify(&sent), js::stringify(&expected));

    for (args, words) in [
        (json!({"prompt": "x", "size": "512 by 512"}), "WIDTHxHEIGHT"),
        (json!({"prompt": " "}), "\"prompt\" must be"),
        (json!({"prompt": "x", "n": 5}), "\"n\" must be"),
        (json!({"prompt": "x", "steps": 0}), "\"steps\" must be"),
        (json!({"prompt": "x", "seed": -1}), "\"seed\" must be"),
    ] {
        let refused = on.call("generate_image", &args).await.unwrap();
        assert_eq!(refused["isError"], true);
        assert!(refused["content"][0]["text"].as_str().unwrap().contains(words), "{refused}");
    }
    within("off", s.local_ai.configure(&json!({"enabled": false}), true)).await;
    assert!(!listed(&tools(&s, Mode::Full)));
}

#[tokio::test(flavor = "local")]
async fn every_listed_media_path_reaches_the_instance_by_its_own_verb_only() {
    let s = Setup::new().await;
    let (rig, anthropic) = proxied(&s).await;
    let paths = [
        "images/generations",
        "images/edits",
        "images/variations",
        "images/depth",
        "audio/transcriptions",
        "audio/translations",
        "audio/speech",
        "audio/isolations",
        "embeddings",
        "audio/voices",
    ];
    for name in paths {
        let path = format!("/v1/{name}");
        let get = name == "audio/voices";
        let right = if get { rig.get(&path, &[KEY]).await } else { rig.post(&path, &[KEY], &json!({})).await };
        let reached = s.requests().pop().expect("a request at the instance");
        assert_eq!(reached["url"], json!(path), "{}", right.text());
        let count = s.requests().len();
        let wrong = if get { rig.post(&path, &[KEY], &json!({})).await } else { rig.get(&path, &[KEY]).await };
        assert_eq!((wrong.status, s.requests().len()), (405, count), "{path}");
    }
    for unlisted in ["/v1/images", "/v1/audio/other", "/v1/embeddings/more"] {
        assert_eq!(rig.post(unlisted, &[KEY], &json!({})).await.status, 404, "{unlisted}");
    }
    assert!(anthropic.requests().is_empty());
    within("stop", s.local_ai.stop()).await;
}
