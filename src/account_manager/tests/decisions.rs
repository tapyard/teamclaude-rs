//! Decisions equal to the sample's: replay of traces that `compare/decisions/` wrote with the Node version, one operation
//! after another, comparing its result, the lines it printed and the whole state it left.
//!
//! Two kinds. `trace.mjs` makes random pools: `tests/fixtures/decisions.jsonl.gz` holds a few, `run.sh` makes thousands and
//! hands them over in `TC_DECISIONS` (read past the overlay of `env`, which hides the real environment from unit tests).
//! `record.mjs` watches the sample's own tests: `tests/fixtures/sample-cases.jsonl.gz` holds what each of them did with its
//! managers, and `sample.rs` replays them by name.

use std::io::{BufRead, Read};

use futures_util::FutureExt;

mod calls;
mod sample;
mod state;

use super::*;
use crate::account_refusal::AccountRefusal;
use crate::codex_usage::normalize_codex_usage_payload;
use crate::console;
use crate::js::{self, stringify};
use crate::oauth::normalize_usage_payload;
use crate::refresh_token_expiry::Tokens;
use crate::rollover::{HoldKind, Windows};
use crate::session_tracker::SessionMetadata;
use state::{State, state_of};

/// A number as the parser reads it, so that equal ones compare equal.
fn number(x: f64) -> Value {
    if js::number::is_safe_integer(x) { json!(x as i64) } else { json!(x) }
}

/// A number, with the ones JSON has no word for.
fn float(x: f64) -> Value {
    if x.is_finite() {
        return number(x);
    }
    json!({"$number": if x.is_nan() { "NaN" } else if x > 0.0 { "Infinity" } else { "-Infinity" }})
}

fn num(value: Option<f64>) -> Value {
    value.map_or(Value::Null, float)
}

fn text<'a>(op: &'a Value, key: &str) -> Option<&'a str> {
    op[key].as_str()
}

fn index_of(account: Option<AccountRef>) -> Value {
    json!(account.map(|a| a.index()))
}

fn build(given: &Value) -> Rc<AccountManager> {
    let s = &given["settings"];
    let options = ManagerOptions {
        routes: s["routes"].clone(),
        distribute_sessions: s["distributeSessions"].clone(),
        adaptive: s["adaptive"].clone(),
        expiry_routing: s["expiryRouting"].clone(),
        prefer_soonest_weekly_reset: s["preferSoonestWeeklyReset"].clone(),
        switch_on_session_reset: s["switchOnSessionReset"].clone(),
        advisor_eligibility: s["advisorEligibility"].clone(),
        session_advice: s["sessionAdvice"].clone(),
        ramp: s["ramp"].clone(),
        ..ManagerOptions::default()
    };
    manager_with(given["accounts"].clone(), s["switchThreshold"].clone(), options)
}

fn saved(m: &AccountManager) -> Value {
    let mut rows = m.export_quota_state();
    for row in rows.as_array_mut().unwrap() {
        for refusal in row["profile"]["familyRefusals"].as_array_mut().unwrap() {
            refusal.as_object_mut().unwrap().shift_remove("armedAt");
        }
    }
    rows
}

struct Replay {
    m: Rc<AccountManager>,
    carried: Option<ObservedGeneration>,
    clock: crate::clock::ClockGuard,
}

