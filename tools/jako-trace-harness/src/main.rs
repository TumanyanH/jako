// SPDX-License-Identifier: GPL-2.0-only
//! Linux host harness for the learner (ADR-0005): records real-app syscall
//! traces into `jako-learner` fixtures and evaluates the learner on them.
//!
//! ```text
//! jako-trace-harness record --app NAME --out FILE [--append]
//!                           [--backend ptrace|ebpf] [--bpf-object PATH]
//!                           [--scrub FROM=TO]... -- CMD [ARGS...]
//! jako-trace-harness eval [--focus PREFIX] [--collapse N] FILE...
//! jako-trace-harness check FILE...
//! jako-trace-harness syscalls
//! ```
#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
mod ebpf;
mod linux;
#[cfg(target_os = "linux")]
mod ptrace;
mod scrub;

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;

use jako_learner::eval::{self, Report};
use jako_learner::fixture::{self, Writer};
use jako_learner::{Config, Trigger};

use crate::linux::{Out, Raw, Tracker};
use crate::scrub::Scrubber;

const USAGE: &str = "\
usage:
  jako-trace-harness record --app NAME --out FILE [--append]
                            [--backend ptrace|ebpf] [--bpf-object PATH]
                            [--scrub FROM=TO]... -- CMD [ARGS...]
  jako-trace-harness eval [--focus PREFIX] [--collapse N] FILE...
                                       top-1/top-3 accuracy per learner order;
                                       --focus also scores paths under PREFIX alone,
                                       --collapse sets the extension-class threshold
                                       (0 = off)
  jako-trace-harness check FILE...     parse, and look for unscrubbed personal data
  jako-trace-harness syscalls          list the traced syscalls
  jako-trace-harness power [--seconds N] FILE...
                                       RAPL cross-check (M7): package power while
                                       idle and while one thread replays the
                                       fixtures through the learner and predictor;
                                       prints `power: ... delta_w=W` (needs
                                       readable /sys/class/powercap energy_uj)

