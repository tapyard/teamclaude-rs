use std::cell::RefCell;

use tokio::sync::oneshot;

use super::*;
use crate::account_manager::{ManagerOptions, SelectionRequest};
use crate::config::live;
use crate::console;
use crate::server::Reloaded;
use crate::server::test_rig::{Calls, Rig, rig};
use crate::support::{Gate, RawResponse, TempHome, eventually, within};

// ── The tools by themselves ──────────────────────────────────

fn fleet() -> Value {
    json!([
        {"id": "id-alice", "name": "alice@example.com", "type": "apikey", "apiKey": "k1", "priority": 0},
        {"id": "id-bob", "name": "bob@example.com (Acme)", "type": "apikey", "apiKey": "k2", "orgName": "Acme", "priority": 1},
        {"id": "id-bob2", "name": "bob@example.com (Globex)", "type": "apikey", "apiKey": "k3", "orgName": "Globex", "priority": 1},
    ])
}

/// The tools over a real pool and a throwaway config file, with the server's hooks replaced by spies.
struct Fixture {
    home: TempHome,
    tools: ManagementTools,
    ctx: ToolContext,
    calls: Calls,
}

fn fixture() -> Fixture {
    fixture_of(Mode::Full, fleet())
}

fn fixture_of(mode: Mode, accounts: Value) -> Fixture {
    let home = TempHome::new();
    let config = json!({"proxy": {"apiKey": "tc-test", "mcp": mode.as_str()}, "switchThreshold": 0.98, "routes": [],
        "accounts": accounts});
    home.write_config(&config);
    let (hooks, calls) = (Rc::new(Hooks::default()), Calls::default());
    let log = |name: &'static str| {
        let calls = calls.clone();
        move || calls.push(name)
    };
    let (reload, persist, probe) = (log("reload"), log("persist"), log("probe"));
    hooks.reload.set(Rc::new(move || {
        reload();
        Box::pin(async { Ok(Reloaded { added: 2, removed: 1 }) })
    }));
    hooks.persist_accounts.set(Rc::new(move || {
        persist();
        Box::pin(async { Ok(()) })
    }));
    hooks.probe_quota.set(Rc::new(move || {
        probe();
        Box::pin(async { Ok(()) })
    }));
    let manager = AccountManager::new(accounts.as_array().unwrap(), json!(0.98), ManagerOptions::default());
    let ctx = ToolContext { manager, config: live(config), hooks, client: Some("ci".into()) };
    Fixture { home, tools: create_tool_set(mode, ctx.clone()), ctx, calls }
}

/// Without one of the hooks a server would have.
fn without(change: impl FnOnce(&mut Hooks)) -> Fixture {
    let mut f = fixture();
    let mut hooks = Hooks::default();
    let old = &f.ctx.hooks;
    for (slot, held) in [(&hooks.persist_accounts, &old.persist_accounts), (&hooks.probe_quota, &old.probe_quota)] {
        slot.set(held.get().unwrap());
    }
    change(&mut hooks);
    f.ctx.hooks = Rc::new(hooks);
    f.tools = create_tool_set(Mode::Full, f.ctx.clone());
    f
}

impl Fixture {
    async fn call(&self, name: &str, args: Value) -> Value {
        self.tools.call(name, &args).await.unwrap()
    }

    async fn ok(&self, name: &str, args: Value) -> Value {
        let result = self.call(name, args).await;
        assert_ne!(result["isError"], true, "{name}: {result}");
        // As it goes over the wire: `300` and `300.0` are one number there.
        js::parse(&js::stringify(&result["structuredContent"])).unwrap()
    }

    async fn refused(&self, name: &str, args: Value) -> String {
        let result = self.call(name, args).await;
        assert_eq!(result["isError"], true, "{name} should have refused");
        result["content"][0]["text"].as_str().unwrap().to_string()
    }

    fn names(&self) -> Vec<String> {
        self.ctx.manager.list().iter().map(|a| a.name()).collect()
    }

    fn entry(&self, index: usize) -> Value {
        self.ctx.config.borrow()["accounts"][index].clone()
    }

    fn current(&self) -> i64 {
        self.ctx.manager.current_index.get()
    }

    fn failing_reload(&self, message: &'static str) {
        self.ctx.hooks.reload.set(Rc::new(move || Box::pin(async move { Err(Error::new(message)) })));
    }
}

fn unknown_tool(result: Result<Value, ToolError>) -> bool {
    matches!(result, Err(ToolError::Protocol(e)) if e.code == INVALID_PARAMS && e.message.starts_with("Unknown tool"))
}

// js: mcp-tools.test.js:62
#[tokio::test(flavor = "local")]
async fn read_mode_has_the_read_tools_only() {
    let f = fixture_of(Mode::Read, fleet());
    let names: Vec<Value> = f.tools.list().as_array().unwrap().iter().map(|t| t["name"].clone()).collect();
    assert_eq!(names, ["get_status", "get_quota", "get_settings"]);
    assert!(unknown_tool(f.tools.call("switch_account", &json!({"account": "alice@example.com"})).await));
    assert_eq!(f.current(), 0);
}

