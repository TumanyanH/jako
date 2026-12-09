// SPDX-License-Identifier: GPL-2.0-only
//! The Linux process model (M9b): loading programs, `execve`, `fork`,
//! `wait4` and pipes.
//!
//! # Loading
//! A program is an ELF executable, static or dynamic, fixed-address or
//! position-independent ([`jako_linux::elf`]). A PIE loads at
//! [`PIE_BASE`]. A dynamic program's interpreter (`PT_INTERP`, glibc's
//! `ld.so`) is read through the process's own namespace and loaded at
//! [`INTERP_BASE`]; the thread starts in the interpreter, which finds the
//! program through `AT_PHDR`, `AT_ENTRY` and `AT_BASE`. Every segment is
//! mapped eagerly and its bytes copied (private mappings). A file starting
//! with `#!` runs its interpreter, as Linux does, up to four levels deep.
//!
//! # Processes
//! - `fork`, `vfork` and `clone` without `CLONE_VM` or `CLONE_THREAD` give a
//!   child with a copy-on-write snapshot of the address space (M2), a copy
//!   of the descriptor table, and the same session. `vfork` (and
//!   `clone(CLONE_VM | CLONE_VFORK)`, which glibc's `posix_spawn` uses) is a
//!   plain copy too: the child's writes don't reach the parent, which is
//!   harmless for a child that only calls `execve` or `_exit`. Threads are
//!   M9c.
//! - `execve` builds the new image, then [`proc::exec_current`] starts it
//!   in a new thread with the same pid and ends the old one.
//! - `wait4` reaps ended children; orphans are reaped by the kernel.
//!
//! # Honest gaps
//! - Descriptors copied by `fork` don't share their file offset with the
//!   parent's (Linux shares the open file description).
//! - Signals are still not delivered (M9c): `SIGCHLD` is never sent, and a
//!   broken pipe ends the writer unless it ignores `SIGPIPE`.

use super::*;
use crate::vfs::Bytes;
use alloc::collections::BTreeMap;
use jako_linux::elf as lelf;

/// Where a position-independent executable is loaded.
pub const PIE_BASE: u64 = 0x5555_5555_4000;
/// Where the program interpreter is loaded (above the `mmap` area, below
/// the stack).
pub const INTERP_BASE: u64 = 0x7f00_0000_0000;
/// Longest `#!` chain.
const MAX_SHEBANG: usize = 4;
/// Most `argv` plus `envp` strings, and their total size.
const MAX_ARGS: usize = 4096;
const MAX_ARG_BYTES: usize = 256 * 1024;

const CLONE_VM: u64 = 0x100;
const CLONE_VFORK: u64 = 0x4000;
const CLONE_THREAD: u64 = 0x10000;
const CLONE_SETTLS: u64 = 0x80000;
const CLONE_PARENT_SETTID: u64 = 0x100000;
const CLONE_CHILD_CLEARTID: u64 = 0x200000;
const CLONE_CHILD_SETTID: u64 = 0x1000000;
const WNOHANG: u64 = 1;
const SIGPIPE: u64 = 13;

fn elf_err(e: lelf::ElfError) -> i32 {
    match e {
        lelf::ElfError::NotElf => ENOEXEC,
        _ => ENOEXEC,
    }
}

/// Map `img`'s segments at `bias` into `space` and record them in `vm`.
/// Pages two segments share get the union of their permissions. Returns
/// the end of the highest segment.
fn map_image(
    space: &AddressSpace,
    vm: &mut Vm,
    img: &lelf::Image<'_>,
    bias: u64,
) -> Result<u64, i32> {
    let mut pages: BTreeMap<u64, Prot> = BTreeMap::new();
    for l in &img.loads {
        let start = (l.vaddr + bias) & !(PAGE - 1);
        let end = (l.vaddr + bias + l.memsz).next_multiple_of(PAGE);
        let mut a = start;
        while a < end {
            let p = pages.entry(a).or_insert(Prot::NONE);
            p.read |= l.read || l.exec;
            p.write |= l.write;
            p.exec |= l.exec;
            a += PAGE;
        }
    }
    // Runs of consecutive pages with the same protection.
    let mut runs: Vec<(u64, u64, Prot)> = Vec::new();
    for (&a, &p) in &pages {
        match runs.last_mut() {
            Some((_, end, q)) if *end == a && *q == p => *end = a + PAGE,
            _ => runs.push((a, a + PAGE, p)),
        }
    }
    for &(start, end, prot) in &runs {
        vm.add(start, end, prot, Kind::Image).map_err(|_| ENOMEM)?;
        space
            .map_zeroed_range(
                start,
                (end - start) / PAGE,
                UserPerms {
                    write: prot.write,
                    exec: prot.exec,
                },
            )
            .map_err(|_| ENOMEM)?;
    }
    for l in &img.loads {
        space
            .write_bytes(l.vaddr + bias, l.data)
            .map_err(|_| ENOMEM)?;
    }
    Ok(runs.last().map_or(0, |r| r.1))
}

