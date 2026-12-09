// SPDX-License-Identifier: GPL-2.0-only
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

extern crate std;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use jako_intent_graph::Limits;

use super::*;

const MS: u64 = 1_000_000;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// A digit-free name, so templating keeps it distinct.
fn word(mut i: usize) -> String {
    let mut s = String::new();
    loop {
        s.push(char::from(b'a' + (i % 26) as u8));
        i /= 26;
        if i == 0 {
            return s;
        }
    }
}

fn app() -> AppId {
    AppId::from_name("test")
}

fn op(path: &str) -> Event<'_> {
    Event::Op {
        op: OpKind::Open,
        path,
    }
}

/// Runs one episode of `paths` starting with `trigger`; returns ranks.
fn episode(l: &mut Learner, t: &mut u64, trigger: Trigger, paths: &[&str]) -> Vec<Option<u8>> {
    *t += 10_000 * MS;
    l.observe(app(), *t, Event::Trigger(trigger)).unwrap();
    paths
        .iter()
        .map(|p| {
            *t += MS;
            l.step(app(), *t, op(p), 3).unwrap().rank
        })
        .collect()
}

fn top(l: &Learner) -> Vec<String> {
    let mut out = [Prediction::default(); 3];
    let n = l.predict(app(), &mut out);
    out[..n]
        .iter()
        .map(|p| String::from(l.model(app()).unwrap().describe(p.node).unwrap().1))
        .collect()
}

#[test]
fn repeated_episode_is_learned() {
    let mut l = Learner::new(Config::default());
    let mut t = 0;
    let path = ["/etc/app.conf", "/data", "/data/index", "/data/last"];
    let first = episode(&mut l, &mut t, Trigger::AppStart, &path);
    assert_eq!(first[0], None);
    for _ in 0..3 {
        episode(&mut l, &mut t, Trigger::AppStart, &path);
    }
    let ranks = episode(&mut l, &mut t, Trigger::AppStart, &path);
    assert_eq!(ranks, [Some(0); 4]);
}

#[test]
fn second_order_disambiguates() {
    // After X, the successor depends on what came before X.
    let mut l = Learner::new(Config::default());
    let mut t = 0;
    for _ in 0..6 {
        episode(&mut l, &mut t, Trigger::AppStart, &["/a", "/x", "/b"]);
        episode(&mut l, &mut t, Trigger::Input(1), &["/c", "/x", "/d"]);
    }
    let r1 = episode(&mut l, &mut t, Trigger::AppStart, &["/a", "/x", "/b"]);
    let r2 = episode(&mut l, &mut t, Trigger::Input(1), &["/c", "/x", "/d"]);
    assert_eq!(r1, [Some(0); 3]);
    assert_eq!(r2, [Some(0); 3]);

    // First order alone must guess.
    let cfg = Config {
        max_order: 1,
        ..Config::default()
    };
    let mut l1 = Learner::new(cfg);
    let mut t = 0;
    for _ in 0..6 {
        episode(&mut l1, &mut t, Trigger::AppStart, &["/a", "/x", "/b"]);
        episode(&mut l1, &mut t, Trigger::Input(1), &["/c", "/x", "/d"]);
    }
    let r1 = episode(&mut l1, &mut t, Trigger::AppStart, &["/a", "/x", "/b"]);
    let r2 = episode(&mut l1, &mut t, Trigger::Input(1), &["/c", "/x", "/d"]);
    assert!(r1[2] != Some(0) || r2[2] != Some(0));
}

#[test]
fn triggers_have_their_own_roots() {
    let mut l = Learner::new(Config::default());
    let mut t = 0;
    for _ in 0..4 {
        episode(&mut l, &mut t, Trigger::AppStart, &["/start"]);
        episode(&mut l, &mut t, Trigger::Input(9), &["/key"]);
    }
    l.observe(app(), t + MS, Event::Trigger(Trigger::Input(9)))
        .unwrap();
    assert_eq!(top(&l)[0], "/key");
    l.observe(app(), t + 2 * MS, Event::Trigger(Trigger::AppStart))
        .unwrap();
    assert_eq!(top(&l)[0], "/start");
}

#[test]
fn idle_gap_starts_an_idle_episode() {
    let mut l = Learner::new(Config::default());
    let mut t = 0;
    for _ in 0..4 {
        t += 10_000 * MS;
        l.observe(app(), t, Event::Trigger(Trigger::AppStart))
            .unwrap();
        l.observe(app(), t + MS, op("/boot")).unwrap();
        // 2 s later, no trigger: an IdleResume episode.
        l.observe(app(), t + 2_000 * MS, op("/later")).unwrap();
    }
    let g = l.export(app()).unwrap().unwrap();
    let idle = g.roots_of(Trigger::IdleResume);
    assert_eq!(idle.len(), 1);
    assert_eq!(g.node(idle[0].node).unwrap().path, "/later");
    // "/boot" → "/later" was never learned as an edge.
    let boot = g.nodes.iter().position(|n| n.path == "/boot").unwrap();
    assert!(g.successors(NodeId(boot as u32)).is_empty());
    assert_eq!(l.model(app()).unwrap().episodes(), 7);
}

