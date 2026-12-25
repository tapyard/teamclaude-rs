//! The sample's own tests of the manager, by file and line. A case that also asks the status renderer or a reader of usage
//! is here when `record.mjs` writes those calls down too; `pack.mjs` reads the lists below and builds the fixture.

use super::*;

/// Where two results differ, whatever the order of their keys: random pools check that.
fn differs(node: &Value, rust: &Value) -> Option<String> {
    if node == rust {
        return None;
    }
    match (node, rust) {
        (Value::Object(a), Value::Object(b)) => {
            let keys: IndexSet<&String> = a.keys().chain(b.keys()).collect();
            keys.into_iter().find_map(|key| {
                let part = |map: &serde_json::Map<String, Value>| map.get(key).cloned().unwrap_or(Value::Null);
                differs(&part(a), &part(b)).map(|found| format!(".{key}{found}"))
            })
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            a.iter().zip(b).enumerate().find_map(|(i, (x, y))| differs(x, y).map(|found| format!("[{i}]{found}")))
        }
        _ => {
            let (a, b) = (stringify(node), stringify(rust));
            (a != b).then(|| format!(":\n    node {a}\n    rust {b}"))
        }
    }
}

/// Replay one case; how many calls it made.
fn replay_case(case: &Value) -> Result<usize, String> {
    let printed = console::capture();
    let clock = crate::clock::freeze(0.0);
    let mut managers: HashMap<u64, (Rc<AccountManager>, Expected)> = HashMap::new();
    let (mut calls, mut seen) = (0, 0);
    for (step, line) in case["lines"].as_array().unwrap().iter().enumerate() {
        clock.set(line["now"].as_f64().unwrap());
        if text(line, "op") == Some("pure") {
            calls += 1;
            let out = calls::pure(line);
            if let Some(found) = differs(&line["out"], &out) {
                return Err(format!("{}\n  operation {step} {}\n  out{found}", case["title"], line["fn"]));
            }
            continue;
        }
        let id = line["m"].as_u64().unwrap();
        let mut found = None;
        match text(line, "op").unwrap() {
            "new" => {
                managers.insert(id, (calls::construct(line), Expected::default()));
            }
            "set" => {
                let written = line["state"].as_object().unwrap().clone().into_iter().collect();
                calls::write_all(&managers[&id].0, &written);
            }
            "series" => {
                let series = QuotaSeries::from_json(&line["series"]);
                managers[&id].0.quota_series.replace(series);
            }
            _ => {
                calls += 1;
                if let calls::Outcome::Value(out) = calls::call(&managers[&id].0, line) {
                    found = differs(&calls::normal_sets(&line["out"]), &out).map(|found| format!("out{found}"));
                }
            }
        }
        let (m, expected) = managers.get_mut(&id).unwrap();
        expected.change(&line["state"]);
        let lines = printed.lines();
        let log = json!(lines[seen..]);
        seen = lines.len();
        if line.get("log").is_some() {
            found = found.or_else(|| difference("log", &line["log"], &log));
        }
        if let Some(found) = found.or_else(|| expected.differs(m)) {
            return Err(format!("{}\n  operation {step} {}\n  {found}", case["title"], told(line)));
        }
    }
    Ok(calls)
}

/// Replay the cases of one test file of the sample at these lines, all of them recorded and each with something to check.
#[track_caller]
fn replays(file: &str, lines: &[u64]) {
    let mut wrong = Vec::new();
    let mut replayed = std::collections::BTreeSet::new();
    let given = std::env::var_os("TC_CASES").map(std::path::PathBuf::from);
    for case in open(&given.unwrap_or_else(|| fixture("sample-cases.jsonl.gz"))).lines() {
        let case = case.unwrap();
        // Without parsing the cases of every other file.
        if !case.starts_with(&format!("{{\"file\":\"{file}\"")) {
            continue;
        }
        let case = js::parse(&case).unwrap();
        let line = case["line"].as_u64().unwrap();
        if !lines.contains(&line) {
            continue;
        }
        match replay_case(&case) {
            Ok(0) => wrong.push(format!("{file}:{line} calls nothing")),
            Ok(_) => _ = replayed.insert(line),
            Err(found) => wrong.push(format!("{file}:{line} {found}")),
        }
    }
    let missing: Vec<_> = lines.iter().filter(|line| !replayed.contains(line)).collect();
    assert!(wrong.is_empty() && missing.is_empty(), "{}\nnot replayed: {missing:?}", wrong.join("\n"));
}

// js: account-cordon.test.js:115
// js: account-cordon.test.js:131
// js: account-cordon.test.js:148
// js: account-cordon.test.js:159
// js: account-cordon.test.js:211
#[test]
fn account_cordon() {
    replays("account-cordon.test.js", &[115, 131, 148, 159, 211]);
}

// js: account-disable.test.js:9
// js: account-disable.test.js:15
// js: account-disable.test.js:47
// js: account-disable.test.js:52
#[test]
fn account_disable() {
    replays("account-disable.test.js", &[9, 15, 47, 52]);
}

// js: account-ends-at.test.js:84
// js: account-ends-at.test.js:126
// js: account-ends-at.test.js:147
// js: account-ends-at.test.js:159
// js: account-ends-at.test.js:168
// js: account-ends-at.test.js:189
// js: account-ends-at.test.js:197
// js: account-ends-at.test.js:219
// js: account-ends-at.test.js:226
// js: account-ends-at.test.js:238
// js: account-ends-at.test.js:263
// js: account-ends-at.test.js:285
// js: account-ends-at.test.js:303
// js: account-ends-at.test.js:314
// js: account-ends-at.test.js:442
// js: account-ends-at.test.js:479
#[test]
fn account_ends_at() {
    replays(
        "account-ends-at.test.js",
        &[84, 126, 147, 159, 168, 189, 197, 219, 226, 238, 263, 285, 303, 314, 442, 479],
    );
}

// js: account-error-recovery.test.js:17
// js: account-error-recovery.test.js:25
// js: account-error-recovery.test.js:30
#[test]
fn account_error_recovery() {
    replays("account-error-recovery.test.js", &[17, 25, 30]);
}