backends:
  ptrace  unprivileged (traces the harness's own child); default
  ebpf    raw_syscalls tracepoints via aya; needs root or CAP_BPF+CAP_PERFMON,
          and the object built by `cargo xtask trace-ebpf`
";

/// Default location of the eBPF object built by `cargo xtask trace-ebpf`.
const DEFAULT_BPF_OBJECT: &str = "target/bpfel-unknown-none/release/jako-trace-ebpf";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("record") => record(args.get(1..).unwrap_or(&[])),
        Some("eval") => evaluate(args.get(1..).unwrap_or(&[])),
        Some("check") => check(args.get(1..).unwrap_or(&[])),
        Some("power") => power(args.get(1..).unwrap_or(&[])),
        Some("syscalls") => {
            for (nr, name, kind) in linux::SYSCALLS {
                println!("{nr:4} {name:12} {kind:?}");
            }
            Ok(())
        }
        Some("-h" | "--help" | "help") => {
            print!("{USAGE}");
            Ok(())
        }
        _ => Err(format!("missing or unknown command\n\n{USAGE}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("jako-trace-harness: {e}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Debug, Default)]
struct RecordOpts {
    app: Option<String>,
    out: Option<PathBuf>,
    append: bool,
    backend: String,
    bpf_object: Option<PathBuf>,
    scrub: Vec<(String, String)>,
    cmd: Vec<String>,
}

fn parse_record(args: &[String]) -> Result<RecordOpts, String> {
    let mut o = RecordOpts {
        backend: "ptrace".into(),
        ..RecordOpts::default()
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || it.next().cloned().ok_or(format!("{a} needs a value"));
        match a.as_str() {
            "--app" => o.app = Some(val()?),
            "--out" => o.out = Some(val()?.into()),
            "--append" => o.append = true,
            "--backend" => o.backend = val()?,
            "--bpf-object" => o.bpf_object = Some(val()?.into()),
            "--scrub" => {
                let v = val()?;
                let (from, to) = v.split_once('=').ok_or("--scrub wants FROM=TO")?;
                o.scrub.push((
                    from.trim_end_matches('/').into(),
                    to.trim_end_matches('/').into(),
                ));
            }
            "--" => {
                o.cmd = it.cloned().collect();
                break;
            }
            other => return Err(format!("unknown option {other}\n\n{USAGE}")),
        }
    }
    if o.cmd.is_empty() {
        return Err(format!("no command after --\n\n{USAGE}"));
    }
    Ok(o)
}

fn record(args: &[String]) -> Result<(), String> {
    let o = parse_record(args)?;
    let app = o.app.clone().ok_or("--app is required")?;
    let out = o.out.clone().ok_or("--out is required")?;
    let scrubber = Scrubber::for_current_user(&o.scrub);

    let mut w = if o.append && out.exists() {
        let text = std::fs::read_to_string(&out).map_err(|e| format!("{}: {e}", out.display()))?;
        let t = fixture::parse(&text)
            .map_err(|e| format!("{}:{}: {:?}", out.display(), e.line, e.kind))?;
        if t.app != app {
            return Err(format!(
                "{} is for app `{}`, not `{app}`",
                out.display(),
                t.app
            ));
        }
        Writer::append_to(text)
    } else {
        Writer::new(
            &app,
            &[
                "SPDX-License-Identifier: GPL-2.0-only",
                "Recorded by jako-trace-harness; paths scrubbed (see `check`).",
            ],
        )
    };

    let mut tracker = Tracker::default();
    let mut ops = 0usize;
    let mut started = false;
    let mut sink = |raw: Raw| {
        if let Raw::Start { tgid, .. } = raw {
            let cwd = std::fs::read_link(format!("/proc/{tgid}/cwd"))
                .map(|p| p.into_os_string().into_encoded_bytes())
                .unwrap_or_else(|_| b"/".to_vec());
            tracker.add_root(tgid, cwd);
        }
        match tracker.on(raw) {
            Some(Out::Trigger(ts, Trigger::AppStart)) => {
                w.session(ts);
                w.trigger(ts, Trigger::AppStart);
                started = true;
            }
            Some(Out::Trigger(ts, t)) if started => w.trigger(ts, t),
            Some(Out::Op {
                ts_ns,
                op,
                outcome,
                path,
            }) if started => {
                w.op(ts_ns, op, outcome, &scrubber.apply(&path));
                ops += 1;
            }
            _ => {}
        }
    };
    let status = match o.backend.as_str() {
        #[cfg(target_os = "linux")]
        "ptrace" => ptrace::record(&o.cmd, &mut sink)?,
        #[cfg(target_os = "linux")]
        "ebpf" => {
            let obj = o
                .bpf_object
                .clone()
                .unwrap_or_else(|| DEFAULT_BPF_OBJECT.into());
            ebpf::record(&o.cmd, &obj, &mut sink)?
        }
        other => return Err(format!("unknown backend `{other}`")),
    };
    if !started {
        return Err("the command never started (exec failed?)".into());
    }
    std::fs::write(&out, &w.out).map_err(|e| format!("{}: {e}", out.display()))?;
    eprintln!(
        "jako-trace-harness: {} ops recorded to {} (command exited {status})",
        ops,
        out.display()
    );
    Ok(())
}

fn load(path: &str) -> Result<fixture::Trace, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    fixture::parse(&text).map_err(|e| format!("{path}:{}: {:?}", e.line, e.kind))
}

fn evaluate(args: &[String]) -> Result<(), String> {
    let mut focus = None;
    let mut collapse = Config::default().collapse_after;
    let mut files = args;
    loop {
        match files {
            [flag, v, rest @ ..] if flag == "--focus" => {
                focus = Some(v.as_str());
                files = rest;
            }
            [flag, v, rest @ ..] if flag == "--collapse" => {
                collapse = v.parse().map_err(|_| "--collapse wants a number")?;
                files = rest;
            }
            _ => break,
        }
    }
    if files.is_empty() {
        return Err("eval: no fixture files".into());
    }
    let pct = |bp: u64| format!("{}.{:02}%", bp / 100, bp % 100);
    let mut table = String::from(
        "| app | sessions | ops | order | top-1 | top-3 | top-3 concrete | focus ops | focus top-3 | focus top-3 concrete | templates | model bytes |\n\
         |---|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|\n",
    );
    for f in files {
        let trace = load(f)?;
        for (order, name) in [(0u8, "frequency"), (1, "1st order"), (2, "2nd order")] {
            let cfg = Config {
                max_order: order,
                collapse_after: collapse,
                ..Config::default()
            };
            let r: Report = eval::evaluate(&trace, cfg, focus).map_err(|_| "out of memory")?;
            let _ = writeln!(
                table,
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                r.app,
                r.sessions,
                r.ops,
                name,
                pct(r.top1_bp()),
                pct(r.top3_bp()),
                pct(r.top3_concrete_bp()),
                r.focus_ops,
                pct(r.focus_top3_bp()),
                pct(r.focus_top3_concrete_bp()),
                r.templates,
                r.mem_bytes
            );
        }
    }
    print!("{table}");
    Ok(())
}

