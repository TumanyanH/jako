// SPDX-License-Identifier: GPL-2.0-only
//! System call handlers (the reference is `docs/SYSCALLS.md`).
//!
//! Every handler follows the same rules:
//! - look up the handle and require its rights;
//! - bound every length;
//! - touch user memory only through `copy_from_user` / `copy_to_user`, which
//!   enforce the user's own page permissions.
//!
//! Errors are `jako_abi::Errno`; the caller encodes them as `-(errno)`.

use crate::arch;
use crate::arch::mm::space::{AddressSpace, UserPerms};
use crate::proc::{self, KernelObject};
use crate::spec;
use crate::vfs::{self, Node};
use alloc::vec;
use alloc::vec::Vec;
use jako_abi::{ClockId, DirEntryHeader, Errno, FileKind, Handle, Rights, Stat, open_flags, sys};
use jako_core::cap::CapError;
use jako_fs::MAX_PATH;
use jako_intent_graph::OpKind;

/// Largest single read or write; bigger requests are served partially.
const MAX_IO: usize = 64 * 1024;
/// Largest `random` request.
const MAX_RANDOM: usize = 4096;
/// Per-process limit for `map_anon` memory (256 MiB).
const MAX_HEAP: u64 = 256 * 1024 * 1024;

fn cap_err(e: CapError) -> Errno {
    match e {
        CapError::BadHandle => Errno::BadHandle,
        CapError::Perm | CapError::Escalation => Errno::Perm,
        CapError::Full => Errno::NoMem,
    }
}

fn handle(raw: u64) -> Result<Handle, Errno> {
    u32::try_from(raw).map(Handle).map_err(|_| Errno::BadHandle)
}

fn len(raw: u64, max: usize) -> Result<usize, Errno> {
    usize::try_from(raw)
        .map(|l| l.min(max))
        .map_err(|_| Errno::Inval)
}

fn space() -> Result<AddressSpace, Errno> {
    proc::with_current(|p| p.space.clone()).ok_or(Errno::Inval)
}

/// Clone the object behind `h` after checking `rights`.
fn object(h: u64, rights: Rights) -> Result<KernelObject, Errno> {
    let h = handle(h)?;
    proc::with_current(|p| p.handles.get(h, rights).cloned().map_err(cap_err))
        .ok_or(Errno::Inval)?
}

fn copy_in(ptr: u64, n: usize) -> Result<Vec<u8>, Errno> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(n).map_err(|_| Errno::NoMem)?;
    buf.resize(n, 0);
    space()?
        .copy_from_user(ptr, &mut buf)
        .map_err(|_| Errno::Fault)?;
    Ok(buf)
}

fn copy_out(ptr: u64, data: &[u8]) -> Result<(), Errno> {
    space()?.copy_to_user(ptr, data).map_err(|_| Errno::Fault)
}

fn path_arg(ptr: u64, raw_len: u64) -> Result<alloc::string::String, Errno> {
    let n = usize::try_from(raw_len).map_err(|_| Errno::Inval)?;
    if n > MAX_PATH {
        return Err(Errno::NameTooLong);
    }
    alloc::string::String::from_utf8(copy_in(ptr, n)?).map_err(|_| Errno::Inval)
}

/// Directory behind handle `h`, which must carry `rights`.
fn dir(h: u64, rights: Rights) -> Result<Node, Errno> {
    match object(h, rights)? {
        KernelObject::Dir(node) => Ok(node),
        _ => Err(Errno::NotDir),
    }
}

/// Move the offset of file handle `raw` by `n` bytes.
fn advance(raw: Handle, n: u64) {
    proc::with_current(|p| {
        if let Ok(KernelObject::File { offset, .. }) = p.handles.get_mut(raw, Rights::READ) {
            *offset += n;
        }
    });
}

