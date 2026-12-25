//! The calls a test of the sample makes on a manager, by their JS names and positional arguments.

use std::collections::HashSet;

use super::state::{State, write};
use super::*;
use crate::account_manager::adaptive::Purpose;
use crate::account_manager::expiry::GoverningWindow;
use crate::account_manager::holds::EntitlementRefusal;
use crate::account_manager::select::Ask;

use crate::account_routing::RoutingProxy;
use crate::codex_usage::{CodexModelLimit, CodexUsage, ResetCreditCounts};
use crate::oauth::{BankedResets, Usage, normalize_spend};
use crate::status_renderer::{Paint, RenderOptions, render_status, unavailable_line};

/// What a call gave: a value to compare, or a word that everything it did shows in the state.
pub(super) enum Outcome {
    Value(Value),
    InState,
}
use Outcome::InState;

fn value(v: impl Into<Value>) -> Outcome {
    Outcome::Value(v.into())
}

fn account_value(account: Option<AccountRef>) -> Value {
    account.map_or(Value::Null, |a| json!({"$account": a.index()}))
}

fn reading(v: &Value) -> Option<WindowReading> {
    v.is_object().then(|| WindowReading { utilization: v["utilization"].as_f64(), reset_at: v["resetAt"].as_f64() })
}

fn usage(v: &Value) -> Usage {
    let credits = &v["resetCredits"];
    Usage {
        five_hour: reading(&v["fiveHour"]),
        seven_day: reading(&v["sevenDay"]),
        seven_day_sonnet: reading(&v["sevenDaySonnet"]),
        seven_day_fable: reading(&v["sevenDayFable"]),
        scoped_weekly: v["scopedWeekly"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(family, w)| Some((family.clone(), reading(w)?)))
            .collect(),
        spend: spend(&v["spend"]),
        scoped_weekly_listed: v["scopedWeeklyListed"] == true,
        session_listed: v["sessionListed"] == true,
        reset_credits: credits.is_object().then(|| BankedResets {
            available: credits["available"].as_f64().unwrap(),
            applicable: credits["applicable"].as_f64().unwrap(),
            expires_at: credits["expiresAt"].as_f64(),
            fable: credits["fable"].as_f64().unwrap_or(0.0),
            fable_expires_at: credits["fableExpiresAt"].as_f64(),
        }),
    }
}

pub(super) fn spend(v: &Value) -> Option<Spend> {
    v.is_object().then(|| Spend {
        enabled: v["enabled"] == true,
        used_minor: v["usedMinor"].as_f64(),
        limit_minor: v["limitMinor"].as_f64(),
        currency: v["currency"].as_str().map(str::to_string),
        exponent: v["exponent"].as_f64().unwrap_or(2.0),
        user_disabled: v["userDisabled"] == true,
        disabled_reason: v["disabledReason"].as_str().map(str::to_string),
    })
}

pub(super) fn backend(r: &Value) -> BackendQuota {
    BackendQuota {
        label: r["label"].as_str().unwrap_or_default().into(),
        text: r["text"].as_str().unwrap_or_default().into(),
        utilization: r["utilization"].as_f64(),
        at: r["at"].as_f64().unwrap_or(0.0),
        five_hour: reading(&r["windows"]["fiveHour"]),
        weekly: reading(&r["windows"]["weekly"]),
        monthly: reading(&r["windows"]["monthly"]),
    }
}

fn codex_usage(v: &Value) -> CodexUsage {
    let credits = &v["resetCredits"];
    let buckets = v["modelBuckets"].as_array().into_iter().flatten().map(|b| CodexModelLimit {
        slug: b["slug"].as_str().unwrap_or_default().into(),
        name: b["name"].as_str().unwrap_or_default().into(),
        utilization: b["utilization"].as_f64().unwrap(),
        reset_at: b["resetAt"].as_f64(),
    });
    CodexUsage {
        five_hour: reading(&v["fiveHour"]),
        seven_day: reading(&v["sevenDay"]),
        model_buckets: buckets.collect(),
        plan_type: v["planType"].as_str().map(str::to_string),
        reset_credits: credits.is_object().then(|| ResetCreditCounts {
            available: credits["available"].as_f64().unwrap(),
            applicable: credits["applicable"].as_f64(),
        }),
    }
}

fn window(w: &GoverningWindow) -> Value {
    json!({"window": w.window, "utilization": num(w.utilization), "resetAt": num(w.reset_at)})
}