impl Replay {
    /// `apply` of ops.mjs.
    fn apply(&mut self, op: &Value) -> Value {
        let m = self.m.clone();
        let index = op["index"].as_i64().unwrap_or(-1);
        let account = || m.account(index).unwrap();
        let (model, advisor, session) = (text(op, "model"), text(op, "advisor"), text(op, "session"));
        let provider = text(op, "provider").map(|p| Provider::from_id(p).unwrap());
        let request = || SelectionRequest {
            exclude: op["exclude"].as_array().into_iter().flatten().filter_map(Value::as_i64).collect(),
            model: model.map(str::to_string),
            advisor_model: advisor.map(str::to_string),
            session_id: session.map(str::to_string),
            provider: provider.unwrap_or_default(),
            reserve: op["reserve"] == true,
        };
        let number_at = |key: &str| op[key].as_f64().unwrap();
        let flag = |key: &str| op[key] == true;
        match text(op, "op").unwrap() {
            "select" => {
                let selection = m.select(&request());
                return json!({
                    "account": index_of(selection.account),
                    "rolledOff": index_of(selection.rolled_off),
                });
            }
            "alternate" => return index_of(m.pick_alternate(&request())),
            "observe" => {
                self.carried = m.observed_generation(session, model);
                return self
                    .carried
                    .as_ref()
                    .map_or(Value::Null, |c| json!({"current": c.current, "pin": c.pin, "bucket": c.bucket}));
            }
            "confirm" => m.confirm_stay(&account(), self.carried.as_ref(), session, provider),
            "record" => m.record_session(session, index, model),
            "begin" => {
                let given = &op["metadata"];
                let metadata = SessionMetadata {
                    session_id: text(given, "sessionId"),
                    client: text(given, "client"),
                    ..SessionMetadata::default()
                };
                m.begin_session(session, given.is_object().then_some(&metadata));
            }
            "end" => m.end_session(session, op["usable"].as_bool()),
            "preview" => return json!(m.preview_route_index(model, provider.unwrap())),
            "host" => return index_of(m.conversation_host(session, model, advisor, provider.unwrap())),
            "questions" => return self.questions(op, &account(), model, advisor),
            "adaptive" => return m.adaptive_stats(model, provider),
            "account-of" => return session_account(m.session_account(session, now_ms())),
            "advice" => return m.session_advice(session, now_ms()).to_json(),
            "cooldown" => return json!(m.note_advice_cooldown(session.unwrap(), now_ms())),
            "status" => return m.get_status(flag("detail")),
            "summary" => return m.get_quota_summary(),
            "poll" => return json!(m.refresh_expired_quotas(None, None, None)),
            "start" => return index_of(m.select_active_account()),
            "headers" => {
                let mut headers = Headers::new();
                for (name, value) in op["headers"].as_object().unwrap() {
                    headers.set(name, value.as_str().unwrap());
                }
                m.update_quota(index, &headers, model, op["status"].as_u64().map(|s| s as u16));
            }
            "usage" if account().borrow().provider == Provider::Codex => {
                m.apply_codex_usage_data(index, &normalize_codex_usage_payload(&op["payload"]));
            }
            "usage" => m.apply_usage_data(index, &normalize_usage_payload(&op["payload"], now_ms())),
            "tokens" => m.record_token_usage(index, session, model, &op["usage"]),
            "limited" => m.mark_rate_limited(index, number_at("seconds")),
            "unlimited" => m.clear_rate_limited(index),
            "denied" => {
                let refusal = EntitlementRefusal { detail: Some("policy".into()), ..EntitlementRefusal::default() };
                return num(m.mark_entitlement_denied(index, refusal));
            }
            "allowed" => {
                let epoch = account().borrow().entitlement_epoch;
                m.clear_entitlement_denied(&account(), epoch);
            }
            "model-denied" => return num(m.mark_model_denied(index, model, Some("plan"), None)),
            "family-refused" => return num(m.mark_family_refused(index, model, text(op, "reason").unwrap(), None)),
            "family-served" => {
                let epoch = account().borrow().family_refusal_epoch;
                m.clear_family_refused(&account(), model, epoch);
            }
            "routing-failed" => return num(m.mark_routing_failed(index, None)),
            "refused" => {
                let refusal = AccountRefusal { code: "account_on_hold".into(), message: "on hold".into(), link: None };
                m.mark_refused(&account(), &refusal);
            }
            "profile" => m.apply_profile_data(index, &op["profile"]),
            "credential" => m.mark_credential_rejected(index, "upstream answered 401"),
            "credential-served" => m.clear_credential_rejected(index),
            "billing" => return num(m.mark_billing_rejected(index, now_ms())),
            "billing-served" => m.clear_billing_rejected(index),
            "pause" => m.pause_account(index, number_at("seconds"), None),
            "admit" => {
                let looks = std::cell::Cell::new(0);
                let gone = || looks.replace(looks.get() + 1) > 0;
                // The wait it would begin needs a timer, which is dropped at once.
                let timers = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
                let taken = {
                    let _entered = timers.enter();
                    m.admit(index, gone).now_or_never() == Some(true)
                };
                let cap = m.ramp_cap(&account(), now_ms());
                return json!({"taken": taken, "cap": if cap.is_finite() { number(cap) } else { Value::Null }});
            }
            "release" => return num(m.release(index, flag("successful"))),
            "activity" if flag("open") => m.begin_activity(index),
            "activity" => m.end_activity(index),
            "sign-in" => m.update_account_tokens(
                index,
                &Tokens {
                    access_token: Some(format!("new-{index}")),
                    refresh_token: Some(format!("fresh-{index}")),
                    expires_at: op["expiresAt"].as_f64(),
                    ..Tokens::default()
                },
            ),
            "switch" => return json!(m.set_current_account(index)),
            "disable" => m.set_disabled(index, flag("value")),
            "cordon" => m.set_cordoned(index, flag("value")),
            "release-pins" => {
                let r = m.release_pins(index).unwrap();
                return json!({"name": r.name, "released": r.released, "stillCurrent": r.still_current});
            }
            "pin-route" => return json!(m.set_route_pin(text(op, "name").unwrap(), index).err()),
            "unpin-route" => m.clear_route_pin(text(op, "name").unwrap()),
            "pin-session" => {
                return json!(m.session_pins.borrow_mut().set(session.unwrap(), text(op, "name"), now_ms()));
            }
            "add" => return json!(m.add_account(&op["entry"])),
            "remove" => m.remove_account(index),
            "edit" => edit(&account(), &op["fields"]),
            "reload" => reload(&m, op),
            "clock" => self.clock.set(number_at("now")),
            "history" => return self.history(op),
            "restart" => {
                let state = json!({"quota": saved(&m), "affinity": m.export_affinity_state()});
                self.m = build(op);
                self.m.restore_quota_state(&state["quota"]);
                self.m.restore_affinity_state(&state["affinity"]);
                return state;
            }
            other => panic!("no such operation: {other}"),
        }
        Value::Null
    }

