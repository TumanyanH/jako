// SPDX-License-Identifier: GPL-2.0-only
//! WASI preview 1 (`wasi_snapshot_preview1`) on top of [`Platform`].
//!
//! The file-descriptor table maps WASI fds onto Jako handles:
//! - fd 0: stdin (always empty);
//! - fds 1 and 2: the console;
//! - fd 3: the root directory, pre-opened as `/` (read-only);
//! - fd 4: the writable `/tmp`, pre-opened as `/tmp`. WASI libc picks the
//!   longest matching pre-open, so `/tmp/...` paths go through it.
//!
//! Guest memory is accessed only through bounds-checked slices. A bad
//! pointer yields `EFAULT`, never a host fault.

use crate::{Host, Platform};
use alloc::string::String;
use alloc::vec::Vec;
use jako_abi::{ClockId, Errno, FileKind, Handle, handles, open_flags};
use wasmi::{Caller, Error, Extern, FuncType, Linker, Memory, Val};

/// Import module name for WASI preview 1.
pub const WASI_MODULE: &str = "wasi_snapshot_preview1";
/// Import module name for Jako's own calls (M7):
/// - `input_read() -> i32`: the next scripted key's code (blocks), or -1
///   when the script is done, or `-errno`;
/// - `mark(kind: i32, value: i64) -> i32`: kind 0 = the current step is
///   rendered, with a checksum. 0 or a WASI errno.
pub const JAKO_MODULE: &str = "jako";

/// Functions of [`JAKO_MODULE`].
pub(crate) const JAKO_IMPLEMENTED: &[&str] = &["input_read", "mark"];

pub(crate) fn add_jako_to_linker<P: Platform + 'static>(
    linker: &mut Linker<Host<P>>,
) -> Result<(), wasmi::errors::LinkerError> {
    linker.func_wrap(
        JAKO_MODULE,
        "input_read",
        |mut c: Caller<'_, Host<P>>| -> i32 {
            match c.data_mut().platform.input_read() {
                Ok(code) => i32::from(code),
                Err(Errno::NoEnt) => -1,
                Err(e) => -i32::from(wasi_errno(e)),
            }
        },
    )?;
    linker.func_wrap(
        JAKO_MODULE,
        "mark",
        |mut c: Caller<'_, Host<P>>, kind: i32, value: i64| -> i32 {
            let kind = u64::try_from(kind).unwrap_or(u64::MAX);
            match c.data_mut().platform.mark(kind, value as u64) {
                Ok(()) => 0,
                Err(e) => i32::from(wasi_errno(e)),
            }
        },
    )?;
    Ok(())
}

// WASI errno values (wasi_snapshot_preview1 `errno`).
const ESUCCESS: u16 = 0;
const EAGAIN: u16 = 6;
const EBADF: u16 = 8;
const EDQUOT: u16 = 19;
const EFAULT: u16 = 21;
const EINVAL: u16 = 28;
const EISDIR: u16 = 31;
const ENAMETOOLONG: u16 = 37;
const ENOENT: u16 = 44;
const EEXIST: u16 = 20;
const ENOMEM: u16 = 48;
const ENOSPC: u16 = 51;
const ENOSYS: u16 = 52;
const ENOTSUP: u16 = 58;
const ENOTDIR: u16 = 54;
const ENOTEMPTY: u16 = 55;
const EPERM: u16 = 63;
const ERANGE: u16 = 68;
const EROFS: u16 = 69;
const ENOTCAPABLE: u16 = 76;
const ELOOP: u16 = 32;

