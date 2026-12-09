// SPDX-License-Identifier: GPL-2.0-only
//! The install-time analyzer as a user-space WASI service (ARCHITECTURE §11,
//! OPEN-03): untrusted modules are parsed here, in ring 3, never in the
//! kernel.
//!
//! Usage: `analyze [--budget-ms=N] MODULE.wasm...`
//!
//! For each module:
//! 1. analyze it in runs of at most `N` ms (default 2000, the install-time
//!    budget), resuming until the manifest is complete;
//! 2. encode the manifest;
//! 3. decode it again against the module bytes, as the kernel would.
//!
//! Each module gets one summary line. Exit status 0 if every module was
//! analyzed and its manifest verified, 1 otherwise.
#![forbid(unsafe_code)]

use std::time::Instant;

use jako_analyzer::{Analyzer, Clock, Config, Manifest, OpClass, Progress};

struct Mono(Instant);

impl Clock for Mono {
    fn now_ns(&mut self) -> u64 {
        u64::try_from(self.0.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn analyze(path: &str, budget_ns: u64) -> Result<String, String> {
    let module = std::fs::read(path).map_err(|e| format!("read: {e}"))?;
    let mut clock = Mono(Instant::now());
    let mut a = Analyzer::new(&module, Config::default());
    let mut runs = 0u32;
    loop {
        runs += 1;
        match a.run(&mut clock, budget_ns) {
            Ok(Progress::Done) => break,
            Ok(Progress::Paused) => {}
            Err(e) => return Err(format!("analysis failed: {e:?}")),
        }
    }
    let elapsed_ms = clock.now_ns() / 1_000_000;
    let m = a.manifest().map_err(|e| format!("manifest: {e:?}"))?;
    let bytes = m.encode().map_err(|e| format!("encode: {e:?}"))?;
    let back = Manifest::decode_for(&bytes, &module).map_err(|e| format!("verify: {e:?}"))?;
    if back != m {
        return Err("manifest changed in a round trip".into());
    }
    let count = |c: OpClass| m.sites.iter().filter(|s| s.class == c).count();
    Ok(format!(
        "{} sites ({} read-only, {} volatile, {} effectful), {} functions, {} run(s), {elapsed_ms} ms, \
         {}-byte manifest verified, sha256 {}",
        m.sites.len(),
        count(OpClass::ReadOnly) + count(OpClass::Pure),
        count(OpClass::Volatile),
        count(OpClass::EffectfulBuffer) + count(OpClass::EffectfulSkip),
        m.funcs_total,
        runs,
        bytes.len(),
        hex(m.module_hash.get(..8).unwrap_or(&[])),
    ))
}

fn main() {
    let mut budget_ms = 2000u64;
    let mut modules = Vec::new();
    for arg in std::env::args().skip(1) {
        match arg.strip_prefix("--budget-ms=") {
            Some(v) => match v.parse() {
                Ok(n) => budget_ms = n,
                Err(_) => {
                    eprintln!("analyze: bad budget {v:?}");
                    std::process::exit(2);
                }
            },
            None => modules.push(arg),
        }
    }
    if modules.is_empty() {
        eprintln!("usage: analyze [--budget-ms=N] MODULE.wasm...");
        std::process::exit(2);
    }
    let mut status = 0;
    for path in &modules {
        match analyze(path, budget_ms.saturating_mul(1_000_000)) {
            Ok(summary) => println!("analyze: {path}: {summary}"),
            Err(e) => {
                println!("analyze: {path}: {e}");
                status = 1;
            }
        }
    }
    std::process::exit(status);
}
