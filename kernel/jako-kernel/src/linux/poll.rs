// SPDX-License-Identifier: GPL-2.0-only
//! Waiting on many descriptors (M9d, ADR-0046): `poll`, `ppoll`,
//! `select`, `pselect6`, `epoll`, and `eventfd`.
//!
//! Readiness is computed from the objects' state each time it is asked
//! ([`bits`]); a wait re-checks once per scheduler tick (1 ms) until
//! something is ready, the timeout passes, or a signal arrives (`EINTR`).
//! `epoll` is level-triggered (`EPOLLET` is accepted and reported like
//! level-triggered, which programs that read until `EAGAIN` can't tell
//! apart); `EPOLLONESHOT` disables an entry once it fired.

use super::*;
use crate::arch::sync::IrqSpinLock;
use alloc::collections::BTreeMap;

pub const POLLIN: u32 = 0x1;
pub const POLLPRI: u32 = 0x2;
pub const POLLOUT: u32 = 0x4;
pub const POLLERR: u32 = 0x8;
pub const POLLHUP: u32 = 0x10;
pub const POLLNVAL: u32 = 0x20;
pub const POLLRDNORM: u32 = 0x40;
pub const POLLWRNORM: u32 = 0x100;
const EPOLLONESHOT: u32 = 1 << 30;
const EPOLLET: u32 = 1 << 31;

/// What a descriptor is ready for, as `poll` bits (`POLLIN` also sets
/// `POLLRDNORM`, `POLLOUT` `POLLWRNORM`).
fn bits(d: &Desc) -> u32 {
    let b = match d.object {
        KernelObject::Pipe(id) if crate::pipe::is_anon(id) => {
            let len = crate::pipe::len(id).unwrap_or(0);
            if d.flags & o::ACCMODE == o::WRONLY {
                let mut b = 0;
                if len < crate::pipe::CAPACITY {
                    b |= POLLOUT;
                }
                if !exec::pipe_end_alive(id, false) {
                    b |= POLLERR;
                }
                b
            } else {
                let mut b = 0;
                if len > 0 {
                    b |= POLLIN;
                }
                if !exec::pipe_end_alive(id, true) {
                    b |= POLLHUP;
                }
                b
            }
        }
        KernelObject::Pipe(id) => {
            if crate::pipe::len(id).unwrap_or(0) > 0 {
                POLLIN | POLLOUT
            } else {
                POLLOUT
            }
        }
        KernelObject::Pty { id, master } => term::poll_bits(id, master),
        KernelObject::EventFd(id) => {
            let c = EVENTFDS
                .lock()
                .get(id as usize)
                .copied()
                .flatten()
                .map_or(0, |e| e.0);
            let mut b = 0;
            if c > 0 {
                b |= POLLIN;
            }
            if c < u64::MAX - 1 {
                b |= POLLOUT;
            }
            b
        }
        KernelObject::Epoll(id) => {
            if ready_events(id, 1, false).is_empty() {
                0
            } else {
                POLLIN
            }
        }
        KernelObject::Console
        | KernelObject::File { .. }
        | KernelObject::Dir(_)
        | KernelObject::Display => POLLIN | POLLOUT,
    };
    let mut b = b;
    if b & POLLIN != 0 {
        b |= POLLRDNORM;
    }
    if b & POLLOUT != 0 {
        b |= POLLWRNORM;
    }
    b
}

/// When a wait with `timeout_ns` (None: forever) started now ends.
fn deadline(timeout_ns: Option<u64>) -> Option<u64> {
    timeout_ns.map(|t| arch::timer::now_ns().saturating_add(t))
}

/// One step of a wait: `Ok(true)` when it is over (timed out).
fn tick(deadline: Option<u64>) -> Result<bool, i32> {
    if deadline.is_some_and(|d| arch::timer::now_ns() >= d) {
        return Ok(true);
    }
    if sig::signal_pending() {
        return Err(EINTR);
    }
    proc::sleep_ticks(1);
    Ok(false)
}

