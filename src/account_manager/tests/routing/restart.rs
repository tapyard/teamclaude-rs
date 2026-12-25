//! After a restart with the saved state every decision is the one an uninterrupted process makes
//! (`test/affinity-restart-model.test.js`), but for two things the saved state does not hold: load is saved by the minute,
//! and a roll held for another account is not saved.

use super::*;

const MODES: [&str; 3] = ["load", "even", "adaptive"];
const CONVERSATIONS: [&str; 3] = ["c0", "c1", "c2"];
const SEEDS: u32 = 40;
const PLANTS: usize = 20;
const OPUS: Option<&str> = Some("claude-opus-5");

struct Window {
    id: Id,
    used: f64,
    reset: f64,
}

struct Story {
    start: f64,
    initial: Vec<Window>,
    steps: Vec<Step>,
}

fn story(seed: u32) -> Story {
    let r = &mut Rand::new(seed);
    let int = |r: &mut Rand, lo: f64, hi: f64| lo + (r.next() * (hi - lo + 1.0)).floor();
    let hundredths = |r: &mut Rand, most: f64| js::round(r.next() * most) / 100.0;
    let ids: &[Id] = if seed % 2 == 1 { &['a', 'b', 'c'] } else { &['a', 'b'] };
    let start = date::utc(2026, 11, 21, 12, 0, 0, 0) + int(r, 0.0, MIN - 1.0);
    let initial = ids
        .iter()
        .map(|&id| Window {
            id,
            used: hundredths(r, 90.0),
            reset: start + int(r, 2.0, 160.0) * H + int(r, 0.0, H - 1.0),
        })
        .collect();
    let mut at = start;
    let steps = (0..40)
        .map(|_| {
            at += int(r, 1.0, 30.0) * SEC;
            let kind = r.next();
            let id = |r: &mut Rand| ids[int(r, 0.0, ids.len() as f64 - 1.0) as usize];
            let step = if kind < 0.6 {
                request(CONVERSATIONS[int(r, 0.0, 2.0) as usize], Model::Opus)
            } else if kind < 0.7 {
                usage(id(r), hundredths(r, 97.0), None)
            } else if kind < 0.82 {
                roll(id(r), false)
            } else {
                let long = r.next() < 0.1;
                at += if long { int(r, 61.0, 70.0) } else { int(r, 1.0, 20.0) } * MIN;
                Step::default()
            };
            Step { at, ..step }
        })
        .collect();
    Story { start, initial, steps }
}

/// The requests routed lately, as the tracker holds them.
type Routed = Vec<(f64, Id)>;

/// One run of a story, by step.
#[derive(Default)]
struct Told {
    decisions: IndexMap<usize, Option<Id>>,
    pins: HashMap<usize, Option<Id>>,
    loads: HashMap<usize, Vec<(Id, usize)>>,
    /// Conversations with a roll held that the saved state would lose, after each step.
    holds: Vec<HashSet<&'static str>>,
    windows: HashMap<usize, Routed>,
    routed: Routed,
}

/// Changes to a run at one of its steps, which is then the last.
#[derive(Clone, Copy, Default)]
struct Replay<'a> {
    at: Option<usize>,
    /// Put these routed requests in place of the restored ones.
    window: Option<&'a Routed>,
    /// Send the request of the step to another account.
    planted: Option<usize>,
}

fn name_of(m: &AccountManager, index: i64) -> Option<Id> {
    m.account(index).as_ref().and_then(id_of)
}

fn index_of(m: &AccountManager, id: Id) -> i64 {
    m.list().iter().find(|a| id_of(a) == Some(id)).unwrap().index()
}

/// The accounts in another order after a restart: nothing may go by position.
fn entries(story: &Story, order: usize) -> Value {
    let mut entries: Vec<Value> = story
        .initial
        .iter()
        .map(|w| {
            json!({"id": w.id, "name": w.id, "type": "oauth", "accessToken": format!("synthetic-{}", w.id),
                "expiresAt": story.start + 30.0 * 24.0 * H})
        })
        .collect();
    let n = entries.len();
    entries.rotate_left(order % n);
    if (order / n) % 2 == 1 {
        entries.reverse();
    }
    entries.into()
}

fn serve(m: &AccountManager, c: &str, planted: bool) -> Option<Id> {
    let carried = m.observed_generation(Some(c), OPUS);
    m.begin_session(Some(c), None);
    let request =
        SelectionRequest { model: OPUS.map(str::to_string), session_id: Some(c.into()), ..Default::default() };
    let mut account = m.get_active_account(&request);
    if let Some(chosen) = account.clone().filter(|_| planted) {
        account = m.list().into_iter().find(|a| *a != chosen).or(account);
    }
    if let Some(account) = &account {
        m.record_session(Some(c), account.index(), OPUS);
        m.confirm_stay(account, carried.as_ref(), Some(c), Some(Provider::Anthropic));
    }
    m.end_session(Some(c), None);
    account.as_ref().and_then(id_of)
}

