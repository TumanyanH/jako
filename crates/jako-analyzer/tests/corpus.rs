// SPDX-License-Identifier: GPL-2.0-only
//! M5 "done when" tests on the analyzer corpus (`fixtures/`):
//!
//! - (a) every syscall site is found, with zero misses against the
//!   hand-labelled ground truth (`;; @site` comments in the WAT fixtures,
//!   `fixtures/apps/truth.txt` for the compiled apps);
//! - (b) no site is classified less conservatively than its label;
//! - (c) every exact path slice evaluates to the bytes the real execution
//!   passes. Recall (labelled true paths recovered exactly) is reported, and
//!   must stay at or above the floor in `docs/results/M5-baseline.toml`;
//! - (d) analysis stops within its time budget + 10% and resumes to the
//!   same manifest;
//! - (e) changing any one byte of a module invalidates its manifest.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path as FsPath, PathBuf};
use std::time::Instant;

use jako_abi::{ClockId, DirEntryHeader, Errno, Handle, Stat};
use jako_analyzer::manifest::DecodeError;
use jako_analyzer::{
    Analyzer, Clock, Config, Env, Manifest, OpClass, Path, Progress, Slice, Target, Tok,
};
use jako_wasm::{Limits, Outcome, Platform};

fn fixtures() -> PathBuf {
    FsPath::new(env!("CARGO_MANIFEST_DIR")).join("fixtures")
}

/// One `;; @site` label.
#[derive(Debug)]
struct Label {
    line: usize,
    targets: Vec<String>,
    indirect: bool,
    class: OpClass,
    paths: Vec<Vec<u8>>,
}

fn class(s: &str) -> OpClass {
    match s {
        "Pure" => OpClass::Pure,
        "ReadOnly" => OpClass::ReadOnly,
        "Volatile" => OpClass::Volatile,
        "EffectfulBuffer" => OpClass::EffectfulBuffer,
        "EffectfulSkip" => OpClass::EffectfulSkip,
        _ => panic!("unknown class {s}"),
    }
}

fn labels(text: &str) -> Vec<Label> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let Some((_, rest)) = line.split_once(";; @site ") else {
            continue;
        };
        let mut words = rest.split_whitespace();
        let target = words.next().unwrap();
        let (indirect, targets) = match target.strip_prefix("indirect:") {
            Some(t) => (true, t.split(',').map(String::from).collect()),
            None => (false, vec![target.to_string()]),
        };
        let class = class(words.next().unwrap());
        let paths = rest
            .split("path=\"")
            .skip(1)
            .map(|p| p.split('"').next().unwrap().as_bytes().to_vec())
            .collect();
        out.push(Label {
            line: n + 1,
            targets,
            indirect,
            class,
            paths,
        });
    }
    out
}

/// A platform that records the path of every open and stat, then fails them.
#[derive(Default)]
struct Recorder {
    paths: Vec<Vec<u8>>,
}

impl Platform for Recorder {
    fn write(&mut self, _: Handle, data: &[u8]) -> Result<usize, Errno> {
        Ok(data.len())
    }
    fn read(&mut self, _: Handle, _: &mut [u8]) -> Result<usize, Errno> {
        Err(Errno::BadHandle)
    }
    fn open(&mut self, _: Handle, path: &str, _: u64) -> Result<Handle, Errno> {
        self.paths.push(path.as_bytes().to_vec());
        Err(Errno::NoEnt)
    }
    fn close(&mut self, _: Handle) -> Result<(), Errno> {
        Err(Errno::BadHandle)
    }
    fn stat(&mut self, _: Handle, path: &str) -> Result<Stat, Errno> {
        self.paths.push(path.as_bytes().to_vec());
        Err(Errno::NoEnt)
    }
    fn fstat(&mut self, _: Handle) -> Result<Stat, Errno> {
        Err(Errno::BadHandle)
    }
    fn readdir(&mut self, _: Handle, _: u64) -> Result<Option<(DirEntryHeader, String)>, Errno> {
        Err(Errno::BadHandle)
    }
    fn seek(&mut self, _: Handle, _: i64, _: u8) -> Result<u64, Errno> {
        Err(Errno::BadHandle)
    }
    fn clock_ns(&mut self, _: ClockId) -> Result<u64, Errno> {
        Ok(0)
    }
    fn random(&mut self, buf: &mut [u8]) -> Result<(), Errno> {
        buf.fill(0);
        Ok(())
    }
}