/// What [`load`] built.
pub struct Loaded {
    /// The address space.
    pub space: AddressSpace,
    /// Its memory map.
    pub vm: Vm,
    /// Where the thread starts (the interpreter's entry, or the program's).
    pub start: u64,
    /// The auxiliary-vector facts.
    pub exec: ExecInfo,
}

/// Read the file at `path` through namespace root `root`, relative to
/// `cwd`. Directories and devices are `EACCES`, as for `execve`.
pub fn read_in(root: Node, cwd: &str, path: &str) -> Result<Bytes, i32> {
    let norm = jako_linux::path::normalize(cwd, path).map_err(path_err)?;
    let node = vfs::resolve(root, norm.relative(), &mut ()).map_err(je)?;
    match vfs::kind(node).map_err(je)? {
        FileKind::Regular => vfs::file_bytes(node).map_err(je),
        FileKind::Directory => Err(EACCES),
        _ => Err(EACCES),
    }
}

/// Build an address space for program `bytes`, with its interpreter read
/// through `root`.
pub fn load(bytes: &[u8], root: Node) -> Result<Loaded, i32> {
    let img = lelf::parse(bytes).map_err(elf_err)?;
    let space = AddressSpace::new().map_err(|_| ENOMEM)?;
    let mut vm = Vm::new(LAYOUT);
    let bias = img.bias(PIE_BASE, INTERP_BASE).ok_or(ENOEXEC)?;
    let end = map_image(&space, &mut vm, &img, bias)?;
    vm.set_brk_start(end).map_err(|_| ENOMEM)?;
    let mut exec = ExecInfo {
        phdr: img.phdr.map_or(0, |p| p + bias),
        phent: u64::from(img.phent),
        phnum: u64::from(img.phnum),
        entry: img.entry + bias,
        hwcap: arch::cpu::hwcap(),
        base: 0,
    };
    let mut start = exec.entry;
    if let Some(interp) = img.interp {
        let ibytes = read_in(root, "/", interp)?;
        let iimg = lelf::parse(&ibytes).map_err(elf_err)?;
        if iimg.interp.is_some() {
            return Err(ELIBBAD);
        }
        let ibias = iimg
            .bias(INTERP_BASE, STACK_TOP - STACK_SIZE)
            .ok_or(ENOEXEC)?;
        map_image(&space, &mut vm, &iimg, ibias)?;
        exec.base = ibias;
        start = iimg.entry + ibias;
    }
    Ok(Loaded {
        space,
        vm,
        start,
        exec,
    })
}

/// Put the initial stack in `l`: argv, envp and the auxiliary vector.
/// Returns the stack pointer.
pub fn push_stack(l: &mut Loaded, argv: &[&[u8]], envp: &[&[u8]]) -> Result<u64, i32> {
    l.vm.add(STACK_TOP - STACK_SIZE, STACK_TOP, Prot::RW, Kind::Stack)
        .map_err(|_| ENOMEM)?;
    let mut random = [0u8; 16];
    random[..8].copy_from_slice(&crate::rng::next().to_le_bytes());
    random[8..].copy_from_slice(&crate::rng::next().to_le_bytes());
    let stack = stack::build(STACK_TOP, argv, envp, &l.exec, random).map_err(|_| E2BIG)?;
    let low = stack.sp & !(PAGE - 1);
    l.space
        .map_zeroed_range(low, (STACK_TOP - low) / PAGE, UserPerms::READ_WRITE)
        .map_err(|_| ENOMEM)?;
    l.space
        .write_bytes(stack.sp, &stack.bytes)
        .map_err(|_| ENOMEM)?;
    Ok(stack.sp)
}

/// Registers to start a fresh program.
fn fresh_regs(rip: u64, rsp: u64) -> UserRegs {
    UserRegs {
        gprs: [0; 15],
        rip,
        rsp,
        rflags: 0x202,
        fs_base: 0,
        fx: Default::default(),
    }
}

