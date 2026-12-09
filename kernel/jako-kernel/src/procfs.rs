// SPDX-License-Identifier: GPL-2.0-only
//! A minimal synthetic `/proc` for the Linux view (U5, ADR-0049).
//!
//! Just what `ps`, `top` and htop read:
//! - `/proc/{stat,meminfo,uptime,loadavg,cpuinfo,version}`;
//! - `/proc/self` and `/proc/thread-self`, links to the caller;
//! - `/proc/<pid>/{stat,statm,status,cmdline,comm}` and
//!   `/proc/<pid>/task/<tid>/` with the same files per thread.
//!
//! Files are generated when read, from the scheduler's records
//! ([`crate::proc::snapshot`]), the frame allocator and the CPU time
//! counted here on every timer tick. Times are in Linux's `USER_HZ`
//! (100 per second); the timer runs at 1 kHz. Memory per process is the
//! mapped size only: resident pages are not counted (`statm` and
//! `VmRSS` show 0).
//!
//! Nothing here is versioned or recorded: `/proc` is a view of the
//! present moment, like `/dev`, and undo has nothing of it to restore.

use crate::arch;
use crate::proc::{self, ProcInfo};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::Write;
use core::sync::atomic::{AtomicU64, Ordering};
use jako_abi::{Errno, FileKind};

/// A `/proc` node: `tgid` 0 is the top level; `tid` 0 is the process
/// itself, anything else one of its threads under `task/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct P {
    /// The process, or 0.
    pub tgid: u32,
    /// The thread, or 0.
    pub tid: u32,
    /// Which file.
    pub file: F,
}

/// A file (or directory) of `/proc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum F {
    /// A directory: `/proc`, `/proc/<pid>` or `.../task/<tid>`.
    Dir,
    /// `/proc/<pid>/task`.
    Tasks,
    /// `/proc/self`.
    SelfLink,
    /// `/proc/thread-self`.
    ThreadSelf,
    /// `/proc/stat`.
    Stat,
    /// `/proc/meminfo`.
    Meminfo,
    /// `/proc/uptime`.
    Uptime,
    /// `/proc/loadavg`.
    Loadavg,
    /// `/proc/cpuinfo`.
    Cpuinfo,
    /// `/proc/version`.
    Version,
    /// `/proc/<pid>/stat`.
    PidStat,
    /// `/proc/<pid>/statm`.
    Statm,
    /// `/proc/<pid>/status`.
    Status,
    /// `/proc/<pid>/cmdline`.
    Cmdline,
    /// `/proc/<pid>/comm`.
    Comm,
}

impl P {
    /// `/proc` itself.
    pub const ROOT: P = P {
        tgid: 0,
        tid: 0,
        file: F::Dir,
    };
}

const TOP: &[(&str, F)] = &[
    ("cpuinfo", F::Cpuinfo),
    ("loadavg", F::Loadavg),
    ("meminfo", F::Meminfo),
    ("self", F::SelfLink),
    ("stat", F::Stat),
    ("thread-self", F::ThreadSelf),
    ("uptime", F::Uptime),
    ("version", F::Version),
];

const PER_PID: &[(&str, F)] = &[
    ("cmdline", F::Cmdline),
    ("comm", F::Comm),
    ("stat", F::PidStat),
    ("statm", F::Statm),
    ("status", F::Status),
    ("task", F::Tasks),
];