/// Paths the module passes when it actually runs.
fn real_paths(wasm: &[u8]) -> Vec<Vec<u8>> {
    let (r, rec) = jako_wasm::run(
        wasm,
        vec!["fixture".into()],
        &Limits::default(),
        Recorder::default(),
    );
    match r {
        Ok(Outcome::Exited(_)) => {}
        other => panic!("fixture did not run to completion: {other:?}"),
    }
    rec.paths
}

fn analyze_full(wasm: &[u8]) -> (Manifest, Analyzer<'_>) {
    let mut a = Analyzer::new(wasm, Config::default());
    while a.step(u32::MAX).unwrap() != Progress::Done {}
    let m = a.manifest().unwrap();
    assert!(m.complete);
    (m, a)
}

fn depends_on_entry(s: &Slice) -> bool {
    s.toks
        .iter()
        .any(|t| matches!(t, Tok::Param(_) | Tok::Global(_) | Tok::Load { .. }))
}

/// Evaluates a path in `env`, if it is exact and either rooted at `_start` or
/// independent of any entry state.
fn eval_path(
    path: &Path,
    root: Option<u32>,
    start: Option<u32>,
    env: &impl Env,
) -> Option<Vec<u8>> {
    match path {
        Path::Bytes(b) => Some(b.clone()),
        Path::Mem { ptr, len, exact } => {
            if !exact || !ptr.exact || !len.exact {
                return None;
            }
            let rooted = root.is_some() && root == start;
            if !rooted && (depends_on_entry(ptr) || depends_on_entry(len)) {
                return None;
            }
            let p = ptr.eval(env)?;
            let l = len.eval(env)?;
            assert!(l <= 4096, "implausible path length {l}");
            (0..l)
                .map(|i| env.load(p + i, 1).map(|b| b as u8))
                .collect()
        }
    }
}

fn import_names(m: &Manifest, t: &Target) -> Vec<String> {
    let name = |i: u32| m.imports[i as usize].name.clone();
    match t {
        Target::Import(i) => vec![name(*i)],
        Target::Indirect(c) => c.iter().map(|&i| name(i)).collect(),
    }
}

fn wat_fixtures() -> Vec<(String, String)> {
    let mut v: Vec<_> = fs::read_dir(fixtures())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "wat"))
        .map(|p| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                fs::read_to_string(&p).unwrap(),
            )
        })
        .collect();
    v.sort();
    assert!(v.len() >= 5, "corpus too small");
    v
}