/// The interpreter line of a `#!` script: `(interpreter, optional arg)`.
fn shebang(bytes: &[u8]) -> Option<(String, Option<String>)> {
    let rest = bytes.strip_prefix(b"#!")?;
    let line = rest.split(|&b| b == b'\n').next()?;
    let line = core::str::from_utf8(line.get(..line.len().min(255))?).ok()?;
    let line = line.trim();
    let (interp, arg) = match line.split_once([' ', '\t']) {
        Some((i, a)) => (i, Some(String::from(a.trim()))),
        None => (line, None),
    };
    (!interp.is_empty()).then(|| (String::from(interp), arg.filter(|a| !a.is_empty())))
}

/// Read a NULL-terminated array of string pointers.
fn read_strv(ptr: u64, total: &mut usize) -> Result<Vec<Vec<u8>>, i32> {
    let mut out = Vec::new();
    if ptr == 0 {
        return Ok(out);
    }
    for i in 0..MAX_ARGS as u64 {
        let p = read_u64(ptr + i * 8)?;
        if p == 0 {
            return Ok(out);
        }
        let s = cstr(p)?;
        *total += s.len() + 1;
        if *total > MAX_ARG_BYTES {
            return Err(E2BIG);
        }
        out.push(s.into_bytes());
    }
    Err(E2BIG)
}

/// `execve(path, argv, envp)`. Never returns on success.
pub fn execve(path_ptr: u64, argv_ptr: u64, envp_ptr: u64) -> R {
    let path = cstr(path_ptr)?;
    let mut total = 0;
    let argv = read_strv(argv_ptr, &mut total)?;
    let envp = read_strv(envp_ptr, &mut total)?;
    exec_program(path, argv, envp)
}

/// Replace the calling process with `path`.
pub fn exec_program(mut path: String, mut argv: Vec<Vec<u8>>, envp: Vec<Vec<u8>>) -> R {
    if path.is_empty() {
        return Err(ENOENT);
    }
    let root = root_node()?;
    let cwd = with_linux(|l| l.cwd.clone())?;
    let mut depth = 0;
    let bytes = loop {
        let bytes = read_in(root, &cwd, &path)?;
        let Some((interp, arg)) = shebang(&bytes) else {
            break bytes;
        };
        depth += 1;
        if depth > MAX_SHEBANG {
            return Err(ELOOP);
        }
        let mut new = vec![interp.clone().into_bytes()];
        if let Some(a) = arg {
            new.push(a.into_bytes());
        }
        new.push(path.clone().into_bytes());
        new.extend(argv.into_iter().skip(1));
        argv = new;
        path = interp;
    };
    let mut l = load(&bytes, root)?;
    drop(bytes);
    let argv_refs: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
    let envp_refs: Vec<&[u8]> = envp.iter().map(Vec::as_slice).collect();
    let sp = push_stack(&mut l, &argv_refs, &envp_refs)?;
    // The new personality state: descriptors without close-on-exec, the
    // same directory and mask; handlers reset (ignored signals stay
    // ignored).
    let old_sig = with_sig(|t| t.clone())?;
    let (linux, closed) = with_linux(|old| {
        let mut fds = old.fds.clone();
        let mut closed = Vec::new();
        let doomed: Vec<i32> = fds
            .fds()
            .filter(|&fd| fds.cloexec(fd) == Ok(true))
            .collect();
        for fd in doomed {
            if let Ok(Some(d)) = fds.close(fd) {
                closed.push(d.object);
            }
        }
        let sigactions = old
            .sigactions
            .iter()
            .filter(|(_, a)| handler_of(a) == SIG_IGN)
            .map(|(k, a)| (*k, *a))
            .collect();
        let linux = Linux {
            fds,
            cwd: old.cwd.clone(),
            vm: Vm::new(LAYOUT),
            umask: old.umask,
            sigactions,
            logged: [0; 8],
            // An alarm, the process group, the session and the
            // terminal survive exec.
            alarm_at: old.alarm_at,
            alarm_every: old.alarm_every,
            pgid: old.pgid,
            sid: old.sid,
            ctty: old.ctty,
            stopped: None,
            report: old.report,
        };
        (linux, closed)
    })?;
    let sig = ThreadSig {
        sigmask: old_sig.sigmask,
        pending: old_sig.pending,
        senders: old_sig.senders,
        ..ThreadSig::default()
    };
    let mut linux = linux;
    linux.vm = l.vm;
    let mut args = path.clone();
    for a in argv.iter().skip(1) {
        args.push(' ');
        args.push_str(&String::from_utf8_lossy(a));
    }
    let regs = fresh_regs(l.start, sp);
    let wake = || {
        for o in &closed {
            if let KernelObject::Pipe(id) = *o {
                crate::pipe::wake_all(id);
            }
        }
    };
    match proc::exec_current(l.space, &regs, args, Box::new(Task::new(linux, sig)), &wake) {
        Ok(never) => match never {},
        Err(_) => Err(ENOMEM),
    }
}

