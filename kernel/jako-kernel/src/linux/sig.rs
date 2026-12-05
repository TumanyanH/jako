// SPDX-License-Identifier: GPL-2.0-only
//! Signals, futexes and threads for Linux processes (M9c, ADR-0045).
//!
//! # Signals
//! A signal is posted to a thread (`tgkill`, `raise`) or to a process,
//! which picks a thread that doesn't block it. Posting sets a pending bit
//! and wakes the thread if it is blocked. Every return to user mode
//! ([`on_user_return`]) delivers the lowest pending signal the thread does
//! not block:
//! - ignored: dropped;
//! - default: the action of `jako_linux::signal::default_action` (ending
//!   the whole thread group, or nothing; stopping is M9d);
//! - a handler: a Linux `rt_sigframe` goes on the user stack (or the
//!   alternate stack), and the thread resumes in the handler with the
//!   handler's mask; `rt_sigreturn` ([`rt_sigreturn`]) puts everything back.
//!
//! A blocking call (pipe read or write, `wait4`, `nanosleep`, `pause`,
//! `rt_sigsuspend`, a futex wait) returns `EINTR` when a signal arrives;
//! `read`, `write` and `wait4` run again after a handler installed with
//! `SA_RESTART`. A thread group that ends sends its parent `SIGCHLD`.
//! `alarm` and `setitimer(ITIMER_REAL)` post `SIGALRM`.
//!
//! # Threads
//! `clone(CLONE_VM | CLONE_THREAD | ...)` starts a thread sharing the
//! address space and the group state (descriptors, handlers, memory map),
//! with its own mask, alternate stack and pending set. `exit` ends a thread
//! (clearing and waking its `clear_child_tid`); the last one, or
//! `exit_group`, ends the group.
//!
//! # Futexes
//! Waiters are keyed by (address space, user address): `FUTEX_WAIT`,
//! `FUTEX_WAKE`, their bitset forms, and `FUTEX_REQUEUE` /
//! `FUTEX_CMP_REQUEUE`. The value check and the queueing are atomic under
//! the futex lock, so a wake between them is never lost.

use super::*;
use crate::arch::sync::IrqSpinLock;
use crate::arch::task::UserRegs;
use crate::arch::trap::SyscallFrame;
use jako_linux::signal::{self as ls, Action, Default as Dfl};

const UNBLOCKABLE: u64 = (1 << (9 - 1)) | (1 << (19 - 1));
const SS_DISABLE: u32 = 2;
const SI_USER: i32 = 0;

fn action(sig: u32) -> Action {
    with_linux(|l| {
        l.sigactions
            .get(&sig)
            .map(Action::decode)
            .unwrap_or_default()
    })
    .unwrap_or_default()
}

/// Whether `sig` does nothing when it arrives: its handler is `SIG_IGN`,
/// or it is `SIG_DFL` and the default is to ignore (`SIGCHLD`, `SIGWINCH`,
/// `SIGURG`; `SIGCONT`, whose continuing happens when it is sent).
fn ignored(l: &Linux, sig: u32) -> bool {
    if sig == ls::SIGKILL || sig == ls::SIGSTOP {
        return false;
    }
    let a = l
        .sigactions
        .get(&sig)
        .map(Action::decode)
        .unwrap_or_default();
    match a.handler {
        ls::SIG_IGN => true,
        ls::SIG_DFL => matches!(ls::default_action(sig), Dfl::Ignore | Dfl::Cont),
        _ => false,
    }
}

const SIGCONT: u32 = 18;
/// The stop signals: `SIGSTOP`, `SIGTSTP`, `SIGTTIN`, `SIGTTOU`.
const STOPS: u64 = (1 << (19 - 1)) | (1 << (20 - 1)) | (1 << (21 - 1)) | (1 << (22 - 1));