#[test]
fn wat_fixtures_match_ground_truth() {
    let mut report = Vec::new();
    let (mut labelled, mut recovered) = (0u64, 0u64);
    let mut missed = Vec::new();
    for (name, text) in wat_fixtures() {
        let wasm = wat::parse_str(&text).unwrap_or_else(|e| panic!("{name}: {e}"));
        let truth = labels(&text);
        assert!(!truth.is_empty(), "{name}: no labels");
        let (m, a) = analyze_full(&wasm);

        // (a) Zero misses, and nothing extra.
        let found: Vec<_> = m
            .sites
            .iter()
            .map(|s| {
                (
                    matches!(s.target, Target::Indirect(_)),
                    import_names(&m, &s.target),
                )
            })
            .collect();
        let want: Vec<_> = truth
            .iter()
            .map(|l| (l.indirect, l.targets.clone()))
            .collect();
        assert_eq!(found, want, "{name}: sites differ from ground truth");

        // (b) Never cheaper than the label.
        for (s, l) in m.sites.iter().zip(&truth) {
            assert!(
                s.class >= l.class,
                "{name}:{}: classified {:?}, ground truth {:?}",
                l.line,
                s.class,
                l.class
            );
        }

        // (c) Exact paths equal the real bytes; count labelled paths recovered.
        let norun = text.contains("@norun");
        let real = if norun { Vec::new() } else { real_paths(&wasm) };
        let env = a.initial_state();
        let start = a.info().start_export;
        let mut exact = 0;
        let mut hints = 0;
        for (s, l) in m.sites.iter().zip(&truth) {
            let mut claimed = Vec::new();
            for c in &s.contexts {
                let Some(p) = &c.path else { continue };
                match eval_path(p, c.root, start, &env) {
                    Some(bytes) => {
                        exact += 1;
                        if !norun {
                            assert!(
                                real.contains(&bytes),
                                "{name}:{}: slice gives {:?}, which the program never passes (real: {:?})",
                                l.line,
                                String::from_utf8_lossy(&bytes),
                                real.iter()
                                    .map(|r| String::from_utf8_lossy(r))
                                    .collect::<Vec<_>>()
                            );
                        }
                        claimed.push(bytes);
                    }
                    None => hints += 1,
                }
            }
            for p in &l.paths {
                labelled += 1;
                if claimed.contains(p) {
                    recovered += 1;
                } else {
                    missed.push(format!(
                        "{name}:{} {:?}",
                        l.line,
                        String::from_utf8_lossy(p)
                    ));
                }
                if !norun {
                    assert!(
                        real.contains(p),
                        "{name}:{}: label is not a real path",
                        l.line
                    );
                }
            }
        }

        // Round trip through the binary format.
        let enc = m.encode().unwrap();
        assert_eq!(Manifest::decode_for(&enc, &wasm).unwrap(), m);
        report.push(format!(
            "{name}: {} sites, {} exact paths, {} hints, manifest {} B",
            m.sites.len(),
            exact,
            hints,
            enc.len()
        ));
    }
    println!("{}", report.join("\n"));
    let recall = recovered * 10_000 / labelled.max(1);
    println!(
        "path recall: {recovered}/{labelled} labelled paths recovered exactly ({recall} bp); \
         not recovered: {}",
        missed.join(", ")
    );
    if std::env::var_os("JAKO_PRINT_BASELINE").is_some() {
        println!("path_recall_bp = {recall}");
    }
    assert!(
        recall >= baseline("path_recall_bp"),
        "path recall {recall} bp is below the baseline"
    );
}

/// Reads `key = value` from `docs/results/M5-baseline.toml`.
fn baseline(key: &str) -> u64 {
    let path = FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/results/M5-baseline.toml");
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .find(|(k, _)| k.trim() == key)
        .map(|(_, v)| v.trim().parse().unwrap())
        .unwrap_or_else(|| panic!("no `{key}` in M5-baseline.toml"))
}

#[test]
fn compiled_apps_match_ground_truth() {
    let text = fs::read_to_string(fixtures().join("apps/truth.txt")).unwrap();
    let mut truth: BTreeMap<String, BTreeMap<String, (usize, OpClass)>> = BTreeMap::new();
    for line in text
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
    {
        let w: Vec<&str> = line.split_whitespace().collect();
        truth
            .entry(w[0].to_string())
            .or_default()
            .insert(w[1].to_string(), (w[2].parse().unwrap(), class(w[3])));
    }
    assert_eq!(truth.len(), 3);
    for (app, want) in &truth {
        let wasm = fs::read(fixtures().join(format!("apps/{app}.wasm"))).unwrap();
        let t = Instant::now();
        let (m, _) = analyze_full(&wasm);
        let elapsed = t.elapsed();
        let mut got: BTreeMap<String, (usize, OpClass)> = BTreeMap::new();
        for s in &m.sites {
            let Target::Import(i) = s.target else {
                panic!("{app}: unexpected indirect syscall site at {}", s.offset);
            };
            let e = got
                .entry(m.imports[i as usize].name.clone())
                .or_insert((0, OpClass::Pure));
            e.0 += 1;
            e.1 = e.1.max(s.class);
        }
        let counts = |m: &BTreeMap<String, (usize, OpClass)>| {
            m.iter().map(|(k, v)| (k.clone(), v.0)).collect::<Vec<_>>()
        };
        assert_eq!(counts(&got), counts(want), "{app}: site counts differ");
        for (imp, (_, c)) in want {
            assert!(got[imp].1 >= *c, "{app}: {imp} classified below its label");
        }
        let enc = m.encode().unwrap();
        println!(
            "{app}: {} bytes, {} sites, {} functions, analyzed in {elapsed:?}, manifest {} B",
            wasm.len(),
            m.sites.len(),
            m.funcs_total,
            enc.len()
        );
    }
}

