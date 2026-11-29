// SPDX-License-Identifier: GPL-2.0-only
//! The filesystem namespace: the read-only initramfs from the boot modules,
//! with a writable, versioned [`TmpFs`] mounted at `/tmp` (ADR-0028).
//!
//! # Path resolution
//! Paths resolve from a directory [`Node`] with the capability rules of
//! `jako_fs::Fs::lookup`: a leading `/` means the start directory itself,
//! and `..` above the start fails with `NotCapable`.
//!
//! The mount is crossed when a walk in the initramfs reaches the name `tmp`
//! in the initramfs root. The rest of the path then resolves in the tmpfs
//! from its root. `..` never leads back out of the tmpfs: `/tmp/..` fails
//! with `NotCapable`. That is stricter than POSIX, and no capability is ever
//! widened by it.
//!
//! # Versions
//! The initramfs never changes, so it records nothing in read-sets. Every
//! tmpfs read reports the objects it depended on to a [`Recorder`].

use crate::arch;
use crate::arch::sync::IrqSpinLock;
use alloc::boxed::Box;
use alloc::vec::Vec;
use jako_abi::{Errno, FileKind, Stat};
use jako_fs::tmpfs::{Limits, Recorder, TmpFs};
use jako_fs::{Fs, FsError, Ino, MAX_PATH};

/// Path suffix of the initramfs boot module (see `limine.conf`).
const MODULE: &str = "initramfs.tar";
/// The name of the tmpfs mount point in the initramfs root.
pub const TMP_MOUNT: &str = "tmp";
/// Set in `Stat::ino` of tmpfs inodes, so they never collide with
/// initramfs inode numbers.
pub const TMP_INO_BIT: u64 = 1 << 63;

static FS: IrqSpinLock<Option<&'static Fs<'static>>> = IrqSpinLock::new(None);
static TMP: IrqSpinLock<Option<TmpFs>> = IrqSpinLock::new(None);

/// A filesystem node: which filesystem, and the inode in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Node {
    /// An initramfs inode.
    Init(Ino),
    /// A tmpfs inode.
    Tmp(Ino),
}

impl Node {
    /// The initramfs root.
    pub const ROOT: Node = Node::Init(Ino::ROOT);

    /// Whether the node can be written (it is in the tmpfs).
    pub fn writable(self) -> bool {
        matches!(self, Node::Tmp(_))
    }
}

/// Why the initramfs could not be mounted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountError {
    /// The bootloader did not load `initramfs.tar`.
    NoModule,
    /// The archive is malformed.
    Bad(FsError),
}

/// Limits of the `/tmp` tmpfs.
fn tmp_limits() -> Limits {
    Limits {
        max_bytes: 16 * 1024 * 1024,
        max_inodes: 4096,
    }
}

/// Mount the initramfs, and an empty tmpfs at `/tmp`. The initramfs tree
/// lives for the rest of the kernel's life.
pub fn init() -> Result<usize, MountError> {
    let module = arch::boot::module(MODULE).ok_or(MountError::NoModule)?;
    let fs = Fs::from_tar(module.data).map_err(MountError::Bad)?;
    let nodes = fs.len();
    *FS.lock() = Some(Box::leak(Box::new(fs)));
    *TMP.lock() = Some(TmpFs::new(tmp_limits()));
    Ok(nodes)
}

/// The mounted initramfs, if any.
pub fn get() -> Option<&'static Fs<'static>> {
    *FS.lock()
}

fn init_fs() -> Result<&'static Fs<'static>, Errno> {
    get().ok_or(Errno::NoEnt)
}

/// Run `f` on the tmpfs. The tmpfs lock is the "object lock" of every tmpfs
/// object (ARCHITECTURE §6): a speculative read, a commit's validation and
/// a write are each atomic under it.
pub fn with_tmp<R>(f: impl FnOnce(&mut TmpFs) -> Result<R, Errno>) -> Result<R, Errno> {
    TMP.lock().as_mut().map_or(Err(Errno::NoEnt), f)
}

/// Replace the tmpfs with an empty one (tests: a fresh `/tmp` per run).
/// Handles into the old tmpfs become stale (`BadHandle`).
///
/// Every speculative branch is discarded too. The new tmpfs's version
/// clock starts again, so a read-set entry from the old one could
/// otherwise match an unrelated object in a reused slot.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn reset_tmp() {
    *TMP.lock() = Some(TmpFs::new(tmp_limits()));
    crate::spec::discard_all();
}

