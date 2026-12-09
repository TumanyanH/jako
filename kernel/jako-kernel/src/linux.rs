// SPDX-License-Identifier: GPL-2.0-only
//! The Linux x86_64 personality (M9a; ADR-0020, ADR-0034).
//!
//! An unbranded static ELF runs as a Linux process: same address space,
//! scheduler, trust domain, capabilities and undo as a native one, but its
//! system calls use the Linux numbers and ABI. Each call is executed here
//! against Jako's own objects; the portable parts (effect table, errno,
//! stack, fd table, paths, memory map) are in `jako-linux`.
//!
//! # What a Linux process gets
//! - The initial stack of the psABI: `argv`, `envp` and the auxiliary
//!   vector (`AT_PHDR`, `AT_RANDOM`, ...). The stack region is 8 MiB.
//! - Descriptors 0, 1 and 2 on the console. Reading the console returns
//!   end-of-file: there is no terminal layer yet (M9d).
//! - The filesystem through its root handle, which names the session's
//!   Linux view (M10, ARCHITECTURE §15.3): `/bin` and `/usr` from the OS
//!   image, `/etc` an overlay that copies a file up into `/cfg` when it is
//!   written, `/tmp` the session's scratch, `/home`, `/var/lib`, ... in the
//!   durable domains, and `/dev/null`, `zero`, `random`, `urandom`. Writing
//!   the image is `EROFS`; symbolic links work in the writable domains.
//! - Lazily mapped memory: `brk`, anonymous `mmap` and the stack reserve
//!   addresses, and a page is mapped zeroed on its first touch (the
//!   kernel's own user copies fault pages in the same way).
//!
//! # Honest gaps
//! An unsupported call returns `-ENOSYS` and is logged once per process.
//! The ones a static program meets most:
//! - signals are recorded (`rt_sigaction`, `rt_sigprocmask`) but never
//!   delivered; a signal a process sends itself takes its default action
//!   (end or ignore) and a handler is never run (M9c);
//! - file-backed `mmap`, `fork`/`execve`/`wait4`, pipes and `poll` (M9b);
//! - `ioctl` answers `ENOTTY` for everything: no descriptor is a terminal;
//! - no timestamps, owners or permission bits are stored: files report
//!   time 0, uid 0, mode 0755 (initramfs) or 0644 (tmpfs).
//!
//! # Speculation
//! `openat` and the `stat` family feed the learner like their native
//! counterparts, and a path `stat` is served from a committed level-B
//! branch when one validates (ADR-0020: Linux apps use levels A and B).

use crate::arch;
use crate::arch::mm::paging::USER_END;
use crate::arch::mm::space::{AddressSpace, UserPerms};
use crate::arch::task::ThreadId;
use crate::proc::{self, ExitReason, KernelObject, SpawnError};
use crate::spec;
use crate::vfs::{self, Node};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use jako_abi::{Errno, FileKind, Handle, Rights, Stat, handles, open_flags};
use jako_intent_graph::OpKind;
use jako_linux::abi::{self, at, f, mm, o};
use jako_linux::errno::*;
use jako_linux::fd::{FdError, FdTable};
use jako_linux::path::{self, Normal, PathError};
use jako_linux::stack::{self, ExecInfo};
use jako_linux::vm::{Change, Kind, Layout, Placement, Prot, Vm, VmError};
use jako_linux::{PAGE, nr};

mod exec;
mod poll;
mod sig;
mod term;
use crate::arch::task::UserRegs;
pub use sig::{on_user_return, rt_sigreturn, signal_pending};

/// Top of a Linux process's stack.
pub const STACK_TOP: u64 = 0x7fff_ffff_f000;
/// Size of the stack region (like `ulimit -s` 8192).
const STACK_SIZE: u64 = 8 << 20;
/// Descriptor limit (`RLIMIT_NOFILE`).
const MAX_FDS: usize = 256;
/// Largest single transfer; longer requests are served partially.
const MAX_IO: usize = 64 * 1024;
/// Most `iovec`s in one `readv`/`writev` (`IOV_MAX`).
const MAX_IOV: usize = 1024;
/// The memory map's layout.
const LAYOUT: Layout = Layout {
    mmap_floor: 0x1000_0000_0000,
    mmap_top: 0x7f00_0000_0000,
    user_end: USER_END,
    max_heap: 1 << 30,
};
/// What `uname` reports. Programs check `sysname`; the release is one
/// whose ABI the personality aims at.
const UTSNAME: [&str; 6] = [
    "Linux",
    "jako",
    "6.1.0-jako",
    "#1 SMP Jako M9a",
    "x86_64",
    "(none)",
];
/// The environment a program started by the kernel gets.
const ENV: [&str; 3] = ["PATH=/bin:/sbin", "HOME=/", "LC_ALL=C"];
/// What a program started on a terminal app's pty gets as well (U5).
const TERM_ENV: [&str; 1] = ["TERM=xterm-256color"];
/// Device numbers in `st_dev`.
const DEV_INITRAMFS: u64 = 1;
const DEV_TMPFS: u64 = 2;
const DEV_DOCS: u64 = 3;
/// `st_dev` of synthetic directories and devices (M10).
const DEV_SYNTH: u64 = 4;
/// `st_rdev` of the console: character device 5:1, like `/dev/console`.
const RDEV_CONSOLE: u64 = (5 << 8) | 1;

/// An open file description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Desc {
    /// The object (a `File` carries the shared offset).
    object: KernelObject,
    /// `O_ACCMODE`, `O_APPEND` and `O_NONBLOCK`.
    flags: u64,
    /// The next `getdents64` position of a directory.
    pos: u64,
    /// The normalized path it was opened with (for `fchdir` and `..`).
    path: String,
}

/// The state a Linux thread group (a process) shares: descriptors,
/// directory, memory map, signal handlers. It is plain data, so an undo
/// checkpoint copies it with the rest of the process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Linux {
    fds: FdTable<Desc>,
    cwd: String,
    vm: Vm,
    umask: u32,
    /// `struct kernel_sigaction` per signal, as the program set it.
    sigactions: BTreeMap<u32, [u8; 32]>,
    /// System calls already reported unsupported (a bit per number).
    logged: [u64; 8],
    /// When `SIGALRM` is due (ns of the monotonic clock), or 0.
    alarm_at: u64,
    /// Its interval (`setitimer`), or 0 for one shot.
    alarm_every: u64,
    /// Process group and session (M9d); 0 is the process's own id.
    pgid: u64,
    sid: u64,
    /// The controlling terminal: a pty (M9d).
    ctty: Option<u32>,
    /// Stopped by this signal (job control, M9d).
    stopped: Option<u32>,
    /// A stop or continue the parent's `wait4` has not seen yet.
    report: Option<Report>,
}

/// What `/proc/<pid>` shows of a Linux process (U5).
#[derive(Debug, Clone, Copy)]
pub struct ProcView {
    /// Process group (0: the process's own id).
    pub pgid: u64,
    /// Session (0: the process's own id).
    pub sid: u64,
    /// The controlling pty.
    pub tty: Option<u32>,
    /// Stopped by job control.
    pub stopped: bool,
    /// Bytes mapped.
    pub vsize: u64,
}

impl Linux {
    /// Its `/proc` view.
    pub fn proc_view(&self) -> ProcView {
        ProcView {
            pgid: self.pgid,
            sid: self.sid,
            tty: self.ctty,
            stopped: self.stopped.is_some(),
            vsize: self.vm.regions().map(|r| r.end - r.start).sum(),
        }
    }
}

/// A job-control change for the parent to `wait4` for (M9d).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Report {
    /// Stopped by a signal (`WUNTRACED`).
    Stopped(u32),
    /// Continued (`WCONTINUED`).
    Continued,
}

/// What each thread has of its own (M9c).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadSig {
    /// Blocked signals.
    pub sigmask: u64,
    /// `stack_t` of the alternate signal stack.
    pub altstack: [u8; 24],
    /// `CLONE_CHILD_CLEARTID` / `set_tid_address`: cleared and woken at
    /// exit.
    pub tid_address: u64,
    /// `set_robust_list`.
    pub robust_list: (u64, u64),
    /// Signals posted to this thread and not delivered yet.
    pub pending: u64,
    /// Who sent the last pending signal (for `siginfo`).
    pub senders: [u32; 8],
    /// The mask `rt_sigsuspend` replaced, put back after the handler.
    pub saved_mask: Option<u64>,
}

/// Whether a call that returned `EINTR` runs again after the handler.
pub fn restart_after_signal(nr: u64) -> bool {
    sig::restart_after_signal(nr)
}

/// A Linux thread: its group's shared state and its own (M9c).
#[derive(Debug, Clone)]
pub struct Task {
    /// Shared by every thread of the group.
    pub group: alloc::sync::Arc<crate::arch::sync::IrqSpinLock<Linux>>,
    /// This thread's.
    pub sig: ThreadSig,
}

impl Task {
    /// A thread of a new group.
    pub fn new(l: Linux, sig: ThreadSig) -> Task {
        Task {
            group: alloc::sync::Arc::new(crate::arch::sync::IrqSpinLock::new(l)),
            sig,
        }
    }

