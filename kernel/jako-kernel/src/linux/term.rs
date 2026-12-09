// SPDX-License-Identifier: GPL-2.0-only
//! Terminals for Linux processes (M9d, ADR-0046): pseudo-terminals,
//! sessions, process groups, controlling terminals, and the tty ioctls.
//!
//! - `/dev/ptmx` opens a new pty's master; `/dev/pts/N` its slave, once
//!   unlocked (`TIOCSPTLCK`). `/dev/tty` is the caller's controlling
//!   terminal.
//! - The line discipline is the portable `jako_linux::tty`; this module
//!   moves bytes in and out of it and posts the signals it raises (`^C`,
//!   `^\`, `^Z`) to the terminal's foreground process group, and
//!   `SIGWINCH` when the window size changes.
//! - An end is alive while a live process holds a descriptor for it (as
//!   for pipes): with the master gone, the slave reads end of file and
//!   writes fail with `EIO`; with every slave closed after one was
//!   opened, the master reads `EIO` and polls `POLLHUP`.
//! - Waits poll the state once per scheduler tick (1 ms) and end with
//!   `EINTR` on a signal.
//!
//! Not yet: `SIGTTIN`/`SIGTTOU` for background groups, `SIGHUP` when a
//! session leader exits, orphaned-group rules, undo of pty state.

use super::*;
use crate::arch::sync::IrqSpinLock;
use jako_linux::tty::{Ready, TERMIOS_SIZE, Termios, Tty, Winsize};

const SIGWINCH: u32 = 28;

#[derive(Debug)]
struct Pty {
    tty: Tty,
    /// `c_ispeed`/`c_ospeed` of `struct termios2` (kept, not used).
    speeds: [u8; 8],
    locked: bool,
    /// The session it is the controlling terminal of (0: none).
    session: u64,
    /// The foreground process group.
    fg: u64,
    /// A slave has been opened (before that the master doesn't hang up).
    slave_opened: bool,
    /// A terminal app's pipe told when output arrives for the master and
    /// when the program's side closes (U5).
    notify: Option<crate::pipe::PipeId>,
    /// The hang-up was told.
    hung_told: bool,
}

static PTYS: IrqSpinLock<Vec<Option<Pty>>> = IrqSpinLock::new(Vec::new());

fn with_pty<T>(id: u32, f: impl FnOnce(&mut Pty) -> T) -> Result<T, i32> {
    PTYS.lock()
        .get_mut(id as usize)
        .and_then(Option::as_mut)
        .map(f)
        .ok_or(EIO)
}

fn end_held(id: u32, master: bool) -> bool {
    let object = KernelObject::Pty { id, master };
    // A Linux descriptor, or a native handle (a terminal app's master, a
    // native program's console, U5).
    exec::any_desc(|d| d.object == object) || proc::any_handle(&object)
}

/// `makedev(major, minor)` as Linux encodes `st_rdev`.
pub fn makedev(major: u64, minor: u64) -> u64 {
    ((major & 0xFFFF_F000) << 32)
        | ((major & 0xFFF) << 8)
        | ((minor & 0xFFFF_FF00) << 12)
        | (minor & 0xFF)
}

/// What `fstat` says about an end.
pub fn stat(id: u32, master: bool) -> abi::Stat {
    abi::Stat {
        dev: DEV_SYNTH,
        ino: 0x1000 + u64::from(id) * 2 + u64::from(master),
        nlink: 1,
        mode: abi::mode::CHR | if master { 0o666 } else { 0o620 },
        rdev: if master {
            makedev(5, 2)
        } else {
            makedev(136, u64::from(id))
        },
        blksize: 1024,
        ..abi::Stat::default()
    }
}

// ---- Sessions and process groups -------------------------------------------

/// The group state of thread group `tgid`.
pub fn group_of(tgid: u64) -> Option<alloc::sync::Arc<IrqSpinLock<Linux>>> {
    let t = proc::thread_of(tgid)?;
    proc::with_process(t, |p| p.linux.as_ref().map(|t| t.group.clone())).flatten()
}

fn me() -> u64 {
    proc::with_current(|p| p.tgid).unwrap_or(0)
}

/// `(pgid, sid)` of a group whose thread group is `tgid` (0 stands for the
/// group's own id).
pub fn ids(l: &Linux, tgid: u64) -> (u64, u64) {
    let or = |v: u64| if v == 0 { tgid } else { v };
    (or(l.pgid), or(l.sid))
}

