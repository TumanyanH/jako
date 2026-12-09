// SPDX-License-Identifier: GPL-2.0-only
//! Unit tests: analysis edge cases and manifest hardening.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use alloc::vec;
use alloc::vec::Vec;

use super::*;

fn wasm(text: &str) -> Vec<u8> {
    wat::parse_str(text).unwrap()
}

const OPEN: &str = r#"(import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))"#;

fn one_open(flags: &str) -> Vec<u8> {
    wasm(&alloc::format!(
        r#"(module {OPEN} (memory 1) (data (i32.const 64) "a/b")
           (func (export "_start")
             i32.const 3 i32.const 0 i32.const 64 i32.const 3
             {flags} i64.const 2 i64.const 0 i32.const 0 i32.const 8
             call $path_open drop))"#
    ))
}

#[test]
fn constant_flags_refine_path_open() {
    let m = analyze(&one_open("i32.const 0"), Config::default()).unwrap();
    assert_eq!(m.sites.len(), 1);
    assert_eq!(m.sites[0].class, OpClass::ReadOnly);
    let m = analyze(&one_open("i32.const 9"), Config::default()).unwrap();
    assert_eq!(m.sites[0].class, OpClass::EffectfulSkip);
}

#[test]
fn invalid_modules_are_rejected_with_an_offset() {
    assert!(matches!(
        analyze(b"\0asm\x01\0\0\0\x01", Config::default()),
        Err(Error::Invalid { .. })
    ));
    assert!(matches!(
        analyze(b"not wasm", Config::default()),
        Err(Error::Invalid { offset: 0 })
    ));
    // Every truncation of a valid module is accepted exactly when it is
    // itself a valid module (only the bare 8-byte header is), and never
    // panics.
    let good = one_open("i32.const 0");
    for n in 0..good.len() {
        let ours = analyze(&good[..n], Config::default()).is_ok();
        let theirs = wasmparser::Validator::new()
            .validate_all(&good[..n])
            .is_ok();
        assert_eq!(ours, theirs, "truncation to {n} bytes");
    }
    // An error is sticky.
    let mut a = Analyzer::new(b"\0asm\x02\0\0\0", Config::default());
    let e = a.step(u32::MAX).unwrap_err();
    assert_eq!(a.step(1), Err(e));
}

#[test]
fn too_many_locals_still_finds_sites() {
    let cfg = Config {
        max_locals: 2,
        ..Config::default()
    };
    let w = wasm(&alloc::format!(
        r#"(module {OPEN} (memory 1)
           (func (export "_start") (local i32 i32 i32)
             i32.const 3 i32.const 0 i32.const 64 i32.const 3
             i32.const 0 i64.const 2 i64.const 0 i32.const 0 i32.const 8
             call $path_open drop))"#
    ));
    let m = analyze(&w, cfg).unwrap();
    assert_eq!(m.sites.len(), 1);
    assert!(!m.sites[0].analyzed);
    assert_eq!(m.sites[0].class, OpClass::EffectfulSkip);
}

#[test]
fn manifest_round_trips_and_rejects_corruption() {
    let w = one_open("i32.const 0");
    let m = analyze(&w, Config::default()).unwrap();
    let enc = m.encode().unwrap();
    assert_eq!(Manifest::decode(&enc).unwrap(), m);
    for n in 0..enc.len() {
        assert!(Manifest::decode(&enc[..n]).is_err(), "truncated to {n}");
    }
    let mut longer = enc.clone();
    longer.push(0);
    assert!(Manifest::decode(&longer).is_err());
    for i in 0..enc.len() {
        for bit in 0..8 {
            let mut e = enc.clone();
            e[i] ^= 1 << bit;
            assert!(Manifest::decode(&e).is_err(), "bit {bit} of byte {i}");
        }
    }
}

/// A manifest with a valid CRC but a lie in it is still rejected.
#[test]
fn tampered_manifests_are_rejected() {
    let w = wasm(&alloc::format!(
        r#"(module {OPEN}
           (import "wasi_snapshot_preview1" "fd_write" (func $w (param i32 i32 i32 i32) (result i32)))
           (memory 1)
           (func (export "_start")
             i32.const 1 i32.const 0 i32.const 0 i32.const 0 call $w drop
             i32.const 3 i32.const 0 i32.const 64 i32.const 3
             i32.const 0 i64.const 2 i64.const 0 i32.const 0 i32.const 8
             call $path_open drop))"#
    ));
    let good = analyze(&w, Config::default()).unwrap();
    assert!(Manifest::decode(&good.encode().unwrap()).is_ok());
    let reject = |m: &Manifest, why: &str| {
        assert_eq!(
            Manifest::decode(&m.encode().unwrap()),
            Err(DecodeError::Invalid),
            "{why}"
        );
    };
    // fd_write claimed pure: import class must match the WASI table.
    let mut m = good.clone();
    let i = m.imports.iter().position(|i| i.name == "fd_write").unwrap();
    m.imports[i].class = OpClass::Pure;
    reject(&m, "import class");
    // A site cheaper than its import's floor.
    let mut m = good.clone();
    let s = m
        .sites
        .iter()
        .position(|s| s.target == Target::Import(i as u32))
        .unwrap();
    m.sites[s].class = OpClass::ReadOnly;
    reject(&m, "site below floor");
    // path_open may be ReadOnly (its floor), but not Pure.
    let mut m = good.clone();
    let p = m
        .sites
        .iter()
        .position(|s| s.class == OpClass::ReadOnly)
        .unwrap();
    m.sites[p].class = OpClass::Pure;
    reject(&m, "path_open below floor");
    // Unsorted sites.
    let mut m = good.clone();
    m.sites.swap(0, 1);
    reject(&m, "order");
    // A target past the imports.
    let mut m = good.clone();
    m.sites[0].target = Target::Import(99);
    reject(&m, "target");
    // complete but not all functions analyzed.
    let mut m = good.clone();
    m.funcs_done = 0;
    reject(&m, "coverage");
    // Wrong module.
    let mut other = w.clone();
    other[8] ^= 1;
    assert_eq!(
        Manifest::decode_for(&good.encode().unwrap(), &other),
        Err(DecodeError::WrongModule)
    );
}

