//! The configurations a history is played under (`DIMENSIONS`, `coveringArray`): few rows, in which every two settings meet
//! at every two of their values.

use super::*;

/// One configuration.
#[derive(Clone, Debug, Default)]
pub(super) struct Row {
    pub name: String,
    pub dist: &'static str,
    /// The `expiryRouting` block, `Null` when it is not written.
    pub expiry: Value,
    pub soonest: bool,
    pub session_reset: bool,
    pub persist: bool,
    pub threshold: Value,
    pub routes: Option<&'static str>,
    pub advisor: Option<&'static str>,
    pub ramp: Option<&'static str>,
}

const DIMENSIONS: [(&str, &[&str]); 12] = [
    (
        "dist",
        &["off", "even", "load", "adaptive", "adaptive-pressure", "adaptive-pressure-5h", "adaptive-pressure-soft"],
    ),
    ("expiry", &["absent", "written-off", "on"]),
    ("tolerance", &["1", "1.5", "3"]),
    ("preempt", &["true", "false"]),
    ("reclaim", &["0", "24", "24-across"]),
    ("soonest", &["false", "true"]),
    ("sessionReset", &["true", "false"]),
    ("persist", &["false", "true"]),
    ("threshold", &["0.98", "per-bucket"]),
    ("routes", &["fable", "layered"]),
    ("advisorEligibility", &["none", "strict", "prefer"]),
    ("stormRamp", &["default", "off", "tuned", "malformed"]),
];
const EXPIRY: usize = 1;
/// Settings that mean something only with `expiry` on.
const EXPIRY_ONLY: [usize; 3] = [2, 3, 4];
/// Added to rows that were there before them, so that those rows keep their other settings.
const GROWN: [usize; 2] = [10, 11];