/// Dispatch syscall `number` (except EXIT / DEBUG_PROGRESS / YIELD, handled in `proc`).
pub fn dispatch(number: u64, a: [u64; 6]) -> Result<u64, Errno> {
    match number {
        sys::WRITE => write(a[0], a[1], a[2]),
        sys::READ => read(a[0], a[1], a[2]),
        sys::OPEN => open(a[0], a[1], a[2], a[3]),
        sys::CLOSE => close(a[0]),
        sys::STAT => stat(a[0], a[1], a[2], a[3]),
        sys::FSTAT => fstat(a[0], a[1]),
        sys::READDIR => readdir(a[0], a[1], a[2], a[3]),
        sys::CLOCK => clock(a[0]),
        sys::RANDOM => random(a[0], a[1]),
        sys::MAP_ANON => map_anon(a[0]),
        sys::SEEK => seek(a[0], a[1], a[2]),
        sys::ARGS => args(a[0], a[1]),
        sys::UNLINK => unlink(a[0], a[1], a[2]),
        sys::SPEC_COUNTERS => spec_counters(a[0]),
        sys::INPUT_READ => crate::input::read().map(u64::from),
        sys::MARK => match a[0] {
            0 => {
                crate::input::mark(a[1]);
                Ok(0)
            }
            1 => {
                crate::desktop::mark(a[1]);
                Ok(0)
            }
            _ => Err(Errno::Inval),
        },
        sys::PIPE_OPEN => pipe_open(a[0], a[1]),
        sys::DISPLAY => display(a[0], a[1], a[2], a[3], a[4]),
        sys::UNDO_STATUS => undo_status(a[0], a[1], a[2]),
        sys::CFG_DIFF => cfg_diff(a[0], a[1], a[2]),
        sys::HW_REPORT => {
            let text = crate::hw::report();
            let n = len(a[1], text.len())?;
            copy_out(a[0], text.as_bytes().get(..n).unwrap_or(&[]))?;
            Ok(text.len() as u64)
        }
        sys::INSTALL => {
            let text = match a[0] {
                0 => crate::install::list(),
                1 => {
                    let mut log = alloc::string::String::new();
                    let r = crate::install::run(a[1] as usize, &mut |step| {
                        println!("jako: install: {step}");
                        log.push_str(step);
                        log.push('\n');
                    });
                    if let Err(e) = r {
                        log.push_str("error: ");
                        log.push_str(&e);
                        log.push('\n');
                    }
                    log
                }
                _ => return Err(Errno::Inval),
            };
            let n = len(a[3], text.len())?;
            copy_out(a[2], text.as_bytes().get(..n).unwrap_or(&[]))?;
            Ok(text.len() as u64)
        }
        sys::LAUNCH => launch(a[0], a[1], a[2]),
        sys::PTY_SPAWN => pty_spawn(a[0], a[1], a[2], a[3]),
        sys::PTY_SIZE => pty_size(a[0], a[1]),
        _ => Err(Errno::NoSys),
    }
}

fn write(h: u64, ptr: u64, n: u64) -> Result<u64, Errno> {
    let raw = handle(h)?;
    match object(h, Rights::WRITE)? {
        KernelObject::Console => {
            let data = copy_in(ptr, len(n, MAX_IO)?)?;
            console_out(&data);
            Ok(data.len() as u64)
        }
        KernelObject::Pipe(id) => {
            let data = copy_in(ptr, len(n, crate::pipe::CAPACITY)?)?;
            Ok(crate::pipe::write(id, &data)? as u64)
        }
        KernelObject::Display => Err(Errno::Inval),
        KernelObject::File { node, offset } => {
            let data = copy_in(ptr, len(n, MAX_IO)?)?;
            let done = vfs::write(node, offset, &data)?;
            advance(raw, done as u64);
            Ok(done as u64)
        }
        KernelObject::Dir(_) => Err(Errno::IsDir),
        // A terminal app's master, or a native program's console (U5).
        KernelObject::Pty { id, master } => {
            let data = copy_in(ptr, len(n, MAX_IO)?)?;
            Ok(crate::linux::pty_write(id, master, &data)? as u64)
        }
        // Linux-only objects (M9d) are never in a native handle table.
        KernelObject::EventFd(_) | KernelObject::Epoll(_) => Err(Errno::Inval),
    }
}

