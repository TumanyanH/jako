// SPDX-License-Identifier: GPL-2.0-only
//! Linux x86_64 syscalls → learner operations.
//!
//! Both backends deliver [`Raw`] events. [`Tracker`] keeps a per-process
//! fd table and working directory, so fd-based calls (`read`,
//! `getdents64`, …) and relative paths resolve to absolute paths, and
//! turns each event into at most one fixture record.

use std::collections::HashMap;

use jako_intent_graph::{OpKind, Trigger};
use jako_learner::fixture::Outcome;

/// Paths under this prefix are trigger markers, not file accesses: a
/// scripted session can `stat("/jako-trigger/input/<code>")` to mark an
/// input event (the stat fails with ENOENT and is otherwise invisible).
pub const TRIGGER_PREFIX: &[u8] = b"/jako-trigger/";

const AT_FDCWD: i64 = -100;
const AT_EMPTY_PATH: u64 = 0x1000;
const O_ACCMODE: u64 = 0o3;
const O_CREAT: u64 = 0o100;
const O_TRUNC: u64 = 0o1000;
const O_CLOEXEC: u64 = 0o2000000;
const F_DUPFD: u64 = 0;
const F_DUPFD_CLOEXEC: u64 = 1030;

/// How a syscall names its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// `args[path]` is a path, relative to `args[dirfd]` (or the cwd).
    Path { dirfd: Option<usize>, path: usize },
    /// `args[0]` is an fd.
    Fd,
}

/// What the tracker does with a syscall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Emit an operation.
    Op(OpKind, Target),
    /// `open`-family: the result is an fd. `flags` is the flags argument
    /// index (`None`: `openat2`, whose flags live in memory).
    Open { flags: Option<usize>, creat: bool },
    /// `stat`-family; `flags` is the AT_* flags index.
    Stat { flags: Option<usize> },
    /// `close(fd)`.
    Close,
    /// `dup`, `dup2`, `dup3`, `fcntl(F_DUPFD*)`.
    Dup,
    /// `chdir(path)`.
    Chdir,
    /// `fchdir(fd)`.
    Fchdir,
    /// `execve`/`execveat`.
    Exec,
}

/// The syscalls the harness traces, as `(number, name, kind)`.
pub const SYSCALLS: &[(u32, &str, Kind)] = {
    use Kind::*;
    use OpKind as K;
    const P0: Target = Target::Path {
        dirfd: None,
        path: 0,
    };
    const P1: Target = Target::Path {
        dirfd: Some(0),
        path: 1,
    };
    &[
        (0, "read", Op(K::Read, Target::Fd)),
        (1, "write", Op(K::Write, Target::Fd)),
        (
            2,
            "open",
            Open {
                flags: Some(1),
                creat: false,
            },
        ),
        (3, "close", Close),
        (4, "stat", Stat { flags: None }),
        (6, "lstat", Stat { flags: None }),
        (17, "pread64", Op(K::Read, Target::Fd)),
        (18, "pwrite64", Op(K::Write, Target::Fd)),
        (19, "readv", Op(K::Read, Target::Fd)),
        (20, "writev", Op(K::Write, Target::Fd)),
        (21, "access", Op(K::Access, P0)),
        (32, "dup", Dup),
        (33, "dup2", Dup),
        (59, "execve", Exec),
        (72, "fcntl", Dup),
        (78, "getdents", Op(K::ReadDir, Target::Fd)),
        (80, "chdir", Chdir),
        (81, "fchdir", Fchdir),
        (82, "rename", Op(K::Rename, P0)),
        (83, "mkdir", Op(K::Mkdir, P0)),
        (84, "rmdir", Op(K::Remove, P0)),
        (
            85,
            "creat",
            Open {
                flags: None,
                creat: true,
            },
        ),
        (87, "unlink", Op(K::Remove, P0)),
        (89, "readlink", Op(K::ReadLink, P0)),
        (217, "getdents64", Op(K::ReadDir, Target::Fd)),
        (
            257,
            "openat",
            Open {
                flags: Some(2),
                creat: false,
            },
        ),
        (258, "mkdirat", Op(K::Mkdir, P1)),
        (262, "newfstatat", Stat { flags: Some(3) }),
        (263, "unlinkat", Op(K::Remove, P1)),
        (264, "renameat", Op(K::Rename, P1)),
        (267, "readlinkat", Op(K::ReadLink, P1)),
        (269, "faccessat", Op(K::Access, P1)),
        (292, "dup3", Dup),
        (295, "preadv", Op(K::Read, Target::Fd)),
        (296, "pwritev", Op(K::Write, Target::Fd)),
        (316, "renameat2", Op(K::Rename, P1)),
        (322, "execveat", Exec),
        (327, "preadv2", Op(K::Read, Target::Fd)),
        (328, "pwritev2", Op(K::Write, Target::Fd)),
        (332, "statx", Stat { flags: Some(2) }),
        (
            437,
            "openat2",
            Open {
                flags: None,
                creat: false,
            },
        ),
        (439, "faccessat2", Op(K::Access, P1)),
    ]
};