// js: account-max-spend.test.js:44
// js: account-max-spend.test.js:109
// js: account-max-spend.test.js:226
// js: account-max-spend.test.js:246
#[test]
fn account_max_spend() {
    replays("account-max-spend.test.js", &[44, 109, 226, 246]);
}

// js: account-max-usage.test.js:127
// js: account-max-usage.test.js:139
// js: account-max-usage.test.js:150
// js: account-max-usage.test.js:171
// js: account-max-usage.test.js:189
// js: account-max-usage.test.js:242
// js: account-max-usage.test.js:266
#[test]
fn account_max_usage() {
    replays("account-max-usage.test.js", &[127, 139, 150, 171, 189, 242, 266]);
}

// js: account-refusal.test.js:282
// js: account-refusal.test.js:309
// js: account-refusal.test.js:389
// js: account-refusal.test.js:398
// js: account-refusal.test.js:409
// js: account-refusal.test.js:417
// js: account-refusal.test.js:425
#[test]
fn account_refusal() {
    replays("account-refusal.test.js", &[282, 309, 389, 398, 409, 417, 425]);
}

// js: account-release.test.js:32
// js: account-release.test.js:43
// js: account-release.test.js:56
// js: account-release.test.js:65
// js: account-release.test.js:71
#[test]
fn account_release() {
    replays("account-release.test.js", &[32, 43, 56, 65, 71]);
}

// js: account-routing-manager.test.js:73
#[test]
fn account_routing_manager() {
    replays("account-routing-manager.test.js", &[73]);
}

// js: adaptive-distribution.test.js:72
// js: adaptive-distribution.test.js:80
// js: adaptive-distribution.test.js:91
// js: adaptive-distribution.test.js:102
// js: adaptive-distribution.test.js:117
// js: adaptive-distribution.test.js:128
// js: adaptive-distribution.test.js:137
// js: adaptive-distribution.test.js:157
// js: adaptive-distribution.test.js:173
// js: adaptive-distribution.test.js:189
// js: adaptive-distribution.test.js:218
// js: adaptive-distribution.test.js:232
// js: adaptive-distribution.test.js:246
// js: adaptive-distribution.test.js:257
// js: adaptive-distribution.test.js:322
// js: adaptive-distribution.test.js:335
// js: adaptive-distribution.test.js:346
// js: adaptive-distribution.test.js:355
// js: adaptive-distribution.test.js:430
// js: adaptive-distribution.test.js:440
// js: adaptive-distribution.test.js:447
// js: adaptive-distribution.test.js:459
// js: adaptive-distribution.test.js:465
// js: adaptive-distribution.test.js:496
// js: adaptive-distribution.test.js:507
// js: adaptive-distribution.test.js:515
// js: adaptive-distribution.test.js:529
// js: adaptive-distribution.test.js:547
// js: adaptive-distribution.test.js:570
// js: adaptive-distribution.test.js:609
// js: adaptive-distribution.test.js:668
// js: adaptive-distribution.test.js:684
// js: adaptive-distribution.test.js:696
// js: adaptive-distribution.test.js:710
// js: adaptive-distribution.test.js:720
// js: adaptive-distribution.test.js:729
// js: adaptive-distribution.test.js:741
#[test]
fn adaptive_distribution() {
    replays(
        "adaptive-distribution.test.js",
        &[
            72, 80, 91, 102, 117, 128, 137, 157, 173, 189, 218, 232, 246, 257, 322, 335, 346, 355, 430, 440, 447, 459,
            465, 496, 507, 515, 529, 547, 570, 609, 668, 684, 696, 710, 720, 729, 741,
        ],
    );
}

// js: adaptive-five-hour-soft-margin.test.js:46
// js: adaptive-five-hour-soft-margin.test.js:53
// js: adaptive-five-hour-soft-margin.test.js:60
// js: adaptive-five-hour-soft-margin.test.js:70
// js: adaptive-five-hour-soft-margin.test.js:81
// js: adaptive-five-hour-soft-margin.test.js:90
// js: adaptive-five-hour-soft-margin.test.js:97
// js: adaptive-five-hour-soft-margin.test.js:104
#[test]
fn adaptive_five_hour_soft_margin() {
    replays("adaptive-five-hour-soft-margin.test.js", &[46, 53, 60, 70, 81, 90, 97, 104]);
}

// js: adaptive-pressure-five-hour.test.js:64
// js: adaptive-pressure-five-hour.test.js:72
// js: adaptive-pressure-five-hour.test.js:80
// js: adaptive-pressure-five-hour.test.js:89
// js: adaptive-pressure-five-hour.test.js:104
#[test]
fn adaptive_pressure_five_hour() {
    replays("adaptive-pressure-five-hour.test.js", &[64, 72, 80, 89, 104]);
}

// js: adaptive-pressure.test.js:113
// js: adaptive-pressure.test.js:122
// js: adaptive-pressure.test.js:131
// js: adaptive-pressure.test.js:145
// js: adaptive-pressure.test.js:156
// js: adaptive-pressure.test.js:170
// js: adaptive-pressure.test.js:182
// js: adaptive-pressure.test.js:196
// js: adaptive-pressure.test.js:213
// js: adaptive-pressure.test.js:221
// js: adaptive-pressure.test.js:233
// js: adaptive-pressure.test.js:242
// js: adaptive-pressure.test.js:268
// js: adaptive-pressure.test.js:278
// js: adaptive-pressure.test.js:288
// js: adaptive-pressure.test.js:314
// js: adaptive-pressure.test.js:325
// js: adaptive-pressure.test.js:348
// js: adaptive-pressure.test.js:363
#[test]
fn adaptive_pressure() {
    replays(
        "adaptive-pressure.test.js",
        &[113, 122, 131, 145, 156, 170, 182, 196, 213, 221, 233, 242, 268, 278, 288, 314, 325, 348, 363],
    );
}