#[test]
fn partial_manifest_is_conservative() {
    let w = one_open("i32.const 0");
    let mut a = Analyzer::new(&w, Config::default());
    assert_eq!(a.manifest(), Err(Error::NotReady));
    let mut partials = 0;
    while a.step(1).unwrap() == Progress::Paused {
        if let Ok(m) = a.manifest() {
            assert!(!m.complete);
            // Before its site is resolved, path_open is EffectfulSkip; after,
            // it may be refined. Never cheaper than the final class.
            for s in &m.sites {
                assert!(s.class >= OpClass::ReadOnly);
            }
            Manifest::decode_for(&m.encode().unwrap(), &w).unwrap();
            partials += 1;
        }
    }
    assert!(partials > 0);
    let m = a.manifest().unwrap();
    assert!(m.complete);
    assert_eq!(m.sites[0].class, OpClass::ReadOnly);
}

/// A fake clock that advances by a fixed step on every read.
struct Ticks(u64, u64);
impl Clock for Ticks {
    fn now_ns(&mut self) -> u64 {
        self.0 += self.1;
        self.0
    }
}

#[test]
fn run_pauses_at_the_first_check_after_the_deadline() {
    let w = one_open("i32.const 0");
    let reference = analyze(&w, Config::default()).unwrap();
    let cfg = Config {
        check_every: 1,
        ..Config::default()
    };
    let mut a = Analyzer::new(&w, cfg);
    let mut runs = 0;
    loop {
        // Each read advances 10 ns; a 25 ns budget allows the start read
        // plus two more, so each run does exactly 3 quanta.
        let mut clock = Ticks(0, 10);
        let before = a.units();
        let p = a.run(&mut clock, 25).unwrap();
        runs += 1;
        if p == Progress::Done {
            break;
        }
        assert_eq!(a.units() - before, 3, "run {runs}");
    }
    assert!(runs > 3);
    assert_eq!(a.manifest().unwrap(), reference);
}

#[test]
fn recursion_and_indirect_calls_terminate() {
    let w = wasm(&alloc::format!(
        r#"(module {OPEN} (memory 1)
           (type $t (func (param i32)))
           (table 2 funcref) (elem (i32.const 0) $a $b)
           (func $a (type $t) local.get 0 call $b
             i32.const 3 i32.const 0 local.get 0 i32.const 1
             i32.const 0 i64.const 2 i64.const 0 i32.const 0 i32.const 8
             call $path_open drop)
           (func $b (type $t) local.get 0 call $a
             local.get 0 i32.const 1 call_indirect (type $t))
           (func (export "_start") i32.const 64 call $a))"#
    ));
    let m = analyze(&w, Config::default()).unwrap();
    assert_eq!(m.sites.len(), 1);
    // Constant flags in the site's own function: ReadOnly in every context,
    // including the ones cut off by the depth limit.
    assert_eq!(m.sites[0].class, OpClass::ReadOnly);
    assert!(m.sites[0].contexts.len() <= Config::default().max_contexts + 1);
}

#[test]
fn indirect_candidates_follow_the_table() {
    let w = wasm(
        r#"(module
           (type $w (func (param i32 i32 i32 i32) (result i32)))
           (import "wasi_snapshot_preview1" "fd_write" (func $fw (type $w)))
           (import "wasi_snapshot_preview1" "fd_read" (func $fr (type $w)))
           (import "wasi_snapshot_preview1" "sched_yield" (func $y (result i32)))
           (table 1 funcref) (elem (i32.const 0) $fr)
           (func (export "_start")
             i32.const 0 i32.const 0 i32.const 0 i32.const 0 i32.const 0
             call_indirect (type $w) drop))"#,
    );
    let m = analyze(&w, Config::default()).unwrap();
    // Only fd_read is in a table; fd_write and sched_yield cannot be reached.
    assert_eq!(m.sites.len(), 1);
    assert_eq!(m.sites[0].target, Target::Indirect(vec![1]));
}
