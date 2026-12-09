// SPDX-License-Identifier: GPL-2.0-only
//! The WASI preview 1 import table (ARCHITECTURE §7, §11).
//!
//! Each import has:
//! - a **base class**: its class when nothing is known about its arguments;
//! - an optional **path argument** `(ptr, len)`;
//! - an optional **refinement**: a rule that proves a cheaper class from
//!   constant arguments.
//!
//! An import missing from the table, or from another module, is
//! `EffectfulSkip`. The **floor** is the cheapest class any refinement can
//! reach. The manifest decoder checks each site against it, so a tampered
//! manifest cannot call `fd_write` pure.

use jako_intent_graph::OpClass;

/// Module names whose imports are WASI preview 1 functions.
pub const MODULES: [&str; 2] = ["wasi_snapshot_preview1", "wasi_unstable"];

/// How constant arguments can refine an import's class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refine {
    /// Never refined.
    None,
    /// `path_open`: `ReadOnly` when the flags and rights prove a read-only open.
    PathOpen,
}

/// One WASI function.
#[derive(Debug, Clone, Copy)]
pub struct Spec {
    /// Function name.
    pub name: &'static str,
    /// Class with unknown arguments.
    pub class: OpClass,
    /// Argument indices of the first path, as `(ptr, len)`.
    pub path: Option<(u8, u8)>,
    /// Refinement rule.
    pub refine: Refine,
}

const fn s(name: &'static str, class: OpClass) -> Spec {
    Spec {
        name,
        class,
        path: None,
        refine: Refine::None,
    }
}

const fn p(name: &'static str, class: OpClass, ptr: u8, len: u8) -> Spec {
    Spec {
        name,
        class,
        path: Some((ptr, len)),
        refine: Refine::None,
    }
}

use OpClass::{EffectfulSkip as Skip, Pure, ReadOnly as Ro, Volatile};

/// Every WASI preview 1 function, sorted by name.
///
/// The classes are conservative:
/// - `fd_read`, `fd_seek` and `fd_close` change handle state (offset,
///   numbering), and on a stream `fd_read` consumes input (ARCHITECTURE §7,
///   rule 3). They are `EffectfulSkip`.
/// - Writes into the app's own linear memory (`args_get`, `fd_pread`,
///   ...) are local to the instance, which a branch copies on write, so
///   they don't make an import effectful.
pub const TABLE: &[Spec] = &[
    s("args_get", Ro),
    s("args_sizes_get", Ro),
    s("clock_res_get", Ro),
    s("clock_time_get", Volatile),
    s("environ_get", Ro),
    s("environ_sizes_get", Ro),
    s("fd_advise", Skip),
    s("fd_allocate", Skip),
    s("fd_close", Skip),
    s("fd_datasync", Skip),
    s("fd_fdstat_get", Ro),
    s("fd_fdstat_set_flags", Skip),
    s("fd_fdstat_set_rights", Skip),
    s("fd_filestat_get", Ro),
    s("fd_filestat_set_size", Skip),
    s("fd_filestat_set_times", Skip),
    s("fd_pread", Ro),
    s("fd_prestat_dir_name", Ro),
    s("fd_prestat_get", Ro),
    s("fd_pwrite", Skip),
    s("fd_read", Skip),
    s("fd_readdir", Ro),
    s("fd_renumber", Skip),
    s("fd_seek", Skip),
    s("fd_sync", Skip),
    s("fd_tell", Ro),
    s("fd_write", Skip),
    p("path_create_directory", Skip, 1, 2),
    p("path_filestat_get", Ro, 2, 3),
    p("path_filestat_set_times", Skip, 2, 3),
    p("path_link", Skip, 2, 3),
    Spec {
        name: "path_open",
        class: Skip,
        path: Some((2, 3)),
        refine: Refine::PathOpen,
    },
    p("path_readlink", Ro, 1, 2),
    p("path_remove_directory", Skip, 1, 2),
    p("path_rename", Skip, 1, 2),
    p("path_symlink", Skip, 0, 1),
    p("path_unlink_file", Skip, 1, 2),
    s("poll_oneoff", Skip),
    s("proc_exit", Skip),
    s("proc_raise", Skip),
    s("random_get", Volatile),
    s("sched_yield", Pure),
    s("sock_accept", Skip),
    s("sock_recv", Skip),
    s("sock_send", Skip),
    s("sock_shutdown", Skip),
];

/// The table entry for an import, if it is a known WASI function.
pub fn lookup(module: &str, name: &str) -> Option<&'static Spec> {
    if !MODULES.contains(&module) {
        return None;
    }
    TABLE
        .binary_search_by(|e| e.name.cmp(name))
        .ok()
        .and_then(|i| TABLE.get(i))
}

/// Class of an import whose arguments are unknown.
pub fn base_class(spec: Option<&Spec>) -> OpClass {
    spec.map_or(OpClass::EffectfulSkip, |s| s.class)
}

/// The cheapest class an import can be refined to.
pub fn floor_class(spec: Option<&Spec>) -> OpClass {
    match spec {
        Some(s) if s.refine == Refine::PathOpen => OpClass::ReadOnly,
        other => base_class(other),
    }
}

/// Memory an import's host side writes into the app's linear memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Out {
    /// `size` bytes at the pointer in argument `ptr`.
    Fixed {
        /// Pointer argument.
        ptr: u8,
        /// Bytes written.
        size: u8,
    },
    /// At most `len` bytes (argument) at the pointer in argument `ptr`.
    Sized {
        /// Pointer argument.
        ptr: u8,
        /// Length argument.
        len: u8,
    },
}