// js: mcp-tools.test.js:69
#[test]
fn full_mode_lists_every_tool_in_a_fixed_order() {
    let listed = fixture().tools.list();
    let listed = listed.as_array().unwrap();
    let names: Vec<&str> = listed.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "get_status",
            "get_quota",
            "get_settings",
            "switch_account",
            "reload_config",
            "probe_quota",
            "set_account_enabled",
            "set_account_cordoned",
            "release_account_pins",
            "set_account_priority",
            "set_account_routing",
            "remove_account",
            "set_threshold",
            "set_distribution",
            "set_probe_interval",
            "set_warmup",
            "set_route",
            "remove_route",
            "set_blocked_models",
            "set_client_mode",
        ]
    );
    let named = |name: &str| &listed[names.iter().position(|n| *n == name).unwrap()];
    for tool in listed {
        assert_eq!(tool["annotations"], json!({"readOnlyHint": tool["name"].as_str().unwrap().starts_with("get_")}));
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        assert!(tool["description"].as_str().unwrap().len() > 20);
    }
    assert_eq!(named("set_account_enabled")["inputSchema"]["required"], json!(["account", "enabled"]));
    for (tool, key) in [("set_route", "match"), ("set_route", "accounts"), ("set_blocked_models", "patterns")] {
        assert_eq!(named(tool)["inputSchema"]["properties"][key]["items"], json!({"type": "string"}));
    }
    let mut buckets = vec!["default"];
    buckets.extend(QUOTA_BUCKETS);
    assert_eq!(
        named("set_threshold")["inputSchema"]["properties"]["buckets"]["propertyNames"],
        json!({"enum": buckets})
    );
    assert_eq!(named("set_route")["inputSchema"]["properties"]["bucket"]["enum"], json!(WEEKLY_BUCKET_KEYS));
}

// js: mcp-tools.test.js:102
// js: mcp-tools.test.js:112
#[tokio::test(flavor = "local")]
async fn a_switch_needs_one_account_and_says_what_follows() {
    let f = fixture();
    let text = f.refused("switch_account", json!({"account": "bob@example.com"})).await;
    for part in ["matches 2 accounts", "bob@example.com (Acme)", "bob@example.com (Globex)"] {
        assert!(text.contains(part), "{text}");
    }
    let text = f.refused("switch_account", json!({"account": "nobody@example.com"})).await;
    assert!(text.contains("no account \"nobody@example.com\""));
    assert_eq!(f.current(), 0);
    let done = f.ok("switch_account", json!({"account": "bob@example.com", "org": "Globex"})).await;
    assert_eq!(done, json!({"account": "bob@example.com (Globex)", "eligible": true}));
    assert_eq!(f.current(), 2);
    let next = f.ctx.manager.get_active_account(&SelectionRequest::default()).unwrap();
    assert_eq!(next.name(), "bob@example.com (Globex)");
}

// js: mcp-tools.test.js:123
#[tokio::test(flavor = "local")]
async fn a_name_from_get_status_is_a_name_the_tools_take() {
    let f = fixture_of(
        Mode::Full,
        json!([
            {"id": "a", "name": "ops@example.com (Acme\u{a0}Labs)", "type": "apikey", "apiKey": "k1", "orgName": "Acme\u{a0}Labs"},
            {"id": "b", "name": "ops@example.com (Globex  Inc)", "type": "apikey", "apiKey": "k2", "orgName": "Globex  Inc"},
        ]),
    );
    let status = f.ok("get_status", json!({})).await;
    assert_eq!(status["currentAccount"], status["accounts"][0]["name"]);
    for (index, listed) in status["accounts"].as_array().unwrap().iter().enumerate() {
        let by_name = f.ok("switch_account", json!({"account": listed["name"]})).await;
        assert_eq!((&by_name["account"], f.current()), (&listed["name"], index as i64));
        let by_org = f.ok("switch_account", json!({"account": "ops@example.com", "org": listed["orgName"]})).await;
        assert_eq!(by_org["account"], listed["name"]);
    }
}

// js: mcp-tools.test.js:143
#[tokio::test(flavor = "local")]
async fn arguments_that_do_not_fit_are_a_tool_error_and_nothing_runs() {
    let printed = console::capture();
    let f = fixture();
    for (name, args, words) in [
        ("switch_account", json!({"account": "bob@example.com (Acme)", "force": true}), "takes no argument \"force\""),
        ("switch_account", json!({}), "needs \"account\""),
        (
            "set_account_enabled",
            json!({"account": "alice@example.com", "enabled": "no"}),
            "\"enabled\" must be of type boolean",
        ),
        ("set_blocked_models", json!({"patterns": ["a", 1]}), "\"patterns\" must be a list of strings"),
    ] {
        assert!(f.refused(name, args).await.contains(words), "{words}");
    }
    assert_eq!((f.current(), f.calls.len()), (0, 0));
    assert!(!printed.text().contains("MCP"));
    assert!(unknown_tool(f.tools.call("no_such_tool", &json!({})).await));
}

// js: mcp-tools.test.js:164
// js: mcp-tools.test.js:171
// js: mcp-tools.test.js:341
#[tokio::test(flavor = "local")]
async fn reload_and_probe_go_to_the_servers_hooks() {
    let _printed = console::capture();
    let f = fixture();
    assert_eq!(f.ok("reload_config", json!({})).await, json!({"added": 2, "removed": 1}));
    assert_eq!(f.ok("probe_quota", json!({})).await, json!({"ok": true}));
    assert_eq!(f.calls.all(), ["reload", "probe"]);
    f.failing_reload("x is not a function at /home/op/.config");
    let text = f.refused("reload_config", json!({})).await;
    assert!(text.contains("see the proxy log") && !text.contains("home/op"));

    let bare = without(|hooks| hooks.probe_quota = Default::default());
    assert!(bare.refused("probe_quota", json!({})).await.contains("not available"));
    assert!(bare.refused("reload_config", json!({})).await.contains("not available"));
}