/// Run `f` with signal mask `mask` in place (`ppoll`, `pselect6`,
/// `epoll_pwait`). On `EINTR` the old mask comes back after the handler
/// (as `rt_sigsuspend` does); otherwise at once.
fn with_mask(mask: Option<u64>, f: impl FnOnce() -> R) -> R {
    let Some(m) = mask else { return f() };
    let old = with_sig(|t| core::mem::replace(&mut t.sigmask, m & !((1 << 8) | (1 << 18))))?;
    let r = f();
    with_sig(|t| {
        if r == Err(EINTR) {
            t.saved_mask = Some(old);
        } else {
            t.sigmask = old;
        }
    })?;
    r
}

fn read_mask(ptr: u64, size: u64) -> Result<Option<u64>, i32> {
    if ptr == 0 {
        return Ok(None);
    }
    if size != 8 {
        return Err(EINVAL);
    }
    Ok(Some(read_u64(ptr)?))
}

fn timespec_ns(ptr: u64) -> Result<Option<u64>, i32> {
    if ptr == 0 {
        Ok(None)
    } else {
        read_timespec(ptr).map(Some)
    }
}

// ---- poll and select -------------------------------------------------------

const MAX_FDS: u64 = 4096;

fn do_poll(fds: u64, n: u64, timeout_ns: Option<u64>) -> R {
    if n > MAX_FDS {
        return Err(EINVAL);
    }
    let mut table = copy_in(fds, (n * 8) as usize)?;
    let end = deadline(timeout_ns);
    loop {
        let mut ready = 0u64;
        for e in table.chunks_mut(8) {
            let fd = i32::from_le_bytes([e[0], e[1], e[2], e[3]]);
            let events = u32::from(u16::from_le_bytes([e[4], e[5]]));
            let revents = if fd < 0 {
                0
            } else {
                match desc(fd as u64) {
                    Ok(d) => bits(&d) & (events | POLLERR | POLLHUP),
                    Err(_) => POLLNVAL,
                }
            };
            e[6..8].copy_from_slice(&(revents as u16).to_le_bytes());
            if revents != 0 {
                ready += 1;
            }
        }
        if ready > 0 || tick(end)? {
            copy_out(fds, &table)?;
            return Ok(ready);
        }
    }
}

pub fn poll(fds: u64, n: u64, timeout_ms: u64) -> R {
    let t = timeout_ms as i32;
    do_poll(fds, n, (t >= 0).then(|| t as u64 * 1_000_000))
}

pub fn ppoll(fds: u64, n: u64, ts: u64, mask: u64, size: u64) -> R {
    let timeout = timespec_ns(ts)?;
    let mask = read_mask(mask, size)?;
    with_mask(mask, || do_poll(fds, n, timeout))
}

fn do_select(n: u64, sets: [u64; 3], timeout_ns: Option<u64>) -> R {
    if n > MAX_FDS {
        return Err(EINVAL);
    }
    let bytes = n.div_ceil(64) as usize * 8;
    let mut want = [Vec::new(), Vec::new(), Vec::new()];
    for (w, &p) in want.iter_mut().zip(&sets) {
        if p != 0 {
            *w = copy_in(p, bytes)?;
        }
    }
    let end = deadline(timeout_ns);
    loop {
        let mut got = [vec![0u8; bytes], vec![0u8; bytes], vec![0u8; bytes]];
        let mut count = 0;
        for fd in 0..n as usize {
            let asked: [bool; 3] = core::array::from_fn(|k| {
                want[k]
                    .get(fd / 8)
                    .is_some_and(|b| b & (1 << (fd % 8)) != 0)
            });
            if !asked.iter().any(|&a| a) {
                continue;
            }
            let b = bits(&desc(fd as u64).map_err(|_| EBADF)?);
            let hit = [
                asked[0] && b & (POLLIN | POLLHUP | POLLERR) != 0,
                asked[1] && b & (POLLOUT | POLLERR) != 0,
                asked[2] && b & POLLPRI != 0,
            ];
            for k in 0..3 {
                if hit[k] {
                    got[k][fd / 8] |= 1 << (fd % 8);
                    count += 1;
                }
            }
        }
        if count > 0 || tick(end)? {
            for (g, &p) in got.iter().zip(&sets) {
                if p != 0 {
                    copy_out(p, g)?;
                }
            }
            return Ok(count);
        }
    }
}