    /// Copies of `tasks` that share nothing with them, where tasks that
    /// shared a group share one copy (undo and `fork` must not keep the
    /// live group).
    pub fn copy_groups<'a>(tasks: impl Iterator<Item = &'a mut Option<Box<Task>>>) {
        let mut copies: Vec<(
            usize,
            alloc::sync::Arc<crate::arch::sync::IrqSpinLock<Linux>>,
        )> = Vec::new();
        for t in tasks.flatten() {
            let key = alloc::sync::Arc::as_ptr(&t.group) as usize;
            let copy = match copies.iter().find(|(k, _)| *k == key) {
                Some((_, c)) => c.clone(),
                None => {
                    let c = alloc::sync::Arc::new(crate::arch::sync::IrqSpinLock::new(
                        t.group.lock().clone(),
                    ));
                    copies.push((key, c.clone()));
                    c
                }
            };
            t.group = copy;
        }
    }
}

type R = Result<u64, i32>;

fn je(e: Errno) -> i32 {
    from_jako(e)
}

fn fd_err(e: FdError) -> i32 {
    match e {
        FdError::BadFd => EBADF,
        FdError::Full => EMFILE,
    }
}

fn vm_err(e: VmError) -> i32 {
    match e {
        VmError::NoMem => ENOMEM,
        VmError::Inval => EINVAL,
        VmError::Exist => EEXIST,
    }
}

fn path_err(e: PathError) -> i32 {
    match e {
        PathError::Empty => ENOENT,
        PathError::TooLong => ENAMETOOLONG,
    }
}

fn perms(p: Prot) -> Option<UserPerms> {
    (p.read || p.write || p.exec).then_some(UserPerms {
        write: p.write,
        exec: p.exec,
    })
}

// ---- Process access ------------------------------------------------------

/// Run `f` on the calling thread's group state. The group's lock is taken
/// after the scheduler's is released, and never the other way round.
fn with_linux<T>(f: impl FnOnce(&mut Linux) -> T) -> Result<T, i32> {
    let g = proc::with_current(|p| p.linux.as_ref().map(|t| t.group.clone()))
        .flatten()
        .ok_or(ESRCH)?;
    let mut l = g.lock();
    Ok(f(&mut l))
}

/// Run `f` on the calling thread's own signal state.
fn with_sig<T>(f: impl FnOnce(&mut ThreadSig) -> T) -> Result<T, i32> {
    proc::with_current(|p| p.linux.as_mut().map(|t| f(&mut t.sig)))
        .flatten()
        .ok_or(ESRCH)
}

fn space() -> Result<AddressSpace, i32> {
    proc::with_current(|p| p.space.clone()).ok_or(ESRCH)
}

fn pid() -> u64 {
    proc::with_current(|p| p.pid).unwrap_or(0)
}

fn desc(fd: u64) -> Result<Desc, i32> {
    with_linux(|l| l.fds.get(fd as i32).cloned().map_err(fd_err))?
}

/// Report an unsupported call once per process and return `ENOSYS`.
fn unsupported(nr: u64, what: &str) -> i32 {
    let first = with_linux(|l| {
        let (word, bit) = ((nr / 64) as usize % 8, nr % 64);
        let w = l.logged.get_mut(word);
        let first = w.as_ref().is_some_and(|w| **w & (1 << bit) == 0);
        if let Some(w) = w {
            *w |= 1 << bit;
        }
        first
    })
    .unwrap_or(false);
    if first {
        println!(
            "jako: linux pid {}: {} ({nr}) unsupported{}{what}: -ENOSYS",
            pid(),
            nr::name(nr),
            if what.is_empty() { "" } else { ": " },
        );
    }
    ENOSYS
}

// ---- User memory ---------------------------------------------------------

/// Map the pages of `[ptr, ptr + len)` that the program could touch but
/// hasn't yet (lazy regions), so a kernel copy sees what the program
/// would. `write` asks for write access.
fn fault_in(space: &AddressSpace, ptr: u64, len: usize, write: bool) -> Result<(), i32> {
    if len == 0 {
        return Ok(());
    }
    let end = ptr.checked_add(len as u64).ok_or(EFAULT)?;
    if end > USER_END {
        return Err(EFAULT);
    }
    let mut page = ptr & !(PAGE - 1);
    while page < end {
        if space.translate(page).is_none() {
            let prot = with_linux(|l| l.vm.find(page).map(|r| r.prot))?.ok_or(EFAULT)?;
            if !prot.allows(write, false) {
                return Err(EFAULT);
            }
            let p = perms(prot).ok_or(EFAULT)?;
            // Racing with nothing: the process is single-threaded (M9a).
            match space.map_zeroed(page, p) {
                Ok(()) | Err(arch::mm::paging::MapError::AlreadyMapped) => {}
                Err(_) => return Err(ENOMEM),
            }
        }
        page += PAGE;
    }
    Ok(())
}

fn copy_in(ptr: u64, n: usize) -> Result<Vec<u8>, i32> {
    let space = space()?;
    fault_in(&space, ptr, n, false)?;
    let mut buf = Vec::new();
    buf.try_reserve_exact(n).map_err(|_| ENOMEM)?;
    buf.resize(n, 0);
    space.copy_from_user(ptr, &mut buf).map_err(|_| EFAULT)?;
    Ok(buf)
}

fn copy_out(ptr: u64, data: &[u8]) -> Result<(), i32> {
    let space = space()?;
    fault_in(&space, ptr, data.len(), true)?;
    space.copy_to_user(ptr, data).map_err(|_| EFAULT)
}

fn read_u64(ptr: u64) -> Result<u64, i32> {
    let b = copy_in(ptr, 8)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(b.get(..8).ok_or(EFAULT)?);
    Ok(u64::from_le_bytes(a))
}

/// A NUL-terminated string from user memory, at most `PATH_MAX` bytes.
fn cstr(ptr: u64) -> Result<String, i32> {
    let space = space()?;
    let mut out = Vec::new();
    let mut at = ptr;
    loop {
        // Never read past the page the string may end in.
        let chunk = (PAGE - (at & (PAGE - 1))).min(256) as usize;
        fault_in(&space, at, chunk, false)?;
        let mut buf = vec![0u8; chunk];
        space.copy_from_user(at, &mut buf).map_err(|_| EFAULT)?;
        if let Some(n) = buf.iter().position(|&b| b == 0) {
            out.extend_from_slice(buf.get(..n).unwrap_or(&[]));
            break;
        }
        out.extend_from_slice(&buf);
        if out.len() > path::PATH_MAX {
            return Err(ENAMETOOLONG);
        }
        at += chunk as u64;
    }
    // Jako's filesystems only hold UTF-8 names, so nothing else can exist.
    String::from_utf8(out).map_err(|_| ENOENT)
}

// ---- Spawning ------------------------------------------------------------

/// Spawn Linux program `path` (a path in the Linux view of the default
/// session) with `args`.
pub fn spawn(
    path: &str,
    args: &str,
    class: jako_core::sched::Class,
) -> Result<ThreadId, SpawnError> {
    exec::spawn_path(path, args, class)
}

/// Start `path` with `args` on pty `id` (from [`pty_create`]) for a
/// terminal app (U5). A native Jako program runs in the native view with
/// the slave as its console handle; anything else is a Linux program in
/// the Linux view, on the slave as its controlling terminal. Returns the
/// pty's number; the caller holds its master.
pub fn spawn_on_pty(
    id: u32,
    path: &str,
    args: &str,
    class: jako_core::sched::Class,
) -> Result<(), SpawnError> {
    let native = crate::vfs::read_file(path).filter(|image| {
        jako_core::elf::parse(image, USER_END).is_ok_and(|e| e.brand == jako_core::elf::Brand::Jako)
    });
    match native {
        Some(image) => proc::spawn_elf_on(image, args, class, id)?,
        None => exec::spawn_path_on(path, args, class, Some(id))?,
    };
    Ok(())
}

/// A new pty of `cols` x `rows` for a terminal app (U5); returns its
/// number. The app takes its master before a program starts on it, so the
/// program never finds the master gone.
pub fn pty_create(cols: u16, rows: u16, notify: crate::pipe::PipeId) -> u32 {
    term::create_for_app(cols, rows, notify)
}

/// After a process exited: tell terminal apps whose program is gone.
pub fn pty_hangups() {
    term::hangups();
}

/// Make process `pid` the session leader and foreground group of pty `id`
/// (it is about to start on it, U5).
pub fn bind_pty(id: u32, pid: u64) {
    term::bind(id, pid);
}

/// A terminal app's read of pty `id`'s master (`master`) or a native
/// program's read of its slave: `Ok(0)` once the other side is gone, and
/// `Again` when the master has nothing yet (the app polls it).
pub fn pty_read(id: u32, master: bool, buf: &mut [u8]) -> Result<usize, Errno> {
    let flags = if master { o::NONBLOCK } else { 0 };
    match term::read(id, master, flags, buf) {
        Ok(n) => Ok(n as usize),
        Err(EIO) => Ok(0),
        Err(EAGAIN | EINTR) => Err(Errno::Again),
        Err(_) => Err(Errno::Inval),
    }
}

/// Write to pty `id`'s master (keys from a terminal app) or slave (a
/// native program's output); waits for room.
pub fn pty_write(id: u32, master: bool, data: &[u8]) -> Result<usize, Errno> {
    match term::write(id, master, 0, data) {
        Ok(n) => Ok(n as usize),
        Err(EAGAIN | EINTR) => Err(Errno::Again),
        Err(_) => Err(Errno::Inval),
    }
}