    fn questions(&self, op: &Value, account: &AccountRef, model: Option<&str>, advisor: Option<&str>) -> Value {
        let m = &self.m;
        let index = account.index();
        let provider = Provider::from_id(text(op, "provider").unwrap()).unwrap();
        let query = AvailabilityQuery { recheck_family: op["recheck"] == true, named: op["named"] == true };
        let reason = m.unavailable_reason_for(account, model, advisor, query);
        let tier = m.fallback_tier(account, model, advisor).map(FallbackTier::as_str);
        let parked = m.weekly_parked_buckets(account, model);
        let windows: Vec<Value> = m
            .switch_windows(account, model)
            .iter()
            .map(|w| json!({"bucket": w.bucket, "utilization": num(w.utilization), "threshold": number(w.threshold)}))
            .collect();
        let cap = m.cap_bars(account, model, advisor, CapQuery::default());
        let eligibility = m.eligibility(index, op["manual"] == true).to_json();
        let extra = m.on_extra_usage(index);
        let keeps: Vec<i64> = m.cordon_keeps(text(op, "session"), model).into_iter().collect();
        let remaining = m.cordon_remaining(index, None);
        let pool = pool(m.pool_quota_readings(account, model, advisor, provider));
        let list: Vec<AccountRef> =
            op["list"].as_array().unwrap().iter().map(|i| m.account(i.as_i64().unwrap()).unwrap()).collect();
        let list = index_of(m.pin_list_choice(&list, model, advisor));
        json!({
            "reason": reason, "tier": tier, "parked": parked, "windows": windows, "cap": cap,
            "eligibility": eligibility, "extra": extra, "keeps": keeps, "remaining": remaining, "pool": pool,
            "list": list,
        })
    }

    fn history(&self, op: &Value) -> Value {
        const UNIFIED_WINDOWS: [&str; 4] = ["7d-utilization", "7d-reset", "5h-utilization", "5h-reset"];
        for step in op["steps"].as_array().unwrap() {
            self.clock.set(step["now"].as_f64().unwrap());
            for week in step["weeks"].as_array().unwrap() {
                let values = [&week[1], &week[2], &week[1], &step["fiveHour"]].map(|v| v.as_str().unwrap().to_string());
                let fields: Vec<(&str, String)> = UNIFIED_WINDOWS.into_iter().zip(values).collect();
                self.m.update_quota(week[0].as_i64().unwrap(), &headers(UNIFIED, &fields), None, Some(200));
            }
            self.m.sample_quota_series(now_ms());
        }
        json!(self.m.quota_series.borrow().revision)
    }
}