// js: mcp-tools.test.js:176
// js: mcp-tools.test.js:190
// js: mcp-tools.test.js:248
#[tokio::test(flavor = "local")]
async fn an_account_change_reaches_the_pool_the_config_and_the_file() {
    let f = fixture();
    let alice = || json!({"account": "alice@example.com"});
    let with = |key: &str, value: Value| {
        let mut args = alice();
        args[key] = value;
        args
    };
    let done = f.ok("set_account_enabled", with("enabled", json!(false))).await;
    assert_eq!(done, json!({"account": "alice@example.com", "persisted": true, "enabled": false}));
    assert!(f.ctx.manager.list()[0].borrow().disabled);
    assert_eq!((&f.entry(0)["disabled"], f.calls.all()), (&json!(true), vec![json!("persist")]));
    f.ok("set_account_enabled", with("enabled", json!(true))).await;
    // Not a missing key: the save merges over the entry on disk.
    assert_eq!((f.ctx.manager.list()[0].borrow().disabled, &f.entry(0)["disabled"]), (false, &json!(false)));
    f.ok("set_account_cordoned", with("cordoned", json!(true))).await;
    assert_eq!((f.ctx.manager.list()[0].borrow().cordoned, &f.entry(0)["cordoned"]), (true, &json!(true)));

    let acme = |more: Value| {
        let mut args = json!({"account": "bob@example.com", "org": "Acme"});
        args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        args
    };
    let done = f.ok("set_account_priority", acme(json!({"priority": -3}))).await;
    assert_eq!(done, json!({"account": "bob@example.com (Acme)", "persisted": true, "priority": -3}));
    assert_eq!((f.ctx.manager.list()[1].borrow().priority, &f.entry(1)["priority"]), (-3.0, &json!(-3)));
    assert!(f.refused("set_account_priority", with("priority", json!(1.5))).await.contains("integer"));

    let calls = f.calls.len();
    let done = f.ok("remove_account", acme(json!({}))).await;
    assert_eq!(done, json!({"account": "bob@example.com (Acme)", "persisted": true, "removed": true}));
    assert_eq!(f.names(), ["alice@example.com", "bob@example.com (Globex)"]);
    assert_eq!(f.entry(1)["name"], "bob@example.com (Globex)");
    assert!(crate::account_pairing::removed_account_ids(&f.ctx.config).contains("id-bob"));
    assert_eq!(f.calls.len(), calls + 1);
    assert!(f.refused("remove_account", acme(json!({}))).await.contains("no account"));
}

// js: mcp-tools.test.js:198
// js: mcp-tools.test.js:216
// js: mcp-tools.test.js:229
#[tokio::test(flavor = "local")]
async fn an_accounts_own_proxy_is_set_masked_and_cleared() {
    let printed = console::capture();
    let f = fixture();
    let route = |routing: &str| json!({"account": "bob@example.com", "org": "Acme", "routing": routing});
    let url = "socks5h://alice:s3cret@proxy.example.com:1080"; // gitleaks:allow
    let done = f.ok("set_account_routing", route(url)).await;
    let masked = "socks5h://alice:***@proxy.example.com:1080";
    assert_eq!(done, json!({"account": "bob@example.com (Acme)", "persisted": true, "routing": masked}));
    let held = f.ctx.manager.list()[1].borrow().routing.clone().unwrap();
    assert_eq!((held.protocol.as_str(), held.password.as_deref()), ("socks5h", Some("s3cret")));
    assert_eq!(f.entry(1)["routing"], url);
    // An unescaped `@` is why a URL usually does not parse; it is logged before it is refused.
    f.refused("set_account_routing", route("socks9://alice:s3c@ret@proxy.example.com:1080")).await;
    let logged: Vec<String> = printed.lines().into_iter().filter(|l| l.contains("MCP set_account_routing")).collect();
    assert_eq!(logged.len(), 2);
    assert!(logged[0].contains(masked) && !printed.text().contains("s3c"), "{logged:?}");

    f.ok("set_account_routing", route("none")).await;
    assert!(f.ctx.manager.list()[1].borrow().routing.is_none());
    assert_eq!(f.entry(1).get("routing"), Some(&Value::Null), "a key left out would leave the old one on disk");
    let text = f.refused("set_account_routing", route("https://proxy.example.com")).await;
    assert!(text.contains("unsupported routing protocol"), "{text}");

    let f = fixture();
    f.ctx.config.borrow_mut()["proxy"]["port"] = json!(3456);
    let text = f.refused("set_account_routing", route("http://localhost:3456")).await;
    assert!(text.contains("http://localhost:3456 is this server's own address"), "{text}");
    assert!(f.ctx.manager.list()[1].borrow().routing.is_none() && f.entry(1).get("routing").is_none());
    assert_eq!(f.calls.len(), 0);
}

// js: mcp-tools.test.js:257
// js: mcp-tools.test.js:263
#[tokio::test(flavor = "local")]
async fn a_change_that_cannot_be_saved_is_refused_or_told_apart() {
    let _printed = console::capture();
    let bare = without(|hooks| hooks.persist_accounts = Default::default());
    let text = bare.refused("remove_account", json!({"account": "alice@example.com"})).await;
    assert!(text.contains("cannot save") && bare.names().len() == 3);

    let f = fixture();
    f.ctx
        .hooks
        .persist_accounts
        .set(Rc::new(|| Box::pin(async { Err(Error::new("config lock busy at /home/op/.config")) })));
    let text = f.refused("remove_account", json!({"account": "bob@example.com", "org": "Acme"})).await;
    assert!(text.contains("changed in the running server") && text.contains("could not be saved"));
    assert!(!text.contains("home/op"));
    assert_eq!(f.names(), ["alice@example.com", "bob@example.com (Globex)"]);
}

// js: mcp-tools.test.js:274
#[tokio::test(flavor = "local")]
async fn a_threshold_is_written_and_reloaded_and_a_bad_one_is_not() {
    let f = fixture();
    let stored = || js::stringify(&f.home.read_config()["switchThreshold"]);
    let done = f.ok("set_threshold", json!({"percent": 85})).await;
    assert_eq!(done, json!({"switchThreshold": 0.85, "dropped": []}));
    assert_eq!((stored().as_str(), f.calls.len()), ("0.85", 1));
    let table = json!({"default": 0.85, "unified7d": 0.9});
    let done = f.ok("set_threshold", json!({"buckets": {"unified7d": 90}})).await;
    assert_eq!(done, json!({"switchThreshold": table}));
    assert_eq!(stored(), js::stringify(&table));
    for (args, words) in [
        (json!({"percent": 0}), "1 to 100"),
        (json!({"buckets": {"weekly": 50}}), "Unknown quota bucket"),
        (json!({"buckets": {"unified7d": true}}), "1 to 100"),
        (json!({"buckets": {"unified7d": [95]}}), "1 to 100"),
        (json!({}), "either percent or buckets"),
        (json!({"percent": 50, "buckets": {}}), "either percent or buckets"),
        (json!({"buckets": {}}), "at least one bucket"),
    ] {
        assert!(f.refused("set_threshold", args).await.contains(words), "{words}");
    }
    assert_eq!((stored(), f.calls.len()), (js::stringify(&table), 2));
}

