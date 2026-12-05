// SPDX-License-Identifier: GPL-2.0-only
//! `cargo xtask demo`: the M7 measurement, from a clean checkout.
//!
//! Six boots of the jdocs workload (ROADMAP M7), each with QEMU at 4 vCPUs
//! and 4 GiB, the demo corpus on virtio-blk, and a cold cache per session:
//!
//! | storage | script | speculation |
//! |---|---|---|
//! | throttled (slow-media model, 20 MB/s + 2 ms) | realistic | off, on |
//! | fast (no model, host cache warm) | realistic | off, on |
//! | throttled | randomized control | off, on |
//!
//! The kernel prints one `M7 ...` line per session (`kernel/.../demo.rs`).
//! This module parses them and writes `docs/results/M7.md` (the report)
//! and `docs/results/M7.toml` (the numbers).
//!
//! Every comparison is paired: the off and on boots run the same scripts.
//! Confidence intervals are percentile bootstraps over sessions (2000
//! resamples, fixed seed).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The slow-media model of the throttled configuration (`blk_model=`).
pub const THROTTLED: &str = "20,2000";
/// Per-core power assumed when RAPL is not readable, in watts.
pub const ASSUMED_W_PER_CORE: f64 = 2.0;
const PAGE: f64 = 4096.0;
const BOOTSTRAP: usize = 2000;

/// One configuration.
#[derive(Debug, Clone)]
pub struct Run {
    /// Short name (`throttled-real-on`, ...).
    pub name: String,
    /// `blk_model=` value, if throttled.
    pub model: Option<&'static str>,
    /// `real` or `random`.
    pub script: &'static str,
    /// Speculation on.
    pub spec: bool,
}

/// The six configurations.
pub fn runs() -> Vec<Run> {
    let mut v = Vec::new();
    for (storage, model, script) in [
        ("throttled", Some(THROTTLED), "real"),
        ("fast", None, "real"),
        ("throttled", Some(THROTTLED), "random"),
    ] {
        for spec in [false, true] {
            v.push(Run {
                name: format!("{storage}-{script}-{}", if spec { "on" } else { "off" }),
                model,
                script,
                spec,
            });
        }
    }
    v
}

/// One session's line, parsed.
#[derive(Debug, Clone, Default)]
pub struct Session {
    /// Session index in its script.
    pub index: usize,
    /// jdocs' exit status (-1 if it did not exit).
    pub exit: i64,
    /// Latency of each step (0 = app start), nanoseconds.
    pub lat_ns: Vec<u64>,
    /// Render checksum of each step.
    pub sums: Vec<String>,
    /// The numeric fields.
    pub n: BTreeMap<String, u64>,
}

impl Session {
    fn get(&self, k: &str) -> u64 {
        self.n.get(k).copied().unwrap_or(0)
    }
}

/// Parse every `M7 script=... session=...` line of a serial log.
pub fn parse(log: &str) -> Vec<Session> {
    let mut out = Vec::new();
    for line in log.lines() {
        let line = line.trim_end_matches('\r');
        let Some(rest) = line.strip_prefix("M7 ") else {
            continue;
        };
        if !rest.contains(" session=") || rest.contains(" error=") {
            continue;
        }
        let mut s = Session::default();
        for tok in rest.split_whitespace() {
            let Some((k, v)) = tok.split_once('=') else {
                continue;
            };
            match k {
                "session" => s.index = v.parse().unwrap_or(0),
                "exit" => s.exit = v.parse().unwrap_or(-1),
                "lat_ns" => s.lat_ns = v.split(',').filter_map(|x| x.parse().ok()).collect(),
                "sums" => s.sums = v.split(',').map(String::from).collect(),
                "script" => {}
                _ => {
                    if let Ok(x) = v.parse() {
                        s.n.insert(k.to_string(), x);
                    }
                }
            }
        }
        out.push(s);
    }
    out
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % n.max(1) as u64) as usize
    }
}