/// Whether the conversation has something in its readings that the state file leaves out.
fn holds_unsaved(m: &AccountManager, c: &str) -> bool {
    let tracker = m.session_tracker.borrow();
    let Some(s) = tracker.sessions.get(c) else { return false };
    s.refs.iter().any(|(bucket, obs)| {
        let obs = obs.borrow();
        obs.unescaped.is_some() || s.pins.get(bucket).map(|pin| pin.idx) != obs.idx
    })
}

fn pinned(m: &AccountManager, c: &str, now: f64) -> Option<Id> {
    let tracker = m.session_tracker.borrow();
    let s = tracker.sessions.get(c).filter(|s| s.in_flight > 0 || now - s.last_seen <= KNOWN_TTL)?;
    name_of(m, s.pins.get("unified7d")?.idx)
}

fn tell(story: &Story, mode: &str, restore_after: Option<usize>, replay: Replay<'_>) -> Told {
    let _quiet = console::capture();
    let clock = freeze(story.start);
    let manager = |order| {
        let options = ManagerOptions {
            distribute_sessions: if mode == "even" { json!(true) } else { json!(mode) },
            expiry_routing: json!({"enabled": true, "preempt": true}),
            ..ManagerOptions::default()
        };
        manager_with(entries(story, order), json!(0.98), options)
    };
    let mut m = manager(0);
    for w in &story.initial {
        let account = m.account(index_of(&m, w.id)).unwrap();
        set_quota(&account, json!({"unified7d": w.used, "unified7dReset": w.reset}));
        account.update(|a| a.probing = false);
    }
    let mut told = Told::default();
    for (i, step) in story.steps.iter().enumerate() {
        clock.set(step.at);
        let quota = |change: &dyn Fn(&mut Quota)| {
            m.account(index_of(&m, step.id.unwrap())).unwrap().update(|a| change(&mut a.quota));
        };
        match step.op {
            Op::Request => {
                let c = step.c.unwrap();
                if let Some(window) = replay.window.filter(|_| replay.at == Some(i)) {
                    let routed = window.iter().map(|(at, id)| (*at, index_of(&m, *id))).collect();
                    m.session_tracker.borrow_mut().set_routed(routed);
                }
                let mut ids: Vec<Id> = m.list().iter().filter_map(id_of).collect();
                ids.sort_unstable();
                let load = |id: Id| m.session_tracker.borrow_mut().recent_requests_for(index_of(&m, id), step.at);
                told.loads.insert(i, ids.iter().map(|id| (*id, load(*id))).collect());
                told.pins.insert(i, pinned(&m, c, step.at));
                let routed =
                    m.session_tracker.borrow().routed().iter().map(|(at, idx)| (*at, *idx)).collect::<Vec<_>>();
                told.windows.insert(i, routed.into_iter().map(|(at, idx)| (at, name_of(&m, idx).unwrap())).collect());
                let id = serve(&m, c, replay.planted == Some(i));
                told.decisions.insert(i, id);
                told.routed.extend(id.map(|id| (step.at, id)));
            }
            Op::Usage => quota(&|q| q.unified_7d = step.u7d),
            Op::Roll => quota(&|q| {
                q.unified_7d = Some(0.0);
                // `null + WEEK` is a week after the epoch.
                q.unified_7d_reset = Some(q.unified_7d_reset.unwrap_or(0.0) + WEEK);
            }),
            _ => {}
        }
        if restore_after.is_none() {
            told.holds.push(CONVERSATIONS.into_iter().filter(|c| holds_unsaved(&m, c)).collect());
        }
        if restore_after == Some(i) {
            let saved = |v: Value| js::parse(&js::stringify(&v)).unwrap();
            let (quota, affinity) = (saved(m.export_quota_state()), saved(m.export_affinity_state()));
            m = manager(i);
            m.restore_quota_state(&quota);
            m.restore_affinity_state(&affinity);
        }
        if replay.at == Some(i) {
            break;
        }
    }
    told
}

/// Whether the loads differ by requests at the edge of the load window alone: a restored one counts to the end of its
/// minute.
fn minute_edge(routed: &Routed, restored_at: f64, now: f64, u: &[(Id, usize)], r: &[(Id, usize)]) -> bool {
    let cutoff = now - LOAD_WINDOW;
    let edge = |id: Id| {
        let counts = |at: f64| {
            at <= restored_at
                && at >= restored_at - LOAD_WINDOW
                && at < cutoff
                && ((at / MIN).floor() * MIN + MIN - 1.0).min(restored_at) >= cutoff
        };
        routed.iter().filter(|(at, to)| *to == id && counts(*at)).count()
    };
    let more: Vec<_> = u.iter().zip(r).filter(|((_, u), (_, r))| u != r).collect();
    !more.is_empty() && more.iter().all(|((id, u), (_, r))| *r == u + edge(*id))
}