/// (e) Every single-byte change invalidates the manifest.
#[test]
fn any_byte_change_invalidates_the_manifest() {
    let mut modules: Vec<(String, Vec<u8>, usize)> = wat_fixtures()
        .into_iter()
        .map(|(n, t)| (n, wat::parse_str(&t).unwrap(), 1))
        .collect();
    for app in ["hello", "cat", "spin"] {
        let wasm = fs::read(fixtures().join(format!("apps/{app}.wasm"))).unwrap();
        // Every byte of the small fixtures; a stride through the apps.
        modules.push((app.to_string(), wasm, 97));
    }
    for (name, wasm, stride) in modules {
        let (m, _) = analyze_full(&wasm);
        let enc = m.encode().unwrap();
        assert!(Manifest::decode_for(&enc, &wasm).is_ok());
        let mut checked = 0;
        let mut mutated = wasm.clone();
        for i in (0..wasm.len()).step_by(stride).chain([wasm.len() - 1]) {
            for flip in [0x01u8, 0x80] {
                mutated[i] ^= flip;
                assert!(
                    !m.matches(&mutated),
                    "{name}: byte {i} ^ {flip:#x} kept the manifest"
                );
                assert_eq!(
                    Manifest::decode_for(&enc, &mutated),
                    Err(DecodeError::WrongModule)
                );
                mutated[i] ^= flip;
                checked += 1;
            }
        }
        // A changed length too.
        mutated.push(0);
        assert!(!m.matches(&mutated));
        println!("{name}: {checked} single-byte mutations rejected");
    }
}

struct Real(Instant);
impl Clock for Real {
    fn now_ns(&mut self) -> u64 {
        self.0.elapsed().as_nanos() as u64
    }
}

/// A large synthetic module: many functions with loops, shadow-stack
/// stores, wrappers and syscalls.
fn big_module(funcs: usize) -> Vec<u8> {
    let mut w = String::from(
        r#"(module
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (global $sp (mut i32) (i32.const 65536))
  (data (i32.const 1024) "etc/motd")
  (func $open (param i32 i32 i32) (result i32)
    i32.const 3 i32.const 0 local.get 0 local.get 1 local.get 2
    i64.const 2 i64.const 0 i32.const 0 i32.const 4000 call $path_open)
"#,
    );
    for i in 0..funcs {
        w.push_str(&format!(
            r#"  (func $f{i} (param $n i32) (result i32) (local $p i32) (local $k i32)
    global.get $sp i32.const 32 i32.sub local.tee $p global.set $sp
    local.get $p i64.const 0x64746f6d2f637465 i64.store
    loop $l
      local.get $k i32.const 1 i32.add local.set $k
      local.get $p local.get $k i32.store offset=8
      local.get $k local.get $n i32.lt_u br_if $l
    end
    i32.const 1024 i32.const 8 i32.const {flags} call $open drop
    i32.const 3 i32.const 0 local.get $p i32.const 8 i32.const 0
    i64.const 2 i64.const 0 i32.const 0 i32.const 4000 call $path_open drop
    local.get $p i32.const 32 i32.add global.set $sp
    local.get $k)
"#,
            flags = i % 2
        ));
    }
    w.push_str("  (func (export \"_start\")\n");
    for i in 0..funcs {
        w.push_str(&format!("    i32.const 3 call $f{i} drop\n"));
    }
    w.push_str("  ))\n");
    wat::parse_str(&w).unwrap()
}