pub fn select(n: u64, rd: u64, wr: u64, ex: u64, tv: u64) -> R {
    let timeout = if tv == 0 {
        None
    } else {
        let b = copy_in(tv, 16)?;
        let w = |i: usize| u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap_or([0; 8]));
        Some(w(0) * 1_000_000_000 + w(1) * 1000)
    };
    do_select(n, [rd, wr, ex], timeout)
}

pub fn pselect6(n: u64, rd: u64, wr: u64, ex: u64, ts: u64, sigdata: u64) -> R {
    let timeout = timespec_ns(ts)?;
    let mask = if sigdata == 0 {
        None
    } else {
        let b = copy_in(sigdata, 16)?;
        let w = |i: usize| u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap_or([0; 8]));
        read_mask(w(0), w(1))?
    };
    with_mask(mask, || do_select(n, [rd, wr, ex], timeout))
}

// ---- eventfd ---------------------------------------------------------------

/// Counter and semaphore mode, per eventfd.
static EVENTFDS: IrqSpinLock<Vec<Option<(u64, bool)>>> = IrqSpinLock::new(Vec::new());

fn alloc_slot<T>(table: &IrqSpinLock<Vec<Option<T>>>, value: T, held: impl Fn(u32) -> bool) -> u32 {
    let used: Vec<u32> = table
        .lock()
        .iter()
        .enumerate()
        .filter(|(_, e)| e.is_some())
        .map(|(i, _)| i as u32)
        .collect();
    let free = used.into_iter().find(|&i| !held(i));
    let mut t = table.lock();
    match free.and_then(|i| t.get_mut(i as usize).map(|s| (i, s))) {
        Some((i, slot)) => {
            *slot = Some(value);
            i
        }
        None => {
            t.push(Some(value));
            (t.len() - 1) as u32
        }
    }
}

pub fn eventfd(init: u64, flags: u64) -> R {
    const SEMAPHORE: u64 = 1;
    if flags & !(SEMAPHORE | o::NONBLOCK | o::CLOEXEC) != 0 {
        return Err(EINVAL);
    }
    let id = alloc_slot(
        &EVENTFDS,
        (init & 0xFFFF_FFFF, flags & SEMAPHORE != 0),
        |i| exec::any_desc(|d| d.object == KernelObject::EventFd(i)),
    );
    let d = Desc {
        object: KernelObject::EventFd(id),
        flags: o::RDWR | (flags & o::NONBLOCK),
        pos: 0,
        path: String::from("anon_inode:[eventfd]"),
    };
    let fd = with_linux(|l| l.fds.open(d, flags & o::CLOEXEC != 0).map_err(fd_err))??;
    Ok(fd as u64)
}

pub fn eventfd_read(id: u32, flags: u64, buf: &mut [u8]) -> R {
    if buf.len() < 8 {
        return Err(EINVAL);
    }
    loop {
        let got = {
            let mut t = EVENTFDS.lock();
            let e = t
                .get_mut(id as usize)
                .and_then(Option::as_mut)
                .ok_or(EBADF)?;
            match e.0 {
                0 => None,
                c if e.1 => {
                    e.0 = c - 1;
                    Some(1)
                }
                c => {
                    e.0 = 0;
                    Some(c)
                }
            }
        };
        if let Some(v) = got {
            buf[..8].copy_from_slice(&v.to_le_bytes());
            return Ok(8);
        }
        if flags & o::NONBLOCK != 0 {
            return Err(EAGAIN);
        }
        tick(None)?;
    }
}