/// Nearest-rank quantile of `v` (sorted in place), in the same unit.
fn quantile(v: &mut [f64], q: f64) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(f64::total_cmp);
    let rank = ((q * v.len() as f64).ceil() as usize).clamp(1, v.len());
    v[rank - 1]
}

/// Latencies (ms) of the chosen steps of these sessions.
fn latencies(sessions: &[&Session], start: bool) -> Vec<f64> {
    sessions
        .iter()
        .flat_map(|s| {
            s.lat_ns
                .iter()
                .enumerate()
                .filter(move |(i, _)| (*i == 0) == start)
                .map(|(_, &l)| l as f64 / 1e6)
        })
        .collect()
}

/// p50 and p95 of off and on, the differences, and bootstrap CIs.
#[derive(Debug, Clone, Copy, Default)]
pub struct LatencyCmp {
    /// Number of steps compared (per side).
    pub n: usize,
    /// p50 off, on (ms).
    pub p50: (f64, f64),
    /// p95 off, on (ms).
    pub p95: (f64, f64),
    /// p50 on − off and its 95% CI (ms).
    pub d50: (f64, f64, f64),
    /// p95 on − off and its 95% CI (ms).
    pub d95: (f64, f64, f64),
}

fn compare(off: &[Session], on: &[Session], start: bool) -> LatencyCmp {
    let pairs: Vec<(&Session, &Session)> = off
        .iter()
        .filter_map(|a| on.iter().find(|b| b.index == a.index).map(|b| (a, b)))
        .collect();
    let offs: Vec<&Session> = pairs.iter().map(|p| p.0).collect();
    let ons: Vec<&Session> = pairs.iter().map(|p| p.1).collect();
    let (mut lo, mut ln) = (latencies(&offs, start), latencies(&ons, start));
    let n = lo.len().min(ln.len());
    let p50 = (quantile(&mut lo, 0.5), quantile(&mut ln, 0.5));
    let p95 = (quantile(&mut lo, 0.95), quantile(&mut ln, 0.95));
    let mut rng = Rng(0x4D37);
    let mut d50s = Vec::with_capacity(BOOTSTRAP);
    let mut d95s = Vec::with_capacity(BOOTSTRAP);
    for _ in 0..BOOTSTRAP {
        let pick: Vec<usize> = (0..pairs.len()).map(|_| rng.below(pairs.len())).collect();
        let a: Vec<&Session> = pick.iter().map(|&i| offs[i]).collect();
        let b: Vec<&Session> = pick.iter().map(|&i| ons[i]).collect();
        let (mut la, mut lb) = (latencies(&a, start), latencies(&b, start));
        d50s.push(quantile(&mut lb, 0.5) - quantile(&mut la, 0.5));
        d95s.push(quantile(&mut lb, 0.95) - quantile(&mut la, 0.95));
    }
    let ci = |v: &mut Vec<f64>| (quantile(v, 0.025), quantile(v, 0.975));
    let (c50, c95) = (ci(&mut d50s), ci(&mut d95s));
    LatencyCmp {
        n,
        p50,
        p95,
        d50: (p50.1 - p50.0, c50.0, c50.1),
        d95: (p95.1 - p95.0, c95.0, c95.1),
    }
}

/// Totals of a speculation-on run.
#[derive(Debug, Clone, Copy, Default)]
pub struct SpecTotals {
    /// Branches parked.
    pub speculated: u64,
    /// Branches useful / wasted.
    pub useful: u64,
    /// Branches wasted.
    pub wasted: u64,
    /// Pages prefetched / served.
    pub pages_prefetched: u64,
    /// Pages served from the tier.
    pub pages_served: u64,
    /// Page requests by real reads.
    pub pages_req: u64,
    /// Of those, from speculation / from disk (misses).
    pub from_spec: u64,
    /// Misses read from the device.
    pub from_disk: u64,
    /// Stat results served.
    pub stat_served: u64,
    /// Worker CPU (ns): useful, wasted.
    pub cpu_useful_ns: u64,
    /// Worker CPU wasted (ns).
    pub cpu_wasted_ns: u64,
    /// Highest pool usage (frames).
    pub pool_hwm: u64,
    /// Device bytes read.
    pub blk_bytes: u64,
    /// The adaptive threshold after the last session (1/65536).
    pub threshold: u64,
}