/// The handler word of a stored `kernel_sigaction`.
pub fn handler_of(a: &[u8; 32]) -> u64 {
    u64::from_le_bytes(a.get(..8).and_then(|b| b.try_into().ok()).unwrap_or([0; 8]))
}

/// `SIG_IGN` as a handler.
pub const SIG_IGN: u64 = 1;

/// The calling process's namespace root (its root handle).
pub fn root_node() -> Result<Node, i32> {
    proc::with_current(|p| match p.handles.get(handles::ROOT, Rights::READ) {
        Ok(KernelObject::Dir(n)) => Ok(*n),
        _ => Err(EACCES),
    })
    .ok_or(ESRCH)?
}

/// `fork`, `vfork` and `clone`; threads go to `sig::clone_thread`.
pub fn clone(
    flags: u64,
    newsp: u64,
    ptid: u64,
    ctid: u64,
    tls: u64,
    regs: &dyn Fn() -> UserRegs,
) -> R {
    if flags & CLONE_THREAD != 0 {
        return super::sig::clone_thread(flags, newsp, ptid, ctid, tls, regs);
    }
    if flags & CLONE_VM != 0 && flags & CLONE_VFORK == 0 {
        return Err(unsupported(
            nr::clone,
            "sharing memory without being a thread",
        ));
    }
    proc::reap_orphans();
    let mut child_regs = regs();
    child_regs.gprs[0] = 0;
    if newsp != 0 {
        child_regs.rsp = newsp;
    }
    if flags & CLONE_SETTLS != 0 {
        child_regs.fs_base = tls;
    }
    // The child is in the parent's process group and session (named
    // explicitly: 0 would mean the child's own id), with no alarm and
    // nothing to report.
    let me = proc::with_current(|p| p.tgid).unwrap_or(0);
    let linux = with_linux(|l| {
        let (pgid, sid) = super::term::ids(l, me);
        Linux {
            pgid,
            sid,
            alarm_at: 0,
            alarm_every: 0,
            stopped: None,
            report: None,
            ..l.clone()
        }
    })?;
    let mut sig = ThreadSig {
        sigmask: with_sig(|t| t.sigmask)?,
        altstack: with_sig(|t| t.altstack)?,
        ..ThreadSig::default()
    };
    if flags & CLONE_CHILD_CLEARTID != 0 {
        sig.tid_address = ctid;
    }
    let child_space = space()?.snapshot().map_err(|_| ENOMEM)?;
    let child = proc::fork_current(
        child_space.clone(),
        &child_regs,
        Box::new(Task::new(linux, sig)),
    )
    .map_err(|_| EAGAIN)?;
    let tid = (child as u32).to_le_bytes();
    if flags & CLONE_CHILD_SETTID != 0 && ctid != 0 {
        let _ = child_space.copy_to_user(ctid, &tid);
    }
    if flags & CLONE_PARENT_SETTID != 0 && ptid != 0 {
        copy_out(ptid, &tid)?;
    }
    Ok(child)
}

/// `wait4(pid, wstatus, options, rusage)`.
pub fn wait4(pid: u64, wstatus: u64, options: u64, rusage: u64) -> R {
    let pid = pid as i64;
    if pid < -1 {
        // No process groups yet: treat a group as "any child".
    }
    proc::reap_orphans();
    loop {
        match proc::reap_child(if pid < -1 { -1 } else { pid }) {
            proc::Waited::Reaped(child, reason) => {
                let status: u32 = match reason {
                    ExitReason::Exited(c) => ((c & 0xff) as u32) << 8,
                    ExitReason::Signaled(s) => (s & 0x7f) as u32,
                    ExitReason::Killed => 9,
                    ExitReason::Faulted(_) => 11,
                };
                if wstatus != 0 {
                    copy_out(wstatus, &status.to_le_bytes())?;
                }
                if rusage != 0 {
                    copy_out(rusage, &[0u8; 144])?;
                }
                return Ok(child);
            }
            proc::Waited::NoChild => return Err(ECHILD),
            proc::Waited::Running
                if let Some((child, status)) = super::sig::take_report(pid, options) =>
            {
                if wstatus != 0 {
                    copy_out(wstatus, &status.to_le_bytes())?;
                }
                return Ok(child);
            }
            proc::Waited::Running if options & WNOHANG != 0 => return Ok(0),
            proc::Waited::Running if super::sig::signal_pending() => return Err(EINTR),
            proc::Waited::Running => proc::poll_wait(),
        }
    }
}