// js: advisor-eligibility.test.js:68
// js: advisor-eligibility.test.js:78
// js: advisor-eligibility.test.js:100
// js: advisor-eligibility.test.js:111
// js: advisor-eligibility.test.js:118
// js: advisor-eligibility.test.js:129
// js: advisor-eligibility.test.js:145
// js: advisor-eligibility.test.js:163
// js: advisor-eligibility.test.js:181
// js: advisor-eligibility.test.js:198
// js: advisor-eligibility.test.js:207
// js: advisor-eligibility.test.js:218
// js: advisor-eligibility.test.js:230
// js: advisor-eligibility.test.js:240
// js: advisor-eligibility.test.js:253
// js: advisor-eligibility.test.js:267
// js: advisor-eligibility.test.js:284
#[test]
fn advisor_eligibility() {
    replays(
        "advisor-eligibility.test.js",
        &[68, 78, 100, 111, 118, 129, 145, 163, 181, 198, 207, 218, 230, 240, 253, 267, 284],
    );
}

// js: advisor-routing.test.js:69
// js: advisor-routing.test.js:81
// js: advisor-routing.test.js:88
// js: advisor-routing.test.js:97
// js: advisor-routing.test.js:105
#[test]
fn advisor_routing() {
    replays("advisor-routing.test.js", &[69, 81, 88, 97, 105]);
}

// js: affinity-persistence.test.js:60
// js: affinity-persistence.test.js:257
// js: affinity-persistence.test.js:283
// js: affinity-persistence.test.js:329
// js: affinity-persistence.test.js:348
// js: affinity-persistence.test.js:365
// js: affinity-persistence.test.js:415
// js: affinity-persistence.test.js:437
// js: affinity-persistence.test.js:461
#[test]
fn affinity_persistence() {
    replays("affinity-persistence.test.js", &[60, 257, 283, 329, 348, 365, 415, 437, 461]);
}

// js: after-resets.test.js:100
#[test]
fn after_resets() {
    replays("after-resets.test.js", &[100]);
}

// js: apikey-401-cooldown.test.js:39
// js: apikey-401-cooldown.test.js:136
// js: apikey-401-cooldown.test.js:176
#[test]
fn apikey_401_cooldown() {
    replays("apikey-401-cooldown.test.js", &[39, 136, 176]);
}

// js: billing-hold.test.js:163
#[test]
fn billing_hold() {
    replays("billing-hold.test.js", &[163]);
}

// js: claude-session-window.test.js:402
// js: claude-session-window.test.js:442
// js: claude-session-window.test.js:483
// js: claude-session-window.test.js:530
#[test]
fn claude_session_window() {
    replays("claude-session-window.test.js", &[402, 442, 483, 530]);
}

// js: codex-model-unsupported.test.js:270
#[test]
fn codex_model_unsupported() {
    replays("codex-model-unsupported.test.js", &[270]);
}

// js: codex-reset-credits.test.js:1007
// js: codex-reset-credits.test.js:1021
#[test]
fn codex_reset_credits() {
    replays("codex-reset-credits.test.js", &[1007, 1021]);
}

// js: compact-before-switch.test.js:198
// js: compact-before-switch.test.js:236
// js: compact-before-switch.test.js:256
// js: compact-before-switch.test.js:274
#[test]
fn compact_before_switch() {
    replays("compact-before-switch.test.js", &[198, 236, 256, 274]);
}

// js: entitlement-quarantine.test.js:15
// js: entitlement-quarantine.test.js:131
#[test]
fn entitlement_quarantine() {
    replays("entitlement-quarantine.test.js", &[15, 131]);
}

// js: entitlement-reason.test.js:29
// js: entitlement-reason.test.js:36
// js: entitlement-reason.test.js:56
// js: entitlement-reason.test.js:64
#[test]
fn entitlement_reason() {
    replays("entitlement-reason.test.js", &[29, 36, 56, 64]);
}

// js: even-placement-order.test.js:212
// js: even-placement-order.test.js:227
#[test]
fn even_placement_order() {
    replays("even-placement-order.test.js", &[212, 227]);
}

// js: expiry-pressure.test.js:55
// js: expiry-pressure.test.js:69
// js: expiry-pressure.test.js:80
// js: expiry-pressure.test.js:88
// js: expiry-pressure.test.js:158
// js: expiry-pressure.test.js:225
// js: expiry-pressure.test.js:248
// js: expiry-pressure.test.js:299
// js: expiry-pressure.test.js:303
// js: expiry-pressure.test.js:307
// js: expiry-pressure.test.js:353
// js: expiry-pressure.test.js:369
// js: expiry-pressure.test.js:381
// js: expiry-pressure.test.js:389
// js: expiry-pressure.test.js:405
// js: expiry-pressure.test.js:417
// js: expiry-pressure.test.js:434
// js: expiry-pressure.test.js:445
// js: expiry-pressure.test.js:459
// js: expiry-pressure.test.js:470
// js: expiry-pressure.test.js:491
// js: expiry-pressure.test.js:513
// js: expiry-pressure.test.js:534
// js: expiry-pressure.test.js:575
// js: expiry-pressure.test.js:594
// js: expiry-pressure.test.js:636
// js: expiry-pressure.test.js:651
// js: expiry-pressure.test.js:710
// js: expiry-pressure.test.js:735
// js: expiry-pressure.test.js:753
// js: expiry-pressure.test.js:773
// js: expiry-pressure.test.js:790
// js: expiry-pressure.test.js:831
// js: expiry-pressure.test.js:844
// js: expiry-pressure.test.js:856
// js: expiry-pressure.test.js:876
// js: expiry-pressure.test.js:902
// js: expiry-pressure.test.js:925
// js: expiry-pressure.test.js:947
// js: expiry-pressure.test.js:969
// js: expiry-pressure.test.js:1011
// js: expiry-pressure.test.js:1048
// js: expiry-pressure.test.js:1096
// js: expiry-pressure.test.js:1139
// js: expiry-pressure.test.js:1192
// js: expiry-pressure.test.js:1231
// js: expiry-pressure.test.js:1270
// js: expiry-pressure.test.js:1303
// js: expiry-pressure.test.js:1325
// js: expiry-pressure.test.js:1346
// js: expiry-pressure.test.js:1373
// js: expiry-pressure.test.js:1389
// js: expiry-pressure.test.js:1413
// js: expiry-pressure.test.js:1431
// js: expiry-pressure.test.js:1460
// js: expiry-pressure.test.js:1495
// js: expiry-pressure.test.js:1523
// js: expiry-pressure.test.js:1559
// js: expiry-pressure.test.js:1573
#[test]
fn expiry_pressure() {
    replays(
        "expiry-pressure.test.js",
        &[
            55, 69, 80, 88, 158, 225, 248, 299, 303, 307, 353, 369, 381, 389, 405, 417, 434, 445, 459, 470, 491, 513,
            534, 575, 594, 636, 651, 710, 735, 753, 773, 790, 831, 844, 856, 876, 902, 925, 947, 969, 1011, 1048, 1096,
            1139, 1192, 1231, 1270, 1303, 1325, 1346, 1373, 1389, 1413, 1431, 1460, 1495, 1523, 1559, 1573,
        ],
    );
}