/// Contents of the initramfs file at absolute `path`.
pub fn read_file(path: &str) -> Option<&'static [u8]> {
    let fs = get()?;
    fs.contents(fs.lookup(Ino::ROOT, path).ok()?).ok()
}

/// Resolve `path` from directory `start`. Tmpfs reads are recorded in `rec`.
/// The caller holds no tmpfs lock; see [`resolve_in`] for one that does.
pub fn resolve(start: Node, path: &str, rec: &mut impl Recorder) -> Result<Node, Errno> {
    match walk_init(start, path)? {
        Walk::Done(node) => Ok(node),
        Walk::Tmp(from, rest) => with_tmp(|t| t.lookup(from, rest, rec).map(Node::Tmp)),
    }
}

/// [`resolve`] with the tmpfs already locked.
pub fn resolve_in(
    tmp: &TmpFs,
    start: Node,
    path: &str,
    rec: &mut impl Recorder,
) -> Result<Node, Errno> {
    match walk_init(start, path)? {
        Walk::Done(node) => Ok(node),
        Walk::Tmp(from, rest) => tmp.lookup(from, rest, rec).map(Node::Tmp),
    }
}

/// Where a walk through the initramfs ended.
enum Walk<'p> {
    /// At this node (possibly a tmpfs start node with an empty rest).
    Done(Node),
    /// The rest of the path continues in the tmpfs from this inode.
    Tmp(Ino, &'p str),
}

/// Walk the initramfs part of `path` from `start`.
fn walk_init(start: Node, path: &str) -> Result<Walk<'_>, Errno> {
    if path.len() > MAX_PATH {
        return Err(Errno::NameTooLong);
    }
    let start = match start {
        Node::Tmp(ino) => return Ok(Walk::Tmp(ino, path)),
        Node::Init(ino) => ino,
    };
    let fs = init_fs()?;
    if fs.kind(start)? != FileKind::Directory {
        return Err(Errno::NotDir);
    }
    // The directories walked below `start`, so `..` can step back.
    let mut stack: Vec<Ino> = Vec::new();
    let mut cur = start;
    let mut at = 0usize;
    for comp in path.split('/') {
        let next = at + comp.len() + 1;
        match comp {
            "" | "." => {}
            ".." => cur = stack.pop().ok_or(Errno::NotCapable)?,
            name if cur == Ino::ROOT && name == TMP_MOUNT => {
                let rest = path.get(next.min(path.len())..).unwrap_or("");
                return Ok(Walk::Tmp(Ino::ROOT, rest));
            }
            name => {
                let child = fs.lookup(cur, name)?;
                stack.try_reserve(1).map_err(|_| Errno::NoMem)?;
                stack.push(cur);
                cur = child;
            }
        }
        at = next;
    }
    Ok(Walk::Done(Node::Init(cur)))
}

/// The kind of `node`.
pub fn kind(node: Node) -> Result<FileKind, Errno> {
    match node {
        Node::Init(ino) => init_fs()?.kind(ino),
        Node::Tmp(ino) => with_tmp(|t| t.stat(ino, &mut ()).map(|s| s.kind)),
    }
}

/// `stat` of a tmpfs inode as user space sees it.
pub fn tmp_stat(tmp: &TmpFs, ino: Ino, rec: &mut impl Recorder) -> Result<Stat, Errno> {
    let mut st = tmp.stat(ino, rec)?;
    st.ino |= TMP_INO_BIT;
    Ok(st)
}

/// `stat` of `node`.
pub fn stat(node: Node, rec: &mut impl Recorder) -> Result<Stat, Errno> {
    match node {
        Node::Init(ino) => init_fs()?.stat(ino),
        Node::Tmp(ino) => with_tmp(|t| tmp_stat(t, ino, rec)),
    }
}

/// Resolve `path` from `start` and `stat` it, atomically with respect to
/// tmpfs writes.
pub fn stat_path(start: Node, path: &str, rec: &mut impl Recorder) -> Result<Stat, Errno> {
    match walk_init(start, path)? {
        Walk::Done(Node::Init(ino)) => init_fs()?.stat(ino),
        Walk::Done(Node::Tmp(ino)) => with_tmp(|t| tmp_stat(t, ino, rec)),
        Walk::Tmp(from, rest) => with_tmp(|t| {
            let ino = t.lookup(from, rest, rec)?;
            tmp_stat(t, ino, rec)
        }),
    }
}