/// CPUs counted in `/proc/stat`.
const MAX_CPUS: usize = 64;
/// Per CPU: ticks spent running a process, and idle.
static BUSY: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static IDLE: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Ticks between load-average samples (Linux's 5 s).
pub const LOAD_EVERY: u64 = 5000;
/// The three load averages, fixed point with [`FSHIFT`] bits.
static LOAD: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
const FSHIFT: u32 = 11;
const FIXED_1: u64 = 1 << FSHIFT;
/// `FIXED_1 / exp(5 s / 1, 5, 15 min)`, as Linux has them.
const EXP: [u64; 3] = [1884, 2014, 2037];

/// Timer hook: CPU `cpu` spent this tick running a process (`busy`) or
/// not.
pub fn account(cpu: usize, busy: bool) {
    if let Some(c) = if busy { BUSY.get(cpu) } else { IDLE.get(cpu) } {
        c.fetch_add(1, Ordering::Relaxed);
    }
}

/// Timer hook every [`LOAD_EVERY`] ticks: `running` threads want a CPU.
pub fn sample_load(running: u64) {
    let n = running * FIXED_1;
    for (l, e) in LOAD.iter().zip(EXP) {
        let old = l.load(Ordering::Relaxed);
        l.store((old * e + n * (FIXED_1 - e)) / FIXED_1, Ordering::Relaxed);
    }
}

/// Ticks (1 kHz) to `USER_HZ` (100).
fn hz(ticks: u64) -> u64 {
    ticks / 10
}

fn cpus() -> usize {
    arch::smp::cpu_count().clamp(1, MAX_CPUS)
}

/// The caller's thread and process.
fn caller() -> (u64, u64) {
    proc::with_current(|p| (p.pid, p.tgid)).unwrap_or((0, 0))
}

fn threads(tgid: u32) -> Vec<ProcInfo> {
    proc::snapshot(Some(u64::from(tgid)))
}

/// The kind of `p`.
pub fn kind(p: P) -> FileKind {
    match p.file {
        F::Dir | F::Tasks => FileKind::Directory,
        F::SelfLink | F::ThreadSelf => FileKind::Symlink,
        _ => FileKind::Regular,
    }
}

/// Its inode number (below `vfs::SYNTH_INO_BIT`; above the namespace
/// directories' and the devices').
pub fn ino(p: P) -> u64 {
    (1 << 41)
        | (u64::from(p.tgid & 0xF_FFFF) << 20)
        | (u64::from(p.tid & 0xFFFF) << 4)
        | p.file as u64
}

/// Look `name` up in directory `dir`.
pub fn lookup(dir: P, name: &str) -> Result<P, Errno> {
    match dir.file {
        F::Dir if dir.tgid == 0 => {
            if let Some(&(_, file)) = TOP.iter().find(|(n, _)| *n == name) {
                return Ok(P { file, ..P::ROOT });
            }
            let tgid: u32 = name.parse().map_err(|_| Errno::NoEnt)?;
            let alive = tgid != 0 && threads(tgid).iter().any(|t| t.pid == t.tgid);
            alive
                .then_some(P {
                    tgid,
                    tid: 0,
                    file: F::Dir,
                })
                .ok_or(Errno::NoEnt)
        }
        F::Dir => PER_PID
            .iter()
            .find(|(n, f)| *n == name && (dir.tid == 0 || *f != F::Tasks))
            .map(|&(_, file)| P { file, ..dir })
            .ok_or(Errno::NoEnt),
        F::Tasks => {
            let tid: u32 = name.parse().map_err(|_| Errno::NoEnt)?;
            let alive = threads(dir.tgid).iter().any(|t| t.pid == u64::from(tid));
            alive
                .then_some(P {
                    tgid: dir.tgid,
                    tid,
                    file: F::Dir,
                })
                .ok_or(Errno::NoEnt)
        }
        _ => Err(Errno::NotDir),
    }
}

/// The entries of directory `dir`, in order.
pub fn list(dir: P) -> Result<Vec<(String, P)>, Errno> {
    let mut out = Vec::new();
    match dir.file {
        F::Dir if dir.tgid == 0 => {
            for &(n, file) in TOP {
                out.push((n.to_string(), P { file, ..P::ROOT }));
            }
            for t in proc::snapshot(None) {
                if t.pid == t.tgid
                    && let Ok(tgid) = u32::try_from(t.tgid)
                {
                    out.push((
                        tgid.to_string(),
                        P {
                            tgid,
                            tid: 0,
                            file: F::Dir,
                        },
                    ));
                }
            }
        }
        F::Dir => {
            for &(n, file) in PER_PID {
                if dir.tid == 0 || file != F::Tasks {
                    out.push((n.to_string(), P { file, ..dir }));
                }
            }
        }
        F::Tasks => {
            for t in threads(dir.tgid) {
                if let Ok(tid) = u32::try_from(t.pid) {
                    out.push((
                        tid.to_string(),
                        P {
                            tgid: dir.tgid,
                            tid,
                            file: F::Dir,
                        },
                    ));
                }
            }
        }
        _ => return Err(Errno::NotDir),
    }
    Ok(out)
}

/// The target of `/proc/self` or `/proc/thread-self`.
pub fn readlink(p: P, out: &mut String) -> Result<(), Errno> {
    let (pid, tgid) = caller();
    match p.file {
        F::SelfLink => {
            let _ = write!(out, "{tgid}");
        }
        F::ThreadSelf => {
            let _ = write!(out, "{tgid}/task/{pid}");
        }
        _ => return Err(Errno::Inval),
    }
    Ok(())
}

/// Read file `p` at `offset`.
pub fn read(p: P, offset: u64, buf: &mut [u8]) -> Result<usize, Errno> {
    match kind(p) {
        FileKind::Directory => return Err(Errno::IsDir),
        FileKind::Symlink => return Err(Errno::Inval),
        _ => {}
    }
    let text = contents(p)?;
    let start = usize::try_from(offset)
        .unwrap_or(usize::MAX)
        .min(text.len());
    let n = buf.len().min(text.len() - start);
    buf[..n].copy_from_slice(&text.as_bytes()[start..start + n]);
    Ok(n)
}

/// `comm`: the program's file name, at most 15 bytes.
fn comm(args: &str) -> &str {
    let prog = args.split(' ').next().unwrap_or("");
    let base = prog.rsplit('/').next().unwrap_or(prog);
    let base = base.strip_suffix(".elf").unwrap_or(base);
    let base = base.strip_suffix(".wasm").unwrap_or(base);
    let mut end = base.len().min(15);
    while !base.is_char_boundary(end) {
        end -= 1;
    }
    &base[..end]
}

/// One thread's `stat` line.
fn pid_stat(t: &ProcInfo, nthreads: usize, utime: u64) -> String {
    let view = t.linux.as_ref().map(|l| l.lock().proc_view());
    let own = |v: u64| if v == 0 { t.tgid } else { v };
    let (pgrp, session) = view.map_or((t.tgid, t.tgid), |v| (own(v.pgid), own(v.sid)));
    let tty = view
        .and_then(|v| v.tty)
        .map_or(0, |n| (136 << 8) | n as u64);
    let state = if view.is_some_and(|v| v.stopped) {
        'T'
    } else {
        char::from(t.state)
    };
    let vsize = view.map_or(0, |v| v.vsize);
    // Fields 1-52 of proc(5); what Jako doesn't track is 0.
    format!(
        "{} ({}) {} {} {} {} {} {} 0 0 0 0 0 {} 0 0 0 20 0 {} 0 {} {} 0 \
         18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 17 {} 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n",
        t.pid,
        comm(&t.args),
        state,
        t.ppid,
        pgrp,
        session,
        tty,
        if tty == 0 { -1 } else { pgrp as i64 },
        hz(utime),
        nthreads,
        hz(t.start_tick),
        vsize,
        t.cpu,
    )
}

/// The text of file `p`.
fn contents(p: P) -> Result<String, Errno> {
    let mut s = String::new();
    match p.file {
        F::Stat => {
            let n = cpus();
            let line = |s: &mut String, name: &str, busy: u64, idle: u64| {
                let _ = writeln!(s, "{name} {} 0 0 {} 0 0 0 0 0 0", hz(busy), hz(idle));
            };
            let (busy, idle): (Vec<u64>, Vec<u64>) = (0..n)
                .map(|c| {
                    (
                        BUSY[c].load(Ordering::Relaxed),
                        IDLE[c].load(Ordering::Relaxed),
                    )
                })
                .unzip();
            line(&mut s, "cpu ", busy.iter().sum(), idle.iter().sum());
            for c in 0..n {
                line(&mut s, &format!("cpu{c}"), busy[c], idle[c]);
            }
            let all = proc::snapshot(None);
            let running = all.iter().filter(|t| t.state == b'R').count();
            let st = proc::sched_stats();
            let _ = write!(
                s,
                "intr 0\nctxt {}\nbtime 0\nprocesses {}\nprocs_running {}\nprocs_blocked 0\n",
                st.dispatches.iter().sum::<u64>() + st.idle_dispatches,
                all.iter().map(|t| t.pid).max().unwrap_or(0),
                running.max(1),
            );
        }
        F::Meminfo => {
            let total = arch::mm::total_frame_count() * 4;
            let free = arch::mm::free_frame_count() * 4;
            for (k, v) in [
                ("MemTotal", total),
                ("MemFree", free),
                ("MemAvailable", free),
                ("Buffers", 0),
                ("Cached", 0),
                ("SwapCached", 0),
                ("Active", 0),
                ("Inactive", 0),
                ("SwapTotal", 0),
                ("SwapFree", 0),
                ("Shmem", 0),
                ("SReclaimable", 0),
            ] {
                let _ = writeln!(s, "{:<16}{v:>8} kB", format!("{k}:"));
            }
        }
        F::Uptime => {
            let up = proc::ticks();
            let idle: u64 = IDLE.iter().map(|c| c.load(Ordering::Relaxed)).sum();
            let _ = writeln!(
                s,
                "{}.{:02} {}.{:02}",
                up / 1000,
                up % 1000 / 10,
                idle / 1000,
                idle % 1000 / 10
            );
        }
        F::Loadavg => {
            let all = proc::snapshot(None);
            let running = all.iter().filter(|t| t.state == b'R').count();
            for l in &LOAD {
                let v = l.load(Ordering::Relaxed);
                let _ = write!(
                    s,
                    "{}.{:02} ",
                    v >> FSHIFT,
                    ((v & (FIXED_1 - 1)) * 100) >> FSHIFT
                );
            }
            let _ = writeln!(
                s,
                "{}/{} {}",
                running,
                all.len(),
                all.iter().map(|t| t.pid).max().unwrap_or(0)
            );
        }
        F::Cpuinfo => {
            for c in 0..cpus() {
                let _ = write!(
                    s,
                    "processor\t: {c}\nvendor_id\t: Jako\nmodel name\t: x86_64\n\
                     cpu MHz\t\t: 0.000\nphysical id\t: 0\ncore id\t\t: {c}\n\
                     cpu cores\t: {}\n\n",
                    cpus()
                );
            }
        }
        F::Version => s.push_str("Linux version 6.6.0-jako (jako) #1 SMP\n"),
        F::PidStat | F::Statm | F::Status | F::Cmdline | F::Comm => {
            let all = threads(p.tgid);
            let want = if p.tid == 0 { p.tgid } else { p.tid };
            let t = all
                .iter()
                .find(|t| t.pid == u64::from(want))
                .ok_or(Errno::NoEnt)?;
            // The process's line sums its threads' time.
            let utime = if p.tid == 0 {
                all.iter().map(|t| t.cpu_ticks).sum()
            } else {
                t.cpu_ticks
            };
            let vsize = t.linux.as_ref().map_or(0, |l| l.lock().proc_view().vsize);
            match p.file {
                F::PidStat => s = pid_stat(t, all.len(), utime),
                F::Statm => {
                    let _ = writeln!(s, "{} 0 0 0 0 0 0", vsize / 4096);
                }
                F::Cmdline => {
                    for a in t.args.split(' ').filter(|a| !a.is_empty()) {
                        s.push_str(a);
                        s.push('\0');
                    }
                }
                F::Comm => {
                    s.push_str(comm(&t.args));
                    s.push('\n');
                }
                _ => {
                    let state = match t.state {
                        b'R' => "R (running)",
                        _ => "S (sleeping)",
                    };
                    let _ = write!(
                        s,
                        "Name:\t{}\nUmask:\t0022\nState:\t{state}\nTgid:\t{}\nNgid:\t0\n\
                         Pid:\t{}\nPPid:\t{}\nTracerPid:\t0\nUid:\t0\t0\t0\t0\n\
                         Gid:\t0\t0\t0\t0\nFDSize:\t64\nGroups:\t\nVmSize:\t{} kB\n\
                         VmRSS:\t0 kB\nThreads:\t{}\n",
                        comm(&t.args),
                        t.tgid,
                        t.pid,
                        t.ppid,
                        vsize / 1024,
                        all.len(),
                    );
                }
            }
        }
        F::Dir | F::Tasks | F::SelfLink | F::ThreadSelf => return Err(Errno::IsDir),
    }
    Ok(s)
}