// js: expiry-reclaim.test.js:82
// js: expiry-reclaim.test.js:92
// js: expiry-reclaim.test.js:98
// js: expiry-reclaim.test.js:119
// js: expiry-reclaim.test.js:127
// js: expiry-reclaim.test.js:138
// js: expiry-reclaim.test.js:146
// js: expiry-reclaim.test.js:160
// js: expiry-reclaim.test.js:175
// js: expiry-reclaim.test.js:189
// js: expiry-reclaim.test.js:205
// js: expiry-reclaim.test.js:215
// js: expiry-reclaim.test.js:235
// js: expiry-reclaim.test.js:244
// js: expiry-reclaim.test.js:255
// js: expiry-reclaim.test.js:267
// js: expiry-reclaim.test.js:286
// js: expiry-reclaim.test.js:302
// js: expiry-reclaim.test.js:311
// js: expiry-reclaim.test.js:321
// js: expiry-reclaim.test.js:338
// js: expiry-reclaim.test.js:348
// js: expiry-reclaim.test.js:357
// js: expiry-reclaim.test.js:372
// js: expiry-reclaim.test.js:381
#[test]
fn expiry_reclaim() {
    replays(
        "expiry-reclaim.test.js",
        &[
            82, 92, 98, 119, 127, 138, 146, 160, 175, 189, 205, 215, 235, 244, 255, 267, 286, 302, 311, 321, 338, 348,
            357, 372, 381,
        ],
    );
}

// js: expiry-rollover.test.js:78
// js: expiry-rollover.test.js:86
// js: expiry-rollover.test.js:99
// js: expiry-rollover.test.js:115
// js: expiry-rollover.test.js:133
// js: expiry-rollover.test.js:148
// js: expiry-rollover.test.js:180
// js: expiry-rollover.test.js:199
// js: expiry-rollover.test.js:226
// js: expiry-rollover.test.js:243
// js: expiry-rollover.test.js:256
// js: expiry-rollover.test.js:271
// js: expiry-rollover.test.js:278
// js: expiry-rollover.test.js:289
// js: expiry-rollover.test.js:301
// js: expiry-rollover.test.js:318
// js: expiry-rollover.test.js:344
// js: expiry-rollover.test.js:361
// js: expiry-rollover.test.js:386
// js: expiry-rollover.test.js:425
// js: expiry-rollover.test.js:439
// js: expiry-rollover.test.js:472
// js: expiry-rollover.test.js:489
// js: expiry-rollover.test.js:505
// js: expiry-rollover.test.js:529
// js: expiry-rollover.test.js:579
// js: expiry-rollover.test.js:601
// js: expiry-rollover.test.js:628
// js: expiry-rollover.test.js:647
// js: expiry-rollover.test.js:678
// js: expiry-rollover.test.js:708
// js: expiry-rollover.test.js:774
// js: expiry-rollover.test.js:791
// js: expiry-rollover.test.js:810
// js: expiry-rollover.test.js:837
// js: expiry-rollover.test.js:852
// js: expiry-rollover.test.js:875
// js: expiry-rollover.test.js:897
// js: expiry-rollover.test.js:951
// js: expiry-rollover.test.js:967
// js: expiry-rollover.test.js:993
// js: expiry-rollover.test.js:1011
// js: expiry-rollover.test.js:1033
// js: expiry-rollover.test.js:1054
// js: expiry-rollover.test.js:1072
// js: expiry-rollover.test.js:1097
// js: expiry-rollover.test.js:1122
// js: expiry-rollover.test.js:1161
// js: expiry-rollover.test.js:1199
// js: expiry-rollover.test.js:1237
// js: expiry-rollover.test.js:1272
// js: expiry-rollover.test.js:1302
// js: expiry-rollover.test.js:1340
// js: expiry-rollover.test.js:1374
// js: expiry-rollover.test.js:1413
// js: expiry-rollover.test.js:1439
// js: expiry-rollover.test.js:1470
// js: expiry-rollover.test.js:1500
// js: expiry-rollover.test.js:1530
// js: expiry-rollover.test.js:1553
// js: expiry-rollover.test.js:1584
// js: expiry-rollover.test.js:1623
// js: expiry-rollover.test.js:1661
// js: expiry-rollover.test.js:1706
// js: expiry-rollover.test.js:1731
// js: expiry-rollover.test.js:1780
// js: expiry-rollover.test.js:1832
// js: expiry-rollover.test.js:1862
// js: expiry-rollover.test.js:1891
// js: expiry-rollover.test.js:1919
// js: expiry-rollover.test.js:1941
// js: expiry-rollover.test.js:1974
// js: expiry-rollover.test.js:2043
// js: expiry-rollover.test.js:2084
// js: expiry-rollover.test.js:2121
// js: expiry-rollover.test.js:2153
// js: expiry-rollover.test.js:2191
// js: expiry-rollover.test.js:2218
// js: expiry-rollover.test.js:2270
// js: expiry-rollover.test.js:2283
// js: expiry-rollover.test.js:2299
// js: expiry-rollover.test.js:2324
// js: expiry-rollover.test.js:2345
// js: expiry-rollover.test.js:2377
// js: expiry-rollover.test.js:2401
// js: expiry-rollover.test.js:2428
// js: expiry-rollover.test.js:2467
// js: expiry-rollover.test.js:2486
// js: expiry-rollover.test.js:2521
// js: expiry-rollover.test.js:2540
// js: expiry-rollover.test.js:2559
// js: expiry-rollover.test.js:2608
// js: expiry-rollover.test.js:2627
// js: expiry-rollover.test.js:2646
// js: expiry-rollover.test.js:2667
// js: expiry-rollover.test.js:2678
// js: expiry-rollover.test.js:2694
// js: expiry-rollover.test.js:2720
// js: expiry-rollover.test.js:2746
// js: expiry-rollover.test.js:2758
// js: expiry-rollover.test.js:2786
// js: expiry-rollover.test.js:2810
// js: expiry-rollover.test.js:2928
// js: expiry-rollover.test.js:2958
// js: expiry-rollover.test.js:2981
// js: expiry-rollover.test.js:3014
// js: expiry-rollover.test.js:3050
// js: expiry-rollover.test.js:3076
// js: expiry-rollover.test.js:3110
// js: expiry-rollover.test.js:3138
// js: expiry-rollover.test.js:3181
#[test]
fn expiry_rollover() {
    replays(
        "expiry-rollover.test.js",
        &[
            78, 86, 99, 115, 133, 148, 180, 199, 226, 243, 256, 271, 278, 289, 301, 318, 344, 361, 386, 425, 439, 472,
            489, 505, 529, 579, 601, 628, 647, 678, 708, 774, 791, 810, 837, 852, 875, 897, 951, 967, 993, 1011, 1033,
            1054, 1072, 1097, 1122, 1161, 1199, 1237, 1272, 1302, 1340, 1374, 1413, 1439, 1470, 1500, 1530, 1553, 1584,
            1623, 1661, 1706, 1731, 1780, 1832, 1862, 1891, 1919, 1941, 1974, 2043, 2084, 2121, 2153, 2191, 2218, 2270,
            2283, 2299, 2324, 2345, 2377, 2401, 2428, 2467, 2486, 2521, 2540, 2559, 2608, 2627, 2646, 2667, 2678, 2694,
            2720, 2746, 2758, 2786, 2810, 2928, 2958, 2981, 3014, 3050, 3076, 3110, 3138, 3181,
        ],
    );
}