/// One value per dimension; `None` where the setting is not written.
pub(super) type Cell = [Option<&'static str>; 12];

/// The settings of a cell in place of the defaults.
pub(super) fn cell(settings: &[(&str, &'static str)]) -> Cell {
    let mut cell: Cell = [None; 12];
    let defaults = [
        ("dist", "off"),
        ("expiry", "absent"),
        ("soonest", "false"),
        ("sessionReset", "true"),
        ("persist", "false"),
        ("threshold", "0.98"),
    ];
    for (name, value) in defaults.iter().chain(settings) {
        cell[DIMENSIONS.iter().position(|(d, _)| d == name).unwrap()] = Some(value);
    }
    cell
}

fn expiry_on(
    tolerance: &'static str,
    preempt: &'static str,
    reclaim: &'static str,
) -> [(&'static str, &'static str); 4] {
    [("expiry", "on"), ("tolerance", tolerance), ("preempt", preempt), ("reclaim", reclaim)]
}

/// A cell with expiry routing on.
pub(super) fn cell_on(
    settings: &[(&'static str, &'static str)],
    tolerance: &'static str,
    preempt: &'static str,
    reclaim: &'static str,
) -> Cell {
    let on = expiry_on(tolerance, preempt, reclaim);
    cell(&settings.iter().copied().chain(on).collect::<Vec<_>>())
}

/// The configurations people run.
pub(super) fn profiles() -> Vec<(&'static str, Cell)> {
    vec![
        ("defaults", cell(&[])),
        ("even", cell(&[("dist", "even")])),
        ("adaptive-persist", cell(&[("dist", "adaptive"), ("persist", "true")])),
        ("pressure-scoring", cell_on(&[("dist", "adaptive-pressure")], "3", "false", "0")),
        ("expiry-preempt", cell_on(&[("dist", "even")], "1.5", "true", "0")),
        ("reclaim", cell_on(&[("dist", "adaptive")], "3", "true", "24")),
        ("load", cell(&[("dist", "load")])),
        ("soonest-reset", cell(&[("soonest", "true")])),
        ("no-session-reset-switch", cell(&[("sessionReset", "false")])),
    ]
}

type Pair = (usize, &'static str, usize, &'static str);

fn all_pairs(dims: &[usize]) -> IndexSet<Pair> {
    let mut out = IndexSet::new();
    for (i, &a) in dims.iter().enumerate() {
        for &b in &dims[i + 1..] {
            for va in DIMENSIONS[a].1 {
                for vb in DIMENSIONS[b].1 {
                    let needs_on = EXPIRY_ONLY.contains(&a) || EXPIRY_ONLY.contains(&b);
                    let off = |d: usize, v: &str| d == EXPIRY && v != "on";
                    if !(needs_on && (off(a, va) || off(b, vb))) {
                        out.insert((a, *va, b, *vb));
                    }
                }
            }
        }
    }
    out
}

fn pairs_of(cell: &Cell, dims: &[usize]) -> Vec<Pair> {
    let set: Vec<(usize, &str)> = dims.iter().filter_map(|&d| Some((d, cell[d]?))).collect();
    let pair = |(i, a): (usize, &(usize, &'static str))| {
        set[i + 1..].iter().map(move |b| (a.0, a.1, b.0, b.1)).collect::<Vec<_>>()
    };
    set.iter().enumerate().flat_map(pair).collect()
}

fn gain(cell: &Cell, dims: &[usize], missing: &IndexSet<Pair>) -> usize {
    pairs_of(cell, dims).iter().filter(|pair| missing.contains(*pair)).count()
}

/// The first value of the most gain.
fn best_value(cell: &Cell, d: usize, dims: &[usize], missing: &IndexSet<Pair>) -> &'static str {
    let mut best = (DIMENSIONS[d].1[0], None);
    for &value in DIMENSIONS[d].1 {
        let mut with = *cell;
        with[d] = Some(value);
        let gain = gain(&with, dims, missing);
        if best.1.is_none_or(|most| gain > most) {
            best = (value, Some(gain));
        }
    }
    best.0
}

fn build(first: &Pair, dims: &[usize], missing: &IndexSet<Pair>) -> Cell {
    let mut cell: Cell = [None; 12];
    cell[first.0] = Some(first.1);
    cell[first.2] = Some(first.3);
    if EXPIRY_ONLY.iter().any(|&d| cell[d].is_some()) {
        cell[EXPIRY] = Some("on");
    }
    for &d in dims {
        if cell[d].is_none() && (!EXPIRY_ONLY.contains(&d) || cell[EXPIRY] == Some("on")) {
            cell[d] = Some(best_value(&cell, d, dims, missing));
        }
    }
    cell
}

fn fill(rows: &mut Vec<Cell>, dims: &[usize], missing: &mut IndexSet<Pair>) {
    while !missing.is_empty() {
        let mut best: Option<(Cell, usize)> = None;
        for first in missing.iter().take(24) {
            let cell = build(first, dims, missing);
            let gain = gain(&cell, dims, missing);
            if best.is_none_or(|(_, most)| gain > most) {
                best = Some((cell, gain));
            }
        }
        let (cell, _) = best.unwrap();
        for pair in pairs_of(&cell, dims) {
            missing.shift_remove(&pair);
        }
        rows.push(cell);
    }
}

pub(super) fn covering_array(seeds: &[Cell]) -> Vec<Cell> {
    let mut dims: Vec<usize> = (0..DIMENSIONS.len()).filter(|d| !GROWN.contains(d)).collect();
    let mut missing = all_pairs(&dims);
    let mut rows = seeds.to_vec();
    for row in &rows {
        for pair in pairs_of(row, &dims) {
            missing.shift_remove(&pair);
        }
    }
    fill(&mut rows, &dims, &mut missing);
    for grown in GROWN {
        let covered = all_pairs(&dims);
        dims.push(grown);
        dims.sort_unstable();
        missing = all_pairs(&dims);
        missing.retain(|pair| !covered.contains(pair));
        for row in &mut rows[seeds.len()..] {
            row[grown] = Some(best_value(row, grown, &dims, &missing));
            for pair in pairs_of(row, &dims) {
                missing.shift_remove(&pair);
            }
        }
        fill(&mut rows, &dims, &mut missing);
    }
    rows
}

pub(super) fn to_row(cell: Cell, profile: Option<&str>) -> Row {
    let of = |name: &str| cell[DIMENSIONS.iter().position(|(d, _)| *d == name).unwrap()];
    let is = |name: &str, value: &str| of(name) == Some(value);
    let expiry = match of("expiry") {
        Some("written-off") => json!({"enabled": false, "tolerance": 3, "preempt": false, "reclaimHours": 24}),
        Some("on") => {
            let mut on = json!({"enabled": true, "tolerance": of("tolerance").unwrap().parse::<f64>().unwrap(),
                "preempt": is("preempt", "true"), "reclaimHours": if is("reclaim", "0") { 0 } else { 24 }});
            if is("reclaim", "24-across") {
                on["reclaimAcrossOrganizations"] = json!(true);
            }
            on
        }
        _ => Value::Null,
    };
    let settings: Vec<String> =
        DIMENSIONS.iter().zip(cell).filter_map(|((d, _), value)| Some(format!("{d}={}", value?))).collect();
    let profile = profile.map_or_else(String::new, |p| format!("[{p}] "));
    Row {
        name: format!("{profile}{}", settings.join(" ")),
        dist: of("dist").unwrap(),
        expiry,
        soonest: is("soonest", "true"),
        session_reset: is("sessionReset", "true"),
        persist: is("persist", "true"),
        threshold: if is("threshold", "0.98") { json!(0.98) } else { json!({"default": 0.98, "unified7d": 0.85}) },
        routes: of("routes"),
        advisor: of("advisorEligibility"),
        ramp: of("stormRamp"),
    }
}

/// Every row the histories are played under.
pub(super) fn rows() -> Vec<Row> {
    let profiles = profiles();
    let seeds: Vec<Cell> = profiles.iter().map(|(_, cell)| *cell).collect();
    let mut cells = covering_array(&seeds);
    cells.push(cell_on(&[("dist", "load")], "1.5", "true", "0"));
    let name = |cell: &Cell| profiles.iter().find(|(_, c)| c == cell).map(|(name, _)| *name);
    cells.iter().map(|cell| to_row(*cell, name(cell))).collect()
}

impl Row {
    pub fn expiry(&self) -> Expiry {
        let e = &self.expiry;
        Expiry {
            enabled: e["enabled"] == true,
            tolerance: e["tolerance"].as_f64().map_or(1.5, |t| t.max(1.0)),
            preempt: e["preempt"].as_bool().unwrap_or(true),
            reclaim_hours: e["reclaimHours"].as_f64().unwrap_or(0.0),
            across: e["reclaimAcrossOrganizations"] == true,
        }
    }

    /// Whether the rows' requests declare an advisor, and how it is read.
    pub fn advisor_mode(&self) -> Option<&'static str> {
        match self.advisor {
            Some("default" | "strict") => Some("strict"),
            Some("prefer") => Some("prefer"),
            _ => None,
        }
    }

    fn ramp_settings(&self) -> Value {
        match self.ramp {
            Some("off") => json!({"enabled": false}),
            Some("tuned") => json!({"startConc": 2, "stepConc": 1, "stepMs": 1000, "windowMs": 60000}),
            Some("malformed") => json!({"startConc": 0, "stepMs": "250"}),
            _ => Value::Null,
        }
    }

    /// Whether storm control is on, and at how many requests at once it starts.
    pub fn ramp(&self) -> (bool, usize) {
        let raw = self.ramp_settings();
        (raw["enabled"] != false, raw["startConc"].as_u64().filter(|n| *n > 0).unwrap_or(1) as usize)
    }

    pub fn routes_of(&self, history: &History) -> Vec<RouteDef> {
        if self.routes == Some("layered") {
            return history.tables[0].clone();
        }
        let ids = history.fable_route.iter();
        ids.map(|ids| RouteDef {
            name: "fable",
            globs: vec!["*fable*"],
            accounts: Some(ids.iter().map(Id::to_string).collect()),
        })
        .collect()
    }

    pub fn options(&self, routes: &[RouteDef]) -> ManagerOptions {
        let adaptive = match self.dist {
            "adaptive-pressure" => json!({"scoring": "pressure"}),
            "adaptive-pressure-5h" => json!({"scoring": "pressure", "pressureFiveHour": true}),
            "adaptive-pressure-soft" => json!({"scoring": "pressure", "fiveHourSoftMargin": 0.15}),
            _ => Value::Null,
        };
        let year = Some(365.0 * 24.0 * H);
        ManagerOptions {
            distribute_sessions: match self.dist {
                "off" => json!(false),
                "even" => json!(true),
                "load" => json!("load"),
                _ => json!("adaptive"),
            },
            adaptive: validate_adaptive_config(&adaptive).unwrap(),
            expiry_routing: self.expiry.clone(),
            prefer_soonest_weekly_reset: json!(self.soonest),
            switch_on_session_reset: json!(self.session_reset),
            routes: route_table(routes),
            advisor_eligibility: self.advisor.filter(|a| *a == "strict" || *a == "prefer").into(),
            ramp: self.ramp_settings(),
            family_stale_ms: year,
            status_stale_ms: year,
            throttle_probe_floor_ms: Some(60_000.0),
            ..ManagerOptions::default()
        }
    }
}

pub(super) fn route_table(routes: &[RouteDef]) -> Value {
    routes.iter().map(|r| json!({"name": r.name, "match": r.globs, "accounts": r.accounts})).collect()
}
