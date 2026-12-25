//! The state of a manager as a flat table, name for name that of `compare/decisions/state.mjs`, and how a trace writes
//! into it what a test of the sample wrote by hand.

use super::*;
use crate::adaptive_distribution::Scoring;

pub(super) type State = IndexMap<String, Value>;

fn windows(windows: &Windows) -> Value {
    Value::Object(windows.iter().map(|(name, at)| (name.clone(), number(*at))).collect())
}

fn observation(obs: &ObservationRef) -> Value {
    let obs = obs.borrow();
    let mut holds = Vec::new();
    let mut next = obs.unescaped.as_deref();
    while let Some(hold) = next {
        let (kind, stamp) = match hold.kind {
            HoldKind::Preemption { r#gen } => ("preemption", json!(r#gen)),
            HoldKind::HandBack => ("hand-back", Value::Null),
        };
        holds.push(json!([kind, stamp, hold.idx, windows(&hold.windows), hold.provider]));
        next = hold.prev.as_deref();
    }
    json!([obs.idx, obs.r#gen, windows(&obs.windows), obs.provider, obs.handed_back.as_ref().map(windows), holds])
}

fn object(entries: impl IntoIterator<Item = (String, Value)>) -> Value {
    Value::Object(entries.into_iter().collect())
}

fn sorted(entries: impl IntoIterator<Item = (String, i64)>) -> Value {
    let mut entries: Vec<_> = entries.into_iter().collect();
    entries.sort();
    object(entries.into_iter().map(|(key, index)| (key, json!(index))))
}

pub(super) fn state_of(m: &AccountManager) -> State {
    let mut out = State::new();
    // Null and the value a fresh manager has are left out.
    let mut put = |key: &str, value: Value, none: Value| {
        if !value.is_null() && value != none {
            out.insert(key.to_string(), value);
        }
    };
    let none = Value::Null;
    put("current", json!(m.current_index.get()), none.clone());
    put("manual", json!(m.manual_account.borrow().as_ref().map(AccountRef::index)), none.clone());
    let providers = m.provider_cursors.borrow().iter().map(|(p, i)| (p.as_str().to_string(), *i)).collect::<Vec<_>>();
    put("providerCursors", sorted(providers), json!({}));
    put("routeCursors", sorted(m.route_cursors.borrow().clone()), json!({}));
    put("routePins", sorted(m.route_pins.borrow().clone()), json!({}));
    put("turn", json!(m.untagged_cursor.get()), json!(0));
    put("probeAt", number(m.next_probe_at.get()), json!(0));
    put("probeInterval", number(m.probe_interval_ms.get()), json!(60_000));
    put("gen", json!(m.obs_gen.get()), json!(0));
    put("resting", m.current_obs.borrow().as_ref().map_or(Value::Null, observation), none.clone());
    let episode = |e: &FallbackEpisode| {
        let advisors = object(e.advisors.iter().map(|(key, model)| (key.clone(), json!(model))));
        json!([
            e.account.index(),
            e.paid,
            e.hop_only,
            e.model,
            e.provider.as_str(),
            advisors,
            e.preferred,
            number(e.used_minor_at)
        ])
    };
    let extra = m.extra_usage.borrow();
    let extra = object(extra.iter().map(|(scope, all)| (scope.clone(), all.iter().map(episode).collect())));
    put("extra", extra, json!({}));
    let draining = m.draining_sessions.borrow().as_ref().map(|ids| ids.iter().cloned().collect::<Vec<_>>());
    put("draining", json!(draining), none.clone());
    put("threshold", m.switch_threshold.borrow().clone(), none.clone());
    put("mode", json!(m.distribution_mode.get().as_str()), json!("off"));
    put(
        "scoring",
        json!(if m.scoring.get() == Scoring::Pressure { "pressure" } else { "burndown" }),
        json!("burndown"),
    );
    put("pressureFiveHour", json!(m.pressure_five_hour.get()), json!(false));
    put("fiveHourSoftMargin", number(m.five_hour_soft_margin.get()), json!(0));
    put("advisorEligibility", json!(m.advisor_eligibility.get().as_str()), json!("strict"));
    let narrowing = m.advisor_narrowing.borrow();
    let narrowing =
        narrowing.as_ref().map(|n| json!({"model": n.model, "eligible": n.eligible, "of": n.of, "at": number(n.at)}));
    put("advisorNarrowing", json!(narrowing), none.clone());
    let r = m.expiry_routing.get();
    put(
        "expiryRouting",
        json!({
            "enabled": r.enabled, "tolerance": number(r.tolerance), "preempt": r.preempt,
            "reclaimHours": number(r.reclaim_hours), "reclaimAcrossOrganizations": r.reclaim_across_organizations,
        }),
        none.clone(),
    );
    put("preferSoonest", json!(m.prefer_soonest_weekly_reset.get()), json!(false));
    put("switchOnSessionReset", json!(m.switch_on_session_reset.get()), json!(true));
    let route = |r: &Route| json!({"name": r.name, "match": r.r#match, "accounts": r.accounts, "bucket": r.bucket, "color": r.color});
    put("routes", m.routes.borrow().iter().map(route).collect(), json!([]));
    let cooldowns = m.advice_cooldowns.borrow().iter().map(|(id, at)| (id.clone(), number(*at))).collect::<Vec<_>>();
    put("cooldowns", object(cooldowns), json!({}));
    let pins = m.session_pins.borrow();
    let pins = pins.pins.iter().map(|(id, p)| (id.clone(), json!([p.account, number(p.since), number(p.last_used)])));
    put("sessionPins", object(pins), json!({}));
    put("familyStaleMs", number(m.family_stale_ms.get()), json!(1_800_000));
    put("statusStaleMs", number(m.status_stale_ms.get()), json!(1_800_000));
    put("throttleProbeFloorMs", number(m.throttle_probe_floor_ms.get()), json!(60_000));
    put("series", json!(m.quota_series.borrow().revision), json!(0));
    put("adaptiveStatsAt", num(m.adaptive_stats_cache.borrow().as_ref().map(|(at, _)| *at)), none.clone());
    put("accounts", json!(m.list().len()), none.clone());
    let tracker = m.session_tracker.borrow();
    put("knownTtl", number(tracker.known_ttl_ms), json!(3_600_000));
    put("activeTtl", number(tracker.active_ttl_ms), json!(120_000));
    put("sessions", json!(tracker.sessions.keys().collect::<Vec<_>>()), json!([]));
    for (key, s) in &tracker.sessions {
        let pins = object(s.pins.iter().map(|(bucket, pin)| (bucket.clone(), json!([pin.idx, number(pin.at)]))));
        let refs = object(s.refs.iter().map(|(bucket, obs)| (bucket.clone(), observation(obs))));
        let tokens = s.tokens.iter().map(|(bucket, t)| {
            let counts = [t.cache_read, t.cache_creation, t.input, t.output, t.context, t.reports];
            (bucket.clone(), counts.map(number).to_vec().into())
        });
        let row = json!([
            number(s.first_seen),
            number(s.last_seen),
            s.count,
            s.in_flight,
            s.starved,
            s.model,
            s.session_id,
            s.conversation,
            pins,
            refs,
            object(tokens)
        ]);
        put(&format!("session {key}"), row, none.clone());
    }
    for (i, account) in m.list().iter().enumerate() {
        account_state(m, &account.borrow(), |key, value, none| put(&format!("{i}.{key}"), value, none));
    }
    out
}

fn account_state(m: &AccountManager, a: &Account, mut put: impl FnMut(&str, Value, Value)) {
    let none = Value::Null;
    let texts = [
        ("id", &a.id),
        ("upstream", &a.upstream),
        ("accountUuid", &a.account_uuid),
        ("orgUuid", &a.org_uuid),
        ("orgName", &a.org_name),
        ("organizationType", &a.organization_type),
        ("rateLimitTier", &a.rate_limit_tier),
        ("seatTier", &a.seat_tier),
    ];
    for (key, value) in texts {
        put(key, json!(value), none.clone());
    }
    put("name", json!(a.name), none.clone());
    put("type", json!(a.kind), none.clone());
    put("provider", json!(a.provider.as_str()), json!("anthropic"));
    put("hasClaudeMax", json!(a.has_claude_max), none.clone());
    put("hasClaudePro", json!(a.has_claude_pro), none.clone());
    let lost = a.subscription_lost.as_ref().map(|l| json!({"plan": l.plan, "since": number(l.since)}));
    put("subscriptionLost", json!(lost), none.clone());
    put("status", json!(a.status.as_str()), json!("active"));
    put("errorReason", a.error_reason.as_ref().map_or(Value::Null, ErrorReason::to_json), none.clone());
    let denial = a.entitlement_denial.as_ref();
    let denial = denial.map(|d| json!({"detail": d.detail, "since": number(d.since), "count": d.count}));
    put("entitlementDenial", json!(denial), none.clone());
    let hold = a.billing_hold.map(|hold| if hold == BillingHold::Credit { "credit" } else { "cooldown" });
    put("billingHold", json!(hold), none.clone());
    for (key, value) in [
        ("maxUsage", &a.max_usage),
        ("switchThreshold", &a.switch_threshold),
        ("modelMap", &a.model_map),
        ("models", &a.models),
        ("stripRequestFields", &a.strip_request_fields),
    ] {
        put(key, value.clone(), none.clone());
    }
    for (key, value) in [
        ("displayOrder", a.display_order),
        ("endsAt", a.ends_at),
        ("maxSpend", a.max_spend),
        ("rateLimitedUntil", a.rate_limited_until),
        ("throttledAt", a.throttled_at),
        ("entitlementDeniedUntil", a.entitlement_denied_until),
        ("routingFailedUntil", a.routing_failed_until),
        ("credentialRejectedUntil", a.credential_rejected_until),
        ("billingRejectedUntil", a.billing_rejected_until),
        ("rampStartedAt", a.ramp_started_at),
        ("pausedUntil", a.paused_until),
        ("conc", m.concurrency_learner.borrow().export(a.index)),
    ] {
        put(key, num(value), none.clone());
    }
    for (key, value) in [
        ("priority", a.priority),
        ("entitlementEpoch", a.entitlement_epoch as f64),
        ("modelDenialEpoch", a.model_denial_epoch as f64),
        ("familyRefusalEpoch", a.family_refusal_epoch as f64),
        ("credentialRejections", f64::from(a.credential_rejections)),
        ("billingRejections", f64::from(a.billing_rejections)),
        ("inFlight", f64::from(a.in_flight)),
        ("activitySeq", a.activity_seq as f64),
        ("activityOpen", f64::from(a.activity_open)),
        ("activityEndedAt", a.activity_ended_at),
        ("usage.totalInputTokens", a.usage.total_input_tokens),
        ("usage.totalOutputTokens", a.usage.total_output_tokens),
        ("usage.totalCacheReadTokens", a.usage.total_cache_read_tokens),
        ("usage.totalCacheCreationTokens", a.usage.total_cache_creation_tokens),
        ("usage.totalRequests", a.usage.total_requests as f64),
    ] {
        put(key, number(value), json!(0));
    }
    for (key, value) in [
        ("disabled", a.disabled),
        ("cordoned", a.cordoned),
        ("allowExtraUsage", a.allow_extra_usage),
        ("preferExtraUsage", a.prefer_extra_usage),
        ("afterResets", a.after_resets),
        ("localAI", a.local_ai),
        ("longLived", a.long_lived),
        ("probing", a.probing),
        ("requalify", a.requalify),
        ("sessionResetPending", a.session_reset_pending),
    ] {
        put(key, json!(value), json!(false));
    }
    let denials = a.model_denials.iter().map(|(key, d)| {
        let row = json!({"model": d.model, "until": num(d.until), "detail": d.detail, "since": number(d.since),
            "count": d.count, "epoch": d.epoch});
        (key.clone(), row)
    });
    put("modelDenials", object(denials), json!({}));
    let refusals = a.family_refusals.iter().map(|(key, r)| {
        let row = json!({"family": r.family, "model": r.model, "reason": r.reason, "detail": r.detail,
            "since": number(r.since), "count": r.count, "until": num(r.until), "epoch": r.epoch});
        (key.clone(), row)
    });
    put("familyRefusals", object(refusals), json!({}));

    let q = &a.quota;
    // Its readings come under the names the status gives them.
    let view = status::quota_view(q);
    for (key, value) in view {
        let empty = if matches!(key.as_str(), "scopedWeekly" | "codexModelBuckets") { json!({}) } else { Value::Null };
        match key.as_str() {
            "claudeResetHoldUntil" => {}
            "scopedWeekly" => {
                let read = q.scoped_weekly.iter();
                let read = read.map(|(f, w)| (f.clone(), json!([num(w.utilization), num(w.reset_at)])));
                put("quota.scopedWeekly", object(read), empty);
            }
            // The view goes to JSON, where a NaN is lost.
            _ if q.utilization(&key).is_some_and(f64::is_nan) => put(&format!("quota.{key}"), float(f64::NAN), empty),
            _ => put(&format!("quota.{key}"), value, empty),
        }
    }
    let usage = status::usage_view(&a.usage);
    put("usage.byBucket", usage["byBucket"].clone(), json!({}));
    put("usage.recentModels", usage["recentModels"].clone(), none.clone());
    put("usage.lastUsed", usage["lastUsed"].clone(), none);
    put("burn", m.burn_rate_learner.borrow().export(a.index), json!({}));
    put("outside", m.outside_spend.borrow().export(a.index), json!({}));
}

fn read_windows(v: &Value) -> Windows {
    v.as_object().into_iter().flatten().map(|(name, at)| (name.clone(), at.as_f64().unwrap())).collect()
}

/// An observation as `observation` writes it.
fn read_observation(v: &Value) -> Option<ObservationRef> {
    let v = v.as_array()?;
    let text = |v: &Value| v.as_str().map(str::to_string);
    let mut unescaped = None;
    for hold in v[5].as_array().unwrap().iter().rev() {
        unescaped = Some(Box::new(crate::rollover::Hold {
            kind: hold[1].as_u64().map_or(HoldKind::HandBack, |stamp| HoldKind::Preemption { r#gen: stamp }),
            idx: hold[2].as_i64().unwrap(),
            windows: read_windows(&hold[3]),
            provider: text(&hold[4]),
            prev: unescaped,
        }));
    }
    let obs = crate::rollover::Observation {
        idx: v[0].as_i64(),
        r#gen: v[1].as_u64().unwrap(),
        windows: read_windows(&v[2]),
        provider: text(&v[3]),
        handed_back: v[4].is_object().then(|| read_windows(&v[4])),
        unescaped,
    };
    Some(Rc::new(RefCell::new(obs)))
}

/// Write a value where a test of the sample wrote it; `Null` puts the fresh one back.
pub(super) fn write(m: &AccountManager, key: &str, value: &Value) {
    let index = || value.as_i64().unwrap();
    let cursors = || -> Vec<(String, i64)> {
        value.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v.as_i64().unwrap())).collect()
    };
    match key {
        "current" => m.current_index.set(index()),
        "probeAt" => m.next_probe_at.set(value.as_f64().unwrap_or(0.0)),
        "threshold" => _ = m.switch_threshold.replace(value.clone()),
        "routePins" => _ = m.route_pins.replace(cursors().into_iter().collect()),
        "providerCursors" => {
            let cursors = cursors().into_iter().map(|(p, i)| (Provider::from_id(&p).unwrap(), i));
            m.provider_cursors.replace(cursors.collect());
        }
        "advisorEligibility" => m.set_advisor_eligibility(value),
        "adaptiveStatsAt" => {
            if let Some((at, _)) = &mut *m.adaptive_stats_cache.borrow_mut() {
                *at = value.as_f64().unwrap();
            }
        }
        "resting" => _ = m.current_obs.replace(read_observation(value)),
        _ => {
            let Some((index, field)) = key.split_once('.') else { panic!("no way to write {key}") };
            let index = index.parse().unwrap();
            if field == "conc" {
                return m.concurrency_learner.borrow_mut().restore(index, value);
            }
            m.account(index).unwrap().update(|a| write_account(a, field, value));
        }
    }
}

fn write_account(a: &mut Account, field: &str, value: &Value) {
    let text = || value.as_str().map(str::to_string);
    let at = value.as_f64();
    let on = *value == true;
    if let Some(reading) = field.strip_prefix("quota.") {
        return write_quota(&mut a.quota, reading, value);
    }
    match field {
        "id" => a.id = text(),
        "name" => a.name = text().unwrap(),
        "provider" => a.provider = value.as_str().and_then(Provider::from_id).unwrap_or_default(),
        "organizationType" => a.organization_type = text(),
        "rateLimitTier" => a.rate_limit_tier = text(),
        "hasClaudeMax" => a.has_claude_max = value.as_bool(),
        "priority" => a.priority = at.unwrap_or(0.0),
        "disabled" => a.disabled = on,
        "cordoned" => a.cordoned = on,
        "endsAt" => a.ends_at = at,
        "maxUsage" => a.max_usage = value.clone(),
        "maxSpend" => a.max_spend = at,
        "switchThreshold" => a.switch_threshold = value.clone(),
        "allowExtraUsage" => a.allow_extra_usage = on,
        "preferExtraUsage" => a.prefer_extra_usage = on,
        "afterResets" => a.after_resets = on,
        "longLived" => a.long_lived = on,
        "probing" => a.probing = on,
        "requalify" => a.requalify = on,
        "status" => {
            a.status = match value.as_str() {
                Some("throttled") => AccountStatus::Throttled,
                Some("exhausted") => AccountStatus::Exhausted,
                Some("error") => AccountStatus::Error,
                _ => AccountStatus::Active,
            }
        }
        "inFlight" => a.in_flight = at.unwrap_or(0.0) as u32,
        "activityEndedAt" => a.activity_ended_at = at.unwrap_or(0.0),
        "rateLimitedUntil" => a.rate_limited_until = at,
        "throttledAt" => a.throttled_at = at,
        "rampStartedAt" => a.ramp_started_at = at,
        "entitlementDeniedUntil" => a.entitlement_denied_until = at,
        "entitlementDenial" => {
            a.entitlement_denial = value.is_object().then(|| EntitlementDenial {
                detail: value["detail"].as_str().map(str::to_string),
                since: value["since"].as_f64().unwrap(),
                count: value["count"].as_u64().unwrap() as u32,
            });
        }
        "billingRejectedUntil" => a.billing_rejected_until = at,
        "routingFailedUntil" => a.routing_failed_until = at,
        other => panic!("no way to write {other}"),
    }
}

fn write_quota(q: &mut Quota, field: &str, value: &Value) {
    match field {
        "spend" => q.spend = super::calls::spend(value),
        "scopedWeekly" => {
            let read = value.as_object().into_iter().flatten();
            let read = read.map(|(family, w)| {
                (family.clone(), WindowReading { utilization: w[0].as_f64(), reset_at: w[1].as_f64() })
            });
            q.scoped_weekly = read.collect();
        }
        "codexModelBuckets" => {
            let read = value.as_object().into_iter().flatten().map(|(slug, b)| {
                let bucket = CodexModelBucket {
                    name: b["name"].as_str().unwrap_or_default().into(),
                    utilization: b["utilization"].as_f64(),
                    reset_at: b["resetAt"].as_f64(),
                    seen_at: b["seenAt"].as_f64().unwrap_or(0.0),
                };
                (slug.clone(), bucket)
            });
            q.codex_model_buckets = read.collect();
        }
        "backend" => q.backend = value.is_object().then(|| super::calls::backend(value)),
        "planType" => q.plan_type = value.as_str().map(str::to_string),
        _ if value["$number"] == "NaN" => *q.window_mut(field).unwrap().utilization = Some(f64::NAN),
        _ => set_quota_field(q, field, value),
    }
}