fn pool(readings: Option<IndexMap<&'static str, PoolReading>>) -> Value {
    let reading = |r: PoolReading| json!({"utilization": number(r.utilization), "resetAt": number(r.reset_at)});
    readings.map_or(Value::Null, |pool| pool.into_iter().map(|(name, r)| (name.to_string(), reading(r))).collect())
}

fn session_account(found: Option<SessionAccount>) -> Value {
    let Some(found) = found else { return Value::Null };
    let shown = found.shown.map(|s| json!({"index": s.index, "name": s.name, "via": s.via.as_str()}));
    let cost = found.cost.map(|c| json!({"model": c.model, "bucket": c.bucket, "context": num(c.context)}));
    json!({"shown": shown, "cost": cost, "served": found.served})
}

fn edit(account: &AccountRef, fields: &Value) {
    account.update(|a| {
        for (key, value) in fields.as_object().unwrap() {
            match key.as_str() {
                "priority" => a.priority = value.as_f64().unwrap(),
                "maxUsage" => a.max_usage = value.clone(),
                "switchThreshold" => a.switch_threshold = value.clone(),
                "endsAt" => a.ends_at = value.as_f64(),
                "afterResets" => a.after_resets = *value == true,
                other => panic!("no such field: {other}"),
            }
        }
    });
}

fn reload(m: &AccountManager, op: &Value) {
    let given = |key: &str| op["settings"].get(key);
    if let Some(threshold) = given("switchThreshold") {
        m.switch_threshold.replace(threshold.clone());
    }
    if let Some(routes) = given("routes") {
        m.set_routes(routes);
    }
    if let Some(mode) = given("distributeSessions") {
        m.set_distribute_sessions(mode, op["drain"] == true);
    }
    if let Some(adaptive) = given("adaptive") {
        m.set_adaptive(adaptive);
    }
    if let Some(routing) = given("expiryRouting") {
        m.set_expiry_routing(routing);
    }
    if let Some(enabled) = given("preferSoonestWeeklyReset") {
        m.set_prefer_soonest_weekly_reset(enabled);
    }
    if let Some(enabled) = given("switchOnSessionReset") {
        m.set_switch_on_session_reset(enabled);
    }
    if let Some(mode) = given("advisorEligibility") {
        m.set_advisor_eligibility(mode);
    }
    if let Some(advice) = given("sessionAdvice") {
        m.set_session_advice(advice);
    }
}

/// Where two values differ first, `None` when they are written alike. The order of keys counts.
fn difference(path: &str, node: &Value, rust: &Value) -> Option<String> {
    match (node, rust) {
        (Value::Object(a), Value::Object(b)) => {
            for (key, value) in a {
                let Some(other) = b.get(key) else {
                    return Some(format!("{path}.{key}: node {}, rust has none", stringify(value)));
                };
                if let Some(found) = difference(&format!("{path}.{key}"), value, other) {
                    return Some(found);
                }
            }
            if let Some(key) = b.keys().find(|key| !a.contains_key(*key)) {
                return Some(format!("{path}.{key}: node has none, rust {}", stringify(&b[key.as_str()])));
            }
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            for (i, (x, y)) in a.iter().zip(b).enumerate() {
                if let Some(found) = difference(&format!("{path}[{i}]"), x, y) {
                    return Some(found);
                }
            }
        }
        _ => {}
    }
    let (a, b) = (stringify(node), stringify(rust));
    (a != b).then(|| format!("{path}:\n    node {a}\n    rust {b}"))
}

/// The state of the sample's manager, put together from what each operation changed.
#[derive(Default)]
struct Expected(State);

impl Expected {
    /// Take over a change; `Null` stands for a name that is gone.
    fn change(&mut self, delta: &Value) {
        for (key, value) in delta.as_object().unwrap() {
            if value.is_null() {
                self.0.swap_remove(key);
            } else {
                self.0.insert(key.clone(), value.clone());
            }
        }
    }