/// Map a Jako errno to the WASI errno a module sees.
pub fn wasi_errno(e: Errno) -> u16 {
    match e {
        Errno::NoSys => ENOSYS,
        Errno::Inval => EINVAL,
        Errno::Fault => EFAULT,
        Errno::NoMem => ENOMEM,
        Errno::Perm => EPERM,
        Errno::BadHandle => EBADF,
        Errno::OutOfQuota => EDQUOT,
        Errno::NoEnt => ENOENT,
        Errno::NotDir => ENOTDIR,
        Errno::IsDir => EISDIR,
        Errno::ReadOnly => EROFS,
        Errno::NameTooLong => ENAMETOOLONG,
        Errno::NotCapable => ENOTCAPABLE,
        Errno::Range => ERANGE,
        Errno::Exist => EEXIST,
        Errno::NotEmpty => ENOTEMPTY,
        Errno::NoSpace => ENOSPC,
        Errno::Again => EAGAIN,
        Errno::Loop => ELOOP,
    }
}

type WasiResult<T> = Result<T, u16>;

// WASI filetype values.
const FT_CHAR: u8 = 2;
const FT_DIR: u8 = 3;
const FT_REG: u8 = 4;
const FT_SYMLINK: u8 = 7;

fn filetype(kind: FileKind) -> u8 {
    match kind {
        FileKind::Regular => FT_REG,
        FileKind::Directory => FT_DIR,
        FileKind::CharDevice => FT_CHAR,
        FileKind::Symlink => FT_SYMLINK,
    }
}

// WASI `oflags` and `rights` bits used by `path_open`.
const O_CREAT: u32 = 1 << 0;
const O_DIRECTORY: u32 = 1 << 1;
const O_EXCL: u32 = 1 << 2;
const O_TRUNC: u32 = 1 << 3;
const RIGHT_FD_WRITE: u64 = 1 << 6;
/// All rights defined by preview 1; Jako enforces access with handle rights instead.
const ALL_RIGHTS: u64 = (1 << 29) - 1;

#[derive(Debug, Clone)]
struct Fd {
    /// `None` for stdin, which has no backing handle.
    handle: Option<Handle>,
    kind: FileKind,
    /// Directory name for pre-opened directories.
    preopen: Option<&'static str>,
}

/// WASI fd number -> Jako handle.
#[derive(Debug, Clone)]
pub(crate) struct FdTable(Vec<Option<Fd>>);

impl FdTable {
    pub(crate) fn with_stdio() -> Self {
        let console = |h| {
            Some(Fd {
                handle: Some(h),
                kind: FileKind::CharDevice,
                preopen: None,
            })
        };
        Self(alloc::vec![
            Some(Fd {
                handle: None,
                kind: FileKind::CharDevice,
                preopen: None
            }),
            console(handles::CONSOLE),
            console(handles::CONSOLE),
            Some(Fd {
                handle: Some(handles::ROOT),
                kind: FileKind::Directory,
                preopen: Some("/")
            }),
            Some(Fd {
                handle: Some(handles::TMP),
                kind: FileKind::Directory,
                preopen: Some("/tmp")
            }),
        ])
    }

    fn get(&self, fd: i32) -> WasiResult<&Fd> {
        usize::try_from(fd)
            .ok()
            .and_then(|i| self.0.get(i))
            .and_then(Option::as_ref)
            .ok_or(EBADF)
    }

    fn insert(&mut self, fd: Fd) -> WasiResult<i32> {
        let i = match self.0.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.0.try_reserve(1).map_err(|_| ENOMEM)?;
                self.0.push(None);
                self.0.len() - 1
            }
        };
        if let Some(slot) = self.0.get_mut(i) {
            *slot = Some(fd);
        }
        i32::try_from(i).map_err(|_| ENOMEM)
    }

    fn remove(&mut self, fd: i32) -> WasiResult<Fd> {
        usize::try_from(fd)
            .ok()
            .and_then(|i| self.0.get_mut(i))
            .and_then(Option::take)
            .ok_or(EBADF)
    }
}

// ---- guest memory -------------------------------------------------------

fn range(ptr: i32, len: u32) -> WasiResult<core::ops::Range<usize>> {
    let start = usize::try_from(ptr as u32).map_err(|_| EFAULT)?;
    let end = start
        .checked_add(usize::try_from(len).map_err(|_| EFAULT)?)
        .ok_or(EFAULT)?;
    Ok(start..end)
}