pub fn eventfd_write(id: u32, flags: u64, data: &[u8]) -> R {
    let v = u64::from_le_bytes(
        data.get(..8)
            .and_then(|b| b.try_into().ok())
            .ok_or(EINVAL)?,
    );
    if v == u64::MAX {
        return Err(EINVAL);
    }
    loop {
        let done = {
            let mut t = EVENTFDS.lock();
            let e = t
                .get_mut(id as usize)
                .and_then(Option::as_mut)
                .ok_or(EBADF)?;
            match e.0.checked_add(v) {
                Some(s) if s < u64::MAX => {
                    e.0 = s;
                    true
                }
                _ => false,
            }
        };
        if done {
            return Ok(8);
        }
        if flags & o::NONBLOCK != 0 {
            return Err(EAGAIN);
        }
        tick(None)?;
    }
}

// ---- epoll -----------------------------------------------------------------

/// Interest lists: fd → (events, data).
type Interest = BTreeMap<i32, (u32, u64)>;
static EPOLLS: IrqSpinLock<Vec<Option<Interest>>> = IrqSpinLock::new(Vec::new());

pub fn epoll_create(flags: u64) -> R {
    if flags & !o::CLOEXEC != 0 {
        return Err(EINVAL);
    }
    let id = alloc_slot(&EPOLLS, BTreeMap::new(), |i| {
        exec::any_desc(|d| d.object == KernelObject::Epoll(i))
    });
    let d = Desc {
        object: KernelObject::Epoll(id),
        flags: o::RDWR,
        pos: 0,
        path: String::from("anon_inode:[eventpoll]"),
    };
    let fd = with_linux(|l| l.fds.open(d, flags & o::CLOEXEC != 0).map_err(fd_err))??;
    Ok(fd as u64)
}

fn epoll_id(epfd: u64) -> Result<u32, i32> {
    match desc(epfd)?.object {
        KernelObject::Epoll(id) => Ok(id),
        _ => Err(EINVAL),
    }
}

pub fn epoll_ctl(epfd: u64, op: u64, fd: u64, event: u64) -> R {
    const ADD: u64 = 1;
    const DEL: u64 = 2;
    const MOD: u64 = 3;
    let id = epoll_id(epfd)?;
    if fd == epfd {
        return Err(EINVAL);
    }
    let target = desc(fd)?;
    if matches!(
        target.object,
        KernelObject::File { .. } | KernelObject::Dir(_)
    ) {
        // Regular files are always ready; Linux refuses them.
        return Err(EPERM);
    }
    let ev = if op == DEL {
        None
    } else {
        let b = copy_in(event, 12)?;
        Some((
            u32::from_le_bytes(b[0..4].try_into().map_err(|_| EFAULT)?),
            u64::from_le_bytes(b[4..12].try_into().map_err(|_| EFAULT)?),
        ))
    };
    let mut t = EPOLLS.lock();
    let set = t
        .get_mut(id as usize)
        .and_then(Option::as_mut)
        .ok_or(EBADF)?;
    let fd = fd as i32;
    match (op, ev) {
        (ADD, Some(e)) => {
            if set.contains_key(&fd) {
                return Err(EEXIST);
            }
            set.insert(fd, e);
        }
        (MOD, Some(e)) => {
            *set.get_mut(&fd).ok_or(ENOENT)? = e;
        }
        (DEL, _) => {
            set.remove(&fd).ok_or(ENOENT)?;
        }
        _ => return Err(EINVAL),
    }
    Ok(0)
}