#[derive(Debug, PartialEq, Eq)]
enum Divergence {
    None,
    MinuteEdge,
    UnsavedHold,
    Unexplained(String),
}

/// How the run restored after step `k` differs from the uninterrupted one, at the first decision that does; and loads that
/// differ without a reason.
fn diverges(
    story: &Story,
    mode: &str,
    k: usize,
    u: &Told,
    r: &Told,
    planted: Option<usize>,
) -> (Divergence, Option<String>) {
    let restored_at = story.steps[k].at;
    let mut loads_only = None;
    for (&i, decision) in u.decisions.iter().filter(|(i, _)| **i > k) {
        let step = &story.steps[i];
        let Some(restored) = r.decisions.get(&i) else { break };
        let (u_loads, r_loads) = (&u.loads[&i], &r.loads[&i]);
        let edge = u_loads != r_loads && minute_edge(&u.routed, restored_at, step.at, u_loads, r_loads);
        let told = || {
            format!(
                "{mode}: restored after {k}, step {i} of {:?}: {decision:?} {u_loads:?}, restored {restored:?} {r_loads:?}",
                step.c
            )
        };
        if decision == restored {
            if u_loads != r_loads && !edge && loads_only.is_none() {
                loads_only = Some(told());
            }
            continue;
        }
        if edge {
            // The uninterrupted window in place of the restored one has to undo the difference.
            let replay = Replay { at: Some(i), window: Some(&u.windows[&i]), planted };
            if tell(story, mode, Some(k), replay).decisions[&i] == *decision {
                return (Divergence::MinuteEdge, loads_only);
            }
        }
        if (u_loads == r_loads || edge) && u.holds[k].contains(step.c.unwrap()) {
            let pin = r.pins[&i];
            // Without its roll the conversation stays where it is.
            if pin.is_some() && pin == u.pins[&i] && *restored == pin && decision.is_some() {
                return (Divergence::UnsavedHold, loads_only);
            }
        }
        return (Divergence::Unexplained(told()), loads_only);
    }
    (Divergence::None, loads_only)
}

// js: affinity-restart-model.test.js:246
#[test]
fn after_a_restart_every_decision_is_the_uninterrupted_one() {
    std::thread::scope(|scope| {
        for mode in MODES {
            scope.spawn(move || {
                let mut moves = 0;
                for seed in 1..=SEEDS {
                    let story = story(seed);
                    let u = tell(&story, mode, None, Replay::default());
                    let mut last: HashMap<&str, Option<Id>> = HashMap::new();
                    for (i, id) in &u.decisions {
                        let before = last.insert(story.steps[*i].c.unwrap(), *id);
                        moves += usize::from(before.is_some_and(|before| before != *id));
                    }
                    for k in 0..story.steps.len() - 1 {
                        let r = tell(&story, mode, Some(k), Replay::default());
                        let (divergence, loads) = diverges(&story, mode, k, &u, &r, None);
                        assert!(!matches!(divergence, Divergence::Unexplained(_)), "seed {seed}: {divergence:?}");
                        assert_eq!(loads, None, "seed {seed}");
                    }
                }
                assert!(moves > 0, "{mode}: no story moved a conversation");
            });
        }
    });
}

/// The two reasons above do not excuse everything: a wrong move planted where a load differs by the minute is found.
// js: affinity-restart-model.test.js:291
#[test]
fn a_planted_move_is_not_excused() {
    for mode in MODES {
        let mut planted = 0;
        'stories: for seed in 1..=SEEDS {
            let story = story(seed);
            let u = tell(&story, mode, None, Replay::default());
            for k in 0..story.steps.len() - 1 {
                if planted >= PLANTS {
                    break 'stories;
                }
                let r = tell(&story, mode, Some(k), Replay::default());
                let after = || u.decisions.iter().filter(|(i, _)| **i > k);
                let at = after().find(|(i, d)| {
                    let same = d.is_some() && u.pins[*i] == **d && r.pins[*i] == **d && r.decisions[*i] == **d;
                    let (restored_at, now) = (story.steps[k].at, story.steps[**i].at);
                    same && minute_edge(&u.routed, restored_at, now, &u.loads[*i], &r.loads[*i])
                });
                let Some((&at, _)) = at else { continue };
                if after().any(|(i, d)| *i < at && r.decisions[i] != *d) {
                    continue;
                }
                planted += 1;
                let moved = tell(&story, mode, Some(k), Replay { planted: Some(at), ..Replay::default() });
                let (divergence, _) = diverges(&story, mode, k, &u, &moved, Some(at));
                assert!(
                    matches!(divergence, Divergence::Unexplained(_)),
                    "{mode} seed {seed}, {k}, {at}: {divergence:?}"
                );
            }
        }
        assert!(planted > 0, "{mode}: nowhere to plant a move");
    }
}