fn totals(ss: &[Session]) -> SpecTotals {
    let sum = |k: &str| ss.iter().map(|s| s.get(k)).sum::<u64>();
    SpecTotals {
        speculated: sum("speculated"),
        useful: sum("useful"),
        wasted: sum("wasted"),
        pages_prefetched: sum("pages_prefetched"),
        pages_served: sum("pages_served"),
        pages_req: sum("pages_req"),
        from_spec: sum("from_spec"),
        from_disk: sum("from_disk"),
        stat_served: sum("stat_served"),
        cpu_useful_ns: sum("cpu_useful_ns"),
        cpu_wasted_ns: sum("cpu_wasted_ns"),
        pool_hwm: ss.iter().map(|s| s.get("pool_hwm")).max().unwrap_or(0),
        blk_bytes: sum("blk_bytes"),
        threshold: ss.last().map_or(0, |s| s.get("threshold")),
    }
}

fn pct(num: u64, den: u64) -> String {
    if den == 0 {
        "n/a".into()
    } else {
        format!("{:.1}%", 100.0 * num as f64 / den as f64)
    }
}

/// Watts per busy core from the harness, or `None` if RAPL is unreadable.
fn rapl(root: &Path) -> (Option<f64>, String) {
    let harness = root.join("target/debug/jako-trace-harness");
    let built = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
        .current_dir(root)
        .args(["build", "-p", "jako-trace-harness"])
        .status()
        .is_ok_and(|s| s.success());
    if !built {
        return (None, "the harness did not build".into());
    }
    let fixtures: Vec<PathBuf> = ["nvim", "shell", "make", "git"]
        .iter()
        .map(|n| root.join(format!("crates/jako-learner/fixtures/{n}.trace")))
        .collect();
    let out = Command::new(&harness)
        .arg("power")
        .args(["--seconds", "3"])
        .args(&fixtures)
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let text = String::from_utf8_lossy(&o.stdout).into_owned();
            let w = text
                .split_whitespace()
                .find_map(|t| t.strip_prefix("delta_w=")?.parse().ok());
            (w, text.trim().to_string())
        }
        Ok(o) => (None, String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => (None, format!("{e}")),
    }
}

/// Boot `cmd`, capturing serial to `log`, for at most `timeout`.
pub fn boot(mut cmd: Command, log: &Path, timeout: Duration) -> Result<String, String> {
    let file = fs::File::create(log).map_err(|e| format!("{}: {e}", log.display()))?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(file)
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("cannot start QEMU: {e}"))?;
    let start = Instant::now();
    loop {
        match child.try_wait().map_err(|e| format!("{e}"))? {
            Some(_) => break,
            None if start.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("timed out after {}s", timeout.as_secs()));
            }
            None => std::thread::sleep(Duration::from_millis(200)),
        }
    }
    Ok(String::from_utf8_lossy(&fs::read(log).unwrap_or_default()).into_owned())
}

/// Everything the report needs.
pub struct Results {
    /// Sessions per configuration name.
    pub runs: BTreeMap<String, Vec<Session>>,
    /// Corpus summary.
    pub corpus: String,
    /// Whether the boots used KVM.
    pub kvm: bool,
    /// QEMU version line.
    pub qemu: String,
    /// Host CPU model.
    pub cpu: String,
}

fn ms(x: f64) -> String {
    format!("{x:.2}")
}

fn delta(d: (f64, f64, f64)) -> String {
    format!("{:+.2} [{:+.2}, {:+.2}]", d.0, d.1, d.2)
}