/// (d) Bounded by the budget, and resumable to the identical manifest.
#[test]
fn budget_is_respected_and_resume_is_exact() {
    let wasm = big_module(3000);
    let reference = jako_analyzer::analyze(&wasm, Config::default()).unwrap();
    let reference_bytes = reference.encode().unwrap();

    // Resuming after pauses at many different points gives the same bytes.
    for quantum in [1u32, 7, 64, 1000, 9973] {
        let mut a = Analyzer::new(&wasm, Config::default());
        let mut pauses = 0u64;
        let mut last: Option<Manifest> = None;
        while a.step(quantum).unwrap() == Progress::Paused {
            pauses += 1;
            // A partial manifest is a conservative prefix of the final one.
            if pauses.is_power_of_two()
                && let Ok(p) = a.manifest()
            {
                assert!(!p.complete);
                assert!(p.sites.len() <= reference.sites.len());
                for s in &p.sites {
                    let r = reference
                        .sites
                        .iter()
                        .find(|r| r.offset == s.offset)
                        .expect("partial manifest has a site the final one lacks");
                    assert_eq!(s.target, r.target);
                    assert!(s.class >= r.class, "partial manifest is less conservative");
                }
                let enc = p.encode().unwrap();
                assert_eq!(Manifest::decode_for(&enc, &wasm).unwrap(), p);
                last = Some(p);
            }
        }
        assert!(last.is_some() || quantum > 1000);
        let m = a.manifest().unwrap();
        assert_eq!(m.encode().unwrap(), reference_bytes, "quantum {quantum}");
        println!("quantum {quantum}: {pauses} pauses, same manifest");
    }

    // Real time: each run returns within budget + 10%. A host scheduler can
    // preempt the test, so the best of three attempts counts.
    let budget_ns = 20_000_000u64;
    let mut best = f64::MAX;
    for _attempt in 0..3 {
        let mut clock = Real(Instant::now());
        let mut a = Analyzer::new(&wasm, Config::default());
        let mut worst = 0f64;
        let mut runs = 0;
        loop {
            let t0 = clock.now_ns();
            let p = a.run(&mut clock, budget_ns).unwrap();
            let t1 = clock.now_ns();
            runs += 1;
            if p == Progress::Done {
                break;
            }
            worst = worst.max((t1 - t0) as f64 / budget_ns as f64);
        }
        assert!(runs > 2, "module too small to test the budget");
        assert_eq!(a.manifest().unwrap().encode().unwrap(), reference_bytes);
        println!("real clock: {runs} runs of {budget_ns} ns, worst run {worst:.3} × budget");
        best = best.min(worst);
        if best <= 1.10 {
            break;
        }
    }
    assert!(best <= 1.10, "a run took {best:.3} × its budget");
}

/// A read-only platform over a `jako-fs` archive, like the kernel's.
struct FsPlatform {
    fs: jako_fs::Fs<'static>,
    console: Vec<u8>,
    open: Vec<Option<(jako_fs::Ino, u64)>>,
}

impl FsPlatform {
    fn new(files: &[(&str, &[u8])]) -> Self {
        let entries: Vec<_> = files
            .iter()
            .map(|(p, b)| jako_fs::tar::Entry::file(p, b))
            .collect();
        let archive = jako_fs::tar::write(&entries).unwrap();
        let archive: &'static [u8] = Box::leak(archive.into_boxed_slice());
        Self {
            fs: jako_fs::Fs::from_tar(archive).unwrap(),
            console: Vec::new(),
            open: vec![None, Some((jako_fs::Ino::ROOT, 0))],
        }
    }
    fn obj(&mut self, h: Handle) -> Result<&mut (jako_fs::Ino, u64), Errno> {
        self.open
            .get_mut(h.0 as usize)
            .and_then(Option::as_mut)
            .ok_or(Errno::BadHandle)
    }
}

