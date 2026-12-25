//! Which rows of the table of rollover transitions a request takes (`test-helpers/routing-rollover.js`).

use super::invariants::{Kind, View};
use super::*;

/// What the marks remember between the requests of one history.
#[derive(Default)]
pub(super) struct Marks {
    moves: HashMap<String, usize>,
    resets: HashMap<String, Option<f64>>,
    reclaimed: HashMap<String, (Id, Option<f64>)>,
}

/// Conditions of a reclaim that kept a pin where it was, by the row that is about them.
const REASONS: [(&str, &[&str]); 4] = [
    ("RC-window", &["no deadline ahead", "deadline outside the window"]),
    ("RC-priority", &["another priority"]),
    ("RC-org", &["not known to share an organization"]),
    ("RC-soft", &["held off by fiveHourSoftMargin"]),
];

impl Marks {
    /// The rows this event takes, given the invariants that held on it.
    pub fn take(&mut self, event: &Event<'_>, v: Option<&View<'_>>, ok: &Held, row: &Row) -> Vec<String> {
        let mut out = Vec::new();
        let mut took = |id: &str, taken: bool| {
            if taken {
                out.push(id.to_string());
            }
        };
        let ok = |id: &str| ok.contains(id);
        if let Event::Restart { .. } = event {
            took("PIN-restart-nopersist", ok("U6"));
            return out;
        }
        let (Event::Request(ctx), Some(v)) = (event, v) else { return out };
        if ctx.failover.is_some() || !ctx.plain() {
            return out;
        }
        let fed = |id: Id| &v.world.fed[&id];
        let (ex, model, d) = (&v.ex, ctx.model, ctx.d);
        let dist = row.dist != "off";
        let reclaim = ex.enabled && ex.reclaim_hours > 0.0;
        let moved = |q: Id| d.is_some_and(|d| d != q);
        let ramps = row.ramp != Some("off");
        if let Kind::Rolled(q) = v.kind {
            let stays = d == Some(q) && ok("O29");
            took("RO-roll", moved(q) && (ok("O15") || ok("O5") || ok("O6")));
            took("RO-outband", ok("O15"));
            took("RO-noelig", stays && v.av.iter().all(|a| a.id == q));
            took(&format!("RO-rerank-{}", row.dist), stays && v.av.iter().any(|a| a.id != q));
            took("RO-move-even", moved(q) && ok("O5"));
            took("RO-move-load", moved(q) && ok("O6"));
            took("RA-move", moved(q) && ok("O27") && ramps);
        }
        took("RO-return-settled", ctx.pin_returned && ok("O28"));
        took("RO-restored-held", ctx.pin_held && ok("O28"));
        took("RO-cost", ok("O26"));
        took("PIN-idle", ctx.revived && ok("G1"));
        if let Some(p) = v.p.filter(|_| dist && ctx.tagged) {
            let pin = fed(p);
            took("RO-blocked", v.reason(pin).is_some() && d != Some(p) && ok("U2"));
            took("RO-outranked", v.reason(pin).is_none() && v.outranked(pin) && ok("U3"));
            let reset = pin.governing(model).reset;
            let at = format!("{}|{:?}|{model:?}|{p}", ctx.life, ctx.c);
            let n = self.moves.entry(format!("{at}|{reset:?}")).or_default();
            *n += usize::from(ok("O26"));
            let kept = v.kind == Kind::Pin(p) && d == Some(p) && ok("O1");
            took("RO-handback", ok("O26") && *n == 2);
            took("RO-handback-once", kept && *n >= 2);
            let rolled = self.resets.insert(at, reset).is_some_and(|seen| seen != reset);
            took(
                "RO-preempt-off",
                ex.enabled && !ex.preempt && matches!(v.kind, Kind::Pin(q) if d == Some(q)) && ok("O1") && rolled,
            );
        }
        if let Kind::Pin(q) = v.kind {
            took("RO-stay", ex.enabled && ex.preempt && d == Some(q) && ok("O1"));
        }
        if let Some(cur) = ctx.cur.filter(|cur| !dist && v.world.fed.contains_key(cur)) {
            took("CU-roll", ctx.cur_rolled && ok("O25"));
            let reset = fed(cur).governing(model).reset;
            let at = format!("{}|{cur}|{model:?}", ctx.life);
            let rolled = self.resets.insert(at, reset).is_some_and(|seen| seen != reset);
            took("CU-preempt-off", ex.enabled && !ex.preempt && d == Some(cur) && ok("O2") && rolled);
        }
        if let Kind::Pin(q) = v.kind {
            let pin = fed(q);
            let inside = v.in_band(&v.band, pin);
            took("RC-off", ex.enabled && !reclaim && inside == Some(false) && d == Some(q) && ok("O1"));
            if reclaim {
                took("RC-inband", inside == Some(true) && d == Some(q) && ok("O1"));
                let whys: Vec<_> = v.av.iter().filter(|a| a.id != q).filter_map(|a| v.reclaimable(pin, a)).collect();
                for (id, reasons) in REASONS {
                    let named = reasons.iter().any(|reason| whys.contains(reason));
                    took(id, inside == Some(false) && ok("O11") && named);
                }
                let at = format!("{}|{:?}|{model:?}", ctx.life, ctx.c);
                if let Some((to, reset)) = self.reclaimed.get(&at).filter(|(to, _)| v.p == Some(*to)) {
                    let rolled = fed(*to).governing(model).reset != *reset;
                    took("RC-a-rolls", rolled && (ok("O11") || ok("O1")));
                }
                if let Some(d) = d.filter(|_| moved(q) && ok("O11")) {
                    let to = fed(d);
                    took("RC-move", true);
                    took("RC-across", ex.across && (to.org.is_none() || to.org != pin.org));
                    took("RA-reclaim", ok("O27") && ramps);
                    self.reclaimed.insert(at, (d, to.governing(model).reset));
                }
            }
        }
        if let Kind::Cordon(q) = v.kind {
            took("RC-cordon", reclaim && d == Some(q) && ok("U1"));
        }
        took("RA-cursor", !dist && ok("O27") && ramps);
        took("RA-off", !ramps && ok("O27"));
        took("RA-malformed", row.ramp == Some("malformed") && ok("O27"));
        out
    }
}
