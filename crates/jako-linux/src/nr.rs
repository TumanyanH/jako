// SPDX-License-Identifier: GPL-2.0-only
//! Linux x86_64 system call numbers and their effect classes.
//!
//! Every system call the personality knows has an entry: its name, for the
//! `-ENOSYS` log, and its class (ARCHITECTURE §7), the way
//! `jako-analyzer::wasi` classifies WASI imports. A number missing from the
//! table is `EffectfulSkip` (ADR-0020).
//!
//! The classes are conservative, with the same rules as the WASI table:
//! - calls that move a file offset or directory position, allocate or free
//!   descriptors, or leave the process are `EffectfulSkip`;
//! - stat-like reads of versioned objects are `ReadOnly`;
//! - clocks and randomness are `Volatile`;
//! - changes to the process's own memory map, signal table or thread
//!   pointer stay in its own domain, which a branch copies on write, so
//!   they are `EffectfulBuffer`;
//! - identity queries (`getpid`, `uname`, ...) are `Pure`.
//!
//! Whether the kernel *implements* a call is a separate question: an entry
//! here does not mean it is supported. Unsupported calls return `-ENOSYS`
//! and are logged.

use jako_intent_graph::OpClass;

macro_rules! syscalls {
    ($($name:ident = $nr:expr, $class:ident;)*) => {
        $(
            #[doc = concat!("`", stringify!($name), "`")]
            #[allow(non_upper_case_globals)]
            pub const $name: u64 = $nr;
        )*
        /// Every known system call, sorted by number.
        pub const TABLE: &[Spec] = &[
            $(Spec { nr: $nr, name: stringify!($name), class: OpClass::$class },)*
        ];
    };
}

/// One system call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spec {
    /// Its number on x86_64.
    pub nr: u64,
    /// Its name.
    pub name: &'static str,
    /// Its effect class with unknown arguments.
    pub class: OpClass,
}