fn bytes(mem: &[u8], ptr: i32, len: u32) -> WasiResult<&[u8]> {
    mem.get(range(ptr, len)?).ok_or(EFAULT)
}

fn bytes_mut(mem: &mut [u8], ptr: i32, len: u32) -> WasiResult<&mut [u8]> {
    mem.get_mut(range(ptr, len)?).ok_or(EFAULT)
}

fn put(mem: &mut [u8], ptr: i32, data: &[u8]) -> WasiResult<()> {
    bytes_mut(mem, ptr, data.len() as u32)?.copy_from_slice(data);
    Ok(())
}

fn get_u32(mem: &[u8], ptr: i32) -> WasiResult<u32> {
    let b = bytes(mem, ptr, 4)?;
    let mut a = [0u8; 4];
    a.copy_from_slice(b);
    Ok(u32::from_le_bytes(a))
}

fn get_u64(mem: &[u8], ptr: i32) -> WasiResult<u64> {
    let b = bytes(mem, ptr, 8)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(b);
    Ok(u64::from_le_bytes(a))
}

fn put_u32(mem: &mut [u8], ptr: i32, v: u32) -> WasiResult<()> {
    put(mem, ptr, &v.to_le_bytes())
}

fn put_u64(mem: &mut [u8], ptr: i32, v: u64) -> WasiResult<()> {
    put(mem, ptr, &v.to_le_bytes())
}

fn guest_str(mem: &[u8], ptr: i32, len: i32) -> WasiResult<String> {
    let b = bytes(mem, ptr, u32::try_from(len).map_err(|_| EINVAL)?)?;
    core::str::from_utf8(b)
        .map(String::from)
        .map_err(|_| EINVAL)
}

/// `(ptr, len)` pairs of an iovec array.
fn iovecs(mem: &[u8], iovs: i32, count: i32) -> WasiResult<Vec<(i32, u32)>> {
    let count = usize::try_from(count).map_err(|_| EINVAL)?;
    let mut out = Vec::new();
    out.try_reserve(count).map_err(|_| ENOMEM)?;
    for i in 0..count {
        let at = iovs.wrapping_add(i32::try_from(i * 8).map_err(|_| EFAULT)?);
        out.push((get_u32(mem, at)? as i32, get_u32(mem, at.wrapping_add(4))?));
    }
    Ok(out)
}

fn memory<P>(caller: &Caller<'_, Host<P>>) -> WasiResult<Memory> {
    caller
        .get_export("memory")
        .and_then(Extern::into_memory)
        .ok_or(EFAULT)
}

/// Run `f` with the guest memory and host state, converting the result to a WASI errno.
fn with_mem<P: 'static>(
    caller: &mut Caller<'_, Host<P>>,
    f: impl FnOnce(&mut [u8], &mut Host<P>) -> WasiResult<()>,
) -> i32 {
    let result = memory(caller).and_then(|m| {
        let (mem, host) = m.data_and_store_mut(caller);
        f(mem, host)
    });
    i32::from(result.err().unwrap_or(ESUCCESS))
}

fn handle_of(fd: &Fd) -> WasiResult<Handle> {
    fd.handle.ok_or(EBADF)
}

// ---- the functions ---------------------------------------------------------

/// Names linked by [`add_to_linker`]. Other imported WASI functions get an ENOSYS stub.
pub(crate) const IMPLEMENTED: &[&str] = &[
    "args_get",
    "args_sizes_get",
    "environ_get",
    "environ_sizes_get",
    "fd_write",
    "fd_read",
    "fd_close",
    "fd_seek",
    "fd_tell",
    "fd_fdstat_get",
    "fd_filestat_get",
    "fd_prestat_get",
    "fd_prestat_dir_name",
    "fd_readdir",
    "path_open",
    "path_filestat_get",
    "path_unlink_file",
    "path_remove_directory",
    "path_create_directory",
    "poll_oneoff",
    "clock_time_get",
    "clock_res_get",
    "random_get",
    "proc_exit",
    "sched_yield",
];