/// Up to `max` ready `(events, data)` of epoll `id`; with `consume`,
/// one-shot entries that fired are disabled.
fn ready_events(id: u32, max: usize, consume: bool) -> Vec<(u32, u64)> {
    let interest: Vec<(i32, u32, u64)> = EPOLLS
        .lock()
        .get(id as usize)
        .and_then(Option::as_ref)
        .map(|s| s.iter().map(|(&fd, &(ev, data))| (fd, ev, data)).collect())
        .unwrap_or_default();
    let mut out = Vec::new();
    let mut fired = Vec::new();
    for (fd, ev, data) in interest {
        if out.len() >= max {
            break;
        }
        let Ok(d) = desc(fd as u64) else { continue };
        // An epoll inside an epoll is not looked into (no loops).
        if matches!(d.object, KernelObject::Epoll(_)) {
            continue;
        }
        let r = bits(&d) & (ev | POLLERR | POLLHUP) & !(EPOLLET | EPOLLONESHOT);
        if r != 0 {
            out.push((r, data));
            if ev & EPOLLONESHOT != 0 {
                fired.push(fd);
            }
        }
    }
    if consume && !fired.is_empty() {
        let mut t = EPOLLS.lock();
        if let Some(set) = t.get_mut(id as usize).and_then(Option::as_mut) {
            for fd in fired {
                if let Some(e) = set.get_mut(&fd) {
                    e.0 = 0;
                }
            }
        }
    }
    out
}

fn do_epoll_wait(epfd: u64, events: u64, max: u64, timeout_ns: Option<u64>) -> R {
    if max == 0 || max > 4096 {
        return Err(EINVAL);
    }
    let id = epoll_id(epfd)?;
    let end = deadline(timeout_ns);
    loop {
        let ready = ready_events(id, max as usize, true);
        if !ready.is_empty() || tick(end)? {
            let mut b = Vec::with_capacity(ready.len() * 12);
            for (ev, data) in &ready {
                b.extend_from_slice(&ev.to_le_bytes());
                b.extend_from_slice(&data.to_le_bytes());
            }
            copy_out(events, &b)?;
            return Ok(ready.len() as u64);
        }
    }
}

fn ms(timeout: u64) -> Option<u64> {
    let t = timeout as i32;
    (t >= 0).then(|| t as u64 * 1_000_000)
}

pub fn epoll_wait(epfd: u64, events: u64, max: u64, timeout: u64) -> R {
    do_epoll_wait(epfd, events, max, ms(timeout))
}

pub fn epoll_pwait(epfd: u64, events: u64, max: u64, timeout: u64, mask: u64, size: u64) -> R {
    let mask = read_mask(mask, size)?;
    with_mask(mask, || do_epoll_wait(epfd, events, max, ms(timeout)))
}

pub fn epoll_pwait2(epfd: u64, events: u64, max: u64, ts: u64, mask: u64, size: u64) -> R {
    let timeout = timespec_ns(ts)?;
    let mask = read_mask(mask, size)?;
    with_mask(mask, || do_epoll_wait(epfd, events, max, timeout))
}

// ---- ioctl on other descriptors --------------------------------------------

/// `ioctl` for everything but terminals: `FIONBIO`, `FIOCLEX`,
/// `FIONCLEX`, and `FIONREAD` on pipes and eventfds.
pub fn ioctl_other(fd: u64, d: &Desc, request: u64, arg: u64) -> R {
    const FIONREAD: u64 = 0x541B;
    const FIONBIO: u64 = 0x5421;
    const FIONCLEX: u64 = 0x5450;
    const FIOCLEX: u64 = 0x5451;
    match request {
        FIONBIO => {
            let on = copy_in(arg, 4)?.iter().any(|&b| b != 0);
            with_linux(|l| {
                let d = l.fds.get_mut(fd as i32).map_err(fd_err)?;
                if on {
                    d.flags |= o::NONBLOCK;
                } else {
                    d.flags &= !o::NONBLOCK;
                }
                Ok(0)
            })?
        }
        FIOCLEX | FIONCLEX => with_linux(|l| {
            l.fds
                .set_cloexec(fd as i32, request == FIOCLEX)
                .map(|()| 0)
                .map_err(fd_err)
        })?,
        FIONREAD => {
            let n = match d.object {
                KernelObject::Pipe(id) => crate::pipe::len(id).unwrap_or(0) as u32,
                _ => return Err(ENOTTY),
            };
            copy_out(arg, &n.to_le_bytes())?;
            Ok(0)
        }
        _ => Err(ENOTTY),
    }
}