// js: mcp-tools.test.js:297
#[tokio::test(flavor = "local")]
async fn the_other_settings_write_what_the_cli_would() {
    let f = fixture();
    let disk = |key: &str| f.home.read_config().get(key).cloned();
    let done = f.ok("set_distribution", json!({"mode": "adaptive"})).await;
    assert_eq!(done, json!({"distribution": "adaptive", "changed": true}));
    assert_eq!(disk("distributeSessions"), Some(json!("adaptive")));

    assert_eq!(f.ok("set_probe_interval", json!({"seconds": 300})).await, json!({"quotaProbeSeconds": 300}));
    assert_eq!(disk("quotaProbeSeconds"), Some(json!(300)));
    assert!(f.refused("set_probe_interval", json!({"seconds": 5})).await.contains("Minimum probe interval"));

    let schedule = json!({"mode": "reset", "time": "15:30", "timezone": "Europe/Moscow"});
    let stored = json!({"resetTime": "15:30", "timezone": "Europe/Moscow"});
    let done = f.ok("set_warmup", schedule).await;
    assert_eq!(done, json!({"warmupSeconds": 0, "warmupSchedule": stored}));
    let done = f.ok("set_warmup", json!({"seconds": 600})).await;
    assert_eq!(done, json!({"warmupSeconds": 600, "warmupSchedule": null}));
    assert_eq!(disk("warmupSchedule"), None);
    for (args, words) in [
        (json!({}), "either seconds or a schedule"),
        (json!({"mode": "reset"}), "time and timezone"),
        (json!({"seconds": 600, "time": "15:30"}), "either seconds or a schedule"),
        (json!({"seconds": 600, "timezone": "Europe/Moscow"}), "either seconds or a schedule"),
    ] {
        assert!(f.refused("set_warmup", args).await.contains(words), "{words}");
    }

    let route = json!({"name": "opus", "match": ["claude-opus-*"], "accounts": ["alice@example.com", "ghost"]});
    let mut given = route.clone();
    given["name"] = json!(" opus ");
    let done = f.ok("set_route", given).await;
    assert_eq!(done, json!({"route": route, "updated": false, "unknownAccounts": ["ghost"]}));
    assert_eq!(disk("routes"), Some(json!([route])));
    let text = f.refused("set_route", json!({"name": "typo", "match": ["x"], "bucket": "weekly"})).await;
    assert!(text.contains("\"bucket\" must be one of: ") && text.contains("unified7d"));
    assert_eq!(f.ok("remove_route", json!({"name": "opus"})).await, json!({"removed": "opus"}));
    assert_eq!(disk("routes"), Some(json!([])));
    assert!(f.refused("remove_route", json!({"name": "opus"})).await.contains("not found"));

    let blocked = json!({"patterns": ["claude-opus-*"]});
    assert_eq!(f.ok("set_blocked_models", blocked).await, json!({"blockedModels": ["claude-opus-*"]}));
    assert_eq!(disk("blockedModels"), Some(json!(["claude-opus-*"])));
    let done = f.ok("set_client_mode", json!({"mode": "base-url"})).await;
    assert_eq!((done, disk("defaultClientMode")), (json!({"defaultClientMode": "base-url"}), Some(json!("base-url"))));
    assert!(f.refused("set_client_mode", json!({"mode": "socks"})).await.contains("one of: mitm, base-url"));
}

// js: mcp-tools.test.js:332
#[tokio::test(flavor = "local")]
async fn a_setting_whose_reload_failed_says_both() {
    let _printed = console::capture();
    let f = fixture();
    f.failing_reload("warmer: bad schedule at /etc/private");
    let text = f.refused("set_probe_interval", json!({"seconds": 120})).await;
    assert!(text.contains("saved") && text.contains("reload failed") && !text.contains("etc/private"));
    assert_eq!(f.home.read_config()["quotaProbeSeconds"], 120);
}

// js: mcp-tools.test.js:348
#[tokio::test(flavor = "local")]
async fn writes_run_one_at_a_time() {
    let f = fixture();
    let (gate, order) = (Gate::new(), Calls::default());
    let (held, log) = (gate.clone(), order.clone());
    f.ctx.hooks.reload.set(Rc::new(move || {
        let (held, log) = (held.clone(), log.clone());
        log.push("reload:start");
        Box::pin(async move {
            held.opened().await;
            log.push("reload:end");
            Ok(Reloaded::default())
        })
    }));
    let log = order.clone();
    f.ctx.hooks.persist_accounts.set(Rc::new(move || {
        log.push("persist");
        Box::pin(async { Ok(()) })
    }));
    let release = async {
        eventually("the reload", || order.len() == 1).await;
        // The removal has had its chance to overtake.
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert_eq!(order.all(), ["reload:start"]);
        gate.open();
    };
    let both = async {
        tokio::join!(
            f.ok("set_threshold", json!({"percent": 70})),
            f.ok("remove_account", json!({"account": "alice@example.com"})),
            release
        )
    };
    within("both writes", both).await;
    assert_eq!(order.all(), ["reload:start", "reload:end", "persist"]);
}

// js: mcp-tools.test.js:378
#[tokio::test(flavor = "local")]
async fn a_write_that_never_ends_does_not_hold_the_queue() {
    let _printed = console::capture();
    let mut f = fixture();
    f.tools.write_timeout_ms = 50.0;
    f.ctx.hooks.reload.set(Rc::new(|| Box::pin(std::future::pending())));
    let text = f.refused("set_probe_interval", json!({"seconds": 120})).await;
    assert!(text.contains("did not finish"), "{text}");
    let next = f.ok("set_account_priority", json!({"account": "alice@example.com", "priority": 2})).await;
    assert_eq!((&next["priority"], f.ctx.manager.list()[0].borrow().priority), (&json!(2), 2.0));
}