/// Live thread groups (by leader id) in process group `pgid`.
pub fn members(pgid: u64) -> Vec<u64> {
    let mut groups: Vec<(u64, alloc::sync::Arc<IrqSpinLock<Linux>>)> = Vec::new();
    proc::for_each_process(|p| {
        if p.exit.is_none()
            && p.pid == p.tgid
            && let Some(t) = p.linux.as_ref()
        {
            groups.push((p.tgid, t.group.clone()));
        }
    });
    groups
        .into_iter()
        .filter(|(tgid, g)| ids(&g.lock(), *tgid).0 == pgid)
        .map(|(t, _)| t)
        .collect()
}

/// Post `sig` to every process of group `pgid`. False if it has none.
pub fn signal_group(pgid: u64, sig: u32) -> bool {
    let m = members(pgid);
    let from = me() as u32;
    for &t in &m {
        sig::post_to_group(t, sig, from);
    }
    !m.is_empty()
}

pub fn getpgid(pid: u64) -> R {
    let t = if pid == 0 { me() } else { pid };
    let g = group_of(t).ok_or(ESRCH)?;
    Ok(ids(&g.lock(), t).0)
}

pub fn getsid(pid: u64) -> R {
    let t = if pid == 0 { me() } else { pid };
    let g = group_of(t).ok_or(ESRCH)?;
    Ok(ids(&g.lock(), t).1)
}

pub fn setpgid(pid: u64, pgid: u64) -> R {
    let me = me();
    let target = if pid == 0 { me } else { pid };
    let pgid = if pgid == 0 { target } else { pgid };
    if target != me {
        let child = proc::thread_of(target)
            .and_then(|t| proc::with_process(t, |p| p.ppid == me))
            .unwrap_or(false);
        if !child {
            return Err(ESRCH);
        }
    }
    let my_sid = with_linux(|l| ids(l, me).1)?;
    let g = group_of(target).ok_or(ESRCH)?;
    let mut l = g.lock();
    let (_, sid) = ids(&l, target);
    if sid != my_sid || sid == target {
        // Another session, or a session leader.
        return Err(EPERM);
    }
    l.pgid = pgid;
    Ok(0)
}

pub fn setsid() -> R {
    let me = me();
    with_linux(|l| {
        if ids(l, me).0 == me {
            return Err(EPERM);
        }
        l.pgid = me;
        l.sid = me;
        l.ctty = None;
        Ok(me)
    })?
}

// ---- Opening ---------------------------------------------------------------

/// A path the terminal layer serves itself.
pub enum Special {
    /// `/dev/ptmx`
    Ptmx,
    /// `/dev/pts/N`
    Pts(u32),
    /// `/dev/tty`
    Tty,
}

/// Whether `path` (normalized) is one of the terminal devices.
pub fn special(path: &str) -> Option<Special> {
    match path {
        "/dev/ptmx" | "/dev/pts/ptmx" => Some(Special::Ptmx),
        "/dev/tty" => Some(Special::Tty),
        _ => path
            .strip_prefix("/dev/pts/")
            .and_then(|n| n.parse().ok())
            .map(Special::Pts),
    }
}

fn install(object: KernelObject, flags: u64, path: String) -> R {
    let d = Desc {
        object,
        flags: flags & (o::ACCMODE | o::NONBLOCK),
        pos: 0,
        path,
    };
    let fd = with_linux(|l| l.fds.open(d, flags & o::CLOEXEC != 0).map_err(fd_err))??;
    Ok(fd as u64)
}

/// Open a terminal device.
pub fn open(s: Special, flags: u64) -> R {
    match s {
        Special::Ptmx => {
            let id = create(true);
            install(
                KernelObject::Pty { id, master: true },
                flags,
                String::from("/dev/ptmx"),
            )
        }
        Special::Pts(id) => open_slave(id, flags),
        Special::Tty => {
            let ctty = with_linux(|l| l.ctty)?.ok_or(ENXIO)?;
            open_slave(ctty, flags | o::NOCTTY)
        }
    }
}

/// A new pty, `locked` as `/dev/ptmx` leaves it (until `TIOCSPTLCK`) or
/// not. Returns its number.
fn create(locked: bool) -> u32 {
    // A slot whose ends nobody holds is reused.
    let used: Vec<usize> = PTYS
        .lock()
        .iter()
        .enumerate()
        .filter(|(_, p)| p.is_some())
        .map(|(i, _)| i)
        .collect();
    let reuse = used
        .into_iter()
        .find(|&i| !end_held(i as u32, true) && !end_held(i as u32, false));
    let pty = Pty {
        tty: Tty::new(),
        speeds: [0x00, 0x96, 0, 0, 0x00, 0x96, 0, 0],
        locked,
        session: 0,
        fg: 0,
        slave_opened: false,
        notify: None,
        hung_told: false,
    };
    let mut t = PTYS.lock();
    match reuse {
        Some(i) => {
            if let Some(slot) = t.get_mut(i) {
                *slot = Some(pty);
            }
            i as u32
        }
        None => {
            t.push(Some(pty));
            (t.len() - 1) as u32
        }
    }
}