// js: expiry-routing-config.test.js:60
// js: expiry-routing-config.test.js:69
// js: expiry-routing-config.test.js:78
#[test]
fn expiry_routing_config() {
    replays("expiry-routing-config.test.js", &[60, 69, 78]);
}

// js: extra-usage-contract.test.js:28
// js: extra-usage-contract.test.js:39
// js: extra-usage-contract.test.js:54
// js: extra-usage-contract.test.js:72
// js: extra-usage-contract.test.js:79
// js: extra-usage-contract.test.js:92
// js: extra-usage-contract.test.js:108
// js: extra-usage-contract.test.js:122
// js: extra-usage-contract.test.js:137
// js: extra-usage-contract.test.js:167
// js: extra-usage-contract.test.js:187
// js: extra-usage-contract.test.js:207
// js: extra-usage-contract.test.js:220
// js: extra-usage-contract.test.js:232
#[test]
fn extra_usage_contract() {
    replays("extra-usage-contract.test.js", &[28, 39, 54, 72, 79, 92, 108, 122, 137, 167, 187, 207, 220, 232]);
}

// js: extra-usage-fallback.test.js:47
// js: extra-usage-fallback.test.js:56
// js: extra-usage-fallback.test.js:62
// js: extra-usage-fallback.test.js:80
// js: extra-usage-fallback.test.js:100
// js: extra-usage-fallback.test.js:115
// js: extra-usage-fallback.test.js:124
// js: extra-usage-fallback.test.js:148
// js: extra-usage-fallback.test.js:163
// js: extra-usage-fallback.test.js:175
// js: extra-usage-fallback.test.js:182
// js: extra-usage-fallback.test.js:190
// js: extra-usage-fallback.test.js:201
// js: extra-usage-fallback.test.js:211
// js: extra-usage-fallback.test.js:225
// js: extra-usage-fallback.test.js:237
// js: extra-usage-fallback.test.js:245
// js: extra-usage-fallback.test.js:258
// js: extra-usage-fallback.test.js:268
// js: extra-usage-fallback.test.js:276
// js: extra-usage-fallback.test.js:284
// js: extra-usage-fallback.test.js:292
// js: extra-usage-fallback.test.js:301
// js: extra-usage-fallback.test.js:311
// js: extra-usage-fallback.test.js:323
// js: extra-usage-fallback.test.js:346
// js: extra-usage-fallback.test.js:356
// js: extra-usage-fallback.test.js:367
// js: extra-usage-fallback.test.js:379
// js: extra-usage-fallback.test.js:397
// js: extra-usage-fallback.test.js:407
// js: extra-usage-fallback.test.js:439
// js: extra-usage-fallback.test.js:463
// js: extra-usage-fallback.test.js:474
// js: extra-usage-fallback.test.js:632
// js: extra-usage-fallback.test.js:654
// js: extra-usage-fallback.test.js:667
#[test]
fn extra_usage_fallback() {
    replays(
        "extra-usage-fallback.test.js",
        &[
            47, 56, 62, 80, 100, 115, 124, 148, 163, 175, 182, 190, 201, 211, 225, 237, 245, 268, 276, 284, 292, 301,
            311, 323, 346, 356, 367, 379, 397, 407, 439, 463, 474, 632, 654, 667,
        ],
    );
}

// js: extra-usage-priority.test.js:33
// js: extra-usage-priority.test.js:54
// js: extra-usage-priority.test.js:73
// js: extra-usage-priority.test.js:81
// js: extra-usage-priority.test.js:90
// js: extra-usage-priority.test.js:116
// js: extra-usage-priority.test.js:146
// js: extra-usage-priority.test.js:159
// js: extra-usage-priority.test.js:185
// js: extra-usage-priority.test.js:203
// js: extra-usage-priority.test.js:213
// js: extra-usage-priority.test.js:239
// js: extra-usage-priority.test.js:264
// js: extra-usage-priority.test.js:296
// js: extra-usage-priority.test.js:312
// js: extra-usage-priority.test.js:328
// js: extra-usage-priority.test.js:362
// js: extra-usage-priority.test.js:392
// js: extra-usage-priority.test.js:416
// js: extra-usage-priority.test.js:422
// js: extra-usage-priority.test.js:440
// js: extra-usage-priority.test.js:460
// js: extra-usage-priority.test.js:466
// js: extra-usage-priority.test.js:485
// js: extra-usage-priority.test.js:513
// js: extra-usage-priority.test.js:539
// js: extra-usage-priority.test.js:571
// js: extra-usage-priority.test.js:587
// js: extra-usage-priority.test.js:603
// js: extra-usage-priority.test.js:634
// js: extra-usage-priority.test.js:661
// js: extra-usage-priority.test.js:690
// js: extra-usage-priority.test.js:713
// js: extra-usage-priority.test.js:737
// js: extra-usage-priority.test.js:748
#[test]
fn extra_usage_priority() {
    replays(
        "extra-usage-priority.test.js",
        &[
            33, 54, 73, 81, 90, 116, 146, 159, 185, 203, 213, 239, 264, 296, 312, 328, 362, 392, 416, 422, 440, 460,
            466, 485, 513, 539, 571, 587, 603, 634, 661, 690, 713, 737, 748,
        ],
    );
}