/// Where the host may write app memory during a call. `None` means
/// anywhere (scatter buffers, unknown imports).
pub fn writes(spec: Option<&Spec>) -> Option<&'static [Out]> {
    let name = spec?.name;
    Some(match name {
        "args_sizes_get" | "environ_sizes_get" => &[
            Out::Fixed { ptr: 0, size: 4 },
            Out::Fixed { ptr: 1, size: 4 },
        ],
        "clock_res_get" | "fd_tell" => &[Out::Fixed { ptr: 1, size: 8 }],
        "clock_time_get" => &[Out::Fixed { ptr: 2, size: 8 }],
        "fd_fdstat_get" => &[Out::Fixed { ptr: 1, size: 24 }],
        "fd_filestat_get" => &[Out::Fixed { ptr: 1, size: 64 }],
        "fd_prestat_get" => &[Out::Fixed { ptr: 1, size: 8 }],
        "fd_prestat_dir_name" => &[Out::Sized { ptr: 1, len: 2 }],
        "fd_readdir" => &[
            Out::Sized { ptr: 1, len: 2 },
            Out::Fixed { ptr: 4, size: 4 },
        ],
        "fd_seek" => &[Out::Fixed { ptr: 3, size: 8 }],
        "fd_write" => &[Out::Fixed { ptr: 3, size: 4 }],
        "fd_pwrite" => &[Out::Fixed { ptr: 4, size: 4 }],
        "path_filestat_get" => &[Out::Fixed { ptr: 4, size: 64 }],
        "path_open" => &[Out::Fixed { ptr: 8, size: 4 }],
        "path_readlink" => &[
            Out::Sized { ptr: 3, len: 4 },
            Out::Fixed { ptr: 5, size: 4 },
        ],
        "random_get" => &[Out::Sized { ptr: 0, len: 1 }],
        "args_get" | "environ_get" | "fd_read" | "fd_pread" | "poll_oneoff" | "sock_accept"
        | "sock_recv" | "sock_send" => return None,
        // The rest write no memory.
        _ => &[],
    })
}

/// `path_open` `oflags` that create or change a file.
const O_CREAT: u64 = 1 << 0;
const O_EXCL: u64 = 1 << 2;
const O_TRUNC: u64 = 1 << 3;

/// `fdflags` that imply writing.
const FDFLAG_WRITES: u64 = 0b1_1011; // APPEND | DSYNC | RSYNC | SYNC

/// Rights that only read: `fd_read`, `fd_seek`, `fd_tell`, `fd_advise`,
/// `path_open`, `fd_readdir`, `path_readlink`, `path_filestat_get`,
/// `fd_filestat_get`, `poll_fd_readwrite`. Any other right may write.
const READ_RIGHTS: u64 = (1 << 1)
    | (1 << 2)
    | (1 << 5)
    | (1 << 7)
    | (1 << 13)
    | (1 << 14)
    | (1 << 15)
    | (1 << 18)
    | (1 << 21)
    | (1 << 27);

/// Argument indices a refinement reads.
pub fn refine_args(spec: Option<&Spec>) -> &'static [usize] {
    match spec.map(|s| s.refine) {
        // oflags, fs_rights_base, fdflags. `fs_rights_inheriting` is not
        // needed: it limits *later* opens through the new handle, and each
        // of those is a site classified on its own arguments.
        Some(Refine::PathOpen) => &[4, 5, 7],
        _ => &[],
    }
}

/// Class of an import given its arguments, `None` where an argument is
/// not a proven constant.
pub fn refine(spec: Option<&Spec>, args: &[Option<u64>]) -> OpClass {
    let Some(spec) = spec else {
        return OpClass::EffectfulSkip;
    };
    match spec.refine {
        Refine::None => spec.class,
        Refine::PathOpen => {
            let arg = |i: usize| args.get(i).copied().flatten();
            match (arg(4), arg(5), arg(7)) {
                (Some(oflags), Some(rights), Some(fdflags))
                    if oflags & (O_CREAT | O_EXCL | O_TRUNC) == 0
                        && rights & !READ_RIGHTS == 0
                        && fdflags & FDFLAG_WRITES == 0 =>
                {
                    OpClass::ReadOnly
                }
                _ => spec.class,
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn table_is_sorted_and_complete() {
        assert!(TABLE.windows(2).all(|w| w[0].name < w[1].name));
        assert_eq!(TABLE.len(), 46, "WASI preview 1 has 46 functions");
        assert!(lookup("wasi_snapshot_preview1", "fd_write").is_some());
        assert!(lookup("env", "fd_write").is_none());
        assert!(lookup("wasi_snapshot_preview1", "fd_nope").is_none());
    }

    #[test]
    fn path_open_refinement() {
        let spec = lookup("wasi_unstable", "path_open");
        let ro = [None, None, None, None, Some(0), Some(1 << 1), None, Some(0)];
        assert_eq!(refine(spec, &ro), OpClass::ReadOnly);
        let mut creat = ro;
        creat[4] = Some(O_CREAT);
        assert_eq!(refine(spec, &creat), OpClass::EffectfulSkip);
        let mut write = ro;
        write[5] = Some(1 << 6);
        assert_eq!(refine(spec, &write), OpClass::EffectfulSkip);
        let mut append = ro;
        append[7] = Some(1);
        assert_eq!(refine(spec, &append), OpClass::EffectfulSkip);
        let mut unknown = ro;
        unknown[5] = None;
        assert_eq!(refine(spec, &unknown), OpClass::EffectfulSkip);
        assert_eq!(floor_class(spec), OpClass::ReadOnly);
        assert_eq!(floor_class(None), OpClass::EffectfulSkip);
    }
}