/// Resize pty `id` (`SIGWINCH` to its foreground group).
pub fn pty_resize(id: u32, cols: u16, rows: u16) -> Result<(), Errno> {
    term::set_size(id, cols, rows).map_err(|_| Errno::Inval)
}

/// A process's descriptors, for a debug dump: `fd:object/flags`.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn debug_fds(p: &proc::Process) -> String {
    let mut out = String::new();
    if let Some(t) = p.linux.as_ref()
        && let Some(l) = t.group.try_lock_for(1000)
    {
        for fd in l.fds.fds() {
            if let Ok(d) = l.fds.get(fd) {
                out.push_str(&alloc::format!("{fd}:{:?}/{:o} ", d.object, d.flags));
            }
        }
    }
    out
}

/// The demand-paging hook for a not-present fault at `addr`: map a zeroed
/// page if the current process is a Linux process and its memory map
/// allows the access there. Interrupt context.
pub fn demand_fault(addr: u64, write: bool, exec: bool) -> bool {
    let found =
        proc::with_current(|p| Some((p.linux.as_ref()?.group.clone(), p.space.clone()))).flatten();
    let Some((group, space)) = found else {
        return false;
    };
    let Some(prot) = group.lock().vm.find(addr).map(|r| r.prot) else {
        return false;
    };
    let Some(p) = perms(prot).filter(|_| prot.allows(write, exec)) else {
        return false;
    };
    space.map_zeroed(addr & !(PAGE - 1), p).is_ok()
}

// ---- Dispatch --------------------------------------------------------------

/// Execute Linux system call `nr` for the current process and return what
/// goes in `rax`. `exit` and `exit_group` don't return.
pub fn syscall(nr: u64, a: [u64; 6], regs: &dyn Fn() -> UserRegs) -> u64 {
    match dispatch(nr, a, regs) {
        Ok(v) => v,
        Err(errno) => to_return(errno),
    }
}

fn dispatch(n: u64, a: [u64; 6], regs: &dyn Fn() -> UserRegs) -> R {
    let [a0, a1, a2, a3, a4, a5] = a;
    let fdcwd = at::FDCWD as u64;
    match n {
        nr::read => read(a0, a1, a2),
        nr::write => write(a0, a1, a2),
        nr::open => openat(fdcwd, a0, a1),
        nr::close => {
            let d = with_linux(|l| l.fds.close(a0 as i32).map_err(fd_err))??;
            if let Some(d) = d {
                exec::closed(&d);
            }
            Ok(0)
        }
        nr::stat => fstatat(fdcwd, a0, a1, 0),
        nr::lstat => fstatat(fdcwd, a0, a1, at::SYMLINK_NOFOLLOW),
        nr::fstat => fstat(a0, a1),
        nr::lseek => lseek(a0, a1, a2),
        nr::mmap => mmap(a0, a1, a2, a3, a4, a5),
        nr::mprotect => mprotect(a0, a1, a2),
        nr::munmap => munmap(a0, a1),
        nr::brk => brk(a0),
        nr::rt_sigaction => sigaction(a0, a1, a2, a3),
        nr::rt_sigprocmask => sigprocmask(a0, a1, a2, a3),
        nr::ioctl => ioctl(a0, a1, a2),
        nr::poll => poll::poll(a0, a1, a2),
        nr::ppoll => poll::ppoll(a0, a1, a2, a3, a4),
        nr::select => poll::select(a0, a1, a2, a3, a4),
        nr::pselect6 => poll::pselect6(a0, a1, a2, a3, a4, a5),
        nr::epoll_create => poll::epoll_create(0),
        nr::epoll_create1 => poll::epoll_create(a0),
        nr::epoll_ctl => poll::epoll_ctl(a0, a1, a2, a3),
        nr::epoll_wait => poll::epoll_wait(a0, a1, a2, a3),
        nr::epoll_pwait => poll::epoll_pwait(a0, a1, a2, a3, a4, a5),
        nr::epoll_pwait2 => poll::epoll_pwait2(a0, a1, a2, a3, a4, a5),
        nr::eventfd => poll::eventfd(a0, 0),
        nr::eventfd2 => poll::eventfd(a0, a1),
        nr::pread64 => pread(a0, a1, a2, a3),
        nr::pwrite64 => pwrite(a0, a1, a2, a3),
        nr::readv => vectored(a0, a1, a2, false),
        nr::writev => vectored(a0, a1, a2, true),
        nr::access => faccessat(fdcwd, a0, a1),
        nr::sched_yield => {
            proc::yield_now();
            Ok(0)
        }
        nr::madvise => madvise(a0, a1, a2),
        nr::dup => with_linux(|l| {
            l.fds
                .dup(a0 as i32, 0, false)
                .map(|f| f as u64)
                .map_err(fd_err)
        })?,
        nr::dup2 => dup3(a0, a1, 0, true),
        nr::nanosleep => nanosleep(a0, a1),
        nr::getpid => Ok(proc::with_current(|p| p.tgid).unwrap_or(0)),
        nr::getpgrp => term::getpgid(0),
        nr::gettid => Ok(pid()),
        nr::pause => sig::pause(),
        nr::rt_sigsuspend => sig::sigsuspend(a0, a1),
        nr::rt_sigpending => sig::sigpending(a0, a1),
        nr::alarm => sig::alarm(a0),
        nr::setitimer => sig::setitimer(a0, a1, a2),
        nr::getitimer => sig::setitimer(a0, 0, a1),
        nr::futex => sig::futex(a0, a1, a2, a3, a4, a5),
        nr::sendfile => sendfile(a0, a1, a2, a3),
        nr::exit => sig::thread_exit(a0 & 0xff),
        nr::exit_group => sig::group_exit(ExitReason::Exited(a0 & 0xff)),
        nr::execve => exec::execve(a0, a1, a2),
        nr::fork | nr::vfork => exec::clone(0x11, 0, 0, 0, 0, regs),
        nr::clone => exec::clone(a0, a1, a2, a3, a4, regs),
        // glibc falls back to `clone` and to running without `rseq`.
        nr::clone3 | nr::rseq => Err(ENOSYS),
        nr::wait4 => exec::wait4(a0, a1, a2, a3),
        nr::pipe => exec::pipe2(a0, 0),
        nr::pipe2 => exec::pipe2(a0, a1),
        nr::rename => rename_at(fdcwd, a0, fdcwd, a1, 0),
        nr::renameat => rename_at(a0, a1, a2, a3, 0),
        nr::renameat2 => rename_at(a0, a1, a2, a3, a4),
        // No hard links: git and the rest fall back to `rename`.
        nr::link | nr::linkat => Err(EPERM),
        // No owners or permission bits are stored yet (M11): changing them
        // succeeds and changes nothing.
        nr::chmod
        | nr::fchmod
        | nr::fchmodat
        | nr::chown
        | nr::fchown
        | nr::lchown
        | nr::fchownat => Ok(0),
        // No timestamps are stored yet (M11).
        nr::utimensat | nr::utimes => Ok(0),
        nr::statfs | nr::fstatfs => statfs(a1),
        nr::getrusage => copy_out(a1, &[0u8; 144]).map(|()| 0),
        nr::times => times(a0),
        nr::sysinfo => sysinfo(a0),
        // Sessions and process groups (M9d).
        nr::setpgid => term::setpgid(a0, a1),
        nr::setsid => term::setsid(),
        nr::getpgid => term::getpgid(a0),
        nr::getsid => term::getsid(a0),
        nr::kill => sig::kill(a0 as i64, a1),
        nr::tkill => sig::tgkill(0, a0, a1),
        nr::tgkill => sig::tgkill(a0, a1, a2),
        nr::uname => copy_out(a0, &abi::utsname(UTSNAME)).map(|()| 0),
        nr::fcntl => fcntl(a0, a1, a2),
        // Durability (M11): commit `/cfg` and `/data` to the data disk.
        nr::fsync | nr::fdatasync => {
            desc(a0)?;
            sync_data()
        }
        nr::sync | nr::syncfs => sync_data(),
        // Advisory locks: one user, so every lock is granted (M9d).
        nr::flock => desc(a0).map(|_| 0),
        nr::ftruncate => ftruncate(a0, a1),
        nr::getdents64 => getdents64(a0, a1, a2),
        nr::getcwd => getcwd(a0, a1),
        nr::chdir => chdir(a0),
        nr::fchdir => fchdir(a0),
        nr::mkdir => mkdirat(fdcwd, a0),
        nr::mkdirat => mkdirat(a0, a1),
        nr::rmdir => unlinkat(fdcwd, a0, at::REMOVEDIR),
        nr::unlink => unlinkat(fdcwd, a0, 0),
        nr::unlinkat => unlinkat(a0, a1, a2),
        nr::readlink => readlinkat(fdcwd, a0, a1, a2),
        nr::readlinkat => readlinkat(a0, a1, a2, a3),
        nr::symlink => symlinkat(a0, fdcwd, a1),
        nr::symlinkat => symlinkat(a0, a1, a2),
        nr::umask => {
            with_linux(|l| u64::from(core::mem::replace(&mut l.umask, (a0 & 0o777) as u32)))
        }
        nr::gettimeofday => gettimeofday(a0, a1),
        nr::getrlimit => prlimit(0, a0, 0, a1),
        nr::prlimit64 => prlimit(a0, a1, a2, a3),
        nr::getuid | nr::geteuid | nr::getgid | nr::getegid => Ok(0),
        // Real, effective and saved ids: all root.
        nr::getresuid | nr::getresgid => {
            for p in [a0, a1, a2] {
                copy_out(p, &0u32.to_le_bytes())?;
            }
            Ok(0)
        }
        nr::getppid => Ok(proc::with_current(|p| p.ppid).unwrap_or(0)),
        nr::capget => capget(a0, a1),
        // There is one user and no capability checks: dropping some has
        // nothing to change (htop drops all it doesn't need at start).
        nr::capset => Ok(0),
        nr::prctl => prctl(a0, a1),
        nr::getgroups => Ok(0),
        // Everything runs as root: the filesystem ids were and stay 0.
        nr::setfsuid | nr::setfsgid => Ok(0),
        nr::sigaltstack => sigaltstack(a0, a1),
        nr::arch_prctl => arch_prctl(a0, a1),
        nr::time => time(a0),
        nr::sched_getaffinity => sched_getaffinity(a0, a1, a2),
        nr::set_tid_address => {
            with_sig(|l| l.tid_address = a0)?;
            Ok(pid())
        }
        nr::clock_gettime => clock_gettime(a0, a1),
        nr::clock_getres => clock_getres(a0, a1),
        nr::clock_nanosleep => clock_nanosleep(a0, a1, a2, a3),
        nr::openat => openat(a0, a1, a2),
        nr::newfstatat => fstatat(a0, a1, a2, a3),
        nr::faccessat | nr::faccessat2 => faccessat(a0, a1, a2),
        nr::set_robust_list => {
            if a1 != 24 {
                return Err(EINVAL);
            }
            with_sig(|l| l.robust_list = (a0, a1))?;
            Ok(0)
        }
        nr::dup3 => dup3(a0, a1, a2, false),
        nr::getrandom => getrandom(a0, a1, a2),
        _ => Err(unsupported(n, "")),
    }
}

