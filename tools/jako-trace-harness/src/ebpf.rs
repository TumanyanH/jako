// SPDX-License-Identifier: GPL-2.0-only
//! eBPF backend (ADR-0005): `raw_syscalls:sys_enter`/`sys_exit` and
//! `sched:sched_process_fork` tracepoints, via aya.
//!
//! The kernel side is the `jako-trace-ebpf` crate in `ebpf/`, built with
//! nightly (ADR-0007) by `cargo xtask trace-ebpf`. It is loaded from a
//! file at run time, so this crate itself builds on the pinned stable
//! toolchain. Loading needs root (or `CAP_BPF` + `CAP_PERFMON`).
//!
//! Only processes in the `TRACKED` map are recorded: the root child is
//! inserted before it is resumed, and the fork tracepoint adds every
//! descendant in the kernel, so nothing is missed between a fork and the
//! child's first syscall. Path arguments are read in the kernel at
//! syscall entry (up to [`PATH_LEN`] bytes; longer paths are truncated).
//!
//! The record layout below must match `ebpf/src/main.rs`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use aya::Ebpf;
use aya::maps::{Array, HashMap as BpfHashMap, RingBuf};
use aya::programs::TracePoint;
use nix::sys::signal::{Signal, kill};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;

use crate::linux::{self, Raw, Sys};

/// Bytes of path captured in the kernel.
pub const PATH_LEN: usize = 256;
const REC_LEN: usize = 88 + PATH_LEN;
const KIND_ENTER: u32 = 1;
const KIND_EXIT: u32 = 2;
const KIND_FORK: u32 = 3;
/// `PATHARG` value for a traced syscall without a path argument.
const NO_PATH: u32 = 255;

#[derive(Debug, Clone)]
struct Rec {
    kind: u32,
    tgid: u32,
    tid: u32,
    nr: u64,
    ts: u64,
    args: [u64; 6],
    ret: i64,
    path: Option<Vec<u8>>,
}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

/// Decodes one ring-buffer record:
/// `kind:u32 tgid:u32 tid:u32 path_len:u32 nr:u64 ts:u64 args:[u64;6] ret:i64 path:[u8;PATH_LEN]`.
fn decode(b: &[u8]) -> Option<Rec> {
    if b.len() < REC_LEN {
        return None;
    }
    let path_len = u32_at(b, 12)? as usize;
    let mut args = [0u64; 6];
    for (i, a) in args.iter_mut().enumerate() {
        *a = u64_at(b, 32 + 8 * i)?;
    }
    let path = (path_len > 0).then(|| {
        let raw = b.get(88..88 + path_len.min(PATH_LEN)).unwrap_or(&[]);
        // bpf_probe_read_user_str counts the NUL.
        raw.split(|c| *c == 0).next().unwrap_or(&[]).to_vec()
    });
    Some(Rec {
        kind: u32_at(b, 0)?,
        tgid: u32_at(b, 4)?,
        tid: u32_at(b, 8)?,
        nr: u64_at(b, 16)?,
        ts: u64_at(b, 24)?,
        args,
        ret: u64_at(b, 80)? as i64,
        path,
    })
}

/// Offset of `child_pid` in the `sched_process_fork` record, from tracefs.
fn fork_child_offset() -> Result<u32, String> {
    let paths = [
        "/sys/kernel/tracing/events/sched/sched_process_fork/format",
        "/sys/kernel/debug/tracing/events/sched/sched_process_fork/format",
    ];
    for p in paths {
        let Ok(fmt) = std::fs::read_to_string(p) else {
            continue;
        };
        for line in fmt.lines() {
            if line.contains(" child_pid;") {
                let off = line
                    .split(';')
                    .find_map(|f| f.trim().strip_prefix("offset:"))
                    .and_then(|v| v.parse().ok());
                return off.ok_or_else(|| format!("{p}: no offset for child_pid"));
            }
        }
    }
    Err("cannot read sched_process_fork format from tracefs (are you root?)".into())
}