// ---- For terminal apps (U5) ------------------------------------------------

/// A new pty for a terminal app, `cols` x `rows`, its slave ready to be
/// opened. `notify` gets [`jako_abi::keys::PTY_READY`] when output
/// arrives for an empty master and when the program's side closes.
pub fn create_for_app(cols: u16, rows: u16, notify: crate::pipe::PipeId) -> u32 {
    let id = create(false);
    let _ = with_pty(id, |p| {
        p.tty.winsize = Winsize {
            rows,
            cols,
            ..Winsize::default()
        };
        p.notify = Some(notify);
    });
    id
}

fn tell(pipe: Option<crate::pipe::PipeId>) {
    if let Some(pipe) = pipe {
        let _ = crate::pipe::write(pipe, &jako_abi::keys::PTY_READY.to_le_bytes());
    }
}

/// After a process exited: tell terminal apps whose program side is now
/// closed (U5).
pub fn hangups() {
    let watched: Vec<u32> = PTYS
        .lock()
        .iter()
        .enumerate()
        .filter(|(_, p)| {
            p.as_ref()
                .is_some_and(|p| p.notify.is_some() && p.slave_opened && !p.hung_told)
        })
        .map(|(i, _)| i as u32)
        .collect();
    for id in watched {
        if !end_held(id, false) {
            let pipe = with_pty(id, |p| {
                p.hung_told = true;
                p.notify
            })
            .ok()
            .flatten();
            tell(pipe);
        }
    }
}

/// Make the process `pid` (about to start on pty `id`) its session leader
/// and foreground group: what `setsid` and opening the slave would do.
pub fn bind(id: u32, pid: u64) {
    let _ = with_pty(id, |p| {
        p.session = pid;
        p.fg = pid;
        p.slave_opened = true;
    });
}

/// Change pty `id`'s window size; its foreground group gets `SIGWINCH`.
pub fn set_size(id: u32, cols: u16, rows: u16) -> Result<(), i32> {
    let (changed, fg) = with_pty(id, |p| {
        let w = Winsize {
            rows,
            cols,
            ..p.tty.winsize
        };
        let c = p.tty.winsize != w;
        p.tty.winsize = w;
        (c, p.fg)
    })?;
    if changed && fg != 0 {
        signal_group(fg, SIGWINCH);
    }
    Ok(())
}

fn open_slave(id: u32, flags: u64) -> R {
    let ok = with_pty(id, |p| {
        if p.locked {
            return false;
        }
        p.slave_opened = true;
        true
    })
    .map_err(|_| ENOENT)?;
    if !ok {
        return Err(EIO);
    }
    let fd = install(
        KernelObject::Pty { id, master: false },
        flags,
        alloc::format!("/dev/pts/{id}"),
    )?;
    if flags & o::NOCTTY == 0 {
        // A session leader without a terminal gets this one.
        let _ = make_ctty(id, false);
    }
    Ok(fd)
}

/// Make pty `id` the caller's controlling terminal (`TIOCSCTTY`).
fn make_ctty(id: u32, explicit: bool) -> R {
    let me = me();
    let (pgid, sid, has) = with_linux(|l| {
        let (p, s) = ids(l, me);
        (p, s, l.ctty.is_some())
    })?;
    if sid != me || has {
        return if explicit && has { Ok(0) } else { Err(EPERM) };
    }
    let taken = with_pty(id, |p| {
        if p.session != 0 && p.session != sid && !explicit {
            return false;
        }
        p.session = sid;
        p.fg = pgid;
        true
    })?;
    if !taken {
        return Err(EPERM);
    }
    with_linux(|l| l.ctty = Some(id))?;
    Ok(0)
}

// ---- Reading and writing ---------------------------------------------------

fn wait_tick(nonblock: bool) -> Result<(), i32> {
    if nonblock {
        return Err(EAGAIN);
    }
    if sig::signal_pending() {
        return Err(EINTR);
    }
    proc::poll_wait();
    Ok(())
}