/// What posting `sig` does to thread group `tgid` at once (M9d):
/// `SIGCONT` continues a stopped group (and drops pending stops); a stop
/// signal drops a pending `SIGCONT`.
fn job_effects(tgid: u64, sig: u32) {
    let threads = proc::threads_of(tgid);
    if sig == SIGCONT {
        let Some(group) = term::group_of(tgid) else {
            return;
        };
        let continued = {
            let mut l = group.lock();
            let was = l.stopped.take().is_some();
            if was {
                l.report = Some(Report::Continued);
            }
            was
        };
        for &t in &threads {
            proc::with_process_mut(t, |p| {
                if let Some(x) = p.linux.as_mut() {
                    x.sig.pending &= !STOPS;
                }
            });
        }
        if continued {
            notify_parent(tgid);
        }
    } else if ls::bit(sig) & STOPS != 0 {
        for &t in &threads {
            proc::with_process_mut(t, |p| {
                if let Some(x) = p.linux.as_mut() {
                    x.sig.pending &= !ls::bit(SIGCONT);
                }
            });
        }
    }
}

/// Send `SIGCHLD` to the parent of thread group `tgid`.
fn notify_parent(tgid: u64) {
    let ppid = proc::thread_of(tgid)
        .and_then(|t| proc::with_process(t, |p| p.ppid))
        .unwrap_or(0);
    if ppid != 0 {
        post_to_group(ppid, ls::SIGCHLD, tgid as u32);
    }
}

/// Stop the calling thread's group (the default action of a stop signal)
/// and tell the parent.
fn stop_group(sig: u32) {
    let tgid = proc::with_current(|p| p.tgid).unwrap_or(0);
    let _ = with_linux(|l| {
        l.stopped = Some(sig);
        l.report = Some(Report::Stopped(sig));
    });
    notify_parent(tgid);
}

/// While the calling thread's group is stopped, wait (until `SIGCONT`, or
/// a `SIGKILL` to act on).
fn wait_while_stopped() {
    loop {
        let stopped = with_linux(|l| l.stopped.is_some()).unwrap_or(false);
        let killed = with_sig(|t| t.pending & ls::bit(ls::SIGKILL) != 0).unwrap_or(true);
        if !stopped || killed {
            return;
        }
        proc::sleep_ticks(1);
    }
}

/// A child's stop or continue that `wait4(pid, .., options)` reports:
/// `(child, status)`. `options` has `WUNTRACED` (2) and/or `WCONTINUED` (8).
pub fn take_report(pid: i64, options: u64) -> Option<(u64, u32)> {
    let me = proc::with_current(|p| p.tgid)?;
    let my_pgid = term::getpgid(0).unwrap_or(0);
    let mut kids = Vec::new();
    proc::for_each_process(|p| {
        if p.ppid == me && p.pid == p.tgid && p.exit.is_none() {
            kids.push(p.tgid);
        }
    });
    for k in kids {
        let Some(g) = term::group_of(k) else { continue };
        let mut l = g.lock();
        let pgid = term::ids(&l, k).0;
        let wanted = match pid {
            p if p > 0 => k == p as u64,
            0 => pgid == my_pgid,
            -1 => true,
            p => pgid == (-p) as u64,
        };
        if !wanted {
            continue;
        }
        let status = match l.report {
            Some(Report::Stopped(s)) if options & 2 != 0 => (s << 8) | 0x7F,
            Some(Report::Continued) if options & 8 != 0 => 0xFFFF,
            _ => continue,
        };
        l.report = None;
        return Some((k, status));
    }
    None
}

/// Post `sig` (from process `from`) to thread `t`. False if it is gone.
pub fn post_to_thread(t: ThreadId, sig: u32, from: u32) -> bool {
    let Some((tgid, group, mask)) = proc::with_process(t, |p| {
        p.linux
            .as_ref()
            .map(|x| (p.tgid, x.group.clone(), x.sig.sigmask))
    })
    .flatten() else {
        return false;
    };
    job_effects(tgid, sig);
    // A signal that would be ignored is dropped when it is sent (unless
    // it is blocked: the handler may change by the time it is unblocked),
    // so it never interrupts a call (Linux does the same).
    let drop = mask & ls::bit(sig) == 0 && ignored(&group.lock(), sig);
    let ok = proc::with_process_mut(t, |p| {
        if p.exit.is_some() {
            return false;
        }
        let Some(task) = p.linux.as_mut() else {
            return false;
        };
        if drop {
            return true;
        }
        task.sig.pending |= ls::bit(sig);
        if let Some(s) = task.sig.senders.first_mut() {
            *s = from;
        }
        true
    })
    .unwrap_or(false);
    if ok {
        proc::wake(t);
    }
    ok
}

