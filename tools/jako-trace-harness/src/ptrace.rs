// SPDX-License-Identifier: GPL-2.0-only
//! Unprivileged backend: `ptrace(2)` on our own child.
//!
//! With the default Yama policy (`ptrace_scope = 1`) a process may trace
//! its descendants, so no root is needed. The child is started as
//! `sh -c 'kill -STOP $$; exec "$@"'`; once it has stopped we
//! `PTRACE_SEIZE` it (no `unsafe` `pre_exec` needed), resume it, and
//! start recording at its `exec`. Forks, vforks and clones are followed.
//!
//! This is slower than eBPF (two stops per syscall), which stretches
//! timings. The fixtures' idle gaps come from deliberate pauses in the
//! session scripts, which are far longer than the added overhead.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::process::Command;
use std::time::Instant;

use nix::errno::Errno;
use nix::sys::ptrace::{self, Event, Options};
use nix::sys::signal::{Signal, kill};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;

use crate::linux::{self, Raw, Sys};

const PATH_MAX: usize = 4096;
const SYSCALL_INFO_ENTRY: u8 = 1;
const SYSCALL_INFO_EXIT: u8 = 2;

/// Runs `cmd` to completion, calling `sink` for every event from its
/// `exec` on. Returns the child's exit status code (128+signal if killed).
pub fn record(cmd: &[String], mut sink: impl FnMut(Raw)) -> Result<i32, String> {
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
    let opts = Options::PTRACE_O_TRACESYSGOOD
        | Options::PTRACE_O_TRACEFORK
        | Options::PTRACE_O_TRACEVFORK
        | Options::PTRACE_O_TRACECLONE
        | Options::PTRACE_O_TRACEEXEC
        | Options::PTRACE_O_EXITKILL;
    ptrace::seize(root, opts).map_err(|e| format!("PTRACE_SEIZE: {e}"))?;
    kill(root, Signal::SIGCONT).map_err(|e| format!("SIGCONT: {e}"))?;

    let start = Instant::now();
    let mut st = State {
        start,
        recording: false,
        tgid: HashMap::from([(root.as_raw(), root.as_raw() as u32)]),
        pending: HashMap::new(),
        mem: HashMap::new(),
        live: HashSet::from([root.as_raw()]),
    };
    let mut status = 0;
    while !st.live.is_empty() {
        let ws = match waitpid(None, Some(WaitPidFlag::__WALL)) {
            Ok(ws) => ws,
            Err(Errno::EINTR) => continue,
            Err(Errno::ECHILD) => break,
            Err(e) => return Err(format!("waitpid: {e}")),
        };
        match ws {
            WaitStatus::PtraceSyscall(pid) => {
                st.on_syscall_stop(pid, &mut sink);
                resume(pid, None);
            }
            WaitStatus::PtraceEvent(pid, _, ev) => {
                st.on_event(pid, ev, root, &mut sink);
                resume(pid, None);
            }
            WaitStatus::Stopped(pid, sig) => {
                // New children arrive with SIGSTOP, which is suppressed;
                // other signals are delivered.
                st.live.insert(pid.as_raw());
                resume(pid, (sig != Signal::SIGSTOP).then_some(sig));
            }
            WaitStatus::Exited(pid, code) => {
                st.exit(pid, &mut sink);
                if pid == root {
                    status = code;
                }
            }
            WaitStatus::Signaled(pid, sig, _) => {
                st.exit(pid, &mut sink);
                if pid == root {
                    status = 128 + sig as i32;
                }
            }
            _ => {}
        }
    }
    Ok(status)
}

fn resume(pid: Pid, sig: Option<Signal>) {
    // ESRCH: the tracee died meanwhile; its exit is reported separately.
    let _ = ptrace::syscall(pid, sig);
}

struct State {
    start: Instant,
    recording: bool,
    tgid: HashMap<i32, u32>,
    pending: HashMap<i32, Sys>,
    mem: HashMap<i32, File>,
    live: HashSet<i32>,
}

fn read_tgid(tid: i32) -> Option<u32> {
    let s = std::fs::read_to_string(format!("/proc/{tid}/status")).ok()?;
    s.lines()
        .find_map(|l| l.strip_prefix("Tgid:"))
        .and_then(|v| v.trim().parse().ok())
}

impl State {
    fn tgid_of(&mut self, tid: i32) -> u32 {
        if let Some(t) = self.tgid.get(&tid) {
            return *t;
        }
        let t = read_tgid(tid).unwrap_or(tid as u32);
        self.tgid.insert(tid, t);
        t
    }