pub(crate) fn add_enosys_stub<P: 'static>(
    linker: &mut Linker<Host<P>>,
    name: &str,
    ty: FuncType,
) -> Result<(), wasmi::errors::LinkerError> {
    linker.func_new(WASI_MODULE, name, ty, |_caller, _params, results| {
        if let Some(r) = results.first_mut() {
            *r = Val::I32(i32::from(ENOSYS));
        }
        Ok(())
    })?;
    Ok(())
}

pub(crate) fn add_to_linker<P: Platform + 'static>(
    linker: &mut Linker<Host<P>>,
) -> Result<(), wasmi::errors::LinkerError> {
    let m = WASI_MODULE;

    linker.func_wrap(
        m,
        "args_sizes_get",
        |mut c: Caller<'_, Host<P>>, argc: i32, size: i32| -> i32 {
            with_mem(&mut c, |mem, h| {
                let total: usize = h.args.iter().map(|a| a.len() + 1).sum();
                put_u32(mem, argc, h.args.len() as u32)?;
                put_u32(mem, size, total as u32)
            })
        },
    )?;
    linker.func_wrap(
        m,
        "args_get",
        |mut c: Caller<'_, Host<P>>, argv: i32, buf: i32| -> i32 {
            with_mem(&mut c, |mem, h| {
                let mut at = buf;
                for (i, arg) in h.args.iter().enumerate() {
                    put_u32(mem, argv.wrapping_add(4 * i as i32), at as u32)?;
                    put(mem, at, arg.as_bytes())?;
                    put(mem, at.wrapping_add(arg.len() as i32), &[0])?;
                    at = at.wrapping_add(arg.len() as i32 + 1);
                }
                Ok(())
            })
        },
    )?;
    linker.func_wrap(
        m,
        "environ_sizes_get",
        |mut c: Caller<'_, Host<P>>, count: i32, size: i32| -> i32 {
            with_mem(&mut c, |mem, _| {
                put_u32(mem, count, 0)?;
                put_u32(mem, size, 0)
            })
        },
    )?;
    linker.func_wrap(
        m,
        "environ_get",
        |_c: Caller<'_, Host<P>>, _env: i32, _buf: i32| -> i32 { 0 },
    )?;

    linker.func_wrap(
        m,
        "fd_write",
        |mut c: Caller<'_, Host<P>>, fd: i32, iovs: i32, n: i32, written: i32| -> i32 {
            with_mem(&mut c, |mem, h| {
                let handle = handle_of(h.fds.get(fd)?)?;
                let mut total: u32 = 0;
                for (ptr, len) in iovecs(mem, iovs, n)? {
                    let data = bytes(mem, ptr, len)?;
                    let done = h.platform.write(handle, data).map_err(wasi_errno)?;
                    total = total.saturating_add(done as u32);
                    if done < data.len() {
                        break;
                    }
                }
                put_u32(mem, written, total)
            })
        },
    )?;
    linker.func_wrap(
        m,
        "fd_read",
        |mut c: Caller<'_, Host<P>>, fd: i32, iovs: i32, n: i32, read: i32| -> i32 {
            with_mem(&mut c, |mem, h| {
                let entry = h.fds.get(fd)?.clone();
                let Some(handle) = entry.handle else {
                    return put_u32(mem, read, 0); // stdin: always at end of input
                };
                if entry.kind == FileKind::Directory {
                    return Err(EISDIR);
                }
                let mut total: u32 = 0;
                for (ptr, len) in iovecs(mem, iovs, n)? {
                    let buf = bytes_mut(mem, ptr, len)?;
                    let done = h.platform.read(handle, buf).map_err(wasi_errno)?;
                    total = total.saturating_add(done as u32);
                    if done < buf.len() {
                        break;
                    }
                }
                put_u32(mem, read, total)
            })
        },
    )?;
    linker.func_wrap(
        m,
        "fd_close",
        |mut c: Caller<'_, Host<P>>, fd: i32| -> i32 {
            let h = c.data_mut();
            let result = h.fds.remove(fd).and_then(|entry| match entry.handle {
                // The initial handles are shared or pre-opened: keep them open.
                Some(handle)
                    if handle != handles::CONSOLE
                        && handle != handles::ROOT
                        && handle != handles::TMP =>
                {
                    h.platform.close(handle).map_err(wasi_errno)
                }
                _ => Ok(()),
            });
            i32::from(result.err().unwrap_or(ESUCCESS))
        },
    )?;
    linker.func_wrap(
        m,
        "fd_seek",
        |mut c: Caller<'_, Host<P>>, fd: i32, offset: i64, whence: i32, out: i32| -> i32 {
            with_mem(&mut c, |mem, h| {
                let handle = handle_of(h.fds.get(fd)?)?;
                let whence = u8::try_from(whence)
                    .ok()
                    .filter(|w| *w <= 2)
                    .ok_or(EINVAL)?;
                let pos = h
                    .platform
                    .seek(handle, offset, whence)
                    .map_err(wasi_errno)?;
                put_u64(mem, out, pos)
            })
        },
    )?;
    linker.func_wrap(
        m,
        "fd_tell",
        |mut c: Caller<'_, Host<P>>, fd: i32, out: i32| -> i32 {
            with_mem(&mut c, |mem, h| {
                let handle = handle_of(h.fds.get(fd)?)?;
                let pos = h.platform.seek(handle, 0, 1).map_err(wasi_errno)?;
                put_u64(mem, out, pos)
            })
        },
    )?;
    linker.func_wrap(
        m,
        "fd_fdstat_get",
        |mut c: Caller<'_, Host<P>>, fd: i32, out: i32| -> i32 {
            with_mem(&mut c, |mem, h| {
                let entry = h.fds.get(fd)?;
                let mut s = [0u8; 24];
                if let Some(b) = s.first_mut() {
                    *b = filetype(entry.kind);
                }
                if let Some(dst) = s.get_mut(8..16) {
                    dst.copy_from_slice(&ALL_RIGHTS.to_le_bytes());
                }
                if let Some(dst) = s.get_mut(16..24) {
                    dst.copy_from_slice(&ALL_RIGHTS.to_le_bytes());
                }
                put(mem, out, &s)
            })
        },
    )?;
    linker.func_wrap(
        m,
        "fd_filestat_get",
        |mut c: Caller<'_, Host<P>>, fd: i32, out: i32| -> i32 {
            with_mem(&mut c, |mem, h| {
                let entry = h.fds.get(fd)?;
                let stat = match entry.handle {
                    Some(handle) => h.platform.fstat(handle).map_err(wasi_errno)?,
                    None => jako_abi::Stat {
                        kind: FileKind::CharDevice,
                        ino: 0,
                        size: 0,
                        version: 0,
                    },
                };
                put(mem, out, &filestat(&stat))
            })
        },
    )?;
    linker.func_wrap(
        m,
        "fd_prestat_get",
        |mut c: Caller<'_, Host<P>>, fd: i32, out: i32| -> i32 {
            with_mem(&mut c, |mem, h| {
                let name = h.fds.get(fd)?.preopen.ok_or(EBADF)?;
                let mut s = [0u8; 8]; // tag 0 = directory, then u32 name length
                if let Some(dst) = s.get_mut(4..8) {
                    dst.copy_from_slice(&(name.len() as u32).to_le_bytes());
                }
                put(mem, out, &s)
            })
        },
    )?;
    linker.func_wrap(
        m,
        "fd_prestat_dir_name",
        |mut c: Caller<'_, Host<P>>, fd: i32, path: i32, len: i32| -> i32 {
            with_mem(&mut c, |mem, h| {
                let name = h.fds.get(fd)?.preopen.ok_or(EBADF)?;
                if usize::try_from(len).map_err(|_| EINVAL)? < name.len() {
                    return Err(ENAMETOOLONG);
                }
                put(mem, path, name.as_bytes())
            })
        },
    )?;
    linker.func_wrap(
        m,
        "fd_readdir",
        |mut c: Caller<'_, Host<P>>,
         fd: i32,
         buf: i32,
         buf_len: i32,
         cookie: i64,
         used: i32|
         -> i32 {
            with_mem(&mut c, |mem, h| {
                let handle = handle_of(h.fds.get(fd)?)?;
                let cap = usize::try_from(buf_len).map_err(|_| EINVAL)?;
                let mut out: Vec<u8> = Vec::new();
                let mut index = u64::try_from(cookie).map_err(|_| EINVAL)?;
                while out.len() < cap {
                    let Some((entry, name)) =
                        h.platform.readdir(handle, index).map_err(wasi_errno)?
                    else {
                        break;
                    };
                    index += 1;
                    // dirent: d_next u64, d_ino u64, d_namlen u32, d_type u8, 3 padding bytes.
                    let mut d = [0u8; 24];
                    if let Some(x) = d.get_mut(0..8) {
                        x.copy_from_slice(&index.to_le_bytes());
                    }
                    if let Some(x) = d.get_mut(8..16) {
                        x.copy_from_slice(&entry.ino.to_le_bytes());
                    }
                    if let Some(x) = d.get_mut(16..20) {
                        x.copy_from_slice(&(name.len() as u32).to_le_bytes());
                    }
                    if let Some(x) = d.get_mut(20) {
                        *x = filetype(entry.kind);
                    }
                    out.try_reserve(d.len() + name.len()).map_err(|_| ENOMEM)?;
                    out.extend_from_slice(&d);
                    out.extend_from_slice(name.as_bytes());
                }
                // A full buffer (including a truncated last entry) tells the caller to read again.
                out.truncate(cap);
                put(mem, buf, &out)?;
                put_u32(mem, used, out.len() as u32)
            })
        },
    )?;
    linker.func_wrap(
        m,
        "path_open",
        |mut c: Caller<'_, Host<P>>,
         dirfd: i32,
         _dirflags: i32,
         path: i32,
         path_len: i32,
         oflags: i32,
         rights: i64,
         _inheriting: i64,
         _fdflags: i32,
         out: i32|
         -> i32 {
            with_mem(&mut c, |mem, h| {
                let dir = h.fds.get(dirfd)?;
                if dir.kind != FileKind::Directory {
                    return Err(ENOTDIR);
                }
                let dir = handle_of(dir)?;
                let path = guest_str(mem, path, path_len)?;
                let oflags = oflags as u32;
                let mut flags = 0;
                if oflags & O_DIRECTORY != 0 {
                    flags |= open_flags::DIRECTORY;
                }
                if oflags & O_CREAT != 0 {
                    flags |= open_flags::CREATE;
                }
                if oflags & O_TRUNC != 0 {
                    flags |= open_flags::TRUNCATE;
                }
                if oflags & O_EXCL != 0 {
                    flags |= open_flags::EXCLUSIVE;
                }
                if rights as u64 & RIGHT_FD_WRITE != 0 {
                    flags |= open_flags::WRITE;
                }
                let handle = h.platform.open(dir, &path, flags).map_err(wasi_errno)?;
                let kind = match h.platform.fstat(handle) {
                    Ok(s) => s.kind,
                    Err(e) => {
                        let _ = h.platform.close(handle);
                        return Err(wasi_errno(e));
                    }
                };
                let fd = match h.fds.insert(Fd {
                    handle: Some(handle),
                    kind,
                    preopen: None,
                }) {
                    Ok(fd) => fd,
                    Err(e) => {
                        let _ = h.platform.close(handle);
                        return Err(e);
                    }
                };
                put_u32(mem, out, fd as u32)
            })
        },
    )?;
    linker.func_wrap(
        m,
        "path_filestat_get",
        |mut c: Caller<'_, Host<P>>,
         dirfd: i32,
         _flags: i32,
         path: i32,
         path_len: i32,
         out: i32|
         -> i32 {
            with_mem(&mut c, |mem, h| {
                let dir = handle_of(h.fds.get(dirfd)?)?;
                let path = guest_str(mem, path, path_len)?;
                let stat = h.platform.stat(dir, &path).map_err(wasi_errno)?;
                put(mem, out, &filestat(&stat))
            })
        },
    )?;
    for name in ["path_unlink_file", "path_remove_directory"] {
        linker.func_wrap(
            m,
            name,
            |mut c: Caller<'_, Host<P>>, dirfd: i32, path: i32, path_len: i32| -> i32 {
                with_mem(&mut c, |mem, h| {
                    let dir = handle_of(h.fds.get(dirfd)?)?;
                    let path = guest_str(mem, path, path_len)?;
                    h.platform.unlink(dir, &path).map_err(wasi_errno)
                })
            },
        )?;
    }
    linker.func_wrap(
        m,
        "path_create_directory",
        |mut c: Caller<'_, Host<P>>, dirfd: i32, path: i32, path_len: i32| -> i32 {
            with_mem(&mut c, |mem, h| {
                let dir = handle_of(h.fds.get(dirfd)?)?;
                let path = guest_str(mem, path, path_len)?;
                let flags = open_flags::CREATE | open_flags::EXCLUSIVE | open_flags::DIRECTORY;
                let handle = h.platform.open(dir, &path, flags).map_err(wasi_errno)?;
                h.platform.close(handle).map_err(wasi_errno)
            })
        },
    )?;
    linker.func_wrap(
        m,
        "poll_oneoff",
        |mut c: Caller<'_, Host<P>>, subs: i32, events: i32, n: i32, out: i32| -> i32 {
            with_mem(&mut c, |mem, h| poll_oneoff(mem, h, subs, events, n, out))
        },
    )?;
    linker.func_wrap(
        m,
        "clock_time_get",
        |mut c: Caller<'_, Host<P>>, id: i32, _precision: i64, out: i32| -> i32 {
            with_mem(&mut c, |mem, h| {
                let clock = match id {
                    0 => ClockId::Realtime,
                    1..=3 => ClockId::Monotonic, // process/thread CPU time: approximated
                    _ => return Err(EINVAL),
                };
                let ns = h.platform.clock_ns(clock).map_err(wasi_errno)?;
                put_u64(mem, out, ns)
            })
        },
    )?;
    linker.func_wrap(
        m,
        "clock_res_get",
        |mut c: Caller<'_, Host<P>>, _id: i32, out: i32| -> i32 {
            with_mem(&mut c, |mem, _| put_u64(mem, out, 1_000))
        },
    )?;
    linker.func_wrap(
        m,
        "random_get",
        |mut c: Caller<'_, Host<P>>, buf: i32, len: i32| -> i32 {
            with_mem(&mut c, |mem, h| {
                let dst = bytes_mut(mem, buf, u32::try_from(len).map_err(|_| EINVAL)?)?;
                h.platform.random(dst).map_err(wasi_errno)
            })
        },
    )?;
    linker.func_wrap(
        m,
        "proc_exit",
        |_c: Caller<'_, Host<P>>, code: i32| -> Result<(), Error> { Err(Error::i32_exit(code)) },
    )?;
    linker.func_wrap(m, "sched_yield", |_c: Caller<'_, Host<P>>| -> i32 { 0 })?;
    Ok(())
}