    fn differs(&self, m: &AccountManager) -> Option<String> {
        let actual = state_of(m);
        for (key, value) in &self.0 {
            let Some(other) = actual.get(key) else {
                return Some(format!("state {key}: node {}, rust has none", stringify(value)));
            };
            if value != other
                && let Some(found) = difference(&format!("state {key}"), value, other)
            {
                return Some(found);
            }
        }
        let extra = actual.iter().find(|(key, _)| !self.0.contains_key(*key));
        extra.map(|(key, value)| format!("state {key}: node has none, rust {}", stringify(value)))
    }
}

/// An operation without what it gave, for a message.
fn told(line: &Value) -> String {
    let given = line.as_object().unwrap().iter().filter(|(k, _)| !matches!(k.as_str(), "out" | "log" | "state"));
    stringify(&Value::Object(given.map(|(k, v)| (k.clone(), v.clone())).collect()))
}

/// Replay random pools; how many pools and operations there were, and what differs, once per pool.
fn replay(trace: impl BufRead) -> (usize, usize, Vec<String>) {
    let (mut pools, mut operations, mut wrong) = (0, 0, Vec::new());
    let mut printed = console::capture();
    let mut running: Option<(Replay, Expected)> = None;
    let (mut seed, mut step, mut seen) = (Value::Null, 0, 0);
    for line in trace.lines() {
        let line = js::parse(&line.unwrap()).unwrap();
        let mut out = Value::Null;
        if line.get("seed").is_some() {
            pools += 1;
            step = 0;
            seed = line["seed"].clone();
            drop(running.take());
            // Anew, so that the lines of a pool are all there is to look through.
            drop(printed);
            printed = console::capture();
            seen = 0;
            let clock = crate::clock::freeze(line["now"].as_f64().unwrap());
            running = Some((Replay { m: build(&line), carried: None, clock }, Expected::default()));
        } else {
            step += 1;
        }
        // After a difference everything that follows would differ too.
        let Some((replay, expected)) = &mut running else { continue };
        if step > 0 {
            operations += 1;
            out = replay.apply(&line);
        }
        expected.change(&line["state"]);
        let lines = printed.lines();
        let log = json!(lines[seen..]);
        seen = lines.len();
        let found = difference("out", &line["out"], &out)
            .or_else(|| difference("log", &line["log"], &log))
            .or_else(|| expected.differs(&replay.m));
        if let Some(found) = found {
            wrong.push(format!("seed {seed}, operation {step} {}\n  {found}", told(&line)));
            running = None;
        }
    }
    (pools, operations, wrong)
}

/// A trace, packed when it is one of the fixtures. The sample's lines are compared under the new name.
fn open(path: &std::path::Path) -> Box<dyn BufRead> {
    let file = std::fs::File::open(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    let packed = path.extension().is_some_and(|ext| ext == "gz");
    let mut read: Box<dyn Read> = if packed { Box::new(flate2::read::GzDecoder::new(file)) } else { Box::new(file) };
    let mut text = String::new();
    read.read_to_string(&mut text).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    Box::new(std::io::Cursor::new(crate::support::renamed(&text)))
}

fn fixture(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

#[test]
fn decisions_are_the_samples() {
    let given = std::env::var_os("TC_DECISIONS").map(std::path::PathBuf::from);
    let (pools, operations, wrong) = replay(open(&given.unwrap_or_else(|| fixture("decisions.jsonl.gz"))));
    println!("{pools} pools, {operations} operations, {} differ", wrong.len());
    assert!(pools > 0 && wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A replay that looked at nothing would pass as well.
#[test]
fn a_different_decision_is_found() {
    let node = json!({"a": [1, {"b": 2, "c": null}], "d": 0.5});
    assert_eq!(difference("", &node, &node), None);
    for (rust, path) in [
        (json!({"a": [1, {"b": 3, "c": null}], "d": 0.5}), ".a[1].b"),
        (json!({"a": [1, {"b": 2}], "d": 0.5}), ".a[1].c"),
        (json!({"a": [1, {"b": 2, "c": null}], "d": 0.5, "e": 1}), ".e"),
        (json!({"d": 0.5, "a": [1, {"b": 2, "c": null}]}), ":"),
    ] {
        assert!(difference("", &node, &rust).unwrap().starts_with(path), "{rust}");
    }
}