/// The positional arguments of a call; a missing one is `Null`, as JS defaults one that is left out.
struct Args<'a> {
    m: &'a Rc<AccountManager>,
    all: &'a [Value],
}

impl<'a> Args<'a> {
    fn at(&self, i: usize) -> &'a Value {
        self.all.get(i).unwrap_or(&Value::Null)
    }

    fn text(&self, i: usize) -> Option<&'a str> {
        self.at(i).as_str().filter(|s| !s.is_empty())
    }

    fn index(&self, i: usize) -> i64 {
        self.at(i).as_i64().unwrap_or(-1)
    }

    fn float(&self, i: usize) -> Option<f64> {
        match self.at(i)["$number"].as_str() {
            Some("NaN") => Some(f64::NAN),
            Some("Infinity") => Some(f64::INFINITY),
            _ => self.at(i).as_f64(),
        }
    }

    fn now(&self, i: usize) -> f64 {
        self.float(i).unwrap_or_else(now_ms)
    }

    fn account(&self, i: usize) -> AccountRef {
        self.m.account(self.at(i)["$account"].as_i64().unwrap()).unwrap()
    }

    fn accounts(&self, i: usize) -> Vec<AccountRef> {
        let all = self.at(i).as_array().into_iter().flatten();
        all.map(|a| self.m.account(a["$account"].as_i64().unwrap()).unwrap()).collect()
    }

    fn set(&self, i: usize) -> Option<HashSet<i64>> {
        Some(self.at(i)["$set"].as_array()?.iter().filter_map(Value::as_i64).collect())
    }

    fn metadata(&self, i: usize) -> Option<SessionMetadata<'a>> {
        let given = self.at(i);
        given.is_object().then(|| SessionMetadata {
            client: given["client"].as_str(),
            session_id: given["sessionId"].as_str(),
            conversation: given["conversation"].as_str(),
            dimensions: given["dimensions"].as_object(),
        })
    }

    fn provider(&self, i: usize) -> Option<Provider> {
        self.text(i).and_then(Provider::from_id)
    }
}

fn set_value(set: Option<HashSet<i64>>) -> Value {
    set.map_or(Value::Null, |set| {
        let mut all: Vec<_> = set.into_iter().collect();
        all.sort_unstable();
        json!({"$set": all})
    })
}

/// An unordered set, the way `set_value` writes it.
pub(super) fn normal_sets(v: &Value) -> Value {
    match v {
        Value::Object(map) if map.len() == 1 && map.contains_key("$set") => {
            let mut all: Vec<i64> = map["$set"].as_array().unwrap().iter().filter_map(Value::as_i64).collect();
            all.sort_unstable();
            json!({"$set": all})
        }
        other => other.clone(),
    }
}

/// `new AccountManager(accounts, threshold, options)`.
pub(super) fn construct(line: &Value) -> Rc<AccountManager> {
    let o = &line["options"];
    let listener = &o["listener"];
    let mut options = ManagerOptions {
        listener: listener["host"]
            .as_str()
            .map(|host| ListenAddress { host: host.into(), port: listener["port"].as_u64().unwrap() as u16 }),
        throttle_probe_floor_ms: o["throttleProbeFloorMs"].as_f64(),
        family_stale_ms: o["familyStaleMs"].as_f64(),
        status_stale_ms: o["statusStaleMs"].as_f64(),
        routes: o["routes"].clone(),
        ramp: o["ramp"].clone(),
        distribute_sessions: o["distributeSessions"].clone(),
        adaptive: o["adaptive"].clone(),
        expiry_routing: o["expiryRouting"].clone(),
        session_advice: o["sessionAdvice"].clone(),
        prefer_soonest_weekly_reset: o["preferSoonestWeeklyReset"].clone(),
        switch_on_session_reset: o["switchOnSessionReset"].clone(),
        advisor_eligibility: o["advisorEligibility"].clone(),
        ..ManagerOptions::default()
    };
    if let Some(ttls) = o["ttls"].as_array() {
        let ttl = |i: usize| ttls[i].as_f64().unwrap();
        options.session_tracker = Some(crate::session_tracker::SessionTracker::with_ttls(ttl(0), ttl(1)));
    }
    let threshold = if line["threshold"].is_null() { json!(0.98) } else { line["threshold"].clone() };
    manager_with(line["accounts"].clone(), threshold, options)
}