/// Write `data` to the console for the current process: serial, the
/// process's capture buffer, and undo's list of effects.
pub fn console_out(data: &[u8]) {
    arch::serial::write_bytes(data);
    proc::capture_output(data);
    // The bytes left the machine: undo can't take them back.
    if let Some(pid) = proc::with_current(|p| p.pid) {
        crate::undo::record_effect(crate::undo::EffectKind::Console, pid, data.len() as u64);
    }
}

fn read(h: u64, ptr: u64, n: u64) -> Result<u64, Errno> {
    let raw = handle(h)?;
    let (node, offset) = match object(h, Rights::READ)? {
        KernelObject::File { node, offset } => (node, offset),
        KernelObject::Pipe(id) => {
            let mut buf = vec![0u8; len(n, MAX_IO)?];
            let got = crate::pipe::read(id, &mut buf)?;
            copy_out(ptr, buf.get(..got).unwrap_or(&[]))?;
            return Ok(got as u64);
        }
        KernelObject::Dir(_) => return Err(Errno::IsDir),
        KernelObject::Pty { id, master } => {
            let mut buf = vec![0u8; len(n, MAX_IO)?];
            let got = crate::linux::pty_read(id, master, &mut buf)?;
            copy_out(ptr, buf.get(..got).unwrap_or(&[]))?;
            return Ok(got as u64);
        }
        KernelObject::Console
        | KernelObject::Display
        | KernelObject::EventFd(_)
        | KernelObject::Epoll(_) => return Err(Errno::Inval),
    };
    let mut buf = vec![0u8; len(n, MAX_IO)?];
    let got = vfs::read(node, offset, &mut buf)?;
    copy_out(ptr, buf.get(..got).unwrap_or(&[]))?;
    advance(raw, got as u64);
    Ok(got as u64)
}

/// Open `path` from directory handle `dir_h`.
///
/// - Needs `READ` on the directory, and also `WRITE` to write, create or
///   truncate (else `Perm`).
/// - A file opened for writing gets `READ | WRITE`; a directory inherits
///   the directory handle's `WRITE`; anything else gets `READ`.
fn open(dir_h: u64, path_ptr: u64, path_len: u64, flags: u64) -> Result<u64, Errno> {
    let raw = handle(dir_h)?;
    let dir = dir(dir_h, Rights::READ)?;
    let path = path_arg(path_ptr, path_len)?;
    let dir_rights =
        proc::with_current(|p| p.handles.rights(raw).map_err(cap_err)).ok_or(Errno::Inval)??;
    let writes = flags & (open_flags::WRITE | open_flags::CREATE | open_flags::TRUNCATE) != 0;
    if writes && !dir_rights.contains(Rights::WRITE) {
        return Err(Errno::Perm);
    }
    let node = vfs::open(dir, &path, flags)?;
    let (object, rights) = match vfs::kind(node)? {
        FileKind::Directory => (
            KernelObject::Dir(node),
            if node.writable() && dir_rights.contains(Rights::WRITE) {
                Rights::READ.with(Rights::WRITE)
            } else {
                Rights::READ
            },
        ),
        _ => (
            KernelObject::File { node, offset: 0 },
            if writes {
                Rights::READ.with(Rights::WRITE)
            } else {
                Rights::READ
            },
        ),
    };
    let h = proc::with_current(|p| p.handles.insert(object, rights).map_err(cap_err))
        .ok_or(Errno::Inval)??;
    let op = if writes {
        OpKind::OpenWrite
    } else {
        OpKind::Open
    };
    spec::observe(op, raw.0, dir, &path);
    Ok(u64::from(h.0))
}

fn close(h: u64) -> Result<u64, Errno> {
    let h = handle(h)?;
    proc::with_current(|p| p.handles.remove(h).map(|_| 0).map_err(cap_err)).ok_or(Errno::Inval)?
}