// js: mcp-tools.test.js:390
#[tokio::test(flavor = "local")]
async fn the_queue_takes_only_so_many_writes() {
    let mut f = fixture();
    f.tools.write_queue_depth = 2;
    let releases: Rc<RefCell<Vec<oneshot::Sender<()>>>> = Rc::default();
    let held = releases.clone();
    f.ctx.hooks.reload.set(Rc::new(move || {
        let (tx, rx) = oneshot::channel();
        held.borrow_mut().push(tx);
        Box::pin(async move {
            let _ = rx.await;
            Ok(Reloaded::default())
        })
    }));
    let f = &f;
    let set = |seconds: u32| f.call("set_probe_interval", json!({"seconds": seconds}));
    let release = async |n: usize| {
        eventually("a reload", || releases.borrow().len() == n).await;
        let _ = releases.borrow_mut().pop().unwrap().send(());
    };
    let refused = async {
        eventually("the first write", || releases.borrow().len() == 1).await;
        let refused = set(140).await;
        assert!(refused["content"][0]["text"].as_str().unwrap().contains("2 writes are already waiting"));
        assert_eq!(f.home.read_config()["quotaProbeSeconds"], 120);
        release(1).await;
        release(1).await;
    };
    let (first, second, ()) = within("the writes", async { tokio::join!(set(120), set(130), refused) }).await;
    assert!(first["isError"].is_null() && second["isError"].is_null());
    // The line has cleared.
    let (next, ()) = within("the next write", async { tokio::join!(set(150), release(1)) }).await;
    assert_eq!(next["structuredContent"]["quotaProbeSeconds"].as_f64(), Some(150.0));
}

// js: mcp-tools.test.js:428
// js: mcp-tools.test.js:445
#[tokio::test(flavor = "local")]
async fn a_write_is_logged_with_what_became_of_it() {
    let printed = console::capture();
    let mut f = fixture();
    let audit = |i: usize| printed.lines().into_iter().filter(|l| l.contains("] MCP ")).nth(i).unwrap();
    f.refused("set_threshold", json!({"percent": 0})).await;
    f.refused("set_account_priority", json!({"account": "nobody@example.com", "priority": 1})).await;
    assert!(audit(0).starts_with("[TeamRouter] MCP set_threshold by ci refused ("));
    assert!(audit(1).starts_with("[TeamRouter] MCP set_account_priority by ci refused ("));
    assert!(audit(1).contains("nobody@example.com"));
    f.ok("set_threshold", json!({"percent": 75})).await;
    assert_eq!(audit(2), "[TeamRouter] MCP set_threshold by ci: {\"percent\":75}");
    // A name in the config may hold anything, a line break included.
    f.ctx.client = Some("ci\nforged".into());
    f.tools = create_tool_set(Mode::Full, f.ctx.clone());
    f.ok("switch_account", json!({"account": "alice@example.com"})).await;
    assert_eq!(audit(3), "[TeamRouter] MCP switch_account by ci forged: {\"account\":\"alice@example.com\"}");
    assert!(printed.lines().iter().all(|l| !l.contains('\n')));
}

// ── The endpoint ─────────────────────────────────────────────

const ACCOUNT_SECRET: &str = "sk-ant-account-secret";
const PROXY_KEY: (&str, &str) = ("x-api-key", "tc-proxy-secret");
const CLIENT_KEY: (&str, &str) = ("x-api-key", "tc-client-secret");

async fn endpoint(proxy: Value) -> Rig {
    let accounts = json!([
        {"name": "alice@example.com", "type": "apikey", "apiKey": ACCOUNT_SECRET, "priority": 2},
        {"name": "bob@example.com", "type": "apikey", "apiKey": format!("{ACCOUNT_SECRET}-2"), "disabled": true,
            "orgName": "Acme\u{a0}Labs"},
    ]);
    let config = json!({
        "proxy": proxy,
        "upstream": "http://127.0.0.1:1",
        "switchThreshold": 0.9,
        "quotaProbeSeconds": 300,
        "blockedModels": ["claude-opus-*"],
        "routes": [{"name": "opus", "match": ["claude-opus-*"], "accounts": ["alice@example.com"]}],
        "sx": {"apiKey": "sx-secret", "mode": "always"},
        "upstreamProxy": "http://user:proxy-password@proxy.example:3128", // gitleaks:allow
        "accounts": accounts,
    });
    rig(accounts, config).await
}

fn keyed(more: Value) -> Value {
    let mut proxy = json!({"apiKey": "tc-proxy-secret", "clientKeys": [{"name": "ci", "key": "tc-client-secret"}]});
    proxy.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    proxy
}

async fn rpc(rig: &Rig, method: &str, params: Value, headers: &[(&str, &str)]) -> RawResponse {
    let mut message = json!({"jsonrpc": "2.0", "id": 1, "method": method});
    if !params.is_null() {
        message["params"] = params;
    }
    rig.post("/teamclaude/mcp", headers, &message).await
}

async fn tool(rig: &Rig, name: &str, args: Value, headers: &[(&str, &str)]) -> Value {
    let response = rpc(rig, "tools/call", json!({"name": name, "arguments": args}), headers).await;
    assert_eq!(response.status, 200, "{name}");
    response.json()
}

async fn tool_names(rig: &Rig, headers: &[(&str, &str)]) -> Vec<String> {
    let list = rpc(rig, "tools/list", Value::Null, headers).await.json();
    list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
}

fn error(response: &RawResponse) -> String {
    response.json()["error"].as_str().unwrap().to_string()
}