// js: fable-retry-keeps-cursor.test.js:23
// js: fable-retry-keeps-cursor.test.js:46
// js: fable-retry-keeps-cursor.test.js:56
#[test]
fn fable_retry_keeps_cursor() {
    replays("fable-retry-keeps-cursor.test.js", &[23, 46, 56]);
}

// js: family-scoped-cursor.test.js:47
// js: family-scoped-cursor.test.js:58
// js: family-scoped-cursor.test.js:68
// js: family-scoped-cursor.test.js:85
// js: family-scoped-cursor.test.js:103
// js: family-scoped-cursor.test.js:114
// js: family-scoped-cursor.test.js:132
// js: family-scoped-cursor.test.js:146
// js: family-scoped-cursor.test.js:159
#[test]
fn family_scoped_cursor() {
    replays("family-scoped-cursor.test.js", &[47, 58, 68, 85, 103, 114, 132, 146, 159]);
}

// js: load-distribution.test.js:65
// js: load-distribution.test.js:77
// js: load-distribution.test.js:89
// js: load-distribution.test.js:100
// js: load-distribution.test.js:107
#[test]
fn load_distribution() {
    replays("load-distribution.test.js", &[65, 77, 89, 100, 107]);
}

// js: local-ai-routing.test.js:28
// js: local-ai-routing.test.js:35
// js: local-ai-routing.test.js:45
// js: local-ai-routing.test.js:53
// js: local-ai-routing.test.js:59
// js: local-ai-routing.test.js:66
// js: local-ai-routing.test.js:72
// js: local-ai-routing.test.js:87
// js: local-ai-routing.test.js:100
#[test]
fn local_ai_routing() {
    replays("local-ai-routing.test.js", &[28, 35, 45, 53, 59, 66, 72, 87, 100]);
}

// js: long-lived-account.test.js:121
// js: long-lived-account.test.js:130
#[test]
fn long_lived_account() {
    replays("long-lived-account.test.js", &[121, 130]);
}

// js: manual-switch-priority.test.js:16
// js: manual-switch-priority.test.js:26
// js: manual-switch-priority.test.js:33
// js: manual-switch-priority.test.js:44
// js: manual-switch-priority.test.js:52
// js: manual-switch-priority.test.js:63
// js: manual-switch-priority.test.js:72
// js: manual-switch-priority.test.js:80
// js: manual-switch-priority.test.js:89
// js: manual-switch-priority.test.js:97
// js: manual-switch-priority.test.js:104
// js: manual-switch-priority.test.js:111
// js: manual-switch-priority.test.js:172
// js: manual-switch-priority.test.js:189
// js: manual-switch-priority.test.js:273
// js: manual-switch-priority.test.js:288
// js: manual-switch-priority.test.js:305
// js: manual-switch-priority.test.js:326
// js: manual-switch-priority.test.js:340
// js: manual-switch-priority.test.js:359
// js: manual-switch-priority.test.js:425
// js: manual-switch-priority.test.js:445
// js: manual-switch-priority.test.js:465
// js: manual-switch-priority.test.js:499
// js: manual-switch-priority.test.js:510
// js: manual-switch-priority.test.js:516
// js: manual-switch-priority.test.js:530
#[test]
fn manual_switch_priority() {
    replays(
        "manual-switch-priority.test.js",
        &[
            16, 26, 33, 44, 52, 63, 72, 80, 89, 97, 104, 111, 172, 189, 273, 288, 305, 326, 340, 359, 425, 445, 465,
            499, 510, 516, 530,
        ],
    );
}

// js: max-usage-paths.test.js:23
// js: max-usage-paths.test.js:39
// js: max-usage-paths.test.js:132
// js: max-usage-paths.test.js:176
// js: max-usage-paths.test.js:185
// js: max-usage-paths.test.js:195
// js: max-usage-paths.test.js:204
// js: max-usage-paths.test.js:225
// js: max-usage-paths.test.js:246
// js: max-usage-paths.test.js:267
// js: max-usage-paths.test.js:282
// js: max-usage-paths.test.js:299
#[test]
fn max_usage_paths() {
    replays("max-usage-paths.test.js", &[23, 39, 132, 176, 185, 195, 204, 225, 246, 267, 282, 299]);
}

// js: per-account-threshold.test.js:104
// js: per-account-threshold.test.js:146
#[test]
fn per_account_threshold() {
    replays("per-account-threshold.test.js", &[104, 146]);
}

// js: per-bucket-threshold.test.js:69
#[test]
fn per_bucket_threshold() {
    replays("per-bucket-threshold.test.js", &[69]);
}

// js: per-model-routing.test.js:79
// js: per-model-routing.test.js:141
// js: per-model-routing.test.js:184
// js: per-model-routing.test.js:199
// js: per-model-routing.test.js:213
// js: per-model-routing.test.js:223
#[test]
fn per_model_routing() {
    replays("per-model-routing.test.js", &[79, 141, 184, 199, 213, 223]);
}

// js: pool-quota-headers.test.js:65
#[test]
fn pool_quota_headers() {
    replays("pool-quota-headers.test.js", &[65]);
}