/// Post `sig` to thread group `tgid`: to a thread that doesn't block it,
/// else its first thread. False if the group has no live thread.
pub fn post_to_group(tgid: u64, sig: u32, from: u32) -> bool {
    let threads = proc::threads_of(tgid);
    let open = threads.iter().copied().find(|&t| {
        proc::with_process(t, |p| {
            p.linux
                .as_ref()
                .is_some_and(|x| x.sig.sigmask & ls::bit(sig) == 0)
        }) == Some(true)
    });
    match open.or_else(|| threads.first().copied()) {
        Some(t) => post_to_thread(t, sig, from),
        None => false,
    }
}

/// Whether the calling thread has a signal it doesn't block (checking its
/// alarm first). Blocking calls return `EINTR` when this turns true.
pub fn signal_pending() -> bool {
    check_alarm();
    let Ok(mut set) = with_sig(|t| t.pending & !(t.sigmask & !UNBLOCKABLE)) else {
        return false;
    };
    if set == 0 {
        return false;
    }
    // Only a signal that will do something interrupts (one ignored since
    // it was blocked and posted is dropped on delivery).
    let Ok(acting) = with_linux(|l| {
        let mut acting = false;
        while let Some(sig) = lowest(set) {
            set &= !ls::bit(sig);
            acting |= !ignored(l, sig);
        }
        acting
    }) else {
        return false;
    };
    acting
}

/// Fire the calling group's alarm if it is due.
fn check_alarm() {
    let now = arch::timer::now_ns();
    let due = with_linux(|l| {
        if l.alarm_at != 0 && now >= l.alarm_at {
            l.alarm_at = if l.alarm_every != 0 {
                now + l.alarm_every
            } else {
                0
            };
            true
        } else {
            false
        }
    })
    .unwrap_or(false);
    if due {
        let (tgid, me) = proc::with_current(|p| (p.tgid, p.pid as u32)).unwrap_or((0, 0));
        post_to_group(tgid, ls::SIGALRM, me);
    }
}

/// Whether a call that just returned `EINTR` should run again after the
/// handler: it is one Linux restarts (`read`, `write`, `wait4`, ...) and
/// the signal about to be delivered has `SA_RESTART`.
pub fn restart_after_signal(nr: u64) -> bool {
    const RESTARTABLE: [u64; 7] = [
        nr::read,
        nr::write,
        nr::readv,
        nr::writev,
        nr::pread64,
        nr::pwrite64,
        nr::wait4,
    ];
    if !RESTARTABLE.contains(&nr) {
        return false;
    }
    let Ok(Some(sig)) = with_sig(|t| lowest(t.pending & !(t.sigmask & !UNBLOCKABLE))) else {
        return false;
    };
    let a = action(sig);
    a.handler > ls::SIG_IGN && a.flags & ls::SA_RESTART != 0
}

fn lowest(set: u64) -> Option<u32> {
    (set != 0).then(|| set.trailing_zeros() + 1)
}

fn to_sig(r: &UserRegs) -> ls::Regs {
    ls::Regs {
        gprs: r.gprs,
        rip: r.rip,
        rsp: r.rsp,
        rflags: r.rflags,
        fx: r.fx.0,
    }
}

fn from_sig(r: &ls::Regs, fs_base: u64) -> UserRegs {
    UserRegs {
        gprs: r.gprs,
        rip: r.rip,
        rsp: r.rsp,
        rflags: r.rflags,
        fs_base,
        fx: crate::arch::fpu::FxState(r.fx),
    }
}

/// Deliver the calling thread's signals (the return-to-user hook).
pub fn on_user_return(frame: &mut SyscallFrame<'_>) {
    check_alarm();
    wait_while_stopped();
    loop {
        let next = with_sig(|t| {
            let sig = lowest(t.pending & !(t.sigmask & !UNBLOCKABLE))?;
            t.pending &= !ls::bit(sig);
            Some((sig, t.senders.first().copied().unwrap_or(0)))
        });
        let Ok(Some((sig, from))) = next else { return };
        let act = action(sig);
        match act.handler {
            ls::SIG_IGN => {}
            ls::SIG_DFL => match ls::default_action(sig) {
                Dfl::Term | Dfl::Core => group_exit(ExitReason::Signaled(u64::from(sig))),
                Dfl::Stop => {
                    stop_group(sig);
                    wait_while_stopped();
                }
                Dfl::Ignore | Dfl::Cont => {}
            },
            _ => {
                deliver(frame, sig, from, &act);
                return;
            }
        }
    }
}