// js: mcp-endpoint.test.js:82
// js: mcp-endpoint.test.js:96
#[tokio::test(flavor = "local")]
async fn the_endpoint_is_off_until_it_is_asked_for_in_every_spelling() {
    let _printed = console::capture();
    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    let spellings = ["/teamclaude/mcp", "/teamclaude/mcp/", "/teamclaude/mcp?session=1", "/teamclaude/mcp/?x=1"];
    for mode in [Value::Null, json!("off"), json!(false), json!(true), json!("write"), json!("FULL")] {
        let rig = endpoint(keyed(json!({"mcp": mode}))).await;
        for path in spellings {
            let refused = rig.post(path, &[], &ping).await;
            assert_eq!((refused.status, &refused.json()["ok"]), (404, &json!(false)), "{mode} {path}");
            assert!(error(&refused).contains("proxy.mcp"));
        }
    }
    let rig = endpoint(keyed(json!({"mcp": "read"}))).await;
    for path in spellings {
        let pong = rig.post(path, &[], &ping).await;
        assert_eq!((pong.status, pong.json()), (200, json!({"jsonrpc": "2.0", "id": 1, "result": {}})), "{path}");
    }
    assert_eq!(rig.post("/teamclaude/mcpx", &[], &ping).await.status, 404);
}

// js: mcp-endpoint.test.js:119
// js: mcp-endpoint.test.js:143
// js: mcp-endpoint.test.js:152
// js: mcp-endpoint.test.js:160
// js: mcp-endpoint.test.js:242
#[tokio::test(flavor = "local")]
async fn a_client_shakes_hands_and_lists_the_tools_behind_the_usual_gates() {
    let rig = endpoint(keyed(json!({"mcp": "read"}))).await;
    let hello =
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}});
    let result = rpc(&rig, "initialize", hello, &[]).await.json()["result"].clone();
    assert_eq!(
        (&result["protocolVersion"], &result["serverInfo"]["name"]),
        (&json!("2025-06-18"), &json!("teamclaude"))
    );
    // The version whose tools these are.
    assert_eq!(result["serverInfo"]["version"], ORIGINAL_VERSION);
    let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    assert_eq!(rig.post("/teamclaude/mcp", &[], &note).await.status, 202);
    let list = rpc(&rig, "tools/list", Value::Null, &[]).await.json();
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.iter().map(|t| &t["name"]).collect::<Vec<_>>(), ["get_status", "get_quota", "get_settings"]);
    for tool in tools {
        assert_eq!(
            (&tool["inputSchema"]["type"], &tool["annotations"]["readOnlyHint"]),
            (&json!("object"), &json!(true))
        );
        assert!(tool["description"].as_str().unwrap().len() > 20);
    }
    let get = rig.get("/teamclaude/mcp", &[]).await;
    assert_eq!((get.status, get.header("allow").as_deref()), (405, Some("POST")));
    let page = rpc(&rig, "tools/list", Value::Null, &[("origin", "https://evil.example")]).await;
    assert!(page.status == 403 && error(&page).contains("cross-origin"));
    assert_eq!(rpc(&rig, "ping", json!({"pad": "x".repeat(70 * 1024)}), &[]).await.status, 413);

    rig.config.borrow_mut()["proxy"]["trustLoopback"] = json!(false);
    for (headers, status) in
        [(vec![], 401), (vec![("x-api-key", "wrong")], 401), (vec![PROXY_KEY], 200), (vec![CLIENT_KEY], 200)]
    {
        assert_eq!(rpc(&rig, "ping", Value::Null, &headers).await.status, status, "{headers:?}");
    }
}

// js: mcp-endpoint.test.js:169
// js: mcp-endpoint.test.js:184
#[tokio::test(flavor = "local")]
async fn without_any_key_only_this_machine_has_the_tools() {
    use crate::server::auth::keyless_mcp_refusal;
    use crate::transport::{ByteStream, Headers};
    let refusal = |headers: &[(&str, &str)], remote: Option<&str>, proxy: Value| {
        let mut all: Headers = headers.iter().copied().collect();
        all.set("host", "localhost:3456");
        let mut req = Request::detached("POST", "/teamclaude/mcp", all, ByteStream::empty());
        req.socket.remote_address = remote.map(str::to_string);
        keyless_mcp_refusal(&req, &proxy, None, "the MCP endpoint")
    };
    let full = json!({"mcp": "full"});
    let no_key = |refusal: Option<String>| refusal.unwrap().contains("no proxy key configured");
    for remote in [Some("192.168.1.20"), Some("::ffff:10.0.0.5"), Some("203.0.113.7"), None] {
        assert!(no_key(refusal(&[], remote, json!({"mcp": "full", "host": "0.0.0.0"}))), "{remote:?}");
    }
    for remote in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
        assert_eq!(refusal(&[], Some(remote), full.clone()), None);
    }
    let local = Some("127.0.0.1");
    assert!(no_key(refusal(&[("x-real-ip", "203.0.113.7")], local, full.clone())));
    assert!(no_key(refusal(&[], local, json!({"mcp": "full", "trustLoopback": false}))));
    // An entry without a name is no usable key.
    let _printed = console::capture();
    let orphan = json!({"mcp": "full", "clientKeys": [{"key": "orphan"}]});
    assert!(no_key(refusal(&[], Some("203.0.113.7"), orphan)));
    assert_eq!(refusal(&[], Some("203.0.113.7"), keyed(full.clone())), None);

    let rig = endpoint(full).await;
    let rebound =
        rpc(&rig, "ping", Value::Null, &[("host", "attacker.example"), ("sec-fetch-site", "same-origin")]).await;
    assert!(rebound.status == 403 && error(&rebound).contains("Host header"));
    let named = [("host", "localhost:1"), ("sec-fetch-site", "same-origin")];
    assert_eq!(rpc(&rig, "ping", Value::Null, &named).await.status, 200);
    for header in [("x-forwarded-for", "203.0.113.7"), ("x-real-ip", "203.0.113.7"), ("forwarded", "for=203.0.113.7")] {
        let refused = rpc(&rig, "tools/list", Value::Null, &[header]).await;
        assert!(refused.status == 403 && error(&refused).contains("no proxy key configured"));
    }
    assert_eq!(rpc(&rig, "tools/list", Value::Null, &[]).await.status, 200);
}

