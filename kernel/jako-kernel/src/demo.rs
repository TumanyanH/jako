// SPDX-License-Identifier: GPL-2.0-only
//! The M7 session runner: `jako.demo=NAME` on the command line runs every
//! session of `/docs/sessions/NAME.txt` through jdocs and prints one
//! `M7 ...` line of measurements per session (parsed by `cargo xtask demo`).
//!
//! Each session starts cold:
//! - the page cache is dropped;
//! - every speculative branch is discarded;
//! - the per-session counters are reset.
//!
//! What the learner learned stays, as it would across a user's sessions.
//! `jako.sessions=N` runs only the first N.
#![cfg_attr(feature = "test-boot", allow(dead_code))]

use crate::arch::task::ThreadId;
use crate::blk;
use crate::docs;
use crate::input::{self, Mark};
use crate::proc::{self, ExitReason};
use crate::spec;
use crate::vfs;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;
use jako_core::sched::Class;

/// The workload's program, as wasmrt's argument string.
pub const JDOCS: &str = "/bin/jdocs.wasm";

/// What one session measured.
#[derive(Debug, Clone)]
pub struct SessionResult {
    /// How jdocs ended.
    pub exit: Option<ExitReason>,
    /// One mark per rendered step.
    pub marks: Vec<Mark>,
    /// Speculation counters of the session.
    pub spec: spec::SpecStats,
    /// Page-cache counters of the session.
    pub cache: docs::CacheStats,
    /// Device counters of the session (difference).
    pub blk: blk::BlkStats,
    /// jdocs' adaptive threshold after the session (1/65536).
    pub threshold: u16,
    /// jdocs' console output.
    #[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
    pub output: Vec<u8>,
    /// Wall time of the session, in nanoseconds.
    pub wall_ns: u64,
}

/// The whole contents of a file on the document disk.
pub fn read_disk_file(path: &str) -> Option<Vec<u8>> {
    use crate::namespace::{self, View};
    let root = namespace::root(namespace::BOOT_SESSION, View::Native).ok()?;
    let node = vfs::resolve(root, path, &mut ()).ok()?;
    let size = usize::try_from(vfs::stat(node, &mut ()).ok()?.size).ok()?;
    let mut data = alloc::vec![0u8; size];
    let mut at = 0;
    while at < size {
        let n = vfs::read(node, at as u64, data.get_mut(at..)?).ok()?;
        if n == 0 {
            break;
        }
        at += n;
    }
    data.truncate(at);
    Some(data)
}

/// Parse a session script: one session per line of `code:think_ms` pairs.
pub fn parse_sessions(text: &str) -> Vec<Vec<(u16, u32)>> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            l.split_whitespace()
                .filter_map(|p| {
                    let (c, t) = p.split_once(':')?;
                    Some((c.parse().ok()?, t.parse().ok()?))
                })
                .collect()
        })
        .collect()
}

fn wait(id: ThreadId, max_ticks: u64) -> Option<ExitReason> {
    let deadline = proc::ticks() + max_ticks;
    while proc::ticks() < deadline {
        if let Some(Some((reason, _))) = proc::with_process(id, |p| p.exit) {
            return Some(reason);
        }
        proc::sleep_ticks(2);
    }
    None
}

/// Run one session of jdocs with `steps`, cold. Needs the scheduler.
pub fn run_session(steps: &[(u16, u32)]) -> Result<SessionResult, String> {
    let runtime = vfs::read_file("/sbin/wasmrt").ok_or("no /sbin/wasmrt")?;
    spec::discard_all();
    spec::wait_idle();
    docs::drop_cache();
    docs::reset_stats();
    spec::reset_stats();
    let blk0 = blk::stats();
    let t0 = crate::arch::timer::now_ns();
    input::start(steps);
    let id = proc::spawn_elf(runtime, JDOCS, Class::Normal)
        .map_err(|e| alloc::format!("spawn: {e:?}"))?;
    let think: u64 = steps.iter().map(|&(_, t)| u64::from(t)).sum();
    let exit = wait(id, 60_000 + think);
    if exit.is_none() {
        let _ = proc::kill(id);
    }
    let output = proc::collect(id).map(|p| p.output).unwrap_or_default();
    let marks = input::finish();
    let wall_ns = crate::arch::timer::now_ns() - t0;
    spec::wait_idle();
    let blk1 = blk::stats();
    Ok(SessionResult {
        exit,
        marks,
        spec: spec::stats(),
        cache: docs::stats(),
        blk: blk::BlkStats {
            requests: blk1.requests - blk0.requests,
            bytes: blk1.bytes - blk0.bytes,
        },
        threshold: spec::threshold_of(JDOCS),
        output,
        wall_ns,
    })
}

/// The `M7 ...` line for session `k` of `name`.
pub fn report_line(name: &str, k: usize, r: &SessionResult) -> String {
    let mut line = String::new();
    let exit = match r.exit {
        Some(ExitReason::Exited(c)) => c as i64,
        _ => -1,
    };
    let _ = write!(
        line,
        "M7 script={name} session={k} exit={exit} spec={} wall_ns={}",
        u8::from(spec::enabled()),
        r.wall_ns
    );
    line.push_str(" lat_ns=");
    for (i, m) in r.marks.iter().enumerate() {
        let _ = write!(line, "{}{}", if i > 0 { "," } else { "" }, m.latency_ns);
    }
    line.push_str(" sums=");
    for (i, m) in r.marks.iter().enumerate() {
        let _ = write!(line, "{}{:x}", if i > 0 { "," } else { "" }, m.value);
    }
    let s = &r.spec;
    let c = &r.cache;
    let _ = write!(
        line,
        " speculated={} prefetches={} useful={} wasted={} cpu_useful_ns={} cpu_wasted_ns={} \
         pages_prefetched={} pages_served={} stat_served={} pages_req={} hits={} from_spec={} \
         from_disk={} disk_wait_ns={} blk_requests={} blk_bytes={} pool_hwm={} threshold={} \
         live={} pool_frames={}",
        s.speculated,
        s.prefetches,
        s.useful,
        s.wasted,
        s.cpu_useful_ns,
        s.cpu_wasted_ns,
        s.pages_prefetched,
        s.pages_served,
        s.served,
        c.requested,
        c.hits,
        c.from_spec,
        c.from_disk,
        c.disk_wait_ns,
        r.blk.requests,
        r.blk.bytes,
        s.pool_high_water,
        r.threshold,
        s.live_branches,
        s.pool_frames
    );
    line
}

/// Run the sessions of `/docs/sessions/NAME.txt` (at most `limit`).
/// Returns whether every session exited with 0.
pub fn run(name: &str, limit: Option<usize>) -> bool {
    let path = alloc::format!("/docs/sessions/{name}.txt");
    let Some(text) = read_disk_file(&path) else {
        println!("M7 error=no-script path={path}");
        return false;
    };
    let sessions = parse_sessions(&String::from_utf8_lossy(&text));
    let n = limit.unwrap_or(sessions.len()).min(sessions.len());
    println!(
        "M7 begin script={name} sessions={n} spec={}",
        u8::from(spec::enabled())
    );
    let mut ok = true;
    for (k, steps) in sessions.iter().take(n).enumerate() {
        match run_session(steps) {
            Ok(r) => {
                ok &= r.exit == Some(ExitReason::Exited(0)) && r.marks.len() == steps.len() + 1;
                println!("{}", report_line(name, k, &r));
            }
            Err(e) => {
                ok = false;
                println!("M7 script={name} session={k} error={e}");
            }
        }
    }
    println!("M7 end script={name} ok={}", u8::from(ok));
    ok
}