fn deliver(frame: &mut SyscallFrame<'_>, sig: u32, from: u32, act: &Action) {
    let regs = frame.user_regs();
    let Ok((mask, saved, alt)) = with_sig(|t| (t.sigmask, t.saved_mask.take(), t.altstack)) else {
        return;
    };
    let alt_base = u64::from_le_bytes(alt[0..8].try_into().unwrap_or([0; 8]));
    let alt_flags = u32::from_le_bytes(alt[8..12].try_into().unwrap_or([0; 4]));
    let alt_size = u64::from_le_bytes(alt[16..24].try_into().unwrap_or([0; 8]));
    let on_alt = regs.rsp > alt_base && regs.rsp <= alt_base + alt_size;
    let alt =
        (act.flags & ls::SA_ONSTACK != 0 && alt_flags & SS_DISABLE == 0 && alt_size > 0 && !on_alt)
            .then_some((alt_base, alt_size));
    let f = ls::build(
        sig,
        from,
        SI_USER,
        act,
        &to_sig(&regs),
        saved.unwrap_or(mask),
        alt,
    );
    if copy_out(f.at, &f.bytes).is_err() {
        // No stack to deliver on: the default action of a bad stack.
        group_exit(ExitReason::Signaled(11));
    }
    let extra = if act.flags & ls::SA_NODEFER != 0 {
        0
    } else {
        ls::bit(sig)
    };
    let _ = with_sig(|t| t.sigmask = (mask | act.mask | extra) & !UNBLOCKABLE);
    if act.flags & ls::SA_RESETHAND != 0 {
        let _ = with_linux(|l| l.sigactions.remove(&sig));
    }
    frame.set_user_regs(&from_sig(&f.regs, regs.fs_base));
}

/// `rt_sigreturn`: back from a handler.
pub fn rt_sigreturn(frame: &mut SyscallFrame<'_>) {
    let regs = frame.user_regs();
    let Ok(uc) = copy_in(regs.rsp, 304) else {
        group_exit(ExitReason::Signaled(11));
    };
    let fx = |p: u64| copy_in(p, 512).ok().and_then(|b| b.try_into().ok());
    match ls::restore(&uc, &to_sig(&regs), &fx) {
        Some((r, mask)) => {
            let _ = with_sig(|t| t.sigmask = mask & !UNBLOCKABLE);
            frame.set_user_regs(&from_sig(&r, regs.fs_base));
        }
        None => group_exit(ExitReason::Signaled(11)),
    }
}

/// End the whole thread group with `reason`: the other threads end, the
/// group's leader carries the status, and the parent gets `SIGCHLD`.
pub fn group_exit(reason: ExitReason) -> ! {
    let me = arch::task::current();
    let (pid, tgid, ppid) = proc::with_current(|p| (p.pid, p.tgid, p.ppid)).unwrap_or((0, 0, 0));
    let others: Vec<ThreadId> = proc::threads_of(tgid)
        .into_iter()
        .filter(|&t| t != me)
        .collect();
    for &t in &others {
        let _ = proc::kill(t);
    }
    arch::cpu::without_interrupts(|| FUTEX.lock().retain(|w| !others.contains(&w.thread)));
    clear_child_tid();
    if pid != tgid
        && let Some(leader) = proc::thread_of_any(tgid)
    {
        proc::with_process_mut(leader, |p| {
            let ticks = p.exit.map_or(0, |e| e.1);
            p.exit = Some((reason, ticks));
        });
    }
    if ppid != 0 {
        post_to_group(ppid, ls::SIGCHLD, tgid as u32);
    }
    exec::exit_linux(reason)
}

/// `exit`: end this thread; the last one ends the group.
pub fn thread_exit(code: u64) -> ! {
    let tgid = proc::with_current(|p| p.tgid).unwrap_or(0);
    let me = arch::task::current();
    let others = proc::threads_of(tgid).into_iter().any(|t| t != me);
    if !others {
        group_exit(ExitReason::Exited(code));
    }
    clear_child_tid();
    proc::exit_current(ExitReason::Exited(code))
}