pub fn read(id: u32, master: bool, flags: u64, buf: &mut [u8]) -> R {
    let nonblock = flags & o::NONBLOCK != 0;
    if master {
        loop {
            let got = with_pty(id, |p| {
                (p.tty.master_pending() > 0).then(|| p.tty.master_read(buf.len()))
            })?;
            if let Some(b) = got {
                buf[..b.len()].copy_from_slice(&b);
                return Ok(b.len() as u64);
            }
            let opened = with_pty(id, |p| p.slave_opened)?;
            if opened && !end_held(id, false) {
                return Err(EIO);
            }
            wait_tick(nonblock)?;
        }
    }
    let mut deadline: Option<u64> = None;
    loop {
        let step = with_pty(id, |p| match p.tty.read_ready(buf.len()) {
            Ready::Now(k) => Ok(p.tty.read(k)),
            Ready::Wait { timeout_ds } => Err(timeout_ds),
        })?;
        match step {
            Ok(b) => {
                buf[..b.len()].copy_from_slice(&b);
                return Ok(b.len() as u64);
            }
            Err(ds) => {
                if !end_held(id, true) {
                    return Ok(0);
                }
                if ds > 0 {
                    let now = arch::timer::now_ns();
                    let d = *deadline.get_or_insert(now + u64::from(ds) * 100_000_000);
                    if now >= d {
                        let b = with_pty(id, |p| p.tty.read(buf.len()))?;
                        buf[..b.len()].copy_from_slice(&b);
                        return Ok(b.len() as u64);
                    }
                }
                wait_tick(nonblock)?;
            }
        }
    }
}

pub fn write(id: u32, master: bool, flags: u64, data: &[u8]) -> R {
    let nonblock = flags & o::NONBLOCK != 0;
    if data.is_empty() {
        return Ok(0);
    }
    loop {
        if master {
            let done = with_pty(id, |p| {
                let room = p.tty.input_room();
                (room > 0).then(|| {
                    let n = room.min(data.len());
                    let before = p.tty.master_pending();
                    let raised = p.tty.input(&data[..n]);
                    // Echo is output for the master too.
                    let wake = (before == 0 && p.tty.master_pending() > 0)
                        .then_some(p.notify)
                        .flatten();
                    (n, raised, p.fg, wake)
                })
            })?;
            if let Some((n, raised, fg, wake)) = done {
                tell(wake);
                for r in raised {
                    signal_group(fg, r.signal());
                }
                return Ok(n as u64);
            }
        } else {
            if !end_held(id, true) {
                return Err(EIO);
            }
            let (n, wake) = with_pty(id, |p| {
                let before = p.tty.master_pending();
                let n = p.tty.output(data);
                let wake = (before == 0 && p.tty.master_pending() > 0)
                    .then_some(p.notify)
                    .flatten();
                (n, wake)
            })?;
            tell(wake);
            if n > 0 {
                return Ok(n as u64);
            }
        }
        wait_tick(nonblock)?;
    }
}

/// `poll` bits for an end.
pub fn poll_bits(id: u32, master: bool) -> u32 {
    use super::poll::{POLLHUP, POLLIN, POLLOUT};
    let Ok((inp, out, opened)) = with_pty(id, |p| {
        if master {
            (
                p.tty.master_pending() > 0,
                p.tty.input_room() > 0,
                p.slave_opened,
            )
        } else {
            (p.tty.readable(), p.tty.output_room() >= 2, true)
        }
    }) else {
        return POLLHUP;
    };
    let mut bits = 0;
    if inp {
        bits |= POLLIN;
    }
    if out {
        bits |= POLLOUT;
    }
    let hung = if master {
        opened && !end_held(id, false)
    } else {
        !end_held(id, true)
    };
    if hung {
        bits |= POLLHUP;
        if !master {
            bits |= POLLIN;
        }
    }
    bits
}

// ---- ioctl -----------------------------------------------------------------

mod req {
    pub const TCGETS: u64 = 0x5401;
    pub const TCSETS: u64 = 0x5402;
    pub const TCSETSW: u64 = 0x5403;
    pub const TCSETSF: u64 = 0x5404;
    pub const TCSBRK: u64 = 0x5409;
    pub const TCXONC: u64 = 0x540A;
    pub const TCFLSH: u64 = 0x540B;
    pub const TIOCSCTTY: u64 = 0x540E;
    pub const TIOCGPGRP: u64 = 0x540F;
    pub const TIOCSPGRP: u64 = 0x5410;
    pub const TIOCOUTQ: u64 = 0x5411;
    pub const TIOCGWINSZ: u64 = 0x5413;
    pub const TIOCSWINSZ: u64 = 0x5414;
    pub const FIONREAD: u64 = 0x541B;
    pub const TIOCNOTTY: u64 = 0x5422;
    pub const TCSBRKP: u64 = 0x5425;
    pub const TIOCGSID: u64 = 0x5429;
    pub const TCGETS2: u64 = 0x802C_542A;
    pub const TCSETS2: u64 = 0x402C_542B;
    pub const TCSETSW2: u64 = 0x402C_542C;
    pub const TCSETSF2: u64 = 0x402C_542D;
    pub const TIOCGPTN: u64 = 0x8004_5430;
    pub const TIOCSPTLCK: u64 = 0x4004_5431;
    pub const TIOCGPTPEER: u64 = 0x5441;
}