impl Platform for FsPlatform {
    fn write(&mut self, _: Handle, data: &[u8]) -> Result<usize, Errno> {
        self.console.extend_from_slice(data);
        Ok(data.len())
    }
    fn read(&mut self, h: Handle, buf: &mut [u8]) -> Result<usize, Errno> {
        let (ino, off) = *self.obj(h)?;
        let n = self.fs.read(ino, off, buf)?;
        self.obj(h)?.1 += n as u64;
        Ok(n)
    }
    fn open(&mut self, dir: Handle, path: &str, flags: u64) -> Result<Handle, Errno> {
        if flags & (jako_abi::open_flags::WRITE | jako_abi::open_flags::CREATE) != 0 {
            return Err(Errno::ReadOnly);
        }
        let (dir, _) = *self.obj(dir)?;
        let ino = self.fs.lookup(dir, path)?;
        self.open.push(Some((ino, 0)));
        Ok(Handle(self.open.len() as u32 - 1))
    }
    fn close(&mut self, h: Handle) -> Result<(), Errno> {
        self.open
            .get_mut(h.0 as usize)
            .and_then(Option::take)
            .map(|_| ())
            .ok_or(Errno::BadHandle)
    }
    fn stat(&mut self, dir: Handle, path: &str) -> Result<Stat, Errno> {
        let (dir, _) = *self.obj(dir)?;
        self.fs.stat(self.fs.lookup(dir, path)?)
    }
    fn fstat(&mut self, h: Handle) -> Result<Stat, Errno> {
        if h.0 == 0 {
            return Ok(Stat {
                kind: jako_abi::FileKind::CharDevice,
                ino: 0,
                size: 0,
                version: 0,
            });
        }
        let (ino, _) = *self.obj(h)?;
        self.fs.stat(ino)
    }
    fn readdir(&mut self, _: Handle, _: u64) -> Result<Option<(DirEntryHeader, String)>, Errno> {
        Ok(None)
    }
    fn seek(&mut self, h: Handle, offset: i64, whence: u8) -> Result<u64, Errno> {
        let (ino, cur) = *self.obj(h)?;
        let size = self.fs.stat(ino)?.size as i64;
        let base = match whence {
            0 => 0,
            1 => cur as i64,
            _ => size,
        };
        let pos = u64::try_from(base + offset).map_err(|_| Errno::Inval)?;
        self.obj(h)?.1 = pos;
        Ok(pos)
    }
    fn clock_ns(&mut self, _: ClockId) -> Result<u64, Errno> {
        Ok(0)
    }
    fn random(&mut self, buf: &mut [u8]) -> Result<(), Errno> {
        buf.fill(0);
        Ok(())
    }
}

/// The analyzer compiled to WASM (`services/analyze`) agrees with the host
/// build: the same WASI code path the kernel runs. Needs `JAKO_WASM_APPS`
/// (set by `cargo xtask test-host`).
#[test]
fn analyzer_service_in_wasm_matches_the_host() {
    let Ok(dir) = std::env::var("JAKO_WASM_APPS") else {
        eprintln!("JAKO_WASM_APPS not set; skipping");
        return;
    };
    let service = fs::read(format!("{dir}/analyze.wasm")).unwrap();
    let cat = fs::read(fixtures().join("apps/cat.wasm")).unwrap();
    let host = jako_analyzer::analyze(&cat, Config::default()).unwrap();
    let (r, p) = jako_wasm::run(
        &service,
        vec!["analyze".into(), "/bin/cat.wasm".into()],
        &Limits::default(),
        FsPlatform::new(&[("bin/cat.wasm", &cat)]),
    );
    let out = String::from_utf8_lossy(&p.console).into_owned();
    assert_eq!(r, Ok(Outcome::Exited(0)), "{out}");
    let want = format!("analyze: /bin/cat.wasm: {} sites (", host.sites.len());
    assert!(out.starts_with(&want), "{out}");
    assert!(out.contains("manifest verified"), "{out}");
    let size = host.encode().unwrap().len();
    assert!(out.contains(&format!("{size}-byte manifest")), "{out}");
    print!("{out}");
}