/// `CLONE_CHILD_CLEARTID`: write 0 there and wake one waiter (how
/// `pthread_join` learns a thread ended).
fn clear_child_tid() {
    let addr = with_sig(|t| core::mem::take(&mut t.tid_address)).unwrap_or(0);
    if addr != 0 && copy_out(addr, &0u32.to_le_bytes()).is_ok() {
        futex_wake(addr, 1, u32::MAX);
    }
}

/// `kill(pid, sig)`.
pub fn kill(target: i64, sig: u64) -> R {
    if sig > 64 {
        return Err(EINVAL);
    }
    let (me, session) = proc::with_current(|p| (p.tgid, p.session)).ok_or(ESRCH)?;
    let targets: Vec<u64> = match target {
        t if t > 0 => alloc::vec![t as u64],
        0 => term::members(term::getpgid(0)?),
        -1 => {
            // Every other Linux process of the session.
            let mut g = Vec::new();
            proc::for_each_process(|p| {
                if p.linux.is_some()
                    && p.exit.is_none()
                    && p.session == session
                    && p.tgid != me
                    && !g.contains(&p.tgid)
                {
                    g.push(p.tgid);
                }
            });
            g
        }
        t => term::members((-t) as u64),
    };
    let mut any = false;
    for g in targets {
        let live = !proc::threads_of(g).is_empty();
        any |= live;
        if live && sig != 0 {
            post_to_group(g, sig as u32, me as u32);
        }
    }
    if any { Ok(0) } else { Err(ESRCH) }
}

/// `tgkill(tgid, tid, sig)` and `tkill(tid, sig)` (`tgid` 0).
pub fn tgkill(tgid: u64, tid: u64, sig: u64) -> R {
    if sig > 64 {
        return Err(EINVAL);
    }
    let t = proc::live_thread(tid).ok_or(ESRCH)?;
    if tgid != 0 && proc::with_process(t, |p| p.tgid) != Some(tgid) {
        return Err(ESRCH);
    }
    let me = proc::with_current(|p| p.tgid).unwrap_or(0) as u32;
    if sig != 0 {
        post_to_thread(t, sig as u32, me);
    }
    Ok(0)
}

/// `pause`.
pub fn pause() -> R {
    while !signal_pending() {
        proc::sleep_ticks(1);
    }
    Err(EINTR)
}

/// `rt_sigsuspend(mask, size)`: wait with `mask`; the old mask comes back
/// when the handler returns.
pub fn sigsuspend(mask: u64, size: u64) -> R {
    if size != 8 {
        return Err(EINVAL);
    }
    let m = read_u64(mask)?;
    with_sig(|t| {
        t.saved_mask = Some(t.sigmask);
        t.sigmask = m & !UNBLOCKABLE;
    })?;
    while !signal_pending() {
        proc::sleep_ticks(1);
    }
    Err(EINTR)
}

/// `rt_sigpending(set, size)`.
pub fn sigpending(out: u64, size: u64) -> R {
    if size != 8 {
        return Err(EINVAL);
    }
    let p = with_sig(|t| t.pending & t.sigmask)?;
    copy_out(out, &p.to_le_bytes())?;
    Ok(0)
}

/// Sleep for `ns`, or until a signal: `Err(remaining)`.
pub fn sleep_interruptible(ns: u64) -> Result<(), u64> {
    let end = arch::timer::now_ns() + ns;
    loop {
        let now = arch::timer::now_ns();
        if now >= end {
            return Ok(());
        }
        if signal_pending() {
            return Err(end - now);
        }
        proc::sleep_ticks(1);
    }
}

/// `alarm(seconds)`: the seconds left of the previous alarm.
pub fn alarm(secs: u64) -> R {
    let now = arch::timer::now_ns();
    let old = with_linux(|l| {
        let left = l.alarm_at.saturating_sub(now);
        l.alarm_at = if secs == 0 {
            0
        } else {
            now + secs * 1_000_000_000
        };
        l.alarm_every = 0;
        left
    })?;
    Ok(old.div_ceil(1_000_000_000))
}