/// Put into the manager what a test wrote by hand.
pub(super) fn write_all(m: &AccountManager, state: &State) {
    for (key, value) in state {
        write(m, key, value);
    }
}

pub(super) fn call(m: &Rc<AccountManager>, line: &Value) -> Outcome {
    let a = Args { m, all: line["args"].as_array().unwrap() };
    let method = line["fn"].as_str().unwrap();
    if let Some(part) = line["on"].as_str() {
        return part_call(&a, part, method);
    }
    // `(exclude, model, advisorModel)` from the first argument on.
    let exclude = a.set(0);
    let asked = Ask { exclude: exclude.as_ref(), model: a.text(1), advisor: a.text(2) };
    let request = |provider: Option<Provider>, session: usize| SelectionRequest {
        exclude: a.set(0).unwrap_or_default(),
        model: a.text(1).map(str::to_string),
        advisor_model: a.text(2).map(str::to_string),
        session_id: a.text(session).map(str::to_string),
        provider: provider.unwrap_or_default(),
        reserve: false,
    };
    match method {
        // ── Selection ──
        "getActiveAccount" => {
            let request = SelectionRequest { reserve: a.at(6)["reserve"] == true, ..request(a.provider(4), 3) };
            value(account_value(m.get_active_account(&request)))
        }
        "pickAlternate" => {
            let request =
                SelectionRequest { reserve: a.at(4)["reserve"] == true, session_id: None, ..request(a.provider(3), 9) };
            value(account_value(m.pick_alternate(&request)))
        }
        "selectActiveAccount" => value(account_value(m.select_active_account())),
        "_pickBestAvailable" => value(account_value(m.pick_best_available(asked))),
        "_selectNext" => value(account_value(m.select_next(asked))),
        "_selectProbe" => value(account_value(m.select_probe(asked))),
        "_pickLeastLoaded" => {
            let purpose = if a.text(3) == Some("decision") { Purpose::Decision } else { Purpose::Placement };
            value(account_value(m.pick_least_loaded(asked, purpose)))
        }
        "_pickLeastLoadedEven" => value(account_value(m.pick_least_loaded_even(asked, false, None))),
        "_pickAdaptive" => value(account_value(m.pick_adaptive(asked, Purpose::Placement))),
        "_bandedCandidates" => {
            value(m.banded_candidates(asked).into_iter().map(|a| account_value(Some(a))).collect::<Vec<_>>())
        }
        "_topPressureBand" => {
            let band = m.top_pressure_band(a.accounts(0), a.text(1));
            value(band.into_iter().map(|a| account_value(Some(a))).collect::<Vec<_>>())
        }
        "_withoutFiveHourSoft" => value(set_value(m.without_five_hour_soft(asked))),
        "_excludeOtherProviders" => value(set_value(m.exclude_other_providers(asked.exclude, a.provider(1).unwrap()))),
        "_setCurrent" => {
            m.set_current(&a.account(0));
            InState
        }
        "setCurrentAccount" => value(m.set_current_account(a.index(0))),
        "_switchOnSessionReset" => {
            m.switch_on_session_reset_to(&a.accounts(0), a.text(1), a.set(2).as_ref(), a.text(3));
            InState
        }
        "previewRouteIndex" => value(json!(m.preview_route_index(a.text(0), a.provider(1).unwrap_or_default()))),
        "currentIndexFor" | "_currentIndexForProvider" => value(json!(m.current_index_for(a.provider(0).unwrap()))),
        "conversationHost" => {
            let provider = a.provider(3).unwrap_or_default();
            value(account_value(m.conversation_host(a.text(0), a.text(1), a.text(2), provider)))
        }
        "switchWindows" => {
            let windows = m.switch_windows(&a.account(0), a.text(1));
            let view = |w: &crate::compact_before_switch::SwitchWindow| json!({"bucket": w.bucket, "utilization": num(w.utilization), "threshold": number(w.threshold)});
            value(windows.iter().map(view).collect::<Vec<_>>())
        }
        "observedGeneration" => value(
            m.observed_generation(a.text(0), a.text(1))
                .map_or(Value::Null, |c| json!({"current": c.current, "pin": c.pin, "bucket": c.bucket})),
        ),
        "confirmStay" => {
            let stamp = a.at(1);
            let carried = stamp.is_object().then(|| ObservedGeneration {
                current: stamp["current"].as_u64(),
                pin: stamp["pin"].as_u64(),
                bucket: stamp["bucket"].as_str().map(str::to_string),
            });
            m.confirm_stay(&a.account(0), carried.as_ref(), a.text(2), a.provider(3));
            InState
        }
        "_currentRolledOver" => value(m.current_rolled_over(&a.account(0), a.text(1))),
        "_pinRolledOver" => value(m.pin_rolled_over(a.text(0).unwrap(), &a.account(1), a.text(2))),
        "_isManualChoice" => value(m.is_manual_choice(&a.account(0), a.provider(1))),
        // ── Availability ──
        "_isAvailable" => value(m.is_available(&a.account(0), a.text(1), a.text(2))),
        "unavailableReason" => {
            let options = a.at(3);
            let query =
                AvailabilityQuery { recheck_family: options["recheckFamily"] == true, named: options["named"] == true };
            value(json!(m.unavailable_reason_for(&a.account(0), a.text(1), a.text(2), query)))
        }
        "_isProbeable" => value(m.is_probeable(&a.account(0))),
        "_routeAllows" => value(m.route_allows(&a.account(0).borrow(), a.text(1))),
        "poolQuotaReadings" => {
            let provider = a.provider(3).unwrap_or_default();
            value(pool(m.pool_quota_readings(&a.account(0), a.text(1), a.text(2), provider)))
        }
        "_isNearQuota" => value(m.is_near_quota(&a.account(0), a.text(1))),
        "_modelWeeklyExhausted" => value(m.model_weekly_exhausted(&a.account(0).borrow(), a.text(1))),
        "_governingWeekly" => value(num(m.governing_weekly(&a.account(0).borrow(), a.text(1)))),
        "_governingWeeklyReset" => value(num(m.governing_weekly_reset(&a.account(0).borrow(), a.text(1)))),
        "_maxUtilization" => value(float(m.max_utilization(&a.account(0).borrow(), a.text(1)))),
        "_weeklyBucketFor" => value(m.weekly_bucket_for(a.text(0))),
        "eligibility" => value(m.eligibility(a.index(0), a.at(1)["manualSwitch"] == true).to_json()),
        "pinListChoice" => value(account_value(m.pin_list_choice(&a.accounts(0), a.text(1), a.text(2)))),
        "thresholdFor" => {
            let account = a.at(1).is_object().then(|| a.account(1));
            value(float(match account {
                Some(account) => m.threshold_for(a.text(0).unwrap(), Some(&account.borrow())),
                None => m.threshold_for(a.text(0).unwrap(), None),
            }))
        }
        "capFor" => value(num(m.cap_for(a.text(0).unwrap(), &a.account(1).borrow()))),
        "capExceeded" => value(json!(m.cap_exceeded(&a.account(0), a.text(1)))),
        "capBars" => {
            let options = a.at(3);
            let query =
                CapQuery { pinned: options["pinned"] == true, recheck_family: options["recheckFamily"] == true };
            value(json!(m.cap_bars(&a.account(0), a.text(1), a.text(2), query)))
        }
        "pinBars" => {
            let provider = a.provider(3).unwrap_or_default();
            value(json!(m.pin_bars(&a.account(0), a.text(1), a.text(2), provider)))
        }
        // ── Pressure ──
        "_rankedReset" => value(float(m.ranked_reset(&a.account(0), a.text(1), a.now(2)))),
        "_rankingReset" => value(num(m.ranking_reset(&a.account(0), a.text(1), a.now(2)))),
        "_deadline" => value(num(m.deadline(&a.account(0), a.float(1), a.now(2)))),
        "_rankedPressures" => {
            let ranks = m.ranked_pressures(&a.accounts(0), a.text(1), a.now(2));
            value(ranks.into_iter().map(float).collect::<Vec<_>>())
        }
        "_belowBandFloor" => value(json!(m.below_band_floor(&a.accounts(0), a.text(1), a.now(2)))),
        "_expiryPressure" => value(num(m.expiry_pressure(&a.account(0), a.text(1), a.now(2)))),
        "_placementPressure" => value(float(m.placement_pressure(&a.account(0), a.text(1), a.now(2)))),
        "_fiveHourFactor" => value(float(m.five_hour_factor(&a.account(0).borrow(), a.now(1)))),
        "_governingWindow" => value(window(&m.governing_window(&a.account(0), a.text(1)))),
        "_accountWindows" => value(json!(
            m.account_windows(&a.account(0))
                .iter()
                .map(|(k, v)| (k.clone(), number(*v)))
                .collect::<serde_json::Map<_, _>>()
        )),
        "_bandSnapshot" => {
            let snapshot = m.band_snapshot(&a.accounts(0), a.text(1), a.now(2));
            let account = |b: &crate::band_decision::BandAccount| {
                json!({"index": b.index, "priority": number(b.priority), "utilization": num(b.utilization),
                    "resetAt": num(b.reset_at), "limit": num(b.limit)})
            };
            value(json!({"now": number(snapshot.now), "enabled": snapshot.enabled,
                "tolerance": number(snapshot.tolerance),
                "accounts": snapshot.accounts.iter().map(account).collect::<Vec<_>>()}))
        }
        // ── Sessions ──
        "recordSession" => {
            m.record_session(a.text(0), a.index(1), a.text(2));
            InState
        }
        "beginSession" => {
            m.begin_session(a.text(0), a.metadata(1).as_ref());
            InState
        }
        "endSession" => {
            m.end_session(a.text(0), a.at(1).as_bool());
            InState
        }
        "recordOutcomeForSession" => {
            m.record_outcome_for_session(a.text(0), a.at(1).as_bool());
            InState
        }
        "setDistributeSessions" => {
            m.set_distribute_sessions(a.at(0), a.at(1)["drain"] != false);
            InState
        }
        "sessionStats" => value(m.session_stats()),
        "drainingCount" => value(json!(m.draining_count())),
        "_isDrainingSession" => value(m.is_draining_session(a.text(0).unwrap())),
        "sessionAccount" => value(session_account(m.session_account(a.text(0), a.now(1)))),
        "sessionAdvice" => value(m.session_advice(a.text(0), a.now(1)).to_json()),
        "noteAdviceCooldown" => value(m.note_advice_cooldown(a.text(0).unwrap(), a.now(1))),
        "setSessionAdvice" => {
            m.set_session_advice(a.at(0));
            InState
        }
        "cordonKeeps" => value(json!({"$set": m.cordon_keeps(a.text(0), a.text(1)).into_iter().collect::<Vec<_>>()})),
        "cordonRemaining" => value(json!(m.cordon_remaining(a.index(0), Some(a.at(1)).filter(|v| v.is_object())))),
        "releasePins" => {
            value(m.release_pins(a.index(0)).map_or(
                Value::Null,
                |r| json!({"name": r.name, "released": r.released, "stillCurrent": r.still_current}),
            ))
        }
        "recordTokenUsage" => {
            m.record_token_usage(a.index(0), a.text(1), a.text(2), a.at(3));
            InState
        }
        // ── Settings ──
        "setRoutes" => {
            m.set_routes(a.at(0));
            InState
        }
        "setExpiryRouting" => {
            m.set_expiry_routing(a.at(0));
            InState
        }
        "setAdaptive" => {
            m.set_adaptive(a.at(0));
            InState
        }
        "setAdvisorEligibility" => {
            m.set_advisor_eligibility(a.at(0));
            InState
        }
        "setPreferSoonestWeeklyReset" => {
            m.set_prefer_soonest_weekly_reset(a.at(0));
            InState
        }
        "setSwitchOnSessionReset" => {
            m.set_switch_on_session_reset(a.at(0));
            InState
        }
        "setRoutePin" => value(match m.set_route_pin(a.text(0).unwrap(), a.index(1)) {
            Ok(()) => json!({"ok": true}),
            Err(reason) => json!({"ok": false, "reason": reason}),
        }),
        "clearRoutePin" => {
            m.clear_route_pin(a.text(0).unwrap());
            InState
        }
        "getRoutePin" => value(account_value(m.get_route_pin(a.text(0).unwrap()))),
        "getRoutes" => value(m.get_routes()),
        "setDisabled" => {
            m.set_disabled(a.index(0), a.at(1) == true);
            InState
        }
        "setCordoned" => {
            m.set_cordoned(a.index(0), a.at(1) == true);
            InState
        }
        "setCreditConfig" => {
            m.set_credit_config(a.index(0), a.at(1).clone());
            InState
        }
        "setRouting" => {
            let r = a.at(1);
            let text = |key: &str| r[key].as_str().map(str::to_string);
            let routing = r.is_object().then(|| RoutingProxy {
                protocol: text("protocol").unwrap(),
                host: text("host").unwrap(),
                port: r["port"].as_u64().unwrap() as u16,
                username: text("username"),
                password: text("password"),
            });
            m.set_routing(a.index(0), routing);
            InState
        }
        "addAccount" => value(m.add_account(a.at(0))),
        "removeAccount" => {
            m.remove_account(a.index(0));
            InState
        }
        "updateAccountTokens" => {
            let t = a.at(1);
            let tokens = Tokens {
                access_token: t["accessToken"].as_str().map(str::to_string),
                refresh_token: t["refreshToken"].as_str().map(str::to_string),
                expires_at: t["expiresAt"].as_f64(),
                refresh_token_expires_at: t["refreshTokenExpiresAt"].as_f64(),
            };
            m.update_account_tokens(a.index(0), &tokens);
            InState
        }
        // ── Readings and holds ──
        "updateQuota" => {
            let mut headers = Headers::new();
            for (name, value) in a.at(1).as_object().into_iter().flatten() {
                headers.set(name, js::string_of(value));
            }
            m.update_quota(a.index(0), &headers, a.text(2), a.at(3).as_u64().map(|s| s as u16));
            InState
        }
        "applyUsageData" => {
            // A failed read has nothing to apply.
            if a.at(1).is_object() && a.at(1).get("error").is_none() {
                m.apply_usage_data(a.index(0), &usage(a.at(1)));
            }
            InState
        }
        "applyCodexUsageData" => {
            if a.at(1).is_object() && a.at(1).get("error").is_none() {
                m.apply_codex_usage_data(a.index(0), &codex_usage(a.at(1)));
                // A real read always has the list; a test may leave it out.
                let listed = a.at(1)["modelBuckets"].is_array();
                m.account(a.index(0)).unwrap().update(|a| a.quota.codex_model_buckets_read &= listed);
            }
            InState
        }
        "applyProfileData" => {
            m.apply_profile_data(a.index(0), a.at(1));
            InState
        }
        "updatePlanMetadata" => {
            m.update_plan_metadata(&a.account(0), a.at(1));
            InState
        }
        "refreshExpiredQuotas" => value(m.refresh_expired_quotas(a.text(0), a.set(1).as_ref(), a.text(2))),
        "sweepExpiredQuotas" => {
            m.sweep_expired_quotas();
            InState
        }
        "_clearExpiredQuotas" => {
            m.clear_expired_quotas(&a.account(0));
            InState
        }
        "markRateLimited" => {
            m.mark_rate_limited(a.index(0), a.float(1).unwrap_or(f64::NAN));
            InState
        }
        "clearRateLimited" => {
            m.clear_rate_limited(a.index(0));
            InState
        }
        "markEntitlementDenied" => {
            let o = a.at(1);
            let refusal = EntitlementRefusal {
                detail: o["detail"].as_str().map(str::to_string),
                epoch: o["epoch"].as_u64(),
                seconds: o["seconds"].as_f64(),
            };
            value(num(m.mark_entitlement_denied(a.index(0), refusal)))
        }
        "clearEntitlementDenied" => {
            m.clear_entitlement_denied(&a.account(0), a.at(1).as_u64().unwrap());
            InState
        }
        "isEntitlementDenied" => value(m.is_entitlement_denied(a.index(0))),
        "markModelDenied" => {
            let o = a.at(2);
            value(num(m.mark_model_denied(a.index(0), a.text(1), o["detail"].as_str(), o["epoch"].as_u64())))
        }
        "clearModelDenied" => {
            m.clear_model_denied(&a.account(0), a.text(1), a.at(2).as_u64().unwrap());
            InState
        }
        "modelDenial" => value(m.model_denial(&a.account(0), a.text(1)).map_or(Value::Null, |d| {
            json!({"model": d.model, "until": num(d.until), "detail": d.detail, "since": number(d.since),
                "count": d.count, "epoch": d.epoch})
        })),
        "markFamilyRefused" => {
            let o = a.at(2);
            let reason = o["reason"].as_str().unwrap_or("not-in-plan");
            value(num(m.mark_family_refused(a.index(0), a.text(1), reason, o["detail"].as_str())))
        }
        "familyRefusal" => value(m.family_refusal(&a.account(0), a.text(1)).map_or(Value::Null, |r| {
            json!({"family": r.family, "model": r.model, "reason": r.reason, "detail": r.detail,
                "since": number(r.since), "count": r.count, "until": num(r.until), "epoch": r.epoch})
        })),
        "markRoutingFailed" => value(num(m.mark_routing_failed(a.index(0), a.float(1)))),
        "markCredentialRejected" => {
            m.mark_credential_rejected(a.index(0), a.text(1).unwrap_or_default());
            InState
        }
        "clearCredentialRejected" => {
            m.clear_credential_rejected(a.index(0));
            InState
        }
        "markRefused" => {
            let r = a.at(1);
            let refusal = AccountRefusal {
                code: r["code"].as_str().unwrap().into(),
                message: r["message"].as_str().unwrap().into(),
                link: r["link"].as_str().map(str::to_string),
            };
            m.mark_refused(&a.account(0), &refusal);
            InState
        }
        "markBillingRejected" => value(num(m.mark_billing_rejected(a.index(0), a.now(1)))),
        "clearBillingRejected" => {
            m.clear_billing_rejected(a.index(0));
            InState
        }
        "isBillingRejected" => value(m.is_billing_rejected(a.index(0), a.now(1))),
        "creditStatus" => value(m.credit_status(&a.account(0), a.now(1)).unwrap_or(Value::Null)),
        "applyBackendQuota" => {
            m.apply_backend_quota(a.index(0), backend(a.at(1)));
            InState
        }
        "pauseAccount" => {
            m.pause_account(a.index(0), a.float(1).unwrap_or(f64::NAN), a.float(2));
            InState
        }
        "isPaused" => value(m.is_paused(a.index(0), a.now(1))),
        "_beginRamp" => {
            m.begin_ramp(&a.account(0));
            InState
        }
        "_rampCap" => value(float(m.ramp_cap(&a.account(0), a.now(1)))),
        "release" => value(num(m.release(a.index(0), a.at(1)["successful"] != false))),
        "beginActivity" => {
            m.begin_activity(a.index(0));
            InState
        }
        "endActivity" => {
            m.end_activity(a.index(0));
            InState
        }
        // ── For display and the disk ──
        "getStatus" => value(m.get_status(a.at(0)["sessionDetail"] == true)),
        "getQuotaSummary" => value(m.get_quota_summary()),
        "onExtraUsage" => value(m.on_extra_usage(a.index(0))),
        "fallbackTier" => value(json!(m.fallback_tier(&a.account(0), a.text(1), a.text(2)).map(FallbackTier::as_str))),
        "adaptiveStats" => value(m.adaptive_stats(a.text(0), a.provider(1))),
        "_adaptiveStatsFor" => value(m.adaptive_stats_for(a.text(0), a.provider(1).unwrap(), &a.accounts(2))),
        "exportQuotaState" => value(saved(m)),
        "restoreQuotaState" => {
            m.restore_quota_state(a.at(0));
            InState
        }
        "exportAffinityState" => value(m.export_affinity_state()),
        "restoreAffinityState" => {
            m.restore_affinity_state(a.at(0));
            InState
        }
        "sampleQuotaSeries" => value(m.sample_quota_series(a.now(0))),
        "fleetForecastStatus" => value(m.fleet_forecast_status(a.now(0)).map_or(Value::Null, |f| f.to_json())),
        "fleetTimelineStatus" => value(m.fleet_timeline_status(a.now(0)).unwrap_or(Value::Null)),
        other => panic!("no such method: {other}"),
    }
}