// js: mcp-endpoint.test.js:214
#[tokio::test(flavor = "local")]
async fn a_client_key_only_reads_whatever_the_mode() {
    let rig = endpoint(keyed(json!({"mcp": "full"}))).await;
    let reading = ["get_status", "get_quota", "get_settings"];
    assert_eq!(tool_names(&rig, &[CLIENT_KEY]).await, reading);
    for operator in [vec![PROXY_KEY], vec![]] {
        assert!(tool_names(&rig, &operator).await.contains(&"remove_account".to_string()));
    }
    let refused = tool(&rig, "remove_account", json!({"account": "alice@example.com"}), &[CLIENT_KEY]).await;
    assert_eq!((&refused["error"]["code"], rig.names().len()), (&json!(-32602), 2));
    let settings = tool(&rig, "get_settings", json!({}), &[CLIENT_KEY]).await;
    assert_eq!(settings["result"]["structuredContent"]["mcp"], "full");
}

// js: mcp-endpoint.test.js:249
#[tokio::test(flavor = "local")]
async fn get_status_is_a_summary_of_the_fleet() {
    let rig = endpoint(keyed(json!({"mcp": "read"}))).await;
    rig.hooks.get_status_extra.set(Rc::new(|| {
        json!({
            "clients": {"ci": {"requests": 5}},
            "usageDimensions": {"team": {"core": {"requests": 1}}},
            "server": {"version": "9.9.9", "versionLabel": "9.9.9", "implementation": {"name": "x", "version": "0.1.0"}, "startedAt": "2026-01-01T00:00:00.000Z", "uptimeSeconds": 12,
                "port": 3456, "upstream": "https://user:pw@gateway.example"}, // gitleaks:allow
            "probe": {"enabled": true, "intervalSeconds": 300, "running": false,
                "accounts": [{"name": "alice@example.com", "error": "ECONNRESET at /home/op/secret"}]},
            "warm": {"enabled": false, "intervalSeconds": 0, "running": false, "accounts": []},
        })
    }));
    let reply = tool(&rig, "get_status", json!({}), &[]).await;
    let status = &reply["result"]["structuredContent"];
    assert!(reply["result"].get("isError").is_none());
    assert_eq!(js::parse(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap(), *status);
    let server = json!({"version": "9.9.9", "implementation": {"name": "x", "version": "0.1.0"}, "startedAt": "2026-01-01T00:00:00.000Z", "uptimeSeconds": 12, "port": 3456});
    assert_eq!((&status["server"], &status["currentAccount"]), (&server, &json!("alice@example.com")));
    assert_eq!(status["probe"], json!({"enabled": true, "intervalSeconds": 300, "running": false}));
    assert_eq!(status["warm"], json!({"enabled": false, "intervalSeconds": 0, "running": false}));
    let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(keys(&status["sessions"]), ["active", "known", "draining", "mode"]);
    assert_eq!(keys(status), ["server", "currentAccount", "sessions", "accounts", "probe", "warm", "upstreamPool"]);
    let (alice, bob) = (&status["accounts"][0], &status["accounts"][1]);
    let expected = json!({"name": "alice@example.com", "type": "apikey", "provider": "anthropic", "priority": 2, "disabled": false,
        "cordoned": false, "status": "active", "current": true, "eligible": true, "sessions": 0});
    // Nothing observed yet, so no quota at all.
    assert_eq!(js::stringify(alice), js::stringify(&expected));
    assert_eq!((&bob["disabled"], &bob["orgName"]), (&json!(true), &json!("Acme\u{a0}Labs")));
    assert!(bob["eligible"] == false && bob["reason"].is_string());
}

// js: mcp-endpoint.test.js:292
// js: mcp-endpoint.test.js:300
#[tokio::test(flavor = "local")]
async fn get_quota_and_get_settings_say_what_they_name() {
    let rig = endpoint(keyed(json!({"mcp": "read"}))).await;
    let _clock = crate::clock::freeze(1_790_000_000_000.0);
    rig.hooks.get_quota_extra.set(Rc::new(|| json!({"warmup": {"mode": "off"}})));
    let mut summary = rig.manager.get_quota_summary();
    summary["warmup"] = json!({"mode": "off"});
    let quota = tool(&rig, "get_quota", json!({}), &[]).await;
    assert_eq!(js::stringify(&quota["result"]["structuredContent"]), js::stringify(&summary));
    let settings = tool(&rig, "get_settings", json!({}), &[]).await;
    let expected = json!({
        "switchThreshold": 0.9,
        "distribution": "off",
        "quotaProbeSeconds": 300,
        "warmupSeconds": 0,
        "warmupSchedule": null,
        "routes": [{"name": "opus", "match": ["claude-opus-*"], "accounts": ["alice@example.com"]}],
        "blockedModels": ["claude-opus-*"],
        "defaultClientMode": "mitm",
        "mcp": "read",
    });
    assert_eq!(js::stringify(&settings["result"]["structuredContent"]), js::stringify(&expected));
}

// js: mcp-endpoint.test.js:317
#[tokio::test(flavor = "local")]
async fn no_read_tool_lets_a_credential_out() {
    let rig = endpoint(keyed(json!({"mcp": "full"}))).await;
    rig.hooks.get_status_extra.set(Rc::new(|| {
        json!({"server": {"version": "1", "upstream": "https://user:sx-secret@gateway.example"}}) // gitleaks:allow
    }));
    let list = rpc(&rig, "tools/list", Value::Null, &[]).await.json();
    let tools = list["result"]["tools"].as_array().unwrap();
    let reading: Vec<&Value> = tools.iter().filter(|t| t["annotations"]["readOnlyHint"] == true).collect();
    assert_eq!(reading.len(), 3);
    for described in reading {
        let name = described["name"].as_str().unwrap();
        let text = js::stringify(&tool(&rig, name, json!({}), &[]).await);
        for secret in [ACCOUNT_SECRET, PROXY_KEY.1, CLIENT_KEY.1, "sx-secret", "proxy-password"] {
            assert!(!text.contains(secret), "{name} leaked {secret}");
        }
    }
}

// js: mcp-endpoint.test.js:334
// js: mcp-endpoint.test.js:345
#[tokio::test(flavor = "local")]
async fn a_bad_argument_an_unknown_tool_and_a_mode_that_changed() {
    let rig = endpoint(keyed(json!({"mcp": "read"}))).await;
    let reply = tool(&rig, "get_settings", json!({"verbose": true}), &[]).await;
    assert_eq!(reply["result"]["isError"], true);
    assert!(reply["result"]["content"][0]["text"].as_str().unwrap().contains("verbose"));
    let unknown = tool(&rig, "switch_account", json!({"account": "alice@example.com"}), &[]).await;
    assert_eq!(unknown["error"]["code"], -32602);
    assert_eq!(rpc(&rig, "ping", Value::Null, &[]).await.status, 200);
    rig.config.borrow_mut()["proxy"]["mcp"] = json!("off");
    assert_eq!(rpc(&rig, "ping", Value::Null, &[]).await.status, 404);
}

// js: account-cordon.test.js:336
#[tokio::test(flavor = "local")]
async fn a_cordon_is_written_and_shown() {
    let f = fixture();
    f.ok("set_account_cordoned", json!({"account": "bob@example.com", "org": "Acme", "cordoned": true})).await;
    assert!(f.ctx.manager.list()[1].borrow().cordoned);
    assert_eq!(f.entry(1)["cordoned"], true);
    let status = f.ok("get_status", json!({})).await;
    let row = |i: usize| {
        let row = &status["accounts"][i];
        (row["cordoned"].clone(), row.get("cordonRemaining").cloned(), row["eligible"].clone())
    };
    assert_eq!(row(0), (json!(false), None, json!(true)));
    assert_eq!(row(1), (json!(true), Some(json!(0)), json!(false)));
}

const ADMIN_KEY: &str = "sk-ant-admin01-redaction-test-SECRET-9f8e7d6c5b4a"; // gitleaks:allow

/// Whether a payload, as text, carries the admin key, a part of it or a field for it.
fn assert_no_key(label: &str, text: &str) {
    for part in [ADMIN_KEY, "SECRET-9f8e"] {
        assert!(!text.contains(part), "{label} carries the admin key");
    }
    assert!(!text.to_lowercase().contains("adminkey"), "{label} names an adminKey field");
}

// js: api-credit-redaction.test.js:50
// js: api-credit-redaction.test.js:67
// js: api-credit-redaction.test.js:87
#[tokio::test(flavor = "local")]
async fn an_admin_key_reaches_nobody_with_its_accounts_credit() {
    use crate::anthropic_cost_report::{FailureKind, SpendFailure, SpendReading};
    use crate::api_credit::{CreditMonitor, CreditMonitorOptions};
    let start = crate::js::date::iso_string(clock::now_ms() - 10.0 * 86_400_000.0);
    let accounts = json!([{"name": "credit-key", "type": "apikey", "apiKey": "sk-ant-api03-k", "disabled": true,
        "credit": {"amount": 200, "cycleStart": start[..10], "adminKey": ADMIN_KEY}}]);
    let printed = console::capture();
    let config =
        json!({"proxy": {"mcp": "read"}, "accounts": accounts, "routes": [], "upstream": "http://127.0.0.1:9"});
    let rig = rig(accounts, config).await;
    // A good reading, then a failure whose text quotes the key back.
    let answers = RefCell::new(vec![
        Err(SpendFailure {
            kind: FailureKind::Credential,
            status: Some(401),
            message: format!("Admin API key rejected (HTTP 401): invalid x-api-key {ADMIN_KEY}"),
        }),
        Ok(SpendReading { spent_minor: 2345.0, buckets: 4, pages: 1 }),
    ]);
    let manager = rig.manager.clone();
    let options = CreditMonitorOptions {
        fetch_spend: Rc::new(move |_| {
            let answer = answers.borrow_mut().pop().unwrap();
            Box::pin(async move { answer })
        }),
        ..CreditMonitorOptions::default()
    };
    let monitor = CreditMonitor::new(Rc::new(move || manager.list()), options);
    for _ in 0..2 {
        monitor.poll(&rig.manager.list()[0]).await;
    }
    let status = rig.manager.get_status(false);
    let credit = &status["accounts"][0]["credit"];
    assert_eq!((&credit["source"], credit["spentMinor"].as_f64()), (&json!("admin"), Some(2345.0)));
    assert_eq!(credit["error"]["kind"], "credential");
    assert!(credit["error"]["message"].as_str().unwrap().contains("[admin key]"));
    let quota = rig.manager.get_quota_summary();
    assert_eq!(quota["accounts"][0]["credit"]["spentMinor"].as_f64(), Some(2345.0));
    let rendered = crate::status_renderer::render_status(&status, Default::default());
    for (label, text) in [
        ("the status", js::stringify(&status)),
        ("the quota", js::stringify(&quota)),
        ("the state file", js::stringify(&rig.manager.export_quota_state())),
        ("the rendered status", rendered),
        ("the log", printed.text()),
    ] {
        assert!(!text.is_empty(), "{label}");
        assert_no_key(label, &text);
    }
    for path in ["/teamclaude/status", "/teamclaude/quota"] {
        let response = rig.get(path, &[]).await;
        assert!(response.status == 200 && response.text().contains("\"credit\""), "{path}");
        assert_no_key(path, &response.text());
    }
    for name in ["get_status", "get_quota", "get_settings"] {
        let reply = tool(&rig, name, json!({}), &[]).await;
        assert!(reply["result"].get("isError").is_none());
        if name != "get_settings" {
            let credit = &reply["result"]["structuredContent"]["accounts"][0]["credit"];
            assert_eq!(credit["spentMinor"].as_f64(), Some(2345.0), "{name}");
        }
        assert_no_key(name, &js::stringify(&reply));
    }
}
