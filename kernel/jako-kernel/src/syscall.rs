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
use core::sync::atomic::{AtomicU64, Ordering};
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
        _ => Err(Errno::NoSys),
    }
}

fn write(h: u64, ptr: u64, n: u64) -> Result<u64, Errno> {
    let raw = handle(h)?;
    match object(h, Rights::WRITE)? {
        KernelObject::Console => {
            let data = copy_in(ptr, len(n, MAX_IO)?)?;
            arch::serial::write_bytes(&data);
            proc::capture_output(&data);
            Ok(data.len() as u64)
        }
        KernelObject::File { node, offset } => {
            let data = copy_in(ptr, len(n, MAX_IO)?)?;
            let done = vfs::write(node, offset, &data)?;
            advance(raw, done as u64);
            Ok(done as u64)
        }
        KernelObject::Dir(_) => Err(Errno::IsDir),
    }
}

fn read(h: u64, ptr: u64, n: u64) -> Result<u64, Errno> {
    let raw = handle(h)?;
    let KernelObject::File { node, offset } = object(h, Rights::READ)? else {
        return Err(Errno::IsDir);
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
        KernelObject::Console => Ok(Stat {
            kind: FileKind::CharDevice,
            ino: 0,
            size: 0,
            version: 1,
        }),
        KernelObject::Dir(node) | KernelObject::File { node, .. } => vfs::stat(*node, &mut ()),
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
        x if x == ClockId::Monotonic as u64 || x == ClockId::Realtime as u64 => {
            Ok(arch::timer::now_ns())
        }
        _ => Err(Errno::Inval),
    }
}

/// Kernel PRNG: splitmix64 over a counter mixed with the TSC.
/// NOT cryptographically secure (no hardware entropy source yet).
static RNG: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

fn next_random() -> u64 {
    let mut z = RNG.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed) ^ arch::cpu::rdtsc();
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn random(ptr: u64, n: u64) -> Result<u64, Errno> {
    let n = usize::try_from(n).map_err(|_| Errno::Inval)?;
    if n > MAX_RANDOM {
        return Err(Errno::Inval);
    }
    let mut buf = vec![0u8; n];
    for chunk in buf.chunks_mut(8) {
        let r = next_random().to_le_bytes();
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