/// A function without a manager. A reader of usage gives a typed reading, compared as such: then the sample's own output
/// is what comes back.
pub(super) fn pure(line: &Value) -> Value {
    let (given, options, out) = (&line["args"][0], &line["args"][1], &line["out"]);
    let color = options["color"] == true;
    let alike = |same: bool, read: String| if same { out.clone() } else { json!(read) };
    match line["fn"].as_str().unwrap() {
        "normalizeUsagePayload" => {
            let read = normalize_usage_payload(given, options["now"].as_f64().unwrap());
            alike(read == usage(out), format!("{read:?}"))
        }
        "normalizeCodexUsagePayload" => {
            let read = normalize_codex_usage_payload(given);
            alike(read == codex_usage(out), format!("{read:?}"))
        }
        "normalizeSpend" => {
            let read = normalize_spend(given);
            alike(read == spend(out), format!("{read:?}"))
        }
        "renderStatus" => {
            json!(render_status(given, RenderOptions { color, now: options["now"].as_f64().unwrap() }))
        }
        "unavailableLine" => json!(unavailable_line(given, Paint { color })),
        other => panic!("no such function: {other}"),
    }
}

/// A call on a part the manager holds.
fn part_call(a: &Args<'_>, part: &str, method: &str) -> Outcome {
    let m = a.m;
    let mut tracker = m.session_tracker.borrow_mut();
    match (part, method) {
        ("sessionTracker", "recentRequestsFor") => value(json!(tracker.recent_requests_for(a.index(0), a.now(1)))),
        ("sessionTracker", "activeCountFor") => value(json!(tracker.active_count_for(a.index(0), a.now(1)))),
        ("sessionTracker", "noteRouted") => {
            tracker.note_routed(a.at(0).as_i64(), a.now(1));
            InState
        }
        ("sessionTracker", "touch") => {
            tracker.touch(a.text(0), a.at(1).as_i64(), a.text(2), a.now(3));
            InState
        }
        ("sessionTracker", "beginRequest") => {
            tracker.begin_request(a.text(0), a.now(1), a.metadata(2).as_ref());
            InState
        }
        ("sessionTracker", "recordTokens") => {
            tracker.record_tokens(a.text(0), a.text(1), a.at(2), a.now(3));
            InState
        }
        ("sessionTracker", "refsFor") => {
            tracker.refs_for(a.text(0), a.text(1).unwrap(), a.at(2) == true, a.now(3));
            InState
        }
        ("sessionTracker", "pinnedAccount") => {
            value(json!(tracker.pinned_account(a.text(0), a.text(1).unwrap(), a.now(2))))
        }
        ("sessionTracker", "pinnedAccounts") => value(json!(tracker.pinned_accounts(a.text(0), a.now(1)))),
        ("sessionTracker", "knowsSession") => value(tracker.knows_session(a.text(0), a.now(1))),
        ("sessionTracker", "livePins") => {
            let pin =
                |(id, bucket, idx): &(String, String, i64)| json!({"sessionId": id, "bucket": bucket, "idx": idx});
            value(tracker.live_pins(a.now(0)).iter().map(pin).collect::<Vec<_>>())
        }
        ("sessionTracker", "stats") => value(tracker.stats(a.now(0), a.at(1)["detail"] == true)),
        ("sessionTracker", "recordThreadMessage") => {
            tracker.record_thread_message(a.text(0), a.text(1).unwrap(), a.text(2), a.now(3));
            InState
        }
        ("sessionTracker", "threadOwner") => {
            let owner = tracker.thread_owner(a.text(0), a.text(1), a.now(2));
            value(owner.map_or(Value::Null, |(key, conversation)| json!({"key": key, "conversation": conversation})))
        }
        // Its rows are the sessions of the state.
        ("sessionTracker", "conversationsOf") => InState,
        ("sessionPins", "set") => value(m.session_pins.borrow_mut().set(a.text(0).unwrap(), a.text(1), a.now(2))),
        ("sessionPins", "get") => value(json!(m.session_pins.borrow_mut().get(a.text(0), a.now(1)))),
        ("sessionPins", "rename") => {
            m.session_pins.borrow_mut().rename(a.text(0).unwrap(), a.text(1).unwrap());
            InState
        }
        ("burnRateLearner", "observeUtilization") => {
            let used = a.float(2).unwrap();
            m.burn_rate_learner.borrow_mut().observe_utilization(a.index(0), a.text(1).unwrap(), used, a.now(3));
            InState
        }
        ("burnRateLearner", "reserve") => {
            value(float(m.burn_rate_learner.borrow().reserve(a.index(0), a.text(1).unwrap())))
        }
        ("burnRateLearner", "learnedRate") => {
            value(num(m.burn_rate_learner.borrow().learned_rate(a.index(0), a.text(1).unwrap())))
        }
        ("concurrencyLearner", "cap") => value(float(m.concurrency_learner.borrow().cap(a.index(0)))),
        ("concurrencyLearner", "restore") => {
            m.concurrency_learner.borrow_mut().restore(a.index(0), a.at(1));
            InState
        }
        ("quotaSeries", "all" | "samples") => InState,
        other => panic!("no such method: {other:?}"),
    }
}