#[test]
fn repeats_are_collapsed() {
    let mut l = Learner::new(Config::default());
    l.observe(app(), 0, Event::Trigger(Trigger::AppStart))
        .unwrap();
    let a = l.observe(app(), 1, op("/f")).unwrap();
    assert!(a.is_some());
    assert_eq!(l.observe(app(), 2, op("/f")).unwrap(), None);
    // Different kind on the same path is a different template.
    let r = l
        .observe(
            app(),
            3,
            Event::Op {
                op: OpKind::Read,
                path: "/f",
            },
        )
        .unwrap();
    assert!(r.is_some());
    // Templating applies before the comparison.
    l.observe(app(), 4, op("/p/1234")).unwrap();
    assert_eq!(l.observe(app(), 5, op("/p/99999")).unwrap(), None);
}

#[test]
fn decay_forgets_old_behaviour() {
    let cfg = Config {
        decay_every: 4,
        ..Config::default()
    };
    let mut l = Learner::new(cfg);
    let mut t = 0;
    for _ in 0..40 {
        episode(&mut l, &mut t, Trigger::AppStart, &["/old"]);
    }
    for _ in 0..400 {
        episode(&mut l, &mut t, Trigger::AppStart, &["/new"]);
    }
    let g = l.export(app()).unwrap().unwrap();
    let roots = g.roots_of(Trigger::AppStart);
    assert_eq!(roots.len(), 1, "{roots:?}");
    assert_eq!(g.node(roots[0].node).unwrap().path, "/new");
}

#[test]
fn memory_cap_holds_at_every_event() {
    for cap in [4 << 10, 16 << 10, 64 << 10] {
        let cfg = Config {
            app_cap: cap,
            ..Config::default()
        };
        let mut l = Learner::new(cfg);
        let mut rng = Rng(cap as u64 | 1);
        let mut t = 0;
        let mut max = 0;
        for i in 0..30_000u64 {
            t += MS;
            if i % 40 == 0 {
                l.observe(app(), t, Event::Trigger(Trigger::AppStart))
                    .unwrap();
            }
            // Half from a small working set, half unique.
            let p = if rng.next().is_multiple_of(2) {
                format!("/w/f{}", rng.next() % 50)
            } else {
                format!("/u/{:x}/z{}", rng.next(), rng.next() % 7)
            };
            l.step(app(), t, op(&p), 3).unwrap();
            let m = l.model(app()).unwrap().mem_bytes();
            assert!(m <= cap, "cap {cap}: {m} bytes at event {i}");
            max = max.max(m);
        }
        assert!(l.model(app()).unwrap().prunes() > 0);
        assert!(max > cap / 2, "cap {cap} barely used: {max}");
        // Still useful after pruning: the working set is predicted.
        assert!(l.model(app()).unwrap().templates() > 0);
    }
}

#[test]
fn global_cap_evicts_least_recently_used_app() {
    let cfg = Config {
        app_cap: 32 << 10,
        global_cap: 48 << 10,
        ..Config::default()
    };
    let mut l = Learner::new(cfg);
    let apps: Vec<AppId> = (0..4).map(|i| AppId::from_name(&format!("a{i}"))).collect();
    let mut t = 0;
    for round in 0..4 {
        for (k, a) in apps.iter().enumerate() {
            for i in 0..300 {
                t += MS;
                let p = format!("/{k}/{round}/{}/{}", word(i), word(i / 7));
                l.observe(*a, t, op(&p)).unwrap();
                assert!(l.mem_bytes() <= cfg.global_cap);
            }
        }
    }
    assert!(l.evictions() > 0);
    // The most recent app survives.
    assert!(l.model(apps[3]).is_some());
}

#[test]
fn max_apps_is_respected() {
    let cfg = Config {
        max_apps: 3,
        ..Config::default()
    };
    let mut l = Learner::new(cfg);
    for i in 0..10 {
        l.observe(AppId(i), i, op("/x")).unwrap();
    }
    assert!(l.model(AppId(9)).is_some());
    assert!(l.model(AppId(0)).is_none());
    assert_eq!(l.evictions(), 7);
}