/// Runs `cmd` under the eBPF tracer.
pub fn record(cmd: &[String], object: &Path, mut sink: impl FnMut(Raw)) -> Result<i32, String> {
    let mut bpf = Ebpf::load_file(object).map_err(|e| {
        format!(
            "loading {}: {e} (build it with `cargo xtask trace-ebpf`; loading needs root)",
            object.display()
        )
    })?;
    {
        let mut cfg: Array<_, u32> = bpf
            .map_mut("CONFIG")
            .ok_or("no CONFIG map")?
            .try_into()
            .map_err(|e| format!("CONFIG: {e}"))?;
        cfg.set(0, &fork_child_offset()?, 0)
            .map_err(|e| format!("CONFIG: {e}"))?;
    }
    {
        let mut patharg: BpfHashMap<_, u32, u32> = bpf
            .map_mut("PATHARG")
            .ok_or("no PATHARG map")?
            .try_into()
            .map_err(|e| format!("PATHARG: {e}"))?;
        for (nr, _, _) in linux::SYSCALLS {
            let idx = linux::path_arg(u64::from(*nr)).map_or(NO_PATH, |i| i as u32);
            patharg
                .insert(nr, &idx, 0)
                .map_err(|e| format!("PATHARG: {e}"))?;
        }
    }
    for (prog, cat, name) in [
        ("sys_enter", "raw_syscalls", "sys_enter"),
        ("sys_exit", "raw_syscalls", "sys_exit"),
        ("sched_fork", "sched", "sched_process_fork"),
    ] {
        let p: &mut TracePoint = bpf
            .program_mut(prog)
            .ok_or_else(|| format!("no program {prog}"))?
            .try_into()
            .map_err(|e| format!("{prog}: {e}"))?;
        p.load().map_err(|e| format!("loading {prog}: {e}"))?;
        p.attach(cat, name)
            .map_err(|e| format!("attaching {prog}: {e}"))?;
    }
    let mut ring = RingBuf::try_from(bpf.take_map("EVENTS").ok_or("no EVENTS map")?)
        .map_err(|e| format!("EVENTS: {e}"))?;

    let (prog, args) = cmd.split_first().ok_or("no command given")?;
    let child = Command::new("/bin/sh")
        .args(["-c", "kill -STOP $$; exec \"$@\"", "sh", prog])
        .args(args)
        .spawn()
        .map_err(|e| format!("spawning {prog}: {e}"))?;
    let root = Pid::from_raw(child.id() as i32);
    match waitpid(root, Some(WaitPidFlag::WUNTRACED)) {
        Ok(WaitStatus::Stopped(_, Signal::SIGSTOP)) => {}
        other => return Err(format!("child did not stop: {other:?}")),
    }
    {
        let mut tracked: BpfHashMap<_, u32, u8> = bpf
            .map_mut("TRACKED")
            .ok_or("no TRACKED map")?
            .try_into()
            .map_err(|e| format!("TRACKED: {e}"))?;
        tracked
            .insert(&(root.as_raw() as u32), &1, 0)
            .map_err(|e| format!("TRACKED: {e}"))?;
    }
    kill(root, Signal::SIGCONT).map_err(|e| format!("SIGCONT: {e}"))?;

    let mut st = Decoder {
        root: root.as_raw() as u32,
        started: false,
        pending: HashMap::new(),
        forks: HashMap::new(),
        known: HashSet::new(),
    };
    let status = loop {
        while let Some(item) = ring.next() {
            if let Some(r) = decode(&item) {
                st.on(r, &mut sink);
            }
        }
        match waitpid(root, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::Exited(_, code)) => break code,
            Ok(WaitStatus::Signaled(_, sig, _)) => break 128 + sig as i32,
            Ok(_) => std::thread::sleep(Duration::from_millis(1)),
            Err(e) => return Err(format!("waitpid: {e}")),
        }
    };
    // Drain what the last processes wrote.
    std::thread::sleep(Duration::from_millis(20));
    while let Some(item) = ring.next() {
        if let Some(r) = decode(&item) {
            st.on(r, &mut sink);
        }
    }
    Ok(status)
}