/// `poll_oneoff` for clock subscriptions (what `sleep` uses). It sleeps
/// until the earliest clock subscription fires and reports every clock that
/// has fired by then. Fd subscriptions are not supported: each gets an
/// immediate event with `ENOTSUP`, and the call does not sleep.
///
/// Layouts (preview 1): a subscription is 48 bytes (`userdata` u64, tag u8 at
/// 8, then for clocks: id u32 at 16, timeout u64 at 24, precision u64 at 32,
/// flags u16 at 40, bit 0 = absolute); an event is 32 bytes (`userdata` u64,
/// error u16 at 8, type u8 at 10).
fn poll_oneoff<P: Platform>(
    mem: &mut [u8],
    h: &mut Host<P>,
    subs: i32,
    events: i32,
    n: i32,
    out: i32,
) -> WasiResult<()> {
    const SUB: i32 = 48;
    const EVENT: i32 = 32;
    const TAG_CLOCK: u8 = 0;
    let n = u32::try_from(n).map_err(|_| EINVAL)?;
    if n == 0 {
        return Err(EINVAL);
    }
    // (userdata, tag, Some(relative timeout) for clocks)
    let mut list: Vec<(u64, u8, Option<u64>)> = Vec::new();
    list.try_reserve(n as usize).map_err(|_| ENOMEM)?;
    for i in 0..n as i32 {
        let at = subs.wrapping_add(i.wrapping_mul(SUB));
        let userdata = get_u64(mem, at)?;
        let tag = *bytes(mem, at.wrapping_add(8), 1)?.first().ok_or(EFAULT)?;
        let timeout = if tag == TAG_CLOCK {
            let id = get_u32(mem, at.wrapping_add(16))?;
            let timeout = get_u64(mem, at.wrapping_add(24))?;
            let flags = get_u32(mem, at.wrapping_add(40))? & 0xFFFF;
            let rel = if flags & 1 != 0 {
                let clock = if id == 0 {
                    ClockId::Realtime
                } else {
                    ClockId::Monotonic
                };
                timeout.saturating_sub(h.platform.clock_ns(clock).map_err(wasi_errno)?)
            } else {
                timeout
            };
            Some(rel)
        } else {
            None
        };
        list.push((userdata, tag, timeout));
    }
    let has_fd = list.iter().any(|s| s.2.is_none());
    let wait = list.iter().filter_map(|s| s.2).min();
    let fired = match (has_fd, wait) {
        (false, Some(ns)) => {
            if ns > 0 {
                h.platform.sleep_ns(ns).map_err(wasi_errno)?;
            }
            ns
        }
        _ => 0,
    };
    let mut count: i32 = 0;
    for (userdata, tag, timeout) in list {
        let error = match timeout {
            Some(t) if t <= fired && !has_fd => ESUCCESS,
            Some(_) => continue,
            None => ENOTSUP,
        };
        let mut e = [0u8; EVENT as usize];
        if let Some(x) = e.get_mut(0..8) {
            x.copy_from_slice(&userdata.to_le_bytes());
        }
        if let Some(x) = e.get_mut(8..10) {
            x.copy_from_slice(&error.to_le_bytes());
        }
        if let Some(x) = e.get_mut(10) {
            *x = tag;
        }
        put(mem, events.wrapping_add(count.wrapping_mul(EVENT)), &e)?;
        count += 1;
    }
    put_u32(mem, out, count as u32)
}

/// WASI `filestat`: dev, ino, filetype (+7 padding), nlink, size, atim, mtim, ctim.
fn filestat(s: &jako_abi::Stat) -> [u8; 64] {
    let mut out = [0u8; 64];
    let fields: [(usize, u64); 4] = [
        (8, s.ino),
        (16, u64::from(filetype(s.kind))),
        (24, 1),
        (32, s.size),
    ];
    for (at, v) in fields {
        if let Some(dst) = out.get_mut(at..at + 8) {
            dst.copy_from_slice(&v.to_le_bytes());
        }
    }
    out
}