/// Whether a live process holds an end of anonymous pipe `id`: the read
/// end (`write_end` false) or the write end.
pub fn pipe_end_alive(id: crate::pipe::PipeId, write_end: bool) -> bool {
    any_desc(|d| {
        d.object == KernelObject::Pipe(id) && (d.flags & o::ACCMODE == o::WRONLY) == write_end
    })
}

/// Whether a live process holds a descriptor `pred` accepts.
pub fn any_desc(pred: impl Fn(&Desc) -> bool) -> bool {
    // The groups of live threads, collected under the scheduler's lock and
    // looked at after it is released (never both locks at once).
    let mut groups: Vec<alloc::sync::Arc<crate::arch::sync::IrqSpinLock<Linux>>> = Vec::new();
    proc::for_each_process(|p| {
        if p.exit.is_some() {
            return;
        }
        if let Some(t) = p.linux.as_ref()
            && !groups.iter().any(|g| alloc::sync::Arc::ptr_eq(g, &t.group))
        {
            groups.push(t.group.clone());
        }
    });
    groups.iter().any(|g| {
        let l = g.lock();
        l.fds.fds().any(|fd| l.fds.get(fd).is_ok_and(&pred))
    })
}

/// Whether any live process holds either end of `id`.
fn pipe_in_use(id: crate::pipe::PipeId) -> bool {
    pipe_end_alive(id, false) || pipe_end_alive(id, true)
}

/// `pipe2(fds, flags)`.
pub fn pipe2(fds_ptr: u64, flags: u64) -> R {
    if flags & !(o::CLOEXEC | o::NONBLOCK) != 0 {
        return Err(EINVAL);
    }
    let id = crate::pipe::create_anon(&pipe_in_use).map_err(je)?;
    let cloexec = flags & o::CLOEXEC != 0;
    let end = |acc| Desc {
        object: KernelObject::Pipe(id),
        flags: acc | (flags & o::NONBLOCK),
        pos: 0,
        path: String::from("pipe:"),
    };
    let (r, w) = with_linux(|l| {
        let r = l.fds.open(end(o::RDONLY), cloexec).map_err(fd_err)?;
        match l.fds.open(end(o::WRONLY), cloexec) {
            Ok(w) => Ok((r, w)),
            Err(e) => {
                let _ = l.fds.close(r);
                Err(fd_err(e))
            }
        }
    })??;
    let mut out = [0u8; 8];
    out[..4].copy_from_slice(&r.to_le_bytes());
    out[4..].copy_from_slice(&w.to_le_bytes());
    copy_out(fds_ptr, &out)?;
    Ok(0)
}

/// Read from an anonymous pipe descriptor.
pub fn pipe_read(id: crate::pipe::PipeId, flags: u64, buf: &mut [u8]) -> R {
    use crate::pipe::PipeError;
    match crate::pipe::read_anon(id, buf, flags & o::NONBLOCK != 0, &|| {
        pipe_end_alive(id, true)
    }) {
        Ok(n) => Ok(n as u64),
        Err(PipeError::Again) => Err(EAGAIN),
        Err(PipeError::Interrupted) => Err(EINTR),
        Err(PipeError::Broken) => Err(EPIPE),
        Err(PipeError::Other(e)) => Err(je(e)),
    }
}

/// Write to an anonymous pipe descriptor. With no reader left, the writer
/// gets `SIGPIPE`'s default action (it ends) unless it ignores `SIGPIPE`,
/// in which case it gets `EPIPE`.
pub fn pipe_write(id: crate::pipe::PipeId, flags: u64, data: &[u8]) -> R {
    use crate::pipe::PipeError;
    match crate::pipe::write_anon(id, data, flags & o::NONBLOCK != 0, &|| {
        pipe_end_alive(id, false)
    }) {
        Ok(n) => Ok(n as u64),
        Err(PipeError::Again) => Err(EAGAIN),
        Err(PipeError::Interrupted) => Err(EINTR),
        Err(PipeError::Broken) => {
            let ignored = with_linux(|l| l.sigactions.get(&(SIGPIPE as u32)).map(handler_of))?;
            if ignored == Some(SIG_IGN) {
                Err(EPIPE)
            } else {
                exit_linux(ExitReason::Signaled(SIGPIPE))
            }
        }
        Err(PipeError::Other(e)) => Err(je(e)),
    }
}