// js: prefer-soonest-weekly-reset.test.js:23
// js: prefer-soonest-weekly-reset.test.js:28
// js: prefer-soonest-weekly-reset.test.js:35
// js: prefer-soonest-weekly-reset.test.js:41
// js: prefer-soonest-weekly-reset.test.js:49
// js: prefer-soonest-weekly-reset.test.js:64
// js: prefer-soonest-weekly-reset.test.js:71
// js: prefer-soonest-weekly-reset.test.js:78
// js: prefer-soonest-weekly-reset.test.js:85
#[test]
fn prefer_soonest_weekly_reset() {
    replays("prefer-soonest-weekly-reset.test.js", &[23, 28, 35, 41, 49, 64, 71, 78, 85]);
}

// js: probe-on-exhaustion.test.js:16
// js: probe-on-exhaustion.test.js:27
// js: probe-on-exhaustion.test.js:41
// js: probe-on-exhaustion.test.js:48
// js: probe-on-exhaustion.test.js:57
#[test]
fn probe_on_exhaustion() {
    replays("probe-on-exhaustion.test.js", &[16, 27, 41, 48, 57]);
}

// js: profile-recheck.test.js:160
#[test]
fn profile_recheck() {
    replays("profile-recheck.test.js", &[160]);
}

// js: provider-cursor.test.js:23
// js: provider-cursor.test.js:31
// js: provider-cursor.test.js:40
// js: provider-cursor.test.js:47
// js: provider-cursor.test.js:61
// js: provider-cursor.test.js:71
// js: provider-cursor.test.js:84
// js: provider-cursor.test.js:93
// js: provider-cursor.test.js:142
// js: provider-cursor.test.js:158
// js: provider-cursor.test.js:172
// js: provider-cursor.test.js:189
// js: provider-cursor.test.js:203
// js: provider-cursor.test.js:226
// js: provider-cursor.test.js:243
// js: provider-cursor.test.js:258
// js: provider-cursor.test.js:275
// js: provider-cursor.test.js:295
#[test]
fn provider_cursor() {
    replays(
        "provider-cursor.test.js",
        &[23, 31, 40, 47, 61, 71, 84, 93, 142, 158, 172, 189, 203, 226, 243, 258, 275, 295],
    );
}

// js: quota-persistence.test.js:113
#[test]
fn quota_persistence() {
    replays("quota-persistence.test.js", &[113]);
}

// js: quota-probe.test.js:143
// js: quota-probe.test.js:158
// js: quota-probe.test.js:184
// js: quota-probe.test.js:192
// js: quota-probe.test.js:234
// js: quota-probe.test.js:257
#[test]
fn quota_probe() {
    replays("quota-probe.test.js", &[143, 158, 184, 192, 234, 257]);
}

// js: quota-seen-at.test.js:178
#[test]
fn quota_seen_at() {
    replays("quota-seen-at.test.js", &[178]);
}

// js: quota-series.test.js:146
// js: quota-series.test.js:165
// js: quota-series.test.js:176
// js: quota-series.test.js:198
// js: quota-series.test.js:248
#[test]
fn quota_series() {
    replays("quota-series.test.js", &[146, 165, 176, 198, 248]);
}

// js: recent-models.test.js:8
// js: recent-models.test.js:17
// js: recent-models.test.js:25
#[test]
fn recent_models() {
    replays("recent-models.test.js", &[8, 17, 25]);
}

// js: refresh-token-expiry.test.js:383
#[test]
fn refresh_token_expiry() {
    replays("refresh-token-expiry.test.js", &[383]);
}

// js: rotation-priority.test.js:14
// js: rotation-priority.test.js:22
// js: rotation-priority.test.js:31
// js: rotation-priority.test.js:42
// js: rotation-priority.test.js:51
// js: rotation-priority.test.js:60
// js: rotation-priority.test.js:67
// js: rotation-priority.test.js:77
// js: rotation-priority.test.js:85
// js: rotation-priority.test.js:97
// js: rotation-priority.test.js:109
// js: rotation-priority.test.js:117
// js: rotation-priority.test.js:135
#[test]
fn rotation_priority() {
    replays("rotation-priority.test.js", &[14, 22, 31, 42, 51, 60, 67, 77, 85, 97, 109, 117, 135]);
}

// js: route-cursor.test.js:41
// js: route-cursor.test.js:57
// js: route-cursor.test.js:70
// js: route-cursor.test.js:84
// js: route-cursor.test.js:95
#[test]
fn route_cursor() {
    replays("route-cursor.test.js", &[41, 57, 70, 84, 95]);
}

// js: route-pin.test.js:13
// js: route-pin.test.js:26
// js: route-pin.test.js:38
// js: route-pin.test.js:48
// js: route-pin.test.js:58
// js: route-pin.test.js:67
// js: route-pin.test.js:79
#[test]
fn route_pin() {
    replays("route-pin.test.js", &[13, 26, 38, 48, 58, 67, 79]);
}

// js: route-target.test.js:15
// js: route-target.test.js:25
// js: route-target.test.js:39
// js: route-target.test.js:54
// js: route-target.test.js:62
// js: route-target.test.js:75
#[test]
fn route_target() {
    replays("route-target.test.js", &[15, 25, 39, 54, 62, 75]);
}

// js: selection-hardening.test.js:20
// js: selection-hardening.test.js:35
// js: selection-hardening.test.js:51
// js: selection-hardening.test.js:65
// js: selection-hardening.test.js:85
// js: selection-hardening.test.js:101
#[test]
fn selection_hardening() {
    replays("selection-hardening.test.js", &[20, 35, 51, 65, 85, 101]);
}

// js: session-advice.test.js:41
// js: session-advice.test.js:48
// js: session-advice.test.js:74
// js: session-advice.test.js:86
// js: session-advice.test.js:99
// js: session-advice.test.js:202
// js: session-advice.test.js:212
// js: session-advice.test.js:223
// js: session-advice.test.js:237
// js: session-advice.test.js:253
// js: session-advice.test.js:272
// js: session-advice.test.js:281
// js: session-advice.test.js:299
// js: session-advice.test.js:330
// js: session-advice.test.js:351
// js: session-advice.test.js:371
// js: session-advice.test.js:392
// js: session-advice.test.js:403
// js: session-advice.test.js:415
// js: session-advice.test.js:423
// js: session-advice.test.js:432
// js: session-advice.test.js:444
// js: session-advice.test.js:455
// js: session-advice.test.js:467
// js: session-advice.test.js:481
// js: session-advice.test.js:493
// js: session-advice.test.js:506
// js: session-advice.test.js:523
// js: session-advice.test.js:531
// js: session-advice.test.js:547
// js: session-advice.test.js:558
// js: session-advice.test.js:563
#[test]
fn session_advice() {
    replays(
        "session-advice.test.js",
        &[
            41, 48, 74, 86, 99, 202, 212, 223, 237, 253, 272, 281, 299, 330, 351, 371, 392, 403, 415, 423, 432, 444,
            455, 467, 481, 493, 506, 523, 531, 547, 558, 563,
        ],
    );
}

