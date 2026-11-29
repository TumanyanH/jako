// SPDX-License-Identifier: GPL-2.0-only
//! M4 "done when" tests on the recorded fixture corpus (`fixtures/`):
//!
//! - top-3 next-operation accuracy stays at or above the baseline in
//!   `docs/results/M4-baseline.toml` (evaluation is deterministic integer
//!   arithmetic, so the comparison is exact);
//! - learner memory stays at or below its caps, at every event, while the
//!   whole corpus is replayed 10 times through one learner with perturbed
//!   paths.
//!
//! Set `JAKO_PRINT_BASELINE=1` to print the measured values in the
//! baseline file's format.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use jako_learner::eval::{self, Report};
use jako_learner::fixture::{self, Record, Trace};
use jako_learner::{Config, Learner};

/// The prefix the corpus recorder maps the workspace (user data) to.
const FOCUS: &str = "/work/";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn corpus() -> Vec<Trace> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "trace"))
        .collect();
    files.sort();
    files
        .iter()
        .map(|p| {
            let text = fs::read_to_string(p).unwrap();
            fixture::parse(&text).unwrap_or_else(|e| panic!("{}: {e:?}", p.display()))
        })
        .collect()
}

fn metrics(r: &Report) -> [(&'static str, u64); 4] {
    [
        ("top1_bp", r.top1_bp()),
        ("top3_bp", r.top3_bp()),
        ("top3_concrete_bp", r.top3_concrete_bp()),
        ("focus_top3_bp", r.focus_top3_bp()),
    ]
}

/// Parses the `[app]` / `key = value` subset of TOML the baseline uses.
fn baseline() -> BTreeMap<String, BTreeMap<String, u64>> {
    let text = fs::read_to_string(root().join("docs/results/M4-baseline.toml")).unwrap();
    let mut out: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    let mut section = String::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(s) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = s.to_string();
            continue;
        }
        let (k, v) = line.split_once('=').expect("key = value");
        out.entry(section.clone())
            .or_default()
            .insert(k.trim().to_string(), v.trim().parse().expect("integer"));
    }
    out
}

#[test]
fn top3_accuracy_meets_baseline() {
    let traces = corpus();
    assert!(traces.len() >= 3, "M4 needs at least 3 recorded apps");
    let base = baseline();
    let print = std::env::var_os("JAKO_PRINT_BASELINE").is_some();
    let mut failures = Vec::new();
    for t in &traces {
        assert!(t.sessions.len() >= 10, "{}: too few sessions", t.app);
        let r = eval::evaluate(t, Config::default(), Some(FOCUS)).unwrap();
        if print {
            println!("[{}]", r.app);
            for (k, v) in metrics(&r) {
                println!("{k} = {v}");
            }
        }
        let Some(want) = base.get(&r.app) else {
            failures.push(format!("no baseline for app `{}`", r.app));
            continue;
        };
        for (k, v) in metrics(&r) {
            let Some(&min) = want.get(k) else {
                failures.push(format!("[{}] has no `{k}`", r.app));
                continue;
            };
            if v < min {
                failures.push(format!("{}: {k} = {v} < baseline {min}", r.app));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "below baseline:\n{}",
        failures.join("\n")
    );
}

/// Rewrites user-data paths so every replay looks like new data.
fn perturbed(t: &Trace, round: usize) -> Trace {
    let mut t = t.clone();
    for s in &mut t.sessions {
        for r in &mut s.records {
            if let Record::Op { path, .. } = r
                && let Some(rest) = path.strip_prefix(FOCUS)
            {
                *path = format!("/work/r{round}x/{rest}");
            }
        }
    }
    t
}

#[test]
fn memory_caps_hold_under_10x_replay() {
    let traces = corpus();
    // Caps well below what the corpus needs uncapped (60–340 KB per app),
    // so pruning and eviction both run.
    let cfg = Config {
        app_cap: 48 << 10,
        global_cap: 128 << 10,
        ..Config::default()
    };
    let mut l = Learner::new(cfg);
    let mut events = 0u64;
    let mut peak_total = 0;
    let mut peak_app = 0;
    let mut last = Vec::new();
    for round in 0..10 {
        last.clear();
        for t in &traces {
            let t = perturbed(t, round);
            let r = eval::replay(&mut l, &t, Some(FOCUS), |l| {
                events += 1;
                let total = l.mem_bytes();
                assert!(
                    total <= cfg.global_cap,
                    "global {total} > {}",
                    cfg.global_cap
                );
                peak_total = peak_total.max(total);
            })
            .unwrap();
            assert!(
                r.peak_mem <= cfg.app_cap,
                "{}: {} > app cap",
                r.app,
                r.peak_mem
            );
            peak_app = peak_app.max(r.peak_mem);
            last.push(r);
        }
    }
    println!(
        "10x replay: {events} events, peak total {peak_total} B (cap {}), peak app {peak_app} B (cap {}), {} evictions",
        cfg.global_cap,
        cfg.app_cap,
        l.evictions()
    );
    assert!(peak_app > cfg.app_cap / 2, "app cap never approached");
    assert!(last.iter().any(|r| r.prunes > 0), "pruning never ran");
    // A capped learner still predicts: last round's top-3, every app.
    for r in &last {
        println!(
            "  {}: top-3 {} bp under caps, {} prunes",
            r.app,
            r.top3_bp(),
            r.prunes
        );
        assert!(
            r.top3_bp() > 5_000,
            "{}: capped model stopped predicting",
            r.app
        );
    }
}