/// Looks up a syscall.
pub fn kind(nr: u64) -> Option<Kind> {
    SYSCALLS
        .iter()
        .find(|(n, _, _)| u64::from(*n) == nr)
        .map(|(_, _, k)| *k)
}

/// Which argument (if any) of `nr` is a user-space path string, for the
/// backends to read at syscall entry.
pub fn path_arg(nr: u64) -> Option<usize> {
    match kind(nr)? {
        Kind::Op(_, Target::Path { path, .. }) => Some(path),
        Kind::Open { .. } | Kind::Stat { .. } | Kind::Exec => {
            Some(if matches!(nr, 2 | 4 | 6 | 59 | 85) {
                0
            } else {
                1
            })
        }
        Kind::Chdir => Some(0),
        _ => None,
    }
}

/// Which argument (if any) of `nr` is the directory fd a relative path
/// resolves against. Path-only calls (`open`, `access`, `mkdir`, …)
/// resolve against the working directory.
fn dirfd_arg(nr: u64) -> Option<usize> {
    match kind(nr)? {
        Kind::Op(_, Target::Path { dirfd, .. }) => dirfd,
        Kind::Open { .. } | Kind::Stat { .. } | Kind::Exec => {
            (!matches!(nr, 2 | 4 | 6 | 59 | 85)).then_some(0)
        }
        _ => None,
    }
}

/// One completed syscall.
#[derive(Debug, Clone, Default)]
pub struct Sys {
    /// Monotonic time of the syscall entry, in nanoseconds.
    pub ts_ns: u64,
    /// Process (thread group) id.
    pub tgid: u32,
    /// Syscall number.
    pub nr: u64,
    /// Arguments.
    pub args: [u64; 6],
    /// Return value (negative errno on failure).
    pub ret: i64,
    /// The path argument, read at entry, without its NUL.
    pub path: Option<Vec<u8>>,
    /// For `openat2`: the `open_how.flags` field, if the backend read it.
    pub how_flags: Option<u64>,
}

/// An event from a backend.
#[derive(Debug, Clone)]
pub enum Raw {
    /// Recording starts: the root process `tgid` has exec'd the target.
    Start { tgid: u32, ts_ns: u64 },
    /// A syscall completed.
    Sys(Sys),
    /// `child` is a new process forked from `parent`.
    Fork { parent: u32, child: u32 },
    /// A process exited.
    Exit { tgid: u32 },
}

/// A fixture record produced by the tracker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    /// An input trigger marker.
    Trigger(u64, Trigger),
    /// An operation.
    Op {
        /// Time.
        ts_ns: u64,
        /// Kind.
        op: OpKind,
        /// Outcome.
        outcome: Outcome,
        /// Absolute path.
        path: Vec<u8>,
    },
}

#[derive(Debug, Clone)]
struct Fd {
    path: Vec<u8>,
    cloexec: bool,
}

#[derive(Debug, Clone, Default)]
struct Proc {
    cwd: Vec<u8>,
    fds: HashMap<i64, Fd>,
    last: Option<(OpKind, Vec<u8>)>,
}

/// Per-process state of the traced tree.
#[derive(Debug, Default)]
pub struct Tracker {
    procs: HashMap<u32, Proc>,
}

fn outcome(ret: i64) -> Outcome {
    match ret {
        r if r >= 0 => Outcome::Ok,
        -2 => Outcome::NoEnt,
        -1 | -13 => Outcome::Denied,
        _ => Outcome::Err,
    }
}