syscalls! {
    read = 0, EffectfulSkip;
    write = 1, EffectfulSkip;
    open = 2, EffectfulSkip;
    close = 3, EffectfulSkip;
    stat = 4, ReadOnly;
    fstat = 5, ReadOnly;
    lstat = 6, ReadOnly;
    poll = 7, EffectfulSkip;
    lseek = 8, EffectfulSkip;
    mmap = 9, EffectfulBuffer;
    mprotect = 10, EffectfulBuffer;
    munmap = 11, EffectfulBuffer;
    brk = 12, EffectfulBuffer;
    rt_sigaction = 13, EffectfulBuffer;
    rt_sigprocmask = 14, EffectfulBuffer;
    rt_sigreturn = 15, EffectfulSkip;
    ioctl = 16, EffectfulSkip;
    pread64 = 17, ReadOnly;
    pwrite64 = 18, EffectfulSkip;
    readv = 19, EffectfulSkip;
    writev = 20, EffectfulSkip;
    access = 21, ReadOnly;
    pipe = 22, EffectfulSkip;
    select = 23, EffectfulSkip;
    sched_yield = 24, Pure;
    mremap = 25, EffectfulBuffer;
    msync = 26, EffectfulSkip;
    mincore = 27, ReadOnly;
    madvise = 28, EffectfulBuffer;
    dup = 32, EffectfulSkip;
    dup2 = 33, EffectfulSkip;
    pause = 34, EffectfulSkip;
    nanosleep = 35, EffectfulSkip;
    getitimer = 36, Volatile;
    alarm = 37, EffectfulSkip;
    setitimer = 38, EffectfulSkip;
    getpid = 39, Pure;
    sendfile = 40, EffectfulSkip;
    clone = 56, EffectfulSkip;
    fork = 57, EffectfulSkip;
    vfork = 58, EffectfulSkip;
    execve = 59, EffectfulSkip;
    exit = 60, EffectfulSkip;
    wait4 = 61, EffectfulSkip;
    kill = 62, EffectfulSkip;
    uname = 63, Pure;
    fcntl = 72, EffectfulSkip;
    flock = 73, EffectfulSkip;
    fsync = 74, EffectfulSkip;
    fdatasync = 75, EffectfulSkip;
    truncate = 76, EffectfulSkip;
    ftruncate = 77, EffectfulSkip;
    getdents = 78, EffectfulSkip;
    getcwd = 79, Pure;
    chdir = 80, EffectfulBuffer;
    fchdir = 81, EffectfulBuffer;
    rename = 82, EffectfulSkip;
    mkdir = 83, EffectfulSkip;
    rmdir = 84, EffectfulSkip;
    creat = 85, EffectfulSkip;
    link = 86, EffectfulSkip;
    unlink = 87, EffectfulSkip;
    symlink = 88, EffectfulSkip;
    readlink = 89, ReadOnly;
    chmod = 90, EffectfulSkip;
    fchmod = 91, EffectfulSkip;
    chown = 92, EffectfulSkip;
    fchown = 93, EffectfulSkip;
    lchown = 94, EffectfulSkip;
    umask = 95, EffectfulBuffer;
    gettimeofday = 96, Volatile;
    getrlimit = 97, Pure;
    getrusage = 98, Volatile;
    sysinfo = 99, Volatile;
    times = 100, Volatile;
    getuid = 102, Pure;
    getgid = 104, Pure;
    setuid = 105, EffectfulSkip;
    setgid = 106, EffectfulSkip;
    geteuid = 107, Pure;
    getegid = 108, Pure;
    setpgid = 109, EffectfulSkip;
    getppid = 110, Pure;
    getpgrp = 111, Pure;
    setsid = 112, EffectfulSkip;
    getgroups = 115, Pure;
    getresuid = 118, Pure;
    getresgid = 120, Pure;
    getpgid = 121, Pure;
    setfsuid = 122, EffectfulSkip;
    setfsgid = 123, EffectfulSkip;
    getsid = 124, Pure;
    capget = 125, Pure;
    capset = 126, EffectfulSkip;
    rt_sigpending = 127, ReadOnly;
    rt_sigsuspend = 130, EffectfulSkip;
    sigaltstack = 131, EffectfulBuffer;
    statfs = 137, ReadOnly;
    fstatfs = 138, ReadOnly;
    prctl = 157, EffectfulSkip;
    arch_prctl = 158, EffectfulBuffer;
    setrlimit = 160, EffectfulSkip;
    sync = 162, EffectfulSkip;
    gettid = 186, Pure;
    tkill = 200, EffectfulSkip;
    time = 201, Volatile;
    futex = 202, EffectfulSkip;
    sched_getaffinity = 204, Pure;
    epoll_create = 213, EffectfulSkip;
    getdents64 = 217, EffectfulSkip;
    set_tid_address = 218, EffectfulBuffer;
    clock_gettime = 228, Volatile;
    clock_getres = 229, Pure;
    clock_nanosleep = 230, EffectfulSkip;
    exit_group = 231, EffectfulSkip;
    epoll_wait = 232, EffectfulSkip;
    epoll_ctl = 233, EffectfulSkip;
    tgkill = 234, EffectfulSkip;
    utimes = 235, EffectfulSkip;
    waitid = 247, EffectfulSkip;
    openat = 257, EffectfulSkip;
    mkdirat = 258, EffectfulSkip;
    fchownat = 260, EffectfulSkip;
    newfstatat = 262, ReadOnly;
    unlinkat = 263, EffectfulSkip;
    renameat = 264, EffectfulSkip;
    linkat = 265, EffectfulSkip;
    symlinkat = 266, EffectfulSkip;
    readlinkat = 267, ReadOnly;
    fchmodat = 268, EffectfulSkip;
    faccessat = 269, ReadOnly;
    pselect6 = 270, EffectfulSkip;
    ppoll = 271, EffectfulSkip;
    set_robust_list = 273, EffectfulBuffer;
    utimensat = 280, EffectfulSkip;
    epoll_pwait = 281, EffectfulSkip;
    eventfd = 284, EffectfulSkip;
    eventfd2 = 290, EffectfulSkip;
    epoll_create1 = 291, EffectfulSkip;
    dup3 = 292, EffectfulSkip;
    pipe2 = 293, EffectfulSkip;
    prlimit64 = 302, EffectfulSkip;
    syncfs = 306, EffectfulSkip;
    renameat2 = 316, EffectfulSkip;
    getrandom = 318, Volatile;
    statx = 332, ReadOnly;
    rseq = 334, EffectfulBuffer;
    clone3 = 435, EffectfulSkip;
    faccessat2 = 439, ReadOnly;
    epoll_pwait2 = 441, EffectfulSkip;
}

/// The table entry for system call `nr`.
pub fn lookup(nr: u64) -> Option<&'static Spec> {
    TABLE
        .binary_search_by(|s| s.nr.cmp(&nr))
        .ok()
        .and_then(|i| TABLE.get(i))
}

/// The effect class of `nr`: `EffectfulSkip` when it is not in the table.
pub fn class(nr: u64) -> OpClass {
    lookup(nr).map_or(OpClass::EffectfulSkip, |s| s.class)
}

/// The name of `nr`, or `"?"`.
pub fn name(nr: u64) -> &'static str {
    lookup(nr).map_or("?", |s| s.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_sorted_and_unique() {
        for w in TABLE.windows(2) {
            if let [a, b] = w {
                assert!(a.nr < b.nr, "{} before {}", a.name, b.name);
            }
        }
    }

    #[test]
    fn unknown_calls_are_effectful_skip() {
        assert_eq!(class(9999), OpClass::EffectfulSkip);
        assert_eq!(name(9999), "?");
    }

    #[test]
    fn known_classes() {
        assert_eq!(class(newfstatat), OpClass::ReadOnly);
        assert_eq!(class(clock_gettime), OpClass::Volatile);
        assert_eq!(class(write), OpClass::EffectfulSkip);
        assert_eq!(class(getpid), OpClass::Pure);
        assert_eq!(name(openat), "openat");
    }
}