fn stat_of(object: &KernelObject) -> Result<Stat, Errno> {
    match object {
        KernelObject::Console | KernelObject::Display => Ok(Stat {
            kind: FileKind::CharDevice,
            ino: 0,
            size: 0,
            version: 1,
        }),
        KernelObject::Pipe(id) => Ok(Stat {
            kind: FileKind::CharDevice,
            ino: u64::from(id.0),
            size: crate::pipe::len(*id)? as u64,
            version: 1,
        }),
        KernelObject::Dir(node) | KernelObject::File { node, .. } => vfs::stat(*node, &mut ()),
        KernelObject::Pty { id, .. } => Ok(Stat {
            kind: FileKind::CharDevice,
            ino: u64::from(*id),
            size: 0,
            version: 1,
        }),
        KernelObject::EventFd(_) | KernelObject::Epoll(_) => Err(Errno::Inval),
    }
}

/// `stat` by path: served from a committed level-B branch when one
/// validates (see `spec`), and otherwise computed. The result, success or
/// error, is the same either way.
fn stat(dir_h: u64, path_ptr: u64, path_len: u64, out: u64) -> Result<u64, Errno> {
    let raw = handle(dir_h)?;
    let dir = dir(dir_h, Rights::READ)?;
    let path = path_arg(path_ptr, path_len)?;
    let result = match spec::serve_stat(raw.0, dir, &path) {
        Some(r) => r,
        None => vfs::stat_path(dir, &path, &mut ()),
    };
    spec::observe(OpKind::Stat, raw.0, dir, &path);
    copy_out(out, &result?.encode())?;
    Ok(0)
}

fn fstat(h: u64, out: u64) -> Result<u64, Errno> {
    let raw = handle(h)?;
    let object = proc::with_current(|p| {
        // Any right suffices to stat a handle you hold.
        let rights = p.handles.rights(raw).map_err(cap_err)?;
        p.handles.get(raw, rights).cloned().map_err(cap_err)
    })
    .ok_or(Errno::Inval)??;
    copy_out(out, &stat_of(&object)?.encode())?;
    Ok(0)
}

fn readdir(dir_h: u64, index: u64, out: u64, out_len: u64) -> Result<u64, Errno> {
    let dir = dir(dir_h, Rights::READ)?;
    let Some((ino, name, kind)) = vfs::readdir(dir, index)? else {
        return Ok(0);
    };
    let header = DirEntryHeader {
        ino,
        kind,
        name_len: u16::try_from(name.len()).map_err(|_| Errno::NameTooLong)?,
    };
    let total = DirEntryHeader::SIZE + name.len();
    if usize::try_from(out_len).map_err(|_| Errno::Inval)? < total {
        return Err(Errno::Range);
    }
    let mut buf = Vec::with_capacity(total);
    buf.extend_from_slice(&header.encode());
    buf.extend_from_slice(name.as_bytes());
    copy_out(out, &buf)?;
    Ok(total as u64)
}

fn seek(h: u64, offset: u64, whence: u64) -> Result<u64, Errno> {
    let raw = handle(h)?;
    let KernelObject::File { node, offset: cur } = object(h, Rights::READ)? else {
        return Err(Errno::Inval);
    };
    let size = vfs::stat(node, &mut ())?.size;
    let base = match whence {
        0 => 0i128,
        1 => i128::from(cur),
        2 => i128::from(size),
        _ => return Err(Errno::Inval),
    };
    let new = u64::try_from(base + i128::from(offset as i64)).map_err(|_| Errno::Inval)?;
    proc::with_current(|p| {
        if let Ok(KernelObject::File { offset, .. }) = p.handles.get_mut(raw, Rights::READ) {
            *offset = new;
        }
    });
    Ok(new)
}

/// The caller's own abort counters by coarse class, and nothing finer
/// (ADR-0026): no per-branch reasons, objects or times.
fn spec_counters(out: u64) -> Result<u64, Errno> {
    let domain = proc::with_current(|p| p.domain).ok_or(Errno::Inval)?;
    let mut buf = [0u8; 32];
    for (dst, v) in buf
        .as_chunks_mut::<8>()
        .0
        .iter_mut()
        .zip(spec::counters(domain))
    {
        *dst = v.to_le_bytes();
    }
    copy_out(out, &buf)?;
    Ok(0)
}