    fn read_mem(&mut self, tid: i32, addr: u64, buf: &mut [u8]) -> Option<usize> {
        let f = match self.mem.entry(tid) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(v) => v.insert(File::open(format!("/proc/{tid}/mem")).ok()?),
        };
        f.read_at(buf, addr).ok()
    }

    fn read_str(&mut self, tid: i32, addr: u64) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        let mut chunk = [0u8; 256];
        while out.len() < PATH_MAX {
            let at = addr.checked_add(out.len() as u64)?;
            // Never read across a page boundary in one go: the next page
            // may be unmapped even though the string ends before it.
            let to_page = 4096 - (at % 4096) as usize;
            let want = chunk.len().min(to_page);
            let n = self.read_mem(tid, at, &mut chunk[..want])?;
            if n == 0 {
                return None;
            }
            if let Some(z) = chunk[..n].iter().position(|b| *b == 0) {
                out.extend_from_slice(&chunk[..z]);
                return Some(out);
            }
            out.extend_from_slice(&chunk[..n]);
        }
        Some(out)
    }

    fn on_syscall_stop(&mut self, pid: Pid, sink: &mut impl FnMut(Raw)) {
        if !self.recording {
            return;
        }
        let tid = pid.as_raw();
        let Ok(info) = ptrace::syscall_info(pid) else {
            return;
        };
        let Ok(regs) = ptrace::getregs(pid) else {
            return;
        };
        match info.op {
            SYSCALL_INFO_ENTRY => {
                let nr = regs.orig_rax;
                if linux::kind(nr).is_none() {
                    self.pending.remove(&tid);
                    return;
                }
                let args = [regs.rdi, regs.rsi, regs.rdx, regs.r10, regs.r8, regs.r9];
                let path = linux::path_arg(nr)
                    .and_then(|i| args.get(i).copied())
                    .and_then(|a| self.read_str(tid, a));
                let how_flags = (nr == 437)
                    .then(|| {
                        let mut b = [0u8; 8];
                        (self.read_mem(tid, args[2], &mut b) == Some(8))
                            .then(|| u64::from_le_bytes(b))
                    })
                    .flatten();
                let tgid = self.tgid_of(tid);
                self.pending.insert(
                    tid,
                    Sys {
                        ts_ns: self.start.elapsed().as_nanos() as u64,
                        tgid,
                        nr,
                        args,
                        ret: 0,
                        path,
                        how_flags,
                    },
                );
            }
            SYSCALL_INFO_EXIT => {
                if let Some(mut s) = self.pending.remove(&tid) {
                    s.ret = regs.rax as i64;
                    sink(Raw::Sys(s));
                }
            }
            _ => {}
        }
    }

    fn on_event(&mut self, pid: Pid, ev: i32, root: Pid, sink: &mut impl FnMut(Raw)) {
        let tid = pid.as_raw();
        let fork = [
            Event::PTRACE_EVENT_FORK,
            Event::PTRACE_EVENT_VFORK,
            Event::PTRACE_EVENT_CLONE,
        ];
        if fork.iter().any(|e| *e as i32 == ev) {
            let Ok(new) = ptrace::getevent(pid) else {
                return;
            };
            let new = new as i32;
            self.live.insert(new);
            let parent = self.tgid_of(tid);
            let child = if ev == Event::PTRACE_EVENT_CLONE as i32 {
                read_tgid(new).unwrap_or(new as u32)
            } else {
                new as u32
            };
            self.tgid.insert(new, child);
            if child != parent && self.recording {
                sink(Raw::Fork { parent, child });
            }
        } else if ev == Event::PTRACE_EVENT_EXEC as i32 {
            self.mem.remove(&tid);
            if pid == root && !self.recording {
                // The shell has become the target: start here. The
                // execve's own exit stop follows; drop the shell's entry.
                self.recording = true;
                self.pending.remove(&tid);
                sink(Raw::Start {
                    tgid: tid as u32,
                    ts_ns: self.start.elapsed().as_nanos() as u64,
                });
            }
        }
    }

    fn exit(&mut self, pid: Pid, sink: &mut impl FnMut(Raw)) {
        let tid = pid.as_raw();
        self.live.remove(&tid);
        self.pending.remove(&tid);
        self.mem.remove(&tid);
        if let Some(t) = self.tgid.remove(&tid)
            && t == tid as u32
            && self.recording
        {
            sink(Raw::Exit { tgid: t });
        }
    }
}