// js: session-distribution.test.js:29
// js: session-distribution.test.js:38
// js: session-distribution.test.js:49
// js: session-distribution.test.js:61
// js: session-distribution.test.js:72
// js: session-distribution.test.js:86
// js: session-distribution.test.js:94
// js: session-distribution.test.js:120
// js: session-distribution.test.js:139
// js: session-distribution.test.js:147
// js: session-distribution.test.js:160
// js: session-distribution.test.js:171
// js: session-distribution.test.js:182
// js: session-distribution.test.js:196
// js: session-distribution.test.js:207
// js: session-distribution.test.js:217
// js: session-distribution.test.js:234
// js: session-distribution.test.js:248
// js: session-distribution.test.js:258
// js: session-distribution.test.js:271
// js: session-distribution.test.js:283
// js: session-distribution.test.js:296
// js: session-distribution.test.js:308
// js: session-distribution.test.js:323
// js: session-distribution.test.js:334
// js: session-distribution.test.js:344
// js: session-distribution.test.js:353
// js: session-distribution.test.js:364
// js: session-distribution.test.js:375
// js: session-distribution.test.js:387
#[test]
fn session_distribution() {
    replays(
        "session-distribution.test.js",
        &[
            29, 38, 49, 61, 72, 86, 94, 120, 139, 147, 160, 171, 182, 196, 207, 217, 234, 248, 258, 271, 283, 296, 308,
            323, 334, 344, 353, 364, 375, 387,
        ],
    );
}

// js: session-reset-provider.test.js:64
// js: session-reset-provider.test.js:91
// js: session-reset-provider.test.js:128
// js: session-reset-provider.test.js:186
// js: session-reset-provider.test.js:201
// js: session-reset-provider.test.js:217
// js: session-reset-provider.test.js:250
// js: session-reset-provider.test.js:319
// js: session-reset-provider.test.js:325
// js: session-reset-provider.test.js:331
// js: session-reset-provider.test.js:348
// js: session-reset-provider.test.js:378
#[test]
fn session_reset_provider() {
    replays("session-reset-provider.test.js", &[64, 91, 128, 186, 201, 217, 250, 319, 325, 331, 348, 378]);
}

// js: session-reset-race.test.js:34
// js: session-reset-race.test.js:43
// js: session-reset-race.test.js:50
// js: session-reset-race.test.js:59
// js: session-reset-race.test.js:72
#[test]
fn session_reset_race() {
    replays("session-reset-race.test.js", &[34, 43, 50, 59, 72]);
}

// js: session-token-accounting.test.js:309
// js: session-token-accounting.test.js:321
// js: session-token-accounting.test.js:340
// js: session-token-accounting.test.js:367
#[test]
fn session_token_accounting() {
    replays("session-token-accounting.test.js", &[309, 321, 340, 367]);
}

// js: stale-hold-after-signin.test.js:49
// js: stale-hold-after-signin.test.js:59
#[test]
fn stale_hold_after_signin() {
    replays("stale-hold-after-signin.test.js", &[49, 59]);
}

// js: status-expired-windows.test.js:24
// js: status-expired-windows.test.js:33
// js: status-expired-windows.test.js:45
#[test]
fn status_expired_windows() {
    replays("status-expired-windows.test.js", &[24, 33, 45]);
}

// js: storm-control.test.js:96
#[test]
fn storm_control() {
    replays("storm-control.test.js", &[96]);
}

// js: subscription-fallback-status.test.js:16
// js: subscription-fallback-status.test.js:44
// js: subscription-fallback-status.test.js:64
// js: subscription-fallback-status.test.js:81
#[test]
fn subscription_fallback_status() {
    replays("subscription-fallback-status.test.js", &[16, 44, 64, 81]);
}

// js: subscription-switch.test.js:80
// js: subscription-switch.test.js:94
#[test]
fn subscription_switch() {
    replays("subscription-switch.test.js", &[80, 94]);
}

// js: switch-on-session-reset.test.js:41
// js: switch-on-session-reset.test.js:46
// js: switch-on-session-reset.test.js:51
// js: switch-on-session-reset.test.js:58
// js: switch-on-session-reset.test.js:72
// js: switch-on-session-reset.test.js:78
#[test]
fn switch_on_session_reset() {
    replays("switch-on-session-reset.test.js", &[41, 46, 51, 58, 72, 78]);
}

// js: throttle-revalidation.test.js:15
// js: throttle-revalidation.test.js:22
// js: throttle-revalidation.test.js:38
// js: throttle-revalidation.test.js:54
// js: throttle-revalidation.test.js:77
// js: throttle-revalidation.test.js:88
#[test]
fn throttle_revalidation() {
    replays("throttle-revalidation.test.js", &[15, 22, 38, 54, 77, 88]);
}

// js: unified-status.test.js:79
// js: unified-status.test.js:101
#[test]
fn unified_status() {
    replays("unified-status.test.js", &[79, 101]);
}

// js: upstream-header-hardening.test.js:130
// js: upstream-header-hardening.test.js:145
#[test]
fn upstream_header_hardening() {
    replays("upstream-header-hardening.test.js", &[130, 145]);
}

// js: weekly-gate.test.js:148
// js: weekly-gate.test.js:156
// js: weekly-gate.test.js:168
// js: weekly-gate.test.js:209
// js: weekly-gate.test.js:225
// js: weekly-gate.test.js:236
// js: weekly-gate.test.js:253
// js: weekly-gate.test.js:306
// js: weekly-gate.test.js:325
#[test]
fn weekly_gate() {
    replays("weekly-gate.test.js", &[148, 156, 168, 209, 225, 236, 253, 306, 325]);
}