/// `setitimer(ITIMER_REAL, new, old)` (the other timers are `EINVAL`).
pub fn setitimer(which: u64, new: u64, old: u64) -> R {
    if which != 0 {
        return Err(EINVAL);
    }
    let read_tv = |p: u64| -> Result<(u64, u64), i32> {
        let b = copy_in(p, 32)?;
        let w = |i: usize| u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap_or([0; 8]));
        Ok((
            w(0) * 1_000_000_000 + w(1) * 1000,
            w(2) * 1_000_000_000 + w(3) * 1000,
        ))
    };
    let set = if new != 0 { Some(read_tv(new)?) } else { None };
    let now = arch::timer::now_ns();
    let (left, every) = with_linux(|l| {
        let prev = (l.alarm_at.saturating_sub(now), l.alarm_every);
        if let Some((interval, value)) = set {
            l.alarm_at = if value == 0 { 0 } else { now + value };
            l.alarm_every = interval;
        }
        prev
    })?;
    if old != 0 {
        let mut b = [0u8; 32];
        for (i, v) in [
            every / 1_000_000_000,
            every % 1_000_000_000 / 1000,
            left / 1_000_000_000,
            left % 1_000_000_000 / 1000,
        ]
        .into_iter()
        .enumerate()
        {
            b[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
        }
        copy_out(old, &b)?;
    }
    Ok(0)
}

/// Start a thread (`clone` with `CLONE_THREAD`).
pub fn clone_thread(
    flags: u64,
    newsp: u64,
    ptid: u64,
    ctid: u64,
    tls: u64,
    regs: &dyn Fn() -> UserRegs,
) -> R {
    const CLONE_VM: u64 = 0x100;
    const CLONE_SIGHAND: u64 = 0x800;
    const CLONE_SETTLS: u64 = 0x80000;
    const CLONE_PARENT_SETTID: u64 = 0x100000;
    const CLONE_CHILD_CLEARTID: u64 = 0x200000;
    const CLONE_CHILD_SETTID: u64 = 0x1000000;
    if flags & (CLONE_VM | CLONE_SIGHAND) != CLONE_VM | CLONE_SIGHAND {
        return Err(EINVAL);
    }
    let mut r = regs();
    r.gprs[0] = 0;
    if newsp != 0 {
        r.rsp = newsp;
    }
    if flags & CLONE_SETTLS != 0 {
        r.fs_base = tls;
    }
    let group = proc::with_current(|p| p.linux.as_ref().map(|t| t.group.clone()))
        .flatten()
        .ok_or(ESRCH)?;
    let sig = ThreadSig {
        sigmask: with_sig(|t| t.sigmask)?,
        tid_address: if flags & CLONE_CHILD_CLEARTID != 0 {
            ctid
        } else {
            0
        },
        ..ThreadSig::default()
    };
    let tid = proc::spawn_thread(&r, Box::new(Task { group, sig })).map_err(|_| EAGAIN)?;
    let b = (tid as u32).to_le_bytes();
    if flags & CLONE_PARENT_SETTID != 0 && ptid != 0 {
        copy_out(ptid, &b)?;
    }
    if flags & CLONE_CHILD_SETTID != 0 && ctid != 0 {
        copy_out(ctid, &b)?;
    }
    Ok(tid)
}

// ---- Futexes -------------------------------------------------------------

#[derive(Debug)]
struct Waiter {
    space: u64,
    addr: u64,
    thread: ThreadId,
    bitset: u32,
    woken: bool,
}

static FUTEX: IrqSpinLock<Vec<Waiter>> = IrqSpinLock::new(Vec::new());

fn space_id() -> u64 {
    proc::with_current(|p| p.space.id()).unwrap_or(0)
}

/// Wake up to `n` waiters on `addr` (in the caller's space) whose bitset
/// meets `bitset`. Returns how many.
fn futex_wake(addr: u64, n: u32, bitset: u32) -> u64 {
    let space = space_id();
    let woken: Vec<ThreadId> = arch::cpu::without_interrupts(|| {
        let mut q = FUTEX.lock();
        let mut out = Vec::new();
        for w in q.iter_mut() {
            if out.len() as u32 >= n {
                break;
            }
            if !w.woken && w.space == space && w.addr == addr && w.bitset & bitset != 0 {
                w.woken = true;
                out.push(w.thread);
            }
        }
        out
    });
    for &t in &woken {
        proc::wake(t);
    }
    woken.len() as u64
}