/// Write `docs/results/M7.md` and `M7.toml`.
pub fn report(root: &Path, r: &Results) -> Result<(), String> {
    let get = |name: &str| r.runs.get(name).map(Vec::as_slice).unwrap_or(&[]);
    let (w, rapl_note) = rapl(root);
    let watts = w.unwrap_or(ASSUMED_W_PER_CORE);
    let mut md = String::new();
    let mut toml = String::new();
    let _ = writeln!(md, "<!-- SPDX-License-Identifier: GPL-2.0-only -->");
    let _ = writeln!(md, "# M7 results: jdocs, speculation off vs. on\n");
    let _ = writeln!(
        md,
        "Generated by `cargo xtask demo` ({}). Do not edit by hand; rerun it.\n",
        if r.kvm {
            "KVM"
        } else {
            "**TCG: timings are not representative**"
        }
    );
    let _ = writeln!(md, "## Setup\n");
    let _ = writeln!(md, "- Host: {}; {}.", r.cpu, r.qemu);
    let _ = writeln!(
        md,
        "- Guest: 4 vCPUs, 4 GiB; the corpus on virtio-blk (legacy PCI, read-only), mounted at `/docs`; a cold page cache and no speculative state at the start of every session. The learner keeps what it learned across the sessions of a boot."
    );
    let _ = writeln!(md, "- Corpus: {}.", r.corpus);
    let _ = writeln!(
        md,
        "- **Throttled:** the kernel's slow-media model, 20 MB/s and 2 ms per request, serialized (ADR-0031). **Fast:** no model; the image is in the host page cache."
    );
    let _ = writeln!(
        md,
        "- Sessions: jdocs starts (config, notes listing, the most recently used note), then follows 8 links on scripted keys, 150–350 ms of think time after each render. Realistic scripts follow each note's habitual link 65% of the time and a Zipf-chosen link otherwise. The control picks links uniformly at random."
    );
    let _ = writeln!(
        md,
        "- Latency is from the key's release (or the app's spawn) to jdocs' render mark. Differences are on − off; brackets are 95% bootstrap CIs over sessions. Negative means faster with speculation.\n"
    );

    let mut sections = Vec::new();
    for (title, prefix) in [
        ("Throttled storage, realistic sessions", "throttled-real"),
        ("Fast storage, realistic sessions", "fast-real"),
        ("Randomized control (throttled)", "throttled-random"),
    ] {
        let off = get(&format!("{prefix}-off"));
        let on = get(&format!("{prefix}-on"));
        if off.is_empty() || on.is_empty() {
            sections.push(format!("## {title}\n\nNot run.\n"));
            continue;
        }
        let mut sec = String::new();
        let _ = writeln!(sec, "## {title}\n");
        let mismatched = off
            .iter()
            .filter(|a| {
                on.iter()
                    .find(|b| b.index == a.index)
                    .is_none_or(|b| b.sums != a.sums)
            })
            .count();
        let failed = off.iter().chain(on).filter(|s| s.exit != 0).count();
        let _ = writeln!(
            sec,
            "{} sessions per side. Rendered checksums equal between off and on in {} of {} sessions; {} sessions did not exit cleanly.\n",
            on.len(),
            off.len() - mismatched,
            off.len(),
            failed
        );
        let _ = writeln!(
            sec,
            "| trigger | steps | p50 off | p50 on | Δp50 (ms) | p95 off | p95 on | Δp95 (ms) |"
        );
        let _ = writeln!(sec, "|---|---:|---:|---:|---|---:|---:|---|");
        for (name, start) in [("app start", true), ("open next", false)] {
            let c = compare(off, on, start);
            let _ = writeln!(
                sec,
                "| {name} | {} | {} | {} | {} | {} | {} | {} |",
                c.n,
                ms(c.p50.0),
                ms(c.p50.1),
                delta(c.d50),
                ms(c.p95.0),
                ms(c.p95.1),
                delta(c.d95)
            );
            let key = format!("{prefix}.{}", if start { "start" } else { "next" });
            let _ = writeln!(
                toml,
                "[\"{key}\"]\nsteps = {}\np50_off_ms = {:.3}\np50_on_ms = {:.3}\nd50_ms = [{:.3}, {:.3}, {:.3}]\np95_off_ms = {:.3}\np95_on_ms = {:.3}\nd95_ms = [{:.3}, {:.3}, {:.3}]\n",
                c.n,
                c.p50.0,
                c.p50.1,
                c.d50.0,
                c.d50.1,
                c.d50.2,
                c.p95.0,
                c.p95.1,
                c.d95.0,
                c.d95.1,
                c.d95.2
            );
        }
        let t = totals(on);
        let off_t = totals(off);
        let cpu_total = t.cpu_useful_ns + t.cpu_wasted_ns;
        let wasted_j = t.cpu_wasted_ns as f64 / 1e9 * watts;
        let total_j = cpu_total as f64 / 1e9 * watts;
        let _ = writeln!(sec);
        let _ = writeln!(sec, "| metric | value |");
        let _ = writeln!(sec, "|---|---|");
        let _ = writeln!(sec, "| branches speculated (parked) | {} |", t.speculated);
        let _ = writeln!(
            sec,
            "| precision (branches) = useful / speculated | {} ({} of {}) |",
            pct(t.useful, t.useful + t.wasted),
            t.useful,
            t.useful + t.wasted
        );
        let _ = writeln!(
            sec,
            "| precision (pages) = served / prefetched | {} ({} of {}) |",
            pct(t.pages_served, t.pages_prefetched),
            t.pages_served,
            t.pages_prefetched
        );
        let _ = writeln!(
            sec,
            "| recall = page requests served from speculation / all page requests | {} ({} of {}) |",
            pct(t.from_spec, t.pages_req),
            t.from_spec,
            t.pages_req
        );
        let _ = writeln!(
            sec,
            "| cache misses avoided = from speculation / (from speculation + device reads) | {} |",
            pct(t.from_spec, t.from_spec + t.from_disk)
        );
        let _ = writeln!(
            sec,
            "| CPU on speculation: useful / wasted | {:.2} ms / {:.2} ms |",
            t.cpu_useful_ns as f64 / 1e6,
            t.cpu_wasted_ns as f64 / 1e6
        );
        let _ = writeln!(
            sec,
            "| waste ratio = wasted / (wasted + useful) | {} |",
            pct(t.cpu_wasted_ns, cpu_total)
        );
        let _ = writeln!(
            sec,
            "| energy on speculation (estimate): total / wasted | {:.4} J / {:.4} J at {watts:.2} W per busy core |",
            total_j, wasted_j
        );
        let _ = writeln!(
            sec,
            "| device bytes read: off / on | {:.1} MiB / {:.1} MiB |",
            off_t.blk_bytes as f64 / 1048576.0,
            t.blk_bytes as f64 / 1048576.0
        );
        let _ = writeln!(
            sec,
            "| prefetched but unused | {:.1} MiB |",
            (t.pages_prefetched.saturating_sub(t.pages_served)) as f64 * PAGE / 1048576.0
        );
        let _ = writeln!(
            sec,
            "| speculative pool high-water mark (cap 32 MiB) | {:.2} MiB |",
            t.pool_hwm as f64 * PAGE / 1048576.0
        );
        let _ = writeln!(sec, "| level-B `stat` results served | {} |", t.stat_served);
        let _ = writeln!(
            sec,
            "| jdocs' adaptive threshold at the end | {:.3} |",
            t.threshold as f64 / 65536.0
        );
        let _ = writeln!(
            toml,
            "[\"{prefix}.spec\"]\nchecksum_mismatches = {mismatched}\nfailed_sessions = {failed}\nuseful = {}\nwasted = {}\npages_prefetched = {}\npages_served = {}\npages_req = {}\nfrom_spec = {}\nfrom_disk = {}\ncpu_useful_ns = {}\ncpu_wasted_ns = {}\nenergy_total_j = {total_j:.6}\nenergy_wasted_j = {wasted_j:.6}\npool_hwm_frames = {}\nblk_bytes_off = {}\nblk_bytes_on = {}\nthreshold = {}\n",
            t.useful,
            t.wasted,
            t.pages_prefetched,
            t.pages_served,
            t.pages_req,
            t.from_spec,
            t.from_disk,
            t.cpu_useful_ns,
            t.cpu_wasted_ns,
            t.pool_hwm,
            off_t.blk_bytes,
            t.blk_bytes,
            t.threshold
        );
        sections.push(sec);
    }
    for s in sections {
        let _ = writeln!(md, "{s}");
    }
    let _ = writeln!(md, "## Power\n");
    match w {
        Some(w) => {
            let _ = writeln!(
                md,
                "RAPL cross-check on the host: `jako-trace-harness power` replays the M4 fixtures through the same learner and predictor on one thread. That costs {w:.2} W above idle, and the energy rows above use it.\n\n```\n{rapl_note}\n```\n"
            );
        }
        None => {
            let _ = writeln!(
                md,
                "RAPL was not readable, so the cross-check was skipped: {rapl_note}. The energy rows use an **assumed {ASSUMED_W_PER_CORE} W per busy core**. Rerun with a readable `/sys/class/powercap/*/energy_uj` (for example `sudo chmod o+r` on it) to replace the assumption with a measurement. QEMU has no meaningful power counters.\n"
            );
        }
    }
    let _ = writeln!(
        toml,
        "[power]\nrapl = {}\nwatts_per_core = {watts:.3}\n",
        w.is_some()
    );
    let _ = writeln!(md, "## Notes\n");
    let _ = writeln!(
        md,
        "- The gain comes from level A: the next note's pages are read from the device during think time and promoted into the page cache when jdocs reads them. Parsing and rendering cost the same either way, since the interpreter runs them in both."
    );
    let _ = writeln!(
        md,
        "- On fast storage a cold read costs little, so there is little to hide. The fast-storage rows say how much remains."
    );
    let _ = writeln!(
        md,
        "- In the control, predictions should mostly miss. The adaptive threshold rises when they do, which limits the waste."
    );
    let dir = root.join("docs/results");
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    fs::write(dir.join("M7.md"), md).map_err(|e| format!("M7.md: {e}"))?;
    let header = "# SPDX-License-Identifier: GPL-2.0-only\n# Generated by `cargo xtask demo`.\n\n";
    fs::write(dir.join("M7.toml"), format!("{header}{toml}"))
        .map_err(|e| format!("M7.toml: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_session_lines_and_compares() {
        let log = "noise\nM7 begin script=real sessions=2 spec=1\n\
            M7 script=real session=0 exit=0 spec=0 lat_ns=10000000,20000000,30000000 sums=a,b,c pages_req=5\n\
            M7 script=real session=1 exit=0 spec=0 lat_ns=12000000,22000000,32000000 sums=a,d,e pages_req=6\n";
        let off = parse(log);
        assert_eq!(off.len(), 2);
        assert_eq!(off[1].lat_ns, vec![12_000_000, 22_000_000, 32_000_000]);
        assert_eq!(off[1].get("pages_req"), 6);
        let mut on = off.clone();
        for s in &mut on {
            for l in &mut s.lat_ns {
                *l -= 2_000_000;
            }
        }
        let c = compare(&off, &on, false);
        assert_eq!(c.n, 4);
        assert!((c.d50.0 + 2.0).abs() < 1e-9, "{c:?}");
        assert!(c.d50.1 <= c.d50.0 && c.d50.0 <= c.d50.2);
        let mut v = vec![5.0, 1.0, 3.0, 2.0, 4.0];
        assert_eq!(quantile(&mut v, 0.5), 3.0);
        assert_eq!(quantile(&mut v, 0.95), 5.0);
    }
}