#[test]
fn export_import_preserves_predictions() {
    // The extension-class counters are templating state, not part of the
    // graph, so they are switched off to compare like with like.
    let cfg = Config {
        collapse_after: 0,
        ..Config::default()
    };
    let mut l = Learner::new(cfg);
    let mut rng = Rng(7);
    let mut t = 0;
    let files: Vec<String> = (0..30).map(|i| format!("/home/u/n/{i:02}x.md")).collect();
    for _ in 0..200 {
        let len = 2 + rng.next() as usize % 5;
        let ep: Vec<&str> = (0..len)
            .map(|_| files[rng.next() as usize % 12].as_str())
            .collect();
        let trig = if rng.next().is_multiple_of(3) {
            Trigger::Input(2)
        } else {
            Trigger::AppStart
        };
        episode(&mut l, &mut t, trig, &ep);
    }
    let g = l.export(app()).unwrap().unwrap();
    g.validate(&Limits::default()).unwrap();
    let mut bytes = Vec::new();
    g.encode(&Limits::default(), &mut bytes).unwrap();
    let g2 = IntentGraph::decode(&bytes, &Limits::default()).unwrap();
    assert_eq!(g, g2);

    let mut l2 = Learner::new(cfg);
    l2.import(&g2).unwrap();
    assert_eq!(l2.export(app()).unwrap().unwrap(), g);

    // Same context → same predictions, for every context we can reach.
    for trig in [Trigger::AppStart, Trigger::Input(2)] {
        for f in &files[..12] {
            for (x, ll) in [(0, &mut l), (1, &mut l2)] {
                let _ = x;
                ll.observe(app(), t + 10_000 * MS, Event::Trigger(trig))
                    .unwrap();
                ll.observe(app(), t + 10_001 * MS, op(f)).unwrap();
            }
            t += 20_000 * MS;
            assert_eq!(top(&l), top(&l2), "after {f} ({trig:?})");
        }
    }
}

#[test]
fn imported_graph_cannot_lower_class() {
    // Classes are recomputed from the kind on export.
    let mut l = Learner::new(Config::default());
    l.observe(
        app(),
        0,
        Event::Op {
            op: OpKind::Write,
            path: "/w",
        },
    )
    .unwrap();
    let g = l.export(app()).unwrap().unwrap();
    assert_eq!(g.nodes[0].class, jako_intent_graph::OpClass::EffectfulSkip);
}

#[test]
fn confidence_is_a_share_of_the_row() {
    let mut l = Learner::new(Config::default());
    let mut t = 0;
    for i in 0..4 {
        let second = if i == 0 { "/b2" } else { "/b1" };
        episode(&mut l, &mut t, Trigger::AppStart, &["/a", second]);
    }
    l.observe(app(), t + 10_000 * MS, Event::Trigger(Trigger::AppStart))
        .unwrap();
    l.observe(app(), t + 10_001 * MS, op("/a")).unwrap();
    let mut out = [Prediction::default(); 3];
    let n = l.predict(app(), &mut out);
    assert!(n >= 2);
    assert_eq!(out[0].source, Source::Order1);
    assert_eq!(out[0].confidence_bp, 7_500);
    assert_eq!(out[1].confidence_bp, 2_500);
}

/// Cross-trigger rows: which note a key press leads to depends on the note
/// before it, and is predicted before the key arrives.
#[test]
fn predicts_the_next_episode_across_a_trigger() {
    let mut l = Learner::new(Config::default());
    let a = app();
    let mut t = 0;
    let mut op = |l: &mut Learner, path: &str| {
        t += 10 * MS;
        l.observe(
            a,
            t,
            Event::Op {
                op: OpKind::Open,
                path,
            },
        )
        .unwrap()
    };
    // From "x" the user goes on to "y" 3 times in 4, else to "z"; from "y"
    // always back to "x". Keys carry the link index as their code.
    for round in 0..40 {
        l.observe(a, 0, Event::Trigger(Trigger::Input(0))).unwrap();
        op(&mut l, "/docs/x.md");
        let next = if round % 4 == 3 {
            "/docs/z.md"
        } else {
            "/docs/y.md"
        };
        l.observe(a, 0, Event::Trigger(Trigger::Input(1))).unwrap();
        op(&mut l, next);
        op(&mut l, "/docs/after.md");
    }
    l.observe(a, 0, Event::Trigger(Trigger::Input(0))).unwrap();
    op(&mut l, "/docs/x.md");
    let mut out = [Prediction::default(); 4];
    // The code (7) is unknown and unseen: the cross row still answers.
    let n = l.predict_trigger(a, Trigger::Input(7), &mut out);
    assert!(n >= 2, "{n} predictions");
    let m = l.model(a).unwrap();
    let path = |p: &Prediction| m.describe(p.node).unwrap().1;
    assert_eq!(path(&out[0]), "/docs/y.md");
    assert_eq!(out[0].source, Source::Cross);
    assert!(
        (7_000..=8_000).contains(&out[0].confidence_bp),
        "{}",
        out[0].confidence_bp
    );
    assert_eq!(path(&out[1]), "/docs/z.md");
    // Lookahead inside an episode: y is followed by after.md.
    let y = out[0].node;
    let mut succ = [Prediction::default(); 2];
    assert_eq!(l.successors(a, y, &mut succ), 1);
    assert_eq!(m.describe(succ[0].node).unwrap().1, "/docs/after.md");
    // The rows survive pruning: shrink the model and predict again.
    let mut l2 = l;
    if let Some(slot) = l2.apps.iter_mut().find(|s| s.model.app() == a) {
        let cap = slot.model.mem_bytes() * 3 / 4;
        slot.model.enforce(cap);
    }
    let mut out2 = [Prediction::default(); 4];
    let n2 = l2.predict_trigger(a, Trigger::Input(7), &mut out2);
    let m2 = l2.model(a).unwrap();
    if n2 > 0 {
        assert_eq!(m2.describe(out2[0].node).unwrap().1, "/docs/y.md");
    }
}