/// The anonymous pipes a process holds an end of.
pub fn held_pipes(l: &Linux) -> Vec<crate::pipe::PipeId> {
    let mut ids = Vec::new();
    for fd in l.fds.fds() {
        if let Ok(Desc {
            object: KernelObject::Pipe(id),
            ..
        }) = l.fds.get(fd)
            && !ids.contains(id)
        {
            ids.push(*id);
        }
    }
    ids
}

/// End the calling Linux process: its pipes' waiters look again once it
/// is gone.
pub fn exit_linux(reason: ExitReason) -> ! {
    let pipes = with_linux(|l| held_pipes(l)).unwrap_or_default();
    proc::exit_current_then(reason, &|| {
        for &id in &pipes {
            crate::pipe::wake_all(id);
        }
    })
}

/// A descriptor was closed: wake its pipe's waiters.
pub fn closed(d: &Desc) {
    if let KernelObject::Pipe(id) = d.object {
        crate::pipe::wake_all(id);
    }
}

/// Spawn Linux program `path` (read through `session`'s Linux view) with
/// `args` (M9b: static or dynamic).
pub fn spawn_path(
    path: &str,
    args: &str,
    class: jako_core::sched::Class,
) -> Result<ThreadId, SpawnError> {
    spawn_path_on(path, args, class, None)
}

/// [`spawn_path`], on pty `term` if given (U5): descriptors 0, 1 and 2 are
/// its slave end, it is the controlling terminal, the process leads its
/// session and foreground group, and `TERM` names the emulator.
pub fn spawn_path_on(
    path: &str,
    args: &str,
    class: jako_core::sched::Class,
    term: Option<u32>,
) -> Result<ThreadId, SpawnError> {
    let session = proc::default_session();
    let root = crate::namespace::root(session, crate::namespace::View::Linux)
        .map_err(SpawnError::Namespace)?;
    let bytes = read_in(root, "/", path).map_err(|_| SpawnError::NotFound)?;
    let mut l = load(&bytes, root).map_err(|e| {
        if e == ENOMEM {
            SpawnError::Namespace(Errno::NoMem)
        } else {
            SpawnError::Elf(jako_core::elf::ElfError::NotSupported)
        }
    })?;
    let mut argv: Vec<&[u8]> = vec![path.as_bytes()];
    argv.extend(args.split_whitespace().map(str::as_bytes));
    let mut envp: Vec<&[u8]> = ENV.iter().map(|e| e.as_bytes()).collect();
    if term.is_some() {
        envp.extend(TERM_ENV.iter().map(|e| e.as_bytes()));
    }
    let sp = push_stack(&mut l, &argv, &envp).map_err(|_| SpawnError::ArgsTooLong)?;
    let mut fds = FdTable::new(MAX_FDS);
    let console = |acc| match term {
        Some(id) => Desc {
            object: KernelObject::Pty { id, master: false },
            flags: o::RDWR,
            pos: 0,
            path: alloc::format!("/dev/pts/{id}"),
        },
        None => Desc {
            object: KernelObject::Console,
            flags: acc,
            pos: 0,
            path: String::from("/dev/console"),
        },
    };
    for acc in [o::RDONLY, o::WRONLY, o::WRONLY] {
        fds.open(console(acc), false)
            .map_err(|_| SpawnError::Handles)?;
    }
    let linux = Linux {
        fds,
        cwd: String::from("/"),
        vm: l.vm,
        umask: 0o022,
        sigactions: BTreeMap::new(),
        logged: [0; 8],
        alarm_at: 0,
        alarm_every: 0,
        pgid: 0,
        sid: 0,
        ctty: term,
        stopped: None,
        report: None,
    };
    let mut all = String::from(path);
    for a in args.split_whitespace() {
        all.push(' ');
        all.push_str(a);
    }
    proc::start_linux(
        l.space,
        l.start,
        sp,
        all,
        class,
        Box::new(Task::new(linux, ThreadSig::default())),
        term,
    )
}