fn read_u32(addr: u64) -> Result<u32, i32> {
    let b = copy_in(addr, 4)?;
    Ok(u32::from_le_bytes(
        b.get(..4).and_then(|x| x.try_into().ok()).ok_or(EFAULT)?,
    ))
}

/// `futex(uaddr, op, val, timeout, uaddr2, val3)`.
pub fn futex(uaddr: u64, op: u64, val: u64, timeout: u64, uaddr2: u64, val3: u64) -> R {
    const WAIT: u64 = 0;
    const WAKE: u64 = 1;
    const REQUEUE: u64 = 3;
    const CMP_REQUEUE: u64 = 4;
    const WAIT_BITSET: u64 = 9;
    const WAKE_BITSET: u64 = 10;
    if !uaddr.is_multiple_of(4) {
        return Err(EINVAL);
    }
    let cmd = op & 0x7F;
    match cmd {
        WAIT | WAIT_BITSET => {
            let bitset = if cmd == WAIT_BITSET {
                val3 as u32
            } else {
                u32::MAX
            };
            if bitset == 0 {
                return Err(EINVAL);
            }
            // A deadline: relative for WAIT, absolute for WAIT_BITSET.
            let deadline = if timeout != 0 {
                let t = read_timespec(timeout)?;
                Some(if cmd == WAIT_BITSET {
                    let clock = if op & 256 != 0 { 0 } else { 1 };
                    let now = clock_ns(clock)?;
                    arch::timer::now_ns() + t.saturating_sub(now)
                } else {
                    arch::timer::now_ns() + t
                })
            } else {
                None
            };
            futex_wait(uaddr, val as u32, bitset, deadline)
        }
        WAKE | WAKE_BITSET => {
            let bitset = if cmd == WAKE_BITSET {
                val3 as u32
            } else {
                u32::MAX
            };
            Ok(futex_wake(uaddr, val as u32, bitset))
        }
        REQUEUE | CMP_REQUEUE => {
            if cmd == CMP_REQUEUE && read_u32(uaddr)? != val3 as u32 {
                return Err(EAGAIN);
            }
            let woken = futex_wake(uaddr, val as u32, u32::MAX);
            // `timeout` carries the most to move.
            let space = space_id();
            let mut moved = 0u64;
            arch::cpu::without_interrupts(|| {
                for w in FUTEX.lock().iter_mut() {
                    if moved >= timeout {
                        break;
                    }
                    if !w.woken && w.space == space && w.addr == uaddr {
                        w.addr = uaddr2;
                        moved += 1;
                    }
                }
            });
            Ok(woken + moved)
        }
        _ => Err(unsupported(nr::futex, "this futex operation")),
    }
}

fn futex_wait(addr: u64, val: u32, bitset: u32, deadline: Option<u64>) -> R {
    // Fault the word in first; then the check and the queueing are one
    // step under the lock (no page fault can happen inside it).
    read_u32(addr)?;
    let space = proc::with_current(|p| p.space.clone()).ok_or(ESRCH)?;
    let me = arch::task::current();
    let sid = space.id();
    let queued = arch::cpu::without_interrupts(|| {
        let mut q = FUTEX.lock();
        let mut b = [0u8; 4];
        if space.read_bytes(addr, &mut b).is_err() {
            return Err(EFAULT);
        }
        if u32::from_le_bytes(b) != val {
            return Err(EAGAIN);
        }
        q.push(Waiter {
            space: sid,
            addr,
            thread: me,
            bitset,
            woken: false,
        });
        Ok(())
    });
    queued?;
    let result = loop {
        let woken = arch::cpu::without_interrupts(|| {
            FUTEX.lock().iter().any(|w| w.thread == me && w.woken)
        });
        if woken {
            break Ok(0);
        }
        if signal_pending() {
            break Err(EINTR);
        }
        match deadline {
            Some(d) if arch::timer::now_ns() >= d => break Err(ETIMEDOUT),
            Some(_) => proc::sleep_ticks(1),
            None => proc::block_current(),
        }
    };
    arch::cpu::without_interrupts(|| FUTEX.lock().retain(|w| w.thread != me));
    result
}