// ---- Files ------------------------------------------------------------------

/// Resolve `path` (relative to `dirfd`) to a normalized absolute path.
fn at_path(dirfd: u64, path: &str) -> Result<Normal, i32> {
    let base = if path.starts_with('/') {
        String::from("/")
    } else if dirfd as i32 == at::FDCWD {
        with_linux(|l| l.cwd.clone())?
    } else {
        let d = desc(dirfd)?;
        if !matches!(d.object, KernelObject::Dir(_)) {
            return Err(ENOTDIR);
        }
        d.path
    };
    path::normalize(&base, path).map_err(path_err)
}

/// The capability a normalized path resolves through: the root handle,
/// which names the process's namespace (the Linux view, M10). Returns the
/// handle, its directory node and rights, and the path relative to it.
fn capability(norm: &Normal) -> Result<(Handle, Node, Rights, &str), i32> {
    let (h, rest) = (handles::ROOT, norm.relative());
    let (node, rights) = proc::with_current(|p| {
        let rights = p.handles.rights(h).map_err(|_| EACCES)?;
        match p.handles.get(h, rights) {
            Ok(KernelObject::Dir(node)) => Ok((*node, rights)),
            _ => Err(EACCES),
        }
    })
    .ok_or(ESRCH)??;
    Ok((h, node, rights, rest))
}

/// `EROFS` for a write through the read-only root, else `EACCES`.
fn no_write(h: Handle) -> i32 {
    if h == handles::ROOT { EROFS } else { EACCES }
}