fn check(files: &[String]) -> Result<(), String> {
    let scrubber = Scrubber::for_current_user(&[]);
    let mut bad = 0;
    for f in files {
        let text = std::fs::read_to_string(f).map_err(|e| format!("{f}: {e}"))?;
        let t = fixture::parse(&text).map_err(|e| format!("{f}:{}: {:?}", e.line, e.kind))?;
        let leaks = scrubber.leaks(&text);
        for (n, line) in leaks.iter().take(10) {
            eprintln!("{f}:{n}: personal data: {line}");
        }
        bad += leaks.len();
        println!(
            "{f}: app {}, {} sessions, {} ops, {} suspicious lines",
            t.app,
            t.sessions.len(),
            t.ops(),
            leaks.len()
        );
    }
    if bad > 0 {
        return Err(format!("{bad} line(s) with personal data"));
    }
    Ok(())
}

/// The RAPL package domains: `(energy_uj path, max_energy_range_uj)`.
fn rapl_packages() -> Result<Vec<(PathBuf, u64)>, String> {
    let base = std::path::Path::new("/sys/class/powercap");
    let mut out = Vec::new();
    let entries = std::fs::read_dir(base).map_err(|e| format!("{}: {e}", base.display()))?;
    for e in entries.flatten() {
        let dir = e.path();
        let name = std::fs::read_to_string(dir.join("name")).unwrap_or_default();
        if !name.trim().starts_with("package") {
            continue;
        }
        let max = std::fs::read_to_string(dir.join("max_energy_range_uj"))
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(u64::MAX);
        out.push((dir.join("energy_uj"), max));
    }
    if out.is_empty() {
        return Err("no RAPL package domain under /sys/class/powercap".into());
    }
    Ok(out)
}

fn rapl_read(domains: &[(PathBuf, u64)]) -> Result<Vec<u64>, String> {
    domains
        .iter()
        .map(|(p, _)| {
            std::fs::read_to_string(p)
                .map_err(|e| {
                    format!(
                        "{}: {e} (RAPL needs root, or a readable energy_uj)",
                        p.display()
                    )
                })?
                .trim()
                .parse()
                .map_err(|_| format!("{}: not a number", p.display()))
        })
        .collect()
}

/// Joules used between two readings, handling counter wrap.
fn rapl_joules(domains: &[(PathBuf, u64)], a: &[u64], b: &[u64]) -> f64 {
    domains
        .iter()
        .zip(a.iter().zip(b))
        .map(|((_, max), (x, y))| {
            let d = if y >= x { y - x } else { max - x + y };
            d as f64 / 1e6
        })
        .sum()
}

fn power(args: &[String]) -> Result<(), String> {
    let mut seconds = 3.0f64;
    let mut files = args;
    if let [flag, v, rest @ ..] = files
        && flag == "--seconds"
    {
        seconds = v.parse().map_err(|_| "--seconds wants a number")?;
        files = rest;
    }
    if files.is_empty() {
        return Err("power: no fixture files".into());
    }
    let traces: Vec<fixture::Trace> = files.iter().map(|f| load(f)).collect::<Result<_, _>>()?;
    let domains = rapl_packages()?;
    let window = std::time::Duration::from_secs_f64(seconds);
    // Idle baseline.
    let e0 = rapl_read(&domains)?;
    let t0 = std::time::Instant::now();
    std::thread::sleep(window);
    let e1 = rapl_read(&domains)?;
    let idle_w = rapl_joules(&domains, &e0, &e1) / t0.elapsed().as_secs_f64();
    // One thread replaying the fixtures through the learner and predictor.
    let e2 = rapl_read(&domains)?;
    let t1 = std::time::Instant::now();
    let mut ops = 0u64;
    while t1.elapsed() < window {
        for t in &traces {
            let mut l = jako_learner::Learner::new(Config::default());
            let r = eval::replay(&mut l, t, None, |_| {}).map_err(|_| "out of memory")?;
            ops += r.records as u64;
        }
    }
    let busy_s = t1.elapsed().as_secs_f64();
    let e3 = rapl_read(&domains)?;
    let busy_w = rapl_joules(&domains, &e2, &e3) / busy_s;
    println!(
        "power: idle_w={idle_w:.3} busy_w={busy_w:.3} delta_w={:.3} ops_per_s={:.0} seconds={seconds}",
        busy_w - idle_w,
        ops as f64 / busy_s
    );
    Ok(())
}