struct Decoder {
    root: u32,
    started: bool,
    pending: HashMap<u32, Rec>,
    /// Fork child id → parent process.
    forks: HashMap<u32, u32>,
    known: HashSet<u32>,
}

impl Decoder {
    fn on(&mut self, r: Rec, sink: &mut impl FnMut(Raw)) {
        match r.kind {
            KIND_FORK => {
                // A thread's id never shows up as a tgid, so its entry is inert.
                self.forks.insert(r.args[0] as u32, r.tgid);
            }
            KIND_ENTER => {
                self.pending.insert(r.tid, r);
            }
            KIND_EXIT => {
                let Some(e) = self.pending.remove(&r.tid) else {
                    return;
                };
                if e.nr != r.nr {
                    return;
                }
                if !self.started {
                    // Start at the shell's exec of the target.
                    if e.tgid == self.root && e.nr == 59 && r.ret == 0 {
                        self.started = true;
                        self.known.insert(self.root);
                        sink(Raw::Start {
                            tgid: self.root,
                            ts_ns: e.ts,
                        });
                    }
                    return;
                }
                if self.known.insert(e.tgid)
                    && let Some(parent) = self.forks.get(&e.tgid)
                {
                    sink(Raw::Fork {
                        parent: *parent,
                        child: e.tgid,
                    });
                }
                sink(Raw::Sys(Sys {
                    ts_ns: e.ts,
                    tgid: e.tgid,
                    nr: e.nr,
                    args: e.args,
                    ret: r.ret,
                    path: e.path,
                    how_flags: None,
                }));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(kind: u32, tgid: u32, tid: u32, nr: u64, ret: i64, path: &[u8]) -> Vec<u8> {
        let mut b = vec![0u8; REC_LEN];
        b[0..4].copy_from_slice(&kind.to_le_bytes());
        b[4..8].copy_from_slice(&tgid.to_le_bytes());
        b[8..12].copy_from_slice(&tid.to_le_bytes());
        let len = if path.is_empty() {
            0
        } else {
            path.len() as u32 + 1
        };
        b[12..16].copy_from_slice(&len.to_le_bytes());
        b[16..24].copy_from_slice(&nr.to_le_bytes());
        b[24..32].copy_from_slice(&5u64.to_le_bytes());
        b[32..40].copy_from_slice(&(-100i64 as u64).to_le_bytes());
        b[80..88].copy_from_slice(&(ret as u64).to_le_bytes());
        b[88..88 + path.len()].copy_from_slice(path);
        b
    }

    #[test]
    fn decodes_and_pairs_records() {
        let mut d = Decoder {
            root: 7,
            started: false,
            pending: HashMap::new(),
            forks: HashMap::new(),
            known: HashSet::new(),
        };
        let mut out = Vec::new();
        let mut sink = |r: Raw| out.push(r);
        for b in [
            rec(KIND_ENTER, 7, 7, 257, 0, b"/before"),
            rec(KIND_EXIT, 7, 7, 257, 3, b""),
            rec(KIND_ENTER, 7, 7, 59, 0, b"/bin/app"),
            rec(KIND_EXIT, 7, 7, 59, 0, b""),
            rec(KIND_FORK, 7, 7, 0, 0, b""),
            rec(KIND_ENTER, 7, 7, 257, 0, b"/etc/conf"),
            rec(KIND_EXIT, 7, 7, 257, 3, b""),
        ] {
            d.on(decode(&b).unwrap(), &mut sink);
        }
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(matches!(out[0], Raw::Start { tgid: 7, ts_ns: 5 }));
        match &out[1] {
            Raw::Sys(s) => {
                assert_eq!(s.nr, 257);
                assert_eq!(s.ret, 3);
                assert_eq!(s.path.as_deref(), Some(&b"/etc/conf"[..]));
                assert_eq!(s.args[0] as i64, -100);
            }
            other => panic!("{other:?}"),
        }
    }
}