/// `capget` (htop, through libcap): versions 2 and 3 of the header; the
/// process holds every capability (it is root, and Jako checks none).
fn capget(hdr: u64, data: u64) -> R {
    const V1: u32 = 0x1998_0330;
    const V2: u32 = 0x2007_1026;
    const V3: u32 = 0x2008_0522;
    let h = copy_in(hdr, 4)?;
    let version = h.first_chunk::<4>().map_or(0, |b| u32::from_le_bytes(*b));
    let words = match version {
        V1 => 1,
        V2 | V3 => 2,
        _ => {
            copy_out(hdr, &V3.to_le_bytes())?;
            return if data == 0 { Ok(0) } else { Err(EINVAL) };
        }
    };
    if data == 0 {
        return Ok(0);
    }
    // `{effective, permitted, inheritable}` per 32 capabilities.
    let all = [u32::MAX, 0x1FF];
    let mut out = alloc::vec::Vec::new();
    for w in all.iter().take(words) {
        out.extend_from_slice(&w.to_le_bytes());
        out.extend_from_slice(&w.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
    }
    copy_out(data, &out)?;
    Ok(0)
}

/// `prctl`: the options programs set at start; each is accepted and
/// changes nothing Jako enforces.
fn prctl(option: u64, arg: u64) -> R {
    const PR_GET_KEEPCAPS: u64 = 7;
    const PR_SET_KEEPCAPS: u64 = 8;
    const PR_SET_NAME: u64 = 15;
    const PR_GET_NAME: u64 = 16;
    const PR_GET_SECUREBITS: u64 = 27;
    const PR_SET_SECUREBITS: u64 = 28;
    const PR_CAPBSET_READ: u64 = 23;
    const PR_CAPBSET_DROP: u64 = 24;
    const PR_SET_NO_NEW_PRIVS: u64 = 38;
    const PR_GET_NO_NEW_PRIVS: u64 = 39;
    const PR_CAP_AMBIENT: u64 = 47;
    match option {
        PR_CAPBSET_READ => Ok(u64::from(arg < 41)),
        PR_GET_NAME => {
            let args = proc::with_current(|p| p.args.clone()).unwrap_or_default();
            let prog = args.split(' ').next().unwrap_or("");
            let base = prog.rsplit('/').next().unwrap_or(prog).as_bytes();
            let mut name = [0u8; 16];
            let n = base.len().min(15);
            name[..n].copy_from_slice(&base[..n]);
            copy_out(arg, &name)?;
            Ok(0)
        }
        PR_GET_KEEPCAPS | PR_GET_SECUREBITS | PR_GET_NO_NEW_PRIVS => Ok(0),
        PR_SET_KEEPCAPS | PR_SET_NAME | PR_SET_SECUREBITS | PR_CAPBSET_DROP
        | PR_SET_NO_NEW_PRIVS | PR_CAP_AMBIENT => Ok(0),
        _ => Err(EINVAL),
    }
}

fn openat(dirfd: u64, path_ptr: u64, flags: u64) -> R {
    let path = cstr(path_ptr)?;
    let norm = at_path(dirfd, &path)?;
    if let Some(dev) = term::special(&norm.path) {
        return term::open(dev, flags);
    }
    let (h, start, rights, rel) = capability(&norm)?;
    let acc = flags & o::ACCMODE;
    if acc == o::ACCMODE || (flags & o::CREAT != 0 && flags & o::DIRECTORY != 0) {
        return Err(EINVAL);
    }
    let writes = acc != o::RDONLY || flags & o::CREAT != 0;
    let mut jf = 0;
    if acc != o::RDONLY {
        jf |= open_flags::WRITE;
        if flags & o::TRUNC != 0 {
            jf |= open_flags::TRUNCATE;
        }
    }
    if flags & o::CREAT != 0 {
        jf |= open_flags::CREATE;
        if flags & o::EXCL != 0 {
            jf |= open_flags::EXCLUSIVE;
        }
    }
    if flags & o::DIRECTORY != 0 {
        jf |= open_flags::DIRECTORY;
    }
    if writes && !rights.contains(Rights::WRITE) {
        // Report what Linux would for an existing name first.
        return match vfs::stat_path(start, rel, &mut ()) {
            Ok(_) if flags & o::CREAT != 0 && flags & o::EXCL != 0 => Err(EEXIST),
            Ok(st) if st.kind == FileKind::Directory && acc != o::RDONLY => Err(EISDIR),
            Ok(_) => Err(no_write(h)),
            Err(Errno::NoEnt) if flags & o::CREAT == 0 => Err(ENOENT),
            Err(Errno::NoEnt) => Err(no_write(h)),
            Err(e) => Err(je(e)),
        };
    }
    let node = vfs::open(start, rel, jf).map_err(je)?;
    let kind = vfs::kind(node).map_err(je)?;
    if norm.must_dir && kind != FileKind::Directory {
        return Err(ENOTDIR);
    }
    let object = match kind {
        FileKind::Directory => KernelObject::Dir(node),
        _ => KernelObject::File { node, offset: 0 },
    };
    let d = Desc {
        object,
        flags: flags & (o::ACCMODE | o::APPEND | o::NONBLOCK),
        pos: 0,
        path: norm.path.clone(),
    };
    let fd = with_linux(|l| l.fds.open(d, flags & o::CLOEXEC != 0).map_err(fd_err))??;
    let op = if writes {
        OpKind::OpenWrite
    } else {
        OpKind::Open
    };
    spec::observe(op, h.0, start, rel);
    Ok(fd as u64)
}

/// Read into a kernel buffer from `fd`, moving its offset.
fn read_fd(fd: u64, buf: &mut [u8]) -> R {
    let d = desc(fd)?;
    if d.flags & o::ACCMODE == o::WRONLY {
        return Err(EBADF);
    }
    match d.object {
        // No terminal input yet (M9d): the console reads as end-of-file.
        KernelObject::Console => Ok(0),
        KernelObject::File { node, offset } => {
            let got = vfs::read(node, offset, buf).map_err(je)?;
            set_offset(fd, offset + got as u64)?;
            Ok(got as u64)
        }
        KernelObject::Pipe(id) if crate::pipe::is_anon(id) => exec::pipe_read(id, d.flags, buf),
        KernelObject::Pipe(id) => crate::pipe::read(id, buf).map(|n| n as u64).map_err(je),
        KernelObject::Dir(_) => Err(EISDIR),
        KernelObject::Display | KernelObject::Epoll(_) => Err(EINVAL),
        KernelObject::Pty { id, master } => term::read(id, master, d.flags, buf),
        KernelObject::EventFd(id) => poll::eventfd_read(id, d.flags, buf),
    }
}

/// Write a kernel buffer to `fd`, moving its offset.
fn write_fd(fd: u64, data: &[u8]) -> R {
    let d = desc(fd)?;
    if d.flags & o::ACCMODE == o::RDONLY {
        return Err(EBADF);
    }
    match d.object {
        KernelObject::Console => {
            crate::syscall::console_out(data);
            Ok(data.len() as u64)
        }
        KernelObject::File { node, offset } => {
            let at = if d.flags & o::APPEND != 0 {
                vfs::stat(node, &mut ()).map_err(je)?.size
            } else {
                offset
            };
            let done = vfs::write(node, at, data).map_err(je)?;
            set_offset(fd, at + done as u64)?;
            Ok(done as u64)
        }
        KernelObject::Pipe(id) if crate::pipe::is_anon(id) => exec::pipe_write(id, d.flags, data),
        KernelObject::Pipe(id) => crate::pipe::write(id, data).map(|n| n as u64).map_err(je),
        KernelObject::Dir(_) => Err(EISDIR),
        KernelObject::Display | KernelObject::Epoll(_) => Err(EINVAL),
        KernelObject::Pty { id, master } => term::write(id, master, d.flags, data),
        KernelObject::EventFd(id) => poll::eventfd_write(id, d.flags, data),
    }
}

/// `ioctl(fd, request, arg)`: terminals (M9d), and the generic requests.
fn ioctl(fd: u64, request: u64, arg: u64) -> R {
    let d = desc(fd)?;
    let r = match d.object {
        KernelObject::Pty { id, master } => match term::ioctl(id, master, request, arg) {
            Err(ENOTTY) => poll::ioctl_other(fd, &d, request, arg),
            r => r,
        },
        _ => poll::ioctl_other(fd, &d, request, arg),
    };
    if r == Err(ENOTTY) && matches!(d.object, KernelObject::Pty { .. }) {
        println!("linux: unsupported terminal ioctl {request:#x}");
    }
    r
}

fn set_offset(fd: u64, new: u64) -> Result<(), i32> {
    with_linux(|l| {
        if let Ok(Desc {
            object: KernelObject::File { offset, .. },
            ..
        }) = l.fds.get_mut(fd as i32)
        {
            *offset = new;
        }
    })
}

fn read(fd: u64, ptr: u64, n: u64) -> R {
    let mut buf = vec![0u8; (n as usize).min(MAX_IO)];
    let got = read_fd(fd, &mut buf)?;
    copy_out(ptr, buf.get(..got as usize).unwrap_or(&[]))?;
    Ok(got)
}

fn write(fd: u64, ptr: u64, n: u64) -> R {
    let data = copy_in(ptr, (n as usize).min(MAX_IO))?;
    write_fd(fd, &data)
}

fn vectored(fd: u64, iov: u64, count: u64, is_write: bool) -> R {
    let count = usize::try_from(count).map_err(|_| EINVAL)?;
    if count > MAX_IOV {
        return Err(EINVAL);
    }
    let vecs = copy_in(iov, count * 16)?;
    let mut total = 0u64;
    for v in vecs.as_chunks::<16>().0 {
        let (base, len) = v.split_at(8);
        let word = |w: &[u8]| u64::from_le_bytes(w.try_into().unwrap_or([0; 8]));
        let (base, len) = (word(base), word(len));
        if len == 0 {
            continue;
        }
        let r = if is_write {
            write(fd, base, len)
        } else {
            read(fd, base, len)
        };
        match r {
            Ok(done) => {
                total += done;
                if done < len {
                    break;
                }
            }
            Err(e) if total == 0 => return Err(e),
            Err(_) => break,
        }
    }
    Ok(total)
}

fn pread(fd: u64, ptr: u64, n: u64, off: u64) -> R {
    let d = desc(fd)?;
    if d.flags & o::ACCMODE == o::WRONLY {
        return Err(EBADF);
    }
    let KernelObject::File { node, .. } = d.object else {
        return Err(if matches!(d.object, KernelObject::Dir(_)) {
            EISDIR
        } else {
            ESPIPE
        });
    };
    let mut buf = vec![0u8; (n as usize).min(MAX_IO)];
    let got = vfs::read(node, off, &mut buf).map_err(je)?;
    copy_out(ptr, buf.get(..got).unwrap_or(&[]))?;
    Ok(got as u64)
}

fn pwrite(fd: u64, ptr: u64, n: u64, off: u64) -> R {
    let d = desc(fd)?;
    if d.flags & o::ACCMODE == o::RDONLY {
        return Err(EBADF);
    }
    let KernelObject::File { node, .. } = d.object else {
        return Err(ESPIPE);
    };
    let data = copy_in(ptr, (n as usize).min(MAX_IO))?;
    vfs::write(node, off, &data).map(|n| n as u64).map_err(je)
}

fn sendfile(out_fd: u64, in_fd: u64, off_ptr: u64, count: u64) -> R {
    let mut buf = vec![0u8; (count as usize).min(MAX_IO)];
    let got = if off_ptr == 0 {
        read_fd(in_fd, &mut buf)?
    } else {
        let d = desc(in_fd)?;
        let KernelObject::File { node, .. } = d.object else {
            return Err(EINVAL);
        };
        let off = read_u64(off_ptr)?;
        let got = vfs::read(node, off, &mut buf).map_err(je)?;
        copy_out(off_ptr, &(off + got as u64).to_le_bytes())?;
        got as u64
    };
    write_fd(out_fd, buf.get(..got as usize).unwrap_or(&[]))
}

fn lseek(fd: u64, off: u64, whence: u64) -> R {
    let d = desc(fd)?;
    match d.object {
        KernelObject::File { node, offset } => {
            let size = vfs::stat(node, &mut ()).map_err(je)?.size;
            let base = match whence {
                0 => 0i128,
                1 => i128::from(offset),
                2 => i128::from(size),
                _ => return Err(EINVAL),
            };
            let new = u64::try_from(base + i128::from(off as i64)).map_err(|_| EINVAL)?;
            set_offset(fd, new)?;
            Ok(new)
        }
        KernelObject::Dir(_) if whence == 0 => {
            with_linux(|l| {
                if let Ok(d) = l.fds.get_mut(fd as i32) {
                    d.pos = off;
                }
            })?;
            Ok(off)
        }
        KernelObject::Dir(_) => Err(EINVAL),
        _ => Err(ESPIPE),
    }
}

fn ftruncate(fd: u64, len: u64) -> R {
    let d = desc(fd)?;
    if d.flags & o::ACCMODE == o::RDONLY {
        return Err(EINVAL);
    }
    match d.object {
        KernelObject::File {
            node: Node::Tmp(ino),
            ..
        } => vfs::with_tmp(|t| t.truncate(ino, len))
            .map(|()| 0)
            .map_err(je),
        KernelObject::File { .. } => Err(EROFS),
        _ => Err(EINVAL),
    }
}

/// The Linux `stat` of a Jako one.
fn linux_stat(st: &Stat) -> abi::Stat {
    let (dev, ino) = if st.ino & vfs::SYNTH_INO_BIT == vfs::SYNTH_INO_BIT {
        (DEV_SYNTH, st.ino & !vfs::SYNTH_INO_BIT)
    } else if st.ino & vfs::TMP_INO_BIT != 0 {
        (DEV_TMPFS, st.ino & !vfs::TMP_INO_BIT)
    } else if st.ino & vfs::DOCS_INO_BIT != 0 {
        (DEV_DOCS, st.ino & !vfs::DOCS_INO_BIT)
    } else {
        (DEV_INITRAMFS, st.ino)
    };
    // Inode 0 is reserved on Linux (and `ls` skips it): shift by one.
    let ino = ino + 1;
    let (mode, nlink, rdev) = match st.kind {
        FileKind::Directory => (abi::mode::DIR | 0o755, 2, 0),
        FileKind::Regular if dev == DEV_TMPFS => (abi::mode::REG | 0o644, 1, 0),
        FileKind::Regular => (abi::mode::REG | 0o755, 1, 0),
        FileKind::CharDevice if dev == DEV_SYNTH => {
            // `/dev/null` and friends: Linux's major 1 numbers.
            let minor = match ino.wrapping_sub(1) & 0xFF {
                d if d == vfs::Dev::Null as u64 => 3,
                d if d == vfs::Dev::Zero as u64 => 5,
                d if d == vfs::Dev::Random as u64 => 8,
                _ => 9,
            };
            (abi::mode::CHR | 0o666, 1, (1 << 8) | minor)
        }
        FileKind::CharDevice => (abi::mode::CHR | 0o620, 1, RDEV_CONSOLE),
        FileKind::Symlink => (abi::mode::LNK | 0o777, 1, 0),
    };
    abi::Stat {
        dev,
        ino,
        nlink,
        mode,
        uid: 0,
        gid: 0,
        rdev,
        size: st.size,
        blksize: 4096,
        blocks: st.size.div_ceil(4096) * 8,
        mtime_ns: 0,
    }
}

fn object_stat(object: &KernelObject) -> Result<abi::Stat, i32> {
    match object {
        KernelObject::Console | KernelObject::Display => Ok(abi::Stat {
            dev: 4,
            ino: 1,
            nlink: 1,
            mode: abi::mode::CHR | 0o620,
            rdev: RDEV_CONSOLE,
            blksize: 4096,
            ..abi::Stat::default()
        }),
        KernelObject::Pipe(id) => Ok(abi::Stat {
            dev: 5,
            ino: u64::from(id.0) + 1,
            nlink: 1,
            mode: abi::mode::FIFO | 0o600,
            blksize: 4096,
            ..abi::Stat::default()
        }),
        KernelObject::Dir(node) | KernelObject::File { node, .. } => vfs::stat(*node, &mut ())
            .map(|s| linux_stat(&s))
            .map_err(je),
        KernelObject::Pty { id, master } => Ok(term::stat(*id, *master)),
        KernelObject::EventFd(_) | KernelObject::Epoll(_) => Ok(abi::Stat {
            dev: DEV_SYNTH,
            ino: 0x2000,
            nlink: 1,
            mode: 0o600,
            blksize: 4096,
            ..abi::Stat::default()
        }),
    }
}

fn fstat(fd: u64, out: u64) -> R {
    let st = object_stat(&desc(fd)?.object)?;
    copy_out(out, &st.encode())?;
    Ok(0)
}

/// Stat a normalized path through its capability; a path `stat` may be
/// served by a committed speculative branch.
fn stat_norm(norm: &Normal) -> Result<Stat, i32> {
    let (h, start, _, rel) = capability(norm)?;
    let result = match spec::serve_stat(h.0, start, rel) {
        Some(r) => r,
        None => vfs::stat_path(start, rel, &mut ()),
    };
    spec::observe(OpKind::Stat, h.0, start, rel);
    let st = result.map_err(je)?;
    if norm.must_dir && st.kind != FileKind::Directory {
        return Err(ENOTDIR);
    }
    Ok(st)
}

fn fstatat(dirfd: u64, path_ptr: u64, out: u64, flags: u64) -> R {
    let path = cstr(path_ptr)?;
    if path.is_empty() && flags & at::EMPTY_PATH != 0 {
        if dirfd as i32 == at::FDCWD {
            let cwd = with_linux(|l| l.cwd.clone())?;
            let norm = path::normalize("/", &cwd).map_err(path_err)?;
            copy_out(out, &linux_stat(&stat_norm(&norm)?).encode())?;
            return Ok(0);
        }
        return fstat(dirfd, out);
    }
    let norm = at_path(dirfd, &path)?;
    if let Some(dev) = term::special(&norm.path) {
        let st = match dev {
            term::Special::Ptmx => term::stat(0, true),
            term::Special::Pts(n) => term::stat(n, false),
            term::Special::Tty => term::stat(with_linux(|l| l.ctty)?.ok_or(ENXIO)?, false),
        };
        copy_out(out, &st.encode())?;
        return Ok(0);
    }
    let st = if flags & at::SYMLINK_NOFOLLOW != 0 {
        let (_, start, _, rel) = capability(&norm)?;
        vfs::lstat_path(start, rel).map_err(je)?
    } else {
        stat_norm(&norm)?
    };
    copy_out(out, &linux_stat(&st).encode())?;
    Ok(0)
}

/// Whether a write to the existing name `rel` can succeed: it is in the
/// tmpfs or a device, or an image file in an overlay directory (`/etc`),
/// which a write copies up.
fn writable(start: Node, rel: &str) -> bool {
    match vfs::resolve(start, rel, &mut ()) {
        Ok(Node::Tmp(_) | Node::Dev(_) | Node::Union { .. }) => true,
        Ok(Node::Init(_)) => {
            let parent = jako_fs::ns::split_last(rel).map(|(d, _)| d).unwrap_or("");
            matches!(vfs::resolve(start, parent, &mut ()), Ok(Node::Union { .. }))
        }
        _ => false,
    }
}

fn faccessat(dirfd: u64, path_ptr: u64, mode: u64) -> R {
    let path = cstr(path_ptr)?;
    let norm = at_path(dirfd, &path)?;
    let st = stat_norm(&norm)?;
    let (h, start, rights, rel) = capability(&norm)?;
    if mode & 2 != 0 && !(rights.contains(Rights::WRITE) && writable(start, rel)) {
        return Err(no_write(h));
    }
    if mode & 1 != 0 && linux_stat(&st).mode & 0o111 == 0 {
        return Err(EACCES);
    }
    Ok(0)
}

fn readlinkat(dirfd: u64, path_ptr: u64, buf: u64, size: u64) -> R {
    let path = cstr(path_ptr)?;
    let norm = at_path(dirfd, &path)?;
    let (_, start, _, rel) = capability(&norm)?;
    if size as i64 <= 0 {
        return Err(EINVAL);
    }
    let target = vfs::readlink(start, rel).map_err(je)?;
    let n = target.len().min(size as usize);
    copy_out(buf, target.as_bytes().get(..n).unwrap_or(&[]))?;
    Ok(n as u64)
}

fn symlinkat(target_ptr: u64, dirfd: u64, path_ptr: u64) -> R {
    let target = cstr(target_ptr)?;
    if target.is_empty() {
        return Err(ENOENT);
    }
    let path = cstr(path_ptr)?;
    let norm = at_path(dirfd, &path)?;
    let (h, start, rights, rel) = capability(&norm)?;
    if vfs::lstat_path(start, rel).is_ok() {
        return Err(EEXIST);
    }
    if !rights.contains(Rights::WRITE) {
        return Err(no_write(h));
    }
    vfs::symlink(start, rel, &target).map(|_| 0).map_err(je)
}

fn getdents64(fd: u64, out: u64, len: u64) -> R {
    let d = desc(fd)?;
    let KernelObject::Dir(node) = d.object else {
        return Err(ENOTDIR);
    };
    let limit = (len as usize).min(MAX_IO);
    let ino_of = |n: Node| -> Result<u64, i32> {
        vfs::stat(n, &mut ())
            .map(|s| linux_stat(&s).ino)
            .map_err(je)
    };
    let mut buf = Vec::new();
    let mut pos = d.pos;
    loop {
        let (ino, kind, name): (u64, u8, String) = match pos {
            0 => (ino_of(node)?, abi::dt::DIR, String::from(".")),
            1 => {
                let up = path::normalize(&d.path, "..").map_err(path_err)?;
                let ino = stat_norm(&up).map(|s| linux_stat(&s).ino)?;
                (ino, abi::dt::DIR, String::from(".."))
            }
            i => match vfs::readdir(node, i - 2).map_err(je)? {
                None => break,
                Some((ino, name, kind)) => {
                    let dt = match kind {
                        FileKind::Directory => abi::dt::DIR,
                        FileKind::Regular => abi::dt::REG,
                        FileKind::CharDevice => abi::dt::CHR,
                        FileKind::Symlink => abi::dt::LNK,
                    };
                    let st = Stat {
                        kind,
                        ino,
                        size: 0,
                        version: 0,
                    };
                    (linux_stat(&st).ino, dt, name)
                }
            },
        };
        if !abi::push_dirent64(&mut buf, limit, ino, pos + 1, kind, name.as_bytes()) {
            if buf.is_empty() {
                return Err(EINVAL);
            }
            break;
        }
        pos += 1;
    }
    copy_out(out, &buf)?;
    with_linux(|l| {
        if let Ok(d) = l.fds.get_mut(fd as i32) {
            d.pos = pos;
        }
    })?;
    Ok(buf.len() as u64)
}

fn getcwd(out: u64, size: u64) -> R {
    let mut cwd = with_linux(|l| l.cwd.clone())?.into_bytes();
    cwd.push(0);
    if (size as usize) < cwd.len() {
        return Err(ERANGE);
    }
    copy_out(out, &cwd)?;
    Ok(cwd.len() as u64)
}

fn chdir(path_ptr: u64) -> R {
    let path = cstr(path_ptr)?;
    let norm = at_path(at::FDCWD as u64, &path)?;
    if stat_norm(&norm)?.kind != FileKind::Directory {
        return Err(ENOTDIR);
    }
    with_linux(|l| l.cwd = norm.path)?;
    Ok(0)
}

fn fchdir(fd: u64) -> R {
    let d = desc(fd)?;
    if !matches!(d.object, KernelObject::Dir(_)) {
        return Err(ENOTDIR);
    }
    with_linux(|l| l.cwd = d.path)?;
    Ok(0)
}

fn mkdirat(dirfd: u64, path_ptr: u64) -> R {
    let path = cstr(path_ptr)?;
    let norm = at_path(dirfd, &path)?;
    let (h, start, rights, rel) = capability(&norm)?;
    if vfs::stat_path(start, rel, &mut ()).is_ok() {
        return Err(EEXIST);
    }
    if !rights.contains(Rights::WRITE) {
        return Err(no_write(h));
    }
    let flags = open_flags::CREATE | open_flags::DIRECTORY | open_flags::EXCLUSIVE;
    vfs::open(start, rel, flags).map(|_| 0).map_err(je)
}

fn unlinkat(dirfd: u64, path_ptr: u64, flags: u64) -> R {
    let path = cstr(path_ptr)?;
    let norm = at_path(dirfd, &path)?;
    let (h, start, rights, rel) = capability(&norm)?;
    // A link is removed, not what it names.
    let st = vfs::lstat_path(start, rel).map_err(je)?;
    let want_dir = flags & at::REMOVEDIR != 0;
    match (st.kind == FileKind::Directory, want_dir) {
        (true, false) => return Err(EISDIR),
        (false, true) => return Err(ENOTDIR),
        _ => {}
    }
    if rel.is_empty() {
        // `/` itself.
        return Err(EBUSY);
    }
    // An entry of a namespace directory is a mount point (`/tmp`, `/etc`).
    let parent = jako_fs::ns::split_last(rel).map(|(d, _)| d).unwrap_or("");
    if matches!(vfs::resolve(start, parent, &mut ()), Ok(Node::Ns(..))) {
        return Err(EBUSY);
    }
    if !rights.contains(Rights::WRITE) {
        return Err(no_write(h));
    }
    vfs::unlink(start, rel).map(|()| 0).map_err(je)
}

fn fcntl(fd: u64, cmd: u64, arg: u64) -> R {
    let fd = fd as i32;
    with_linux(|l| match cmd {
        f::DUPFD | f::DUPFD_CLOEXEC => {
            let min = usize::try_from(arg).map_err(|_| EINVAL)?;
            if min >= l.fds.limit() {
                return Err(EINVAL);
            }
            l.fds
                .dup(fd, min, cmd == f::DUPFD_CLOEXEC)
                .map(|n| n as u64)
                .map_err(fd_err)
        }
        f::GETFD => l
            .fds
            .cloexec(fd)
            .map(|c| if c { f::FD_CLOEXEC } else { 0 })
            .map_err(fd_err),
        f::SETFD => l
            .fds
            .set_cloexec(fd, arg & f::FD_CLOEXEC != 0)
            .map(|()| 0)
            .map_err(fd_err),
        f::GETFL => l.fds.get(fd).map(|d| d.flags).map_err(fd_err),
        f::SETFL => {
            let d = l.fds.get_mut(fd).map_err(fd_err)?;
            let settable = o::APPEND | o::NONBLOCK;
            d.flags = (d.flags & !settable) | (arg & settable);
            Ok(0)
        }
        _ => Err(EINVAL),
    })?
}

fn dup3(old: u64, new: u64, flags: u64, dup2: bool) -> R {
    if !dup2 && (old == new || flags & !o::CLOEXEC != 0) {
        return Err(EINVAL);
    }
    let replaced = with_linux(|l| {
        l.fds
            .dup_to(old as i32, new as i32, flags & o::CLOEXEC != 0)
            .map_err(fd_err)
    })??;
    if let Some(d) = replaced {
        exec::closed(&d);
    }
    Ok(new)
}

fn rename_at(olddir: u64, old_ptr: u64, newdir: u64, new_ptr: u64, flags: u64) -> R {
    const NOREPLACE: u64 = 1;
    if flags & !NOREPLACE != 0 {
        return Err(EINVAL);
    }
    let old = at_path(olddir, &cstr(old_ptr)?)?;
    let new = at_path(newdir, &cstr(new_ptr)?)?;
    let (_, start, rights, from) = capability(&old)?;
    let (_, _, _, to) = capability(&new)?;
    if !rights.contains(Rights::WRITE) {
        return Err(EROFS);
    }
    vfs::lstat_path(start, from).map_err(je)?;
    if flags & NOREPLACE != 0 && vfs::lstat_path(start, to).is_ok() {
        return Err(EEXIST);
    }
    if from.is_empty() || to.is_empty() {
        return Err(EBUSY);
    }
    vfs::rename(start, from, start, to).map(|()| 0).map_err(je)
}

/// Commit the persisted domains; an I/O failure is `EIO`.
fn sync_data() -> R {
    crate::data::commit().map(|_| 0).map_err(|_| 5)
}

/// `statfs`: one figure for everything (a RAM filesystem today).
fn statfs(out: u64) -> R {
    let mut b = [0u8; 120];
    let words: [(usize, u64); 7] = [
        (0, 0x0102_1994), // f_type: TMPFS_MAGIC
        (8, PAGE),        // f_bsize
        (16, 8192),       // f_blocks
        (24, 4096),       // f_bfree
        (32, 4096),       // f_bavail
        (40, 8192),       // f_files
        (48, 4096),       // f_ffree
    ];
    for (at, v) in words {
        b[at..at + 8].copy_from_slice(&v.to_le_bytes());
    }
    b[64..72].copy_from_slice(&255u64.to_le_bytes()); // f_namelen
    b[72..80].copy_from_slice(&PAGE.to_le_bytes()); // f_frsize
    copy_out(out, &b).map(|()| 0)
}

/// `times`: process times are not accounted yet; the return value is the
/// clock in ticks of 1/100 s.
fn times(out: u64) -> R {
    if out != 0 {
        copy_out(out, &[0u8; 32])?;
    }
    Ok(arch::timer::now_ns() / 10_000_000)
}

/// `sysinfo`: uptime, memory and the process count.
fn sysinfo(out: u64) -> R {
    let mut b = [0u8; 112];
    let up = arch::timer::now_ns() / 1_000_000_000;
    let free = arch::mm::free_frame_count() * PAGE;
    b[0..8].copy_from_slice(&up.to_le_bytes());
    b[32..40].copy_from_slice(&(free * 2).to_le_bytes()); // totalram (an estimate)
    b[40..48].copy_from_slice(&free.to_le_bytes()); // freeram
    b[104..108].copy_from_slice(&1u32.to_le_bytes()); // mem_unit
    copy_out(out, &b).map(|()| 0)
}

// ---- Memory -------------------------------------------------------------------

fn apply(changes: &[Change]) -> Result<(), i32> {
    let space = space()?;
    for c in changes {
        match *c {
            Change::Unmap { start, end } => {
                space.unmap_range(start, end).map_err(|_| EINVAL)?;
            }
            Change::Protect { start, end, prot } => {
                space
                    .protect_range(start, end, perms(prot))
                    .map_err(|_| EINVAL)?;
            }
        }
    }
    Ok(())
}

fn mmap(addr: u64, len: u64, prot: u64, flags: u64, fd: u64, off: u64) -> R {
    if flags & (mm::MAP_SHARED | mm::MAP_PRIVATE) == 0 || !off.is_multiple_of(PAGE) {
        return Err(EINVAL);
    }
    // A file mapping (M9b) is a private copy of the file's bytes, made at
    // once. A shared mapping is the same while nobody can write it; a
    // shared writable mapping would need write-back (M11).
    let file = if flags & mm::MAP_ANONYMOUS == 0 {
        let d = desc(fd)?;
        let KernelObject::File { node, .. } = d.object else {
            return Err(ENODEV);
        };
        if flags & mm::MAP_SHARED != 0 && prot & mm::PROT_WRITE != 0 {
            return Err(unsupported(nr::mmap, "shared writable file mappings (M11)"));
        }
        if d.flags & o::ACCMODE == o::WRONLY {
            return Err(EACCES);
        }
        Some(node)
    } else {
        // Shared anonymous memory is copied by `fork` like private memory
        // (no process shares memory with another until M9c).
        None
    };
    let placement = if flags & mm::MAP_FIXED_NOREPLACE != 0 {
        Placement::FixedNoReplace
    } else if flags & mm::MAP_FIXED != 0 {
        Placement::Fixed
    } else {
        Placement::Hint
    };
    let (at, changes) =
        with_linux(|l| l.vm.map(addr, len, Prot::from_bits(prot), placement))?.map_err(vm_err)?;
    apply(&changes)?;
    if let Some(node) = file {
        map_file(at, len, Prot::from_bits(prot), node, off)?;
    }
    Ok(at)
}

/// Fill a new mapping at `at` with the file's bytes from `off`; the rest
/// of the last page, and any page past the end of the file, is zero.
fn map_file(at: u64, len: u64, prot: Prot, node: Node, off: u64) -> Result<(), i32> {
    let len = len.next_multiple_of(PAGE);
    let size = vfs::stat(node, &mut ()).map_err(je)?.size;
    let want = size.saturating_sub(off).min(len) as usize;
    let space = space()?;
    // The pages exist at once (not on first touch), with the mapping's
    // own protection; the kernel's write below ignores it.
    space
        .map_zeroed_range(
            at,
            len / PAGE,
            UserPerms {
                write: prot.write,
                exec: prot.exec,
            },
        )
        .map_err(|_| ENOMEM)?;
    let mut buf = vec![0u8; want.min(1 << 20)];
    let mut done = 0usize;
    while done < want {
        let n = (want - done).min(buf.len());
        let got = vfs::read(node, off + done as u64, &mut buf[..n]).map_err(je)?;
        if got == 0 {
            break;
        }
        space
            .write_bytes(at + done as u64, &buf[..got])
            .map_err(|_| ENOMEM)?;
        done += got;
    }
    if !(prot.read || prot.write || prot.exec) {
        // PROT_NONE: keep the bytes, but no user access (as `mprotect`).
        space
            .protect_range(at, at + len, None)
            .map_err(|_| EINVAL)?;
    }
    Ok(())
}

fn munmap(addr: u64, len: u64) -> R {
    let changes = with_linux(|l| l.vm.unmap(addr, len))?.map_err(vm_err)?;
    apply(&changes)?;
    Ok(0)
}

fn mprotect(addr: u64, len: u64, prot: u64) -> R {
    let changes =
        with_linux(|l| l.vm.protect(addr, len, Prot::from_bits(prot)))?.map_err(vm_err)?;
    apply(&changes)?;
    Ok(0)
}

fn brk(req: u64) -> R {
    let (b, changes) = with_linux(|l| l.vm.set_brk(req))?;
    apply(&changes)?;
    Ok(b)
}

fn madvise(addr: u64, len: u64, advice: u64) -> R {
    const DONTNEED: u64 = 4;
    const FREE: u64 = 8;
    if !addr.is_multiple_of(PAGE) {
        return Err(EINVAL);
    }
    if advice != DONTNEED && advice != FREE {
        return Ok(0); // the other advice only tunes paging
    }
    // Drop the pages: the next touch maps fresh zeros, as Linux does for
    // private anonymous memory. ELF segments are left alone (Linux would
    // re-read them from the file; we can't).
    let end = addr.checked_add(len.next_multiple_of(PAGE)).ok_or(EINVAL)?;
    let ranges: Vec<(u64, u64)> = with_linux(|l| {
        l.vm.regions()
            .filter(|r| r.kind != Kind::Image && r.start < end && r.end > addr)
            .map(|r| (r.start.max(addr), r.end.min(end)))
            .collect()
    })?;
    let space = space()?;
    for (s, e) in ranges {
        space.unmap_range(s, e).map_err(|_| EINVAL)?;
    }
    Ok(0)
}

// ---- Signals (recorded, not delivered: M9c) -----------------------------------

const SIGKILL: u64 = 9;
const SIGSTOP: u64 = 19;

fn sigaction(sig: u64, act: u64, old: u64, size: u64) -> R {
    if size != 8 || !(1..=64).contains(&sig) {
        return Err(EINVAL);
    }
    if act != 0 && (sig == SIGKILL || sig == SIGSTOP) {
        return Err(EINVAL);
    }
    let new = if act != 0 {
        let b = copy_in(act, 32)?;
        let mut a = [0u8; 32];
        a.copy_from_slice(b.get(..32).ok_or(EFAULT)?);
        Some(a)
    } else {
        None
    };
    let prev = with_linux(|l| {
        let prev = l.sigactions.get(&(sig as u32)).copied().unwrap_or([0; 32]);
        if let Some(a) = new {
            l.sigactions.insert(sig as u32, a);
        }
        prev
    })?;
    if old != 0 {
        copy_out(old, &prev)?;
    }
    Ok(0)
}

fn sigprocmask(how: u64, set: u64, old: u64, size: u64) -> R {
    if size != 8 {
        return Err(EINVAL);
    }
    let new = if set != 0 { Some(read_u64(set)?) } else { None };
    let unblockable = (1 << (SIGKILL - 1)) | (1 << (SIGSTOP - 1));
    let prev = with_sig(|l| {
        let prev = l.sigmask;
        if let Some(s) = new {
            l.sigmask = match how {
                0 => prev | s,
                1 => prev & !s,
                2 => s,
                _ => return Err(EINVAL),
            } & !unblockable;
        }
        Ok(prev)
    })??;
    if old != 0 {
        copy_out(old, &prev.to_le_bytes())?;
    }
    Ok(0)
}

fn sigaltstack(ss: u64, old: u64) -> R {
    let new = if ss != 0 {
        let b = copy_in(ss, 24)?;
        let mut a = [0u8; 24];
        a.copy_from_slice(b.get(..24).ok_or(EFAULT)?);
        Some(a)
    } else {
        None
    };
    let prev = with_sig(|l| {
        let prev = l.altstack;
        if let Some(a) = new {
            l.altstack = a;
        }
        prev
    })?;
    if old != 0 {
        copy_out(old, &prev)?;
    }
    Ok(0)
}

// ---- Time, randomness, identity -------------------------------------------------

fn clock_ns(clock: u64) -> Result<u64, i32> {
    use abi::clock::*;
    match clock {
        REALTIME | REALTIME_COARSE => Ok(crate::clock::realtime_ns()),
        MONOTONIC | MONOTONIC_RAW | MONOTONIC_COARSE | BOOTTIME => Ok(arch::timer::now_ns()),
        _ => Err(EINVAL),
    }
}

fn clock_gettime(clock: u64, out: u64) -> R {
    let ns = clock_ns(clock)?;
    copy_out(out, &abi::timespec(ns, 1))?;
    Ok(0)
}

fn clock_getres(clock: u64, out: u64) -> R {
    clock_ns(clock)?;
    if out != 0 {
        copy_out(out, &abi::timespec(1, 1))?;
    }
    Ok(0)
}

fn gettimeofday(tv: u64, tz: u64) -> R {
    if tv != 0 {
        copy_out(tv, &abi::timespec(crate::clock::realtime_ns(), 1000))?;
    }
    if tz != 0 {
        copy_out(tz, &[0; 8])?;
    }
    Ok(0)
}

fn time(out: u64) -> R {
    let s = crate::clock::realtime_ns() / 1_000_000_000;
    if out != 0 {
        copy_out(out, &s.to_le_bytes())?;
    }
    Ok(s)
}

fn read_timespec(ptr: u64) -> Result<u64, i32> {
    let b = copy_in(ptr, 16)?;
    let mut a = [0u8; 16];
    a.copy_from_slice(b.get(..16).ok_or(EFAULT)?);
    abi::timespec_ns(&a).ok_or(EINVAL)
}

fn nanosleep(req: u64, rem: u64) -> R {
    let ns = read_timespec(req)?;
    let left = match sig::sleep_interruptible(ns) {
        Ok(()) => 0,
        Err(left) => left,
    };
    if rem != 0 {
        let mut b = [0u8; 16];
        b[..8].copy_from_slice(&(left / 1_000_000_000).to_le_bytes());
        b[8..].copy_from_slice(&(left % 1_000_000_000).to_le_bytes());
        copy_out(rem, &b)?;
    }
    if left != 0 { Err(EINTR) } else { Ok(0) }
}

fn clock_nanosleep(clock: u64, flags: u64, req: u64, rem: u64) -> R {
    const TIMER_ABSTIME: u64 = 1;
    let now = clock_ns(clock)?;
    let ns = read_timespec(req)?;
    if flags & TIMER_ABSTIME != 0 {
        if sig::sleep_interruptible(ns.saturating_sub(now)).is_err() {
            return Err(EINTR);
        }
        Ok(0)
    } else {
        nanosleep(req, rem)
    }
}

fn getrandom(out: u64, len: u64, flags: u64) -> R {
    if flags & !0b111 != 0 {
        return Err(EINVAL);
    }
    let n = (len as usize).min(4096);
    let mut buf = vec![0u8; n];
    for chunk in buf.chunks_mut(8) {
        let r = crate::rng::next().to_le_bytes();
        chunk.copy_from_slice(r.get(..chunk.len()).unwrap_or(&[]));
    }
    copy_out(out, &buf)?;
    Ok(n as u64)
}

fn prlimit(who: u64, resource: u64, new: u64, old: u64) -> R {
    if who != 0 && who != pid() {
        return Err(ESRCH);
    }
    if resource >= 16 {
        return Err(EINVAL);
    }
    if new != 0 {
        return Err(EPERM);
    }
    let (cur, max) = match resource {
        abi::rlimit::STACK => (STACK_SIZE, abi::rlimit::INFINITY),
        abi::rlimit::NOFILE => (MAX_FDS as u64, MAX_FDS as u64),
        _ => (abi::rlimit::INFINITY, abi::rlimit::INFINITY),
    };
    if old != 0 {
        let mut b = [0u8; 16];
        b[..8].copy_from_slice(&cur.to_le_bytes());
        b[8..].copy_from_slice(&max.to_le_bytes());
        copy_out(old, &b)?;
    }
    Ok(0)
}

fn sched_getaffinity(who: u64, len: u64, out: u64) -> R {
    if who != 0 && who != pid() {
        return Err(ESRCH);
    }
    if len < 8 || !len.is_multiple_of(8) {
        return Err(EINVAL);
    }
    let mut mask = 0u64;
    for cpu in 0..arch::MAX_CPUS.min(64) {
        if arch::smp::online(cpu) {
            mask |= 1 << cpu;
        }
    }
    copy_out(out, &mask.to_le_bytes())?;
    Ok(8)
}

fn arch_prctl(code: u64, addr: u64) -> R {
    use abi::arch_prctl::*;
    match code {
        SET_FS => arch::fpu::set_fs_base(addr).map(|()| 0).map_err(|_| EPERM),
        GET_FS => copy_out(addr, &arch::fpu::fs_base().to_le_bytes()).map(|()| 0),
        SET_GS | GET_GS => Err(unsupported(nr::arch_prctl, "the GS base")),
        _ => Err(EINVAL),
    }
}