/// [`stat_path`] with the tmpfs already locked.
pub fn stat_path_in(
    tmp: &TmpFs,
    start: Node,
    path: &str,
    rec: &mut impl Recorder,
) -> Result<Stat, Errno> {
    match resolve_in(tmp, start, path, rec)? {
        Node::Init(ino) => init_fs()?.stat(ino),
        Node::Tmp(ino) => tmp_stat(tmp, ino, rec),
    }
}

/// Read file bytes at `offset` into `buf`.
pub fn read(node: Node, offset: u64, buf: &mut [u8]) -> Result<usize, Errno> {
    match node {
        Node::Init(ino) => init_fs()?.read(ino, offset, buf),
        Node::Tmp(ino) => with_tmp(|t| t.read(ino, offset, buf, &mut ())),
    }
}

/// The `index`-th entry of directory `dir`: `(stat ino, name, kind)`.
pub fn readdir(
    dir: Node,
    index: u64,
) -> Result<Option<(u64, alloc::string::String, FileKind)>, Errno> {
    match dir {
        Node::Init(ino) => Ok(init_fs()?
            .readdir(ino, index)?
            .map(|(i, name, kind)| (i.0, alloc::string::String::from(name), kind))),
        Node::Tmp(ino) => with_tmp(|t| {
            Ok(t.readdir(ino, index, &mut ())?.map(|(i, name, kind)| {
                (i.0 | TMP_INO_BIT, alloc::string::String::from(name), kind)
            }))
        }),
    }
}

/// Split `path` into its parent directory part and final name.
fn split_last(path: &str) -> Result<(&str, &str), Errno> {
    let trimmed = path.trim_end_matches('/');
    let (dir, name) = trimmed.rsplit_once('/').unwrap_or(("", trimmed));
    if name.is_empty() || name == "." || name == ".." {
        return Err(Errno::Inval);
    }
    Ok((dir, name))
}

/// Open or create `path` from `start` (`flags`: `jako_abi::open_flags`).
/// Returns the node; creation and truncation happen only in the tmpfs.
pub fn open(start: Node, path: &str, flags: u64) -> Result<Node, Errno> {
    use jako_abi::open_flags as f;
    let create = flags & f::CREATE != 0;
    let found = resolve(start, path, &mut ());
    let node = match found {
        Ok(_) if create && flags & f::EXCLUSIVE != 0 => return Err(Errno::Exist),
        Ok(node) => node,
        Err(Errno::NoEnt) if create => {
            let (dir, name) = split_last(path)?;
            let Node::Tmp(parent) = resolve(start, dir, &mut ())? else {
                return Err(Errno::ReadOnly);
            };
            let kind = if flags & f::DIRECTORY != 0 {
                FileKind::Directory
            } else {
                FileKind::Regular
            };
            // Another process may create the name between the lookup and
            // here: without EXCLUSIVE, open what it created.
            match with_tmp(|t| t.create(parent, name, kind)) {
                Ok(ino) => return Ok(Node::Tmp(ino)),
                Err(Errno::Exist) if flags & f::EXCLUSIVE == 0 => resolve(start, path, &mut ())?,
                Err(e) => return Err(e),
            }
        }
        Err(e) => return Err(e),
    };
    let kind = kind(node)?;
    if flags & f::DIRECTORY != 0 && kind != FileKind::Directory {
        return Err(Errno::NotDir);
    }
    let writes = flags & (f::WRITE | f::TRUNCATE) != 0;
    if writes {
        if kind == FileKind::Directory {
            return Err(Errno::IsDir);
        }
        let Node::Tmp(ino) = node else {
            return Err(Errno::ReadOnly);
        };
        if flags & f::TRUNCATE != 0 {
            with_tmp(|t| t.truncate(ino, 0))?;
        }
    }
    Ok(node)
}

/// Write `data` at `offset` of a tmpfs file.
pub fn write(node: Node, offset: u64, data: &[u8]) -> Result<usize, Errno> {
    match node {
        Node::Init(_) => Err(Errno::ReadOnly),
        Node::Tmp(ino) => with_tmp(|t| t.write(ino, offset, data)),
    }
}

/// Remove the file or empty directory `path` from `start`.
pub fn unlink(start: Node, path: &str) -> Result<(), Errno> {
    let (dir, name) = split_last(path)?;
    match resolve(start, dir, &mut ())? {
        // The mount point itself, or anything in the initramfs.
        Node::Init(ino) if ino == Ino::ROOT && name == TMP_MOUNT => Err(Errno::ReadOnly),
        Node::Init(ino) => {
            init_fs()?.lookup(ino, name)?;
            Err(Errno::ReadOnly)
        }
        Node::Tmp(parent) => with_tmp(|t| t.unlink(parent, name)),
    }
}