fn unlink(dir_h: u64, path_ptr: u64, path_len: u64) -> Result<u64, Errno> {
    let dir = dir(dir_h, Rights::READ.with(Rights::WRITE))?;
    let path = path_arg(path_ptr, path_len)?;
    vfs::unlink(dir, &path)?;
    Ok(0)
}

fn clock(id: u64) -> Result<u64, Errno> {
    match id {
        x if x == ClockId::Monotonic as u64 => Ok(arch::timer::now_ns()),
        x if x == ClockId::Realtime as u64 => Ok(crate::clock::realtime_ns()),
        _ => Err(Errno::Inval),
    }
}

fn random(ptr: u64, n: u64) -> Result<u64, Errno> {
    let n = usize::try_from(n).map_err(|_| Errno::Inval)?;
    if n > MAX_RANDOM {
        return Err(Errno::Inval);
    }
    let mut buf = vec![0u8; n];
    for chunk in buf.chunks_mut(8) {
        let r = crate::rng::next().to_le_bytes();
        chunk.copy_from_slice(r.get(..chunk.len()).unwrap_or(&[]));
    }
    copy_out(ptr, &buf)?;
    Ok(0)
}

fn map_anon(n: u64) -> Result<u64, Errno> {
    if n == 0 {
        return Err(Errno::Inval);
    }
    let bytes = n.checked_next_multiple_of(4096).ok_or(Errno::NoMem)?;
    let (space, addr) = proc::with_current(|p| {
        let used = p.heap_next - proc::HEAP_BASE;
        if used.saturating_add(bytes) > MAX_HEAP {
            return Err(Errno::NoMem);
        }
        let addr = p.heap_next;
        p.heap_next += bytes; // reserve the range before mapping it
        Ok((p.space.clone(), addr))
    })
    .ok_or(Errno::Inval)??;
    // On failure the range stays reserved (already-mapped pages are freed with the space).
    space
        .map_zeroed_range(addr, bytes / 4096, UserPerms::READ_WRITE)
        .map_err(|_| Errno::NoMem)?;
    Ok(addr)
}

fn args(ptr: u64, n: u64) -> Result<u64, Errno> {
    let args = proc::with_current(|p| p.args.clone()).ok_or(Errno::Inval)?;
    let n = len(n, args.len())?;
    copy_out(ptr, args.as_bytes().get(..n).unwrap_or(&[]))?;
    Ok(args.len() as u64)
}

fn pipe_open(name_ptr: u64, name_len: u64) -> Result<u64, Errno> {
    let n = usize::try_from(name_len).map_err(|_| Errno::Inval)?;
    if n > crate::pipe::MAX_NAME {
        return Err(Errno::NameTooLong);
    }
    let name = alloc::string::String::from_utf8(copy_in(name_ptr, n)?).map_err(|_| Errno::Inval)?;
    let id = crate::pipe::open(&name)?;
    let h = proc::with_current(|p| {
        p.handles
            .insert(KernelObject::Pipe(id), Rights::READ.with(Rights::WRITE))
            .map_err(cap_err)
    })
    .ok_or(Errno::Inval)??;
    Ok(u64::from(h.0))
}

fn display(h: u64, op: u64, a: u64, b: u64, c: u64) -> Result<u64, Errno> {
    let KernelObject::Display = object(h, Rights::WRITE)? else {
        return Err(Errno::Inval);
    };
    match op {
        jako_abi::display::INFO => {
            let (w, h) = crate::display::size().ok_or(Errno::NoEnt)?;
            Ok(u64::from(w) << 32 | u64::from(h))
        }
        jako_abi::display::PRESENT => crate::display::present(&space()?, a, b, c).map(|()| 0),
        jako_abi::display::VOLATILE => crate::display::set_volatile(a).map(|()| 0),
        _ => Err(Errno::Inval),
    }
}