/// Lexically joins `rel` onto `base` and normalizes `.`/`..`/`//`.
pub fn resolve(base: &[u8], rel: &[u8]) -> Vec<u8> {
    let mut parts: Vec<&[u8]> = Vec::new();
    let joined: Vec<&[u8]> = if rel.first() == Some(&b'/') {
        rel.split(|b| *b == b'/').collect()
    } else {
        base.split(|b| *b == b'/')
            .chain(rel.split(|b| *b == b'/'))
            .collect()
    };
    for c in joined {
        match c {
            b"" | b"." => {}
            b".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    let mut out = Vec::with_capacity(rel.len() + base.len() + 1);
    for p in &parts {
        out.push(b'/');
        out.extend_from_slice(p);
    }
    if out.is_empty() {
        out.push(b'/');
    }
    out
}

impl Tracker {
    /// Registers the root process with its working directory.
    pub fn add_root(&mut self, tgid: u32, cwd: Vec<u8>) {
        self.procs.insert(
            tgid,
            Proc {
                cwd,
                ..Proc::default()
            },
        );
    }

    fn proc(&mut self, tgid: u32) -> &mut Proc {
        self.procs.entry(tgid).or_default()
    }

    fn base(&mut self, tgid: u32, dirfd: Option<i64>) -> Option<Vec<u8>> {
        let p = self.proc(tgid);
        match dirfd {
            None | Some(AT_FDCWD) => Some(p.cwd.clone()),
            Some(fd) => p.fds.get(&fd).map(|f| f.path.clone()),
        }
    }

    fn path_of(&mut self, s: &Sys) -> Option<Vec<u8>> {
        let rel = s.path.as_deref()?;
        let dirfd = dirfd_arg(s.nr)
            .and_then(|i| s.args.get(i))
            .map(|v| *v as i64);
        if rel.first() == Some(&b'/') {
            return Some(resolve(b"/", rel));
        }
        let base = self.base(s.tgid, dirfd)?;
        Some(resolve(&base, rel))
    }

    /// Converts one event.
    pub fn on(&mut self, raw: Raw) -> Option<Out> {
        match raw {
            Raw::Start { ts_ns, .. } => Some(Out::Trigger(ts_ns, Trigger::AppStart)),
            Raw::Fork { parent, child } => {
                let mut p = self.procs.get(&parent).cloned().unwrap_or_default();
                p.last = None;
                self.procs.insert(child, p);
                None
            }
            Raw::Exit { tgid } => {
                self.procs.remove(&tgid);
                None
            }
            Raw::Sys(s) => self.on_sys(s),
        }
    }

    fn emit(&mut self, s: &Sys, op: OpKind, path: Vec<u8>) -> Option<Out> {
        if let Some(rest) = path.strip_prefix(TRIGGER_PREFIX) {
            let code = rest
                .strip_prefix(b"input/")
                .and_then(|c| std::str::from_utf8(c).ok())
                .and_then(|c| c.parse().ok());
            return code.map(|c| Out::Trigger(s.ts_ns, Trigger::Input(c)));
        }
        // Consecutive identical operations of one process (chunked reads)
        // are recorded once.
        let p = self.proc(s.tgid);
        if p.last.as_ref().is_some_and(|(o, l)| *o == op && *l == path) {
            return None;
        }
        p.last = Some((op, path.clone()));
        Some(Out::Op {
            ts_ns: s.ts_ns,
            op,
            outcome: outcome(s.ret),
            path,
        })
    }

    fn on_sys(&mut self, s: Sys) -> Option<Out> {
        let kind = kind(s.nr)?;
        let arg = |i: usize| s.args.get(i).copied().unwrap_or(0);
        match kind {
            Kind::Op(op, Target::Fd) => {
                let path = self.proc(s.tgid).fds.get(&(arg(0) as i64))?.path.clone();
                self.emit(&s, op, path)
            }
            Kind::Op(op, Target::Path { .. }) => {
                let path = self.path_of(&s)?;
                self.emit(&s, op, path)
            }
            Kind::Stat { flags } => {
                let empty = s.path.as_deref().is_none_or(<[u8]>::is_empty);
                if flags.is_some_and(|i| arg(i) & AT_EMPTY_PATH != 0) && empty {
                    return None; // fstat-like: not a lookup by path
                }
                let path = self.path_of(&s)?;
                self.emit(&s, OpKind::Stat, path)
            }
            Kind::Open { flags, creat } => {
                let path = self.path_of(&s)?;
                let flags = match (flags, s.how_flags) {
                    (Some(i), _) => Some(arg(i)),
                    (None, f) if !creat => f,
                    _ => None,
                };
                let write = creat
                    || flags.is_none_or(|f| f & O_ACCMODE != 0 || f & (O_CREAT | O_TRUNC) != 0);
                if s.ret >= 0 {
                    let cloexec = flags.is_some_and(|f| f & O_CLOEXEC != 0);
                    self.proc(s.tgid).fds.insert(
                        s.ret,
                        Fd {
                            path: path.clone(),
                            cloexec,
                        },
                    );
                }
                let op = if write {
                    OpKind::OpenWrite
                } else {
                    OpKind::Open
                };
                self.emit(&s, op, path)
            }
            Kind::Close => {
                let p = self.proc(s.tgid);
                p.fds.remove(&(arg(0) as i64));
                None
            }
            Kind::Dup => {
                if s.ret < 0 {
                    return None;
                }
                let (cloexec, ok) = match s.nr {
                    72 => (
                        arg(1) == F_DUPFD_CLOEXEC,
                        matches!(arg(1), F_DUPFD | F_DUPFD_CLOEXEC),
                    ),
                    292 => (arg(2) & O_CLOEXEC != 0, true),
                    _ => (false, true),
                };
                if !ok {
                    return None;
                }
                let p = self.proc(s.tgid);
                if let Some(f) = p.fds.get(&(arg(0) as i64)).cloned() {
                    p.fds.insert(
                        s.ret,
                        Fd {
                            path: f.path,
                            cloexec,
                        },
                    );
                }
                None
            }
            Kind::Chdir => {
                if s.ret == 0 {
                    let path = self.path_of(&s)?;
                    self.proc(s.tgid).cwd = path;
                }
                None
            }
            Kind::Fchdir => {
                if s.ret == 0 {
                    let p = self.proc(s.tgid);
                    if let Some(f) = p.fds.get(&(arg(0) as i64)) {
                        p.cwd = f.path.clone();
                    }
                }
                None
            }
            Kind::Exec => {
                let path = self.path_of(&s)?;
                if s.ret == 0 {
                    let p = self.proc(s.tgid);
                    p.fds.retain(|_, f| !f.cloexec);
                }
                self.emit(&s, OpKind::Exec, path)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sys(nr: u64, args: [u64; 6], ret: i64, path: Option<&str>) -> Raw {
        Raw::Sys(Sys {
            ts_ns: 1,
            tgid: 10,
            nr,
            args,
            ret,
            path: path.map(|p| p.as_bytes().to_vec()),
            how_flags: None,
        })
    }

    fn op_path(o: Option<Out>) -> Option<(OpKind, String)> {
        match o? {
            Out::Op { op, path, .. } => Some((op, String::from_utf8(path).unwrap())),
            Out::Trigger(..) => None,
        }
    }

    #[test]
    fn resolves_fds_and_relative_paths() {
        let mut t = Tracker::default();
        t.add_root(10, b"/work".to_vec());
        let cwd = AT_FDCWD as u64;
        let o = t.on(sys(257, [cwd, 0, 0, 0, 0, 0], 3, Some("notes/../a.md")));
        assert_eq!(op_path(o), Some((OpKind::Open, "/work/a.md".into())));
        let o = t.on(sys(0, [3, 0, 0, 0, 0, 0], 100, None));
        assert_eq!(op_path(o), Some((OpKind::Read, "/work/a.md".into())));
        // A second chunk is not recorded again.
        assert_eq!(t.on(sys(0, [3, 0, 0, 0, 0, 0], 100, None)), None);
        // dup keeps the path; close forgets it.
        t.on(sys(32, [3, 0, 0, 0, 0, 0], 4, None));
        t.on(sys(3, [3, 0, 0, 0, 0, 0], 0, None));
        assert_eq!(t.on(sys(0, [3, 0, 0, 0, 0, 0], 1, None)), None);
        let o = t.on(sys(1, [4, 0, 0, 0, 0, 0], 1, None));
        assert_eq!(op_path(o), Some((OpKind::Write, "/work/a.md".into())));
        // openat relative to a directory fd.
        t.on(sys(257, [cwd, 0, 0o200000, 0, 0, 0], 5, Some("/etc")));
        let o = t.on(sys(262, [5, 0, 0, 0, 0, 0], -2, Some("hosts")));
        assert_eq!(op_path(o), Some((OpKind::Stat, "/etc/hosts".into())));
        // fstat-like statx is skipped.
        assert_eq!(t.on(sys(332, [5, 0, 0x1000, 0, 0, 0], 0, Some(""))), None);
        // chdir changes relative resolution.
        t.on(sys(80, [0; 6], 0, Some("/tmp")));
        let o = t.on(sys(21, [0; 6], 0, Some("x")));
        assert_eq!(op_path(o), Some((OpKind::Access, "/tmp/x".into())));
    }

    #[test]
    fn write_opens_and_triggers() {
        let mut t = Tracker::default();
        t.add_root(10, b"/".to_vec());
        let cwd = AT_FDCWD as u64;
        let o = t.on(sys(257, [cwd, 0, 0o1 | 0o100, 0, 0, 0], 3, Some("/w")));
        assert_eq!(op_path(o), Some((OpKind::OpenWrite, "/w".into())));
        // openat2 with unknown flags is treated as a write.
        let o = t.on(sys(437, [cwd, 0, 0, 0, 0, 0], 4, Some("/r")));
        assert_eq!(op_path(o), Some((OpKind::OpenWrite, "/r".into())));
        let o = t.on(sys(4, [0; 6], -2, Some("/jako-trigger/input/7")));
        assert_eq!(o, Some(Out::Trigger(1, Trigger::Input(7))));
    }

    #[test]
    fn exec_drops_cloexec_fds_and_fork_copies() {
        let mut t = Tracker::default();
        t.add_root(10, b"/".to_vec());
        let cwd = AT_FDCWD as u64;
        t.on(sys(257, [cwd, 0, O_CLOEXEC, 0, 0, 0], 3, Some("/c")));
        t.on(sys(257, [cwd, 0, 0, 0, 0, 0], 4, Some("/k")));
        t.on(Raw::Fork {
            parent: 10,
            child: 11,
        });
        let o = t.on(sys(59, [0; 6], 0, Some("/bin/x")));
        assert_eq!(op_path(o), Some((OpKind::Exec, "/bin/x".into())));
        assert_eq!(t.on(sys(0, [3, 0, 0, 0, 0, 0], 1, None)), None);
        assert!(t.on(sys(0, [4, 0, 0, 0, 0, 0], 1, None)).is_some());
        let child = Raw::Sys(Sys {
            tgid: 11,
            nr: 0,
            args: [3, 0, 0, 0, 0, 0],
            ret: 1,
            ..Sys::default()
        });
        assert!(t.on(child).is_some());
    }

    #[test]
    fn resolve_normalizes() {
        assert_eq!(resolve(b"/a/b", b"../c"), b"/a/c");
        assert_eq!(resolve(b"/a", b"/x/./y//z"), b"/x/y/z");
        assert_eq!(resolve(b"/", b"../.."), b"/");
    }

    #[test]
    fn path_args_match_table() {
        assert_eq!(path_arg(257), Some(1));
        assert_eq!(path_arg(2), Some(0));
        assert_eq!(path_arg(59), Some(0));
        assert_eq!(path_arg(322), Some(1));
        assert_eq!(path_arg(80), Some(0));
        assert_eq!(path_arg(0), None);
        assert_eq!(dirfd_arg(257), Some(0));
        assert_eq!(dirfd_arg(80), None);
        // Path-only calls have no dirfd (args[0] is the path pointer).
        for nr in [2, 4, 6, 21, 59, 82, 83, 84, 85, 87, 89] {
            assert_eq!(dirfd_arg(nr), None, "syscall {nr}");
        }
        for nr in [258, 262, 263, 264, 267, 269, 316, 322, 332, 437, 439] {
            assert_eq!(dirfd_arg(nr), Some(0), "syscall {nr}");
        }
    }
}