fn read_u32(p: u64) -> Result<u32, i32> {
    let b = copy_in(p, 4)?;
    Ok(u32::from_le_bytes(
        b.get(..4).and_then(|x| x.try_into().ok()).ok_or(EFAULT)?,
    ))
}

/// An ioctl on pty end `id`.
pub fn ioctl(id: u32, master: bool, request: u64, arg: u64) -> R {
    use req::*;
    match request {
        TCGETS => {
            let t = with_pty(id, |p| p.tty.termios)?;
            copy_out(arg, &t.encode())?;
            Ok(0)
        }
        TCGETS2 => {
            let (t, sp) = with_pty(id, |p| (p.tty.termios, p.speeds))?;
            let mut b = t.encode().to_vec();
            b.extend_from_slice(&sp);
            copy_out(arg, &b)?;
            Ok(0)
        }
        TCSETS | TCSETSW | TCSETSF | TCSETS2 | TCSETSW2 | TCSETSF2 => {
            let two = matches!(request, TCSETS2 | TCSETSW2 | TCSETSF2);
            let b = copy_in(arg, if two { TERMIOS_SIZE + 8 } else { TERMIOS_SIZE })?;
            let t = Termios::decode(&b).ok_or(EFAULT)?;
            with_pty(id, |p| {
                if matches!(request, TCSETSF | TCSETSF2) {
                    p.tty.flush_input();
                }
                if two && let Some(sp) = b.get(TERMIOS_SIZE..TERMIOS_SIZE + 8) {
                    p.speeds.copy_from_slice(sp);
                }
                p.tty.set_termios(t);
            })?;
            Ok(0)
        }
        TIOCGWINSZ => {
            let w = with_pty(id, |p| p.tty.winsize)?;
            copy_out(arg, &w.encode())?;
            Ok(0)
        }
        TIOCSWINSZ => {
            let w = Winsize::decode(&copy_in(arg, 8)?).ok_or(EFAULT)?;
            let (changed, fg) = with_pty(id, |p| {
                let c = p.tty.winsize != w;
                p.tty.winsize = w;
                (c, p.fg)
            })?;
            if changed && fg != 0 {
                signal_group(fg, SIGWINCH);
            }
            Ok(0)
        }
        TIOCGPGRP => {
            let fg = with_pty(id, |p| p.fg)?;
            copy_out(arg, &(fg as u32).to_le_bytes())?;
            Ok(0)
        }
        TIOCSPGRP => {
            let pg = u64::from(read_u32(arg)?);
            if members(pg).is_empty() {
                return Err(EPERM);
            }
            with_pty(id, |p| p.fg = pg)?;
            Ok(0)
        }
        TIOCGSID => {
            let s = with_pty(id, |p| p.session)?;
            if s == 0 {
                return Err(ENOTTY);
            }
            copy_out(arg, &(s as u32).to_le_bytes())?;
            Ok(0)
        }
        TIOCSCTTY => make_ctty(id, true),
        TIOCNOTTY => {
            with_linux(|l| {
                if l.ctty == Some(id) {
                    l.ctty = None;
                }
            })?;
            Ok(0)
        }
        FIONREAD | TIOCOUTQ => {
            let n = with_pty(id, |p| {
                if (request == FIONREAD) == master {
                    p.tty.master_pending()
                } else if request == FIONREAD {
                    p.tty.slave_pending()
                } else {
                    0
                }
            })?;
            copy_out(arg, &(n as u32).to_le_bytes())?;
            Ok(0)
        }
        TCFLSH => {
            with_pty(id, |p| {
                if arg == 0 || arg == 2 {
                    p.tty.flush_input();
                }
                if arg == 1 || arg == 2 {
                    p.tty.flush_output();
                }
            })?;
            Ok(0)
        }
        TCSBRK | TCSBRKP | TCXONC => Ok(0),
        TIOCGPTN if master => {
            copy_out(arg, &id.to_le_bytes())?;
            Ok(0)
        }
        TIOCSPTLCK if master => {
            let lock = read_u32(arg)? != 0;
            with_pty(id, |p| p.locked = lock)?;
            Ok(0)
        }
        TIOCGPTPEER if master => open_slave(id, arg),
        _ => Err(ENOTTY),
    }
}