/// `cfg diff` (M10): the caller must hold a namespace root.
fn cfg_diff(h: u64, out: u64, out_len: u64) -> Result<u64, Errno> {
    let KernelObject::Dir(node) = object(h, Rights::READ)? else {
        return Err(Errno::NotDir);
    };
    if !node.is_ns_root() {
        return Err(Errno::Perm);
    }
    let text = crate::vfs::cfg_diff_text()?;
    let n = len(out_len, text.len())?;
    copy_out(out, text.as_bytes().get(..n).unwrap_or(&[]))?;
    Ok(text.len() as u64)
}

fn launch(h: u64, app: u64, app_len: u64) -> Result<u64, Errno> {
    let KernelObject::Display = object(h, Rights::WRITE)? else {
        return Err(Errno::Inval);
    };
    let name = copy_in(app, len(app_len, 64)?)?;
    let name = core::str::from_utf8(&name).map_err(|_| Errno::Inval)?;
    crate::desktop::launch(name).map(u64::from)
}

/// Split a `pty_spawn` size into columns and rows (each at least 1).
fn pty_cells(size: u64) -> Result<(u16, u16), Errno> {
    let (cols, rows) = ((size & 0xFFFF) as u16, ((size >> 16) & 0xFFFF) as u16);
    if cols == 0 || rows == 0 || size >> 32 != 0 {
        return Err(Errno::Inval);
    }
    Ok((cols, rows))
}

fn pty_spawn(cmd: u64, cmd_len: u64, size: u64, notify: u64) -> Result<u64, Errno> {
    let (cols, rows) = pty_cells(size)?;
    let KernelObject::Pipe(notify) = object(notify, Rights::WRITE)? else {
        return Err(Errno::Inval);
    };
    let cmd = copy_in(cmd, len(cmd_len, 4096)?)?;
    let cmd = core::str::from_utf8(&cmd).map_err(|_| Errno::Inval)?;
    let (path, args) = cmd.trim().split_once(' ').unwrap_or((cmd.trim(), ""));
    if path.is_empty() {
        return Err(Errno::Inval);
    }
    // Take the master first: a program that writes at once must find it.
    let id = crate::linux::pty_create(cols, rows, notify);
    let master = KernelObject::Pty { id, master: true };
    let h = proc::with_current(|p| {
        p.handles
            .insert(master, Rights::READ.with(Rights::WRITE))
            .map_err(cap_err)
    })
    .ok_or(Errno::Inval)??;
    // Its programs join the caller's session.
    let session = proc::with_current(|p| p.session).ok_or(Errno::Inval)?;
    let before = proc::default_session();
    proc::set_default_session(session);
    let r = crate::linux::spawn_on_pty(id, path, args, jako_core::sched::Class::Normal);
    proc::set_default_session(before);
    if let Err(e) = r {
        let _ = proc::with_current(|p| p.handles.remove(h));
        return Err(match e {
            proc::SpawnError::NotFound => Errno::NoEnt,
            _ => Errno::NoMem,
        });
    }
    Ok(u64::from(h.0))
}

fn pty_size(h: u64, size: u64) -> Result<u64, Errno> {
    let KernelObject::Pty { id, master: true } = object(h, Rights::WRITE)? else {
        return Err(Errno::Inval);
    };
    let (cols, rows) = pty_cells(size)?;
    crate::linux::pty_resize(id, cols, rows)?;
    Ok(0)
}

fn undo_status(h: u64, out: u64, out_len: u64) -> Result<u64, Errno> {
    let KernelObject::Display = object(h, Rights::WRITE)? else {
        return Err(Errno::Inval);
    };
    let text = alloc::format!(
        "{}{}",
        crate::upgrade::status_text(),
        crate::undo::status_text()
    );
    let n = len(out_len, text.len())?;
    copy_out(out, text.as_bytes().get(..n).unwrap_or(&[]))?;
    Ok(text.len() as u64)
}
