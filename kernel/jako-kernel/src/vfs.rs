// SPDX-License-Identifier: GPL-2.0-only
//! Filesystems and namespaces (M10, ADR-0035, ARCHITECTURE §15).
//!
//! # Filesystems
//! - The **OS image**: the read-only initramfs from the boot modules
//!   ([`Node::Init`]). It is `/os` in the native view.
//! - The **tmpfs** ([`Node::Tmp`]): every writable domain lives in it, as
//!   top-level directories (see [`DOMAIN_DIRS`]): `cfg/`, `data/` and
//!   `scratch/`. One tmpfs means one copy-on-write snapshot covers them all
//!   (undo, M8b). It moves to disk with M11.
//! - The **document disk** ([`Node::Disk`], M7), read-only, at `/docs`.
//! - **Devices** ([`Node::Dev`]): `/dev/null`, `zero`, `random`, `urandom`.
//!
//! # Namespaces
//! A process sees a namespace: synthetic directories ([`Node::Ns`]) whose
//! entries are nodes of the filesystems above (see [`crate::namespace`]).
//! The native view has `/os`, `/cfg`, `/data`, `/scratch`; the Linux view
//! projects a classic tree onto the same objects, with `/etc` an overlay
//! ([`Node::Union`]) of `/os/defaults/etc` under `/cfg/system/etc`.
//!
//! # Path resolution
//! Paths are walked component by component by [`jako_fs::ns::resolve`],
//! which owns the capability rules: `..` only steps back along the walk
//! (`NotCapable` above a handle's directory; `/..` is `/` at a namespace
//! root), and symbolic links are expanded where they are found, at most
//! 40 per walk. Every tmpfs read is reported to a [`Recorder`].
//!
//! # Versions
//! The image, the disk, the devices and the namespace tables never change,
//! so they record nothing in read-sets.

use crate::arch;
use crate::arch::sync::IrqSpinLock;
use crate::namespace::{self, NsId};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use jako_abi::{Errno, FileKind, Stat};
use jako_fs::ns::{self, Backend, Walk};
use jako_fs::overlay;
use jako_fs::tmpfs::{Limits, Recorder, TmpFs};
use jako_fs::{Fs, FsError, Ino, MAX_PATH};

/// Path suffix of the initramfs boot module (see `limine.conf`).
pub const MODULE: &str = "initramfs.tar";
/// Where `/etc`'s defaults live in the OS image.
pub const DEFAULTS_ETC: &str = "defaults/etc";
/// Set in `Stat::ino` of document-disk inodes.
pub const DOCS_INO_BIT: u64 = 1 << 62;
/// Set in `Stat::ino` of tmpfs inodes, so they never collide with
/// initramfs inode numbers.
pub const TMP_INO_BIT: u64 = 1 << 63;
/// Set in `Stat::ino` of synthetic directories and devices.
pub const SYNTH_INO_BIT: u64 = 3 << 62;

/// The writable domains' directories in the tmpfs, created at boot (and
/// by [`reset_tmp`]). ARCHITECTURE §15.2 and §15.3 say what each is for.
pub const DOMAIN_DIRS: &[&str] = &[
    "cfg/system/etc",
    "cfg/users",
    "data/users/root",
    "data/apps",
    "data/system/var/lib",
    "data/system/var/log",
    "data/system/var/spool",
    "data/system/var/mail",
    "data/local",
    "data/opt",
    "data/srv",
    "scratch/boot/run",
    "scratch/boot/vartmp",
    "scratch/boot/mnt",
    "scratch/session",
    "scratch/cache/system",
];

static FS: IrqSpinLock<Option<&'static Fs<'static>>> = IrqSpinLock::new(None);
static TMP: IrqSpinLock<Option<TmpFs>> = IrqSpinLock::new(None);

/// A device file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Dev {
    /// Reads end, writes vanish.
    Null,
    /// Reads zeros, writes vanish.
    Zero,
    /// Reads random bytes.
    Random,
    /// Reads random bytes.
    Urandom,
}

impl Dev {
    /// Every device, with its name in `/dev`.
    pub const ALL: [(&'static str, Dev); 4] = [
        ("null", Dev::Null),
        ("random", Dev::Random),
        ("urandom", Dev::Urandom),
        ("zero", Dev::Zero),
    ];
}

/// A filesystem node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Node {
    /// An OS-image (initramfs) inode.
    Init(Ino),
    /// A tmpfs inode.
    Tmp(Ino),
    /// A document-disk inode (read-only, page-cached).
    Disk(Ino),
    /// Synthetic directory `dir` of namespace `ns`.
    Ns(NsId, u16),
    /// An overlay directory: a tmpfs directory over an image directory.
    Union {
        /// The writable tmpfs directory.
        upper: Ino,
        /// The image directory below it.
        lower: Ino,
    },
    /// A device.
    Dev(Dev),
    /// A file or directory of the synthetic `/proc` (U5).
    Proc(crate::procfs::P),
}

impl Node {
    /// The OS image's root (kernel-internal access to the image).
    pub const ROOT: Node = Node::Init(Ino::ROOT);

    /// Whether the node can be written: it is in the tmpfs, an overlay
    /// directory (whose writes go to the tmpfs) or a device.
    pub fn writable(self) -> bool {
        matches!(self, Node::Tmp(_) | Node::Union { .. } | Node::Dev(_))
    }

    /// Whether this is a namespace root: walks from it may use `/..` and
    /// absolute symbolic links.
    pub fn is_ns_root(self) -> bool {
        matches!(self, Node::Ns(_, 0))
    }
}

/// Why the initramfs could not be mounted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountError {
    /// The bootloader did not load `initramfs.tar`.
    NoModule,
    /// The archive is malformed.
    Bad(FsError),
    /// The domains could not be laid out in the tmpfs.
    Domains(Errno),
}

/// Limits of the tmpfs.
fn tmp_limits() -> Limits {
    Limits {
        max_bytes: 32 * 1024 * 1024,
        max_inodes: 8192,
    }
}

/// A tmpfs with the domains laid out, `/cfg/system/etc` mirroring the
/// image's `/etc` directories, and the boot session.
fn fresh_tmp(fs: &Fs<'_>) -> Result<TmpFs, Errno> {
    let mut t = TmpFs::new(tmp_limits());
    for path in DOMAIN_DIRS {
        mkdir_p(&mut t, Ino::ROOT, path)?;
    }
    if let Ok(lower) = fs.lookup(Ino::ROOT, DEFAULTS_ETC) {
        let upper = t.lookup(Ino::ROOT, "cfg/system/etc", &mut ())?;
        overlay::mirror_dirs(&mut t, upper, fs, lower)?;
    }
    Ok(t)
}

fn mkdir_p(t: &mut TmpFs, from: Ino, path: &str) -> Result<Ino, Errno> {
    let mut cur = from;
    for name in path.split('/').filter(|c| !c.is_empty()) {
        cur = match t.lookup_child(cur, name, &mut ()) {
            Ok(i) => i,
            Err(Errno::NoEnt) => t.create(cur, name, FileKind::Directory)?,
            Err(e) => return Err(e),
        };
    }
    Ok(cur)
}

/// After `/cfg` and `/data` were loaded from the data disk (M11): any
/// domain directory the disk lacks is created, `/etc`'s image directories
/// are mirrored again, and namespaces are rebuilt on the new inodes.
pub fn after_data_load() -> Result<(), Errno> {
    let fs = init_fs()?;
    with_tmp(|t| {
        for path in DOMAIN_DIRS {
            mkdir_p(t, Ino::ROOT, path)?;
        }
        if let Ok(lower) = fs.lookup(Ino::ROOT, DEFAULTS_ETC) {
            let upper = t.lookup(Ino::ROOT, "cfg/system/etc", &mut ())?;
            overlay::mirror_dirs(t, upper, fs, lower)?;
        }
        Ok(())
    })?;
    namespace::reset();
    Ok(())
}

/// Mount the initramfs and lay out the tmpfs. The initramfs tree lives for
/// the rest of the kernel's life.
pub fn init() -> Result<usize, MountError> {
    let module = arch::boot::module(MODULE).ok_or(MountError::NoModule)?;
    let fs = Fs::from_tar(module.data).map_err(MountError::Bad)?;
    let nodes = fs.len();
    let fs: &'static Fs<'static> = Box::leak(Box::new(fs));
    *FS.lock() = Some(fs);
    *TMP.lock() = Some(fresh_tmp(fs).map_err(MountError::Domains)?);
    namespace::reset();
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

/// Replace the tmpfs with a fresh one (tests: a fresh `/tmp` per run).
/// Handles into the old tmpfs become stale (`BadHandle`), and so do the
/// namespaces built on it: sessions start again.
///
/// Every speculative branch is discarded too. The new tmpfs's version
/// clock starts again, so a read-set entry from the old one could
/// otherwise match an unrelated object in a reused slot.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn reset_tmp() {
    if let Some(fs) = get()
        && let Ok(t) = fresh_tmp(fs)
    {
        *TMP.lock() = Some(t);
    }
    namespace::reset();
    crate::spec::discard_all();
}

/// A copy-on-write snapshot of the tmpfs (undo, M8b): shares every page.
pub fn snapshot_tmp() -> Option<TmpFs> {
    TMP.lock().as_ref().map(TmpFs::clone)
}

/// Go back to `snap`. The version clock does not go back (`TmpFs::restore`).
/// Handles held by processes that are not restored with it may now name
/// other files or none (`BadHandle`); undo restores every process at once.
pub fn restore_tmp(snap: &TmpFs) {
    if let Some(t) = TMP.lock().as_mut() {
        t.restore(snap);
    }
}

/// [`TmpFs::content_digest`] of the live tmpfs.
pub fn tmp_digest() -> u64 {
    TMP.lock().as_ref().map_or(0, TmpFs::content_digest)
}

/// Contents of the OS-image file at absolute image `path` (kernel use:
/// programs, test fixtures).
pub fn read_file(path: &str) -> Option<&'static [u8]> {
    let fs = get()?;
    fs.contents(fs.lookup(Ino::ROOT, path).ok()?).ok()
}

/// The tmpfs inode at `path` (from the tmpfs root).
pub fn tmp_dir(path: &str) -> Result<Ino, Errno> {
    with_tmp(|t| t.lookup(Ino::ROOT, path, &mut ()))
}

/// The image inode at `path`, if it exists.
pub fn image_dir(path: &str) -> Option<Ino> {
    get()?.lookup(Ino::ROOT, path).ok()
}

/// The entries of image directory `path`: `(name, node)`.
pub fn image_children(path: &str) -> Vec<(String, Node)> {
    let Some(fs) = get() else { return Vec::new() };
    let Ok(dir) = fs.lookup(Ino::ROOT, path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut i = 0;
    while let Ok(Some((ino, name, _))) = fs.readdir(dir, i) {
        out.push((String::from(name), Node::Init(ino)));
        i += 1;
    }
    out
}

// ---- Sessions (ADR-0035) -----------------------------------------------------

/// The name of session `id`'s directory under `scratch/session`.
fn session_path(id: u32) -> String {
    alloc::format!("scratch/session/{id}")
}

/// Create session `id`'s scratch scope (`scratch/session/<id>/tmp`), if it
/// does not exist yet, and return its `tmp` directory.
pub fn session_tmp(id: u32) -> Result<Ino, Errno> {
    with_tmp(|t| mkdir_p(t, Ino::ROOT, &alloc::format!("{}/tmp", session_path(id))))
}

/// End session `id`: its scratch scope is removed with everything in it.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn end_session(id: u32) -> Result<(), Errno> {
    with_tmp(|t| {
        let sessions = t.lookup(Ino::ROOT, "scratch/session", &mut ())?;
        match remove_tree(t, sessions, &alloc::format!("{id}")) {
            Ok(()) | Err(Errno::NoEnt) => Ok(()),
            Err(e) => Err(e),
        }
    })
}

/// Remove `name` from `dir`, and everything below it.
fn remove_tree(t: &mut TmpFs, dir: Ino, name: &str) -> Result<(), Errno> {
    let ino = t.lookup_child(dir, name, &mut ())?;
    if t.stat(ino, &mut ())?.kind == FileKind::Directory {
        while let Some((_, child, _)) = t.readdir(ino, 0, &mut ())? {
            let child = String::from(child);
            remove_tree(t, ino, &child)?;
        }
    }
    t.unlink(dir, name)
}

/// Empty `scratch/cache`: caches may be dropped at any time (memory
/// pressure, M6c). Returns the bytes freed.
pub fn drop_caches() -> usize {
    with_tmp(|t| {
        let before = t.used_bytes();
        let cache = t.lookup(Ino::ROOT, "scratch/cache", &mut ())?;
        let mut apps = Vec::new();
        let mut i = 0;
        while let Some((_, name, _)) = t.readdir(cache, i, &mut ())? {
            apps.push(String::from(name));
            i += 1;
        }
        for app in apps {
            let dir = t.lookup_child(cache, &app, &mut ())?;
            while let Some((_, child, _)) = t.readdir(dir, 0, &mut ())? {
                let child = String::from(child);
                remove_tree(t, dir, &child)?;
            }
        }
        Ok(before - t.used_bytes())
    })
    .unwrap_or(0)
}

// ---- Walking -----------------------------------------------------------------

fn disk_fs() -> Result<&'static Fs<'static>, Errno> {
    crate::docs::get().ok_or(Errno::NoEnt)
}

/// The walker's view of every filesystem, with the tmpfs locked.
struct Kernel<'a, R: Recorder> {
    tmp: &'a TmpFs,
    rec: &'a mut R,
}

impl<R: Recorder> Backend for Kernel<'_, R> {
    type Node = Node;

    fn lookup(&mut self, dir: Node, name: &str) -> Result<Node, Errno> {
        match dir {
            Node::Init(i) => init_fs()?.lookup(i, name).map(Node::Init),
            Node::Tmp(i) => self.tmp.lookup_child(i, name, self.rec).map(Node::Tmp),
            Node::Disk(i) => disk_fs()?.lookup(i, name).map(Node::Disk),
            Node::Ns(id, d) => namespace::lookup(id, d, name),
            Node::Union { upper, lower } => {
                match overlay::lookup(self.tmp, upper, init_fs()?, Some(lower), name, self.rec)? {
                    overlay::Entry::Upper(u) => Ok(Node::Tmp(u)),
                    overlay::Entry::Lower(l) => Ok(Node::Init(l)),
                    overlay::Entry::Both { upper, lower } => Ok(Node::Union { upper, lower }),
                }
            }
            Node::Dev(_) => Err(Errno::NotDir),
            Node::Proc(p) => crate::procfs::lookup(p, name).map(Node::Proc),
        }
    }

    fn kind(&mut self, node: Node) -> Result<FileKind, Errno> {
        kind_in(self.tmp, node, self.rec)
    }

    fn readlink(&mut self, node: Node, out: &mut String) -> Result<(), Errno> {
        match node {
            Node::Tmp(i) => {
                out.push_str(self.tmp.readlink(i, self.rec)?);
                Ok(())
            }
            Node::Init(i) => {
                out.push_str(init_fs()?.readlink(i)?);
                Ok(())
            }
            Node::Proc(p) => crate::procfs::readlink(p, out),
            _ => Err(Errno::Inval),
        }
    }
}

fn kind_in(tmp: &TmpFs, node: Node, rec: &mut impl Recorder) -> Result<FileKind, Errno> {
    match node {
        Node::Init(i) => init_fs()?.kind(i),
        Node::Tmp(i) => tmp.stat(i, rec).map(|s| s.kind),
        Node::Disk(i) => disk_fs()?.kind(i),
        Node::Ns(..) | Node::Union { .. } => Ok(FileKind::Directory),
        Node::Dev(_) => Ok(FileKind::CharDevice),
        Node::Proc(p) => Ok(crate::procfs::kind(p)),
    }
}

fn how(start: Node, follow_last: bool) -> Walk {
    Walk {
        root: start.is_ns_root(),
        follow_last,
    }
}

/// Resolve `path` from directory `start`, following links. Tmpfs reads are
/// recorded in `rec`. The caller holds no tmpfs lock; see [`resolve_in`]
/// for one that does.
pub fn resolve(start: Node, path: &str, rec: &mut impl Recorder) -> Result<Node, Errno> {
    with_tmp(|t| resolve_in(t, start, path, rec))
}

/// [`resolve`] with the tmpfs already locked.
pub fn resolve_in(
    tmp: &TmpFs,
    start: Node,
    path: &str,
    rec: &mut impl Recorder,
) -> Result<Node, Errno> {
    ns::resolve(&mut Kernel { tmp, rec }, start, path, how(start, true))
}

/// [`resolve`], not following a link in the last component.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn resolve_nofollow(start: Node, path: &str) -> Result<Node, Errno> {
    with_tmp(|t| {
        ns::resolve(
            &mut Kernel {
                tmp: t,
                rec: &mut (),
            },
            start,
            path,
            how(start, false),
        )
    })
}

/// The directory `path` names its last component in, and that name.
fn parent_in<'p>(tmp: &TmpFs, start: Node, path: &'p str) -> Result<(Node, &'p str), Errno> {
    ns::resolve_parent(
        &mut Kernel { tmp, rec: &mut () },
        start,
        path,
        how(start, true),
    )
}

fn disk_stat(ino: Ino) -> Result<Stat, Errno> {
    let mut st = disk_fs()?.stat(ino)?;
    st.ino |= DOCS_INO_BIT;
    Ok(st)
}

fn synth_stat(node: Node) -> Stat {
    let (kind, n) = match node {
        Node::Ns(id, d) => (FileKind::Directory, (u64::from(id.0) << 16) | u64::from(d)),
        Node::Dev(d) => (FileKind::CharDevice, (1 << 40) | d as u64),
        Node::Proc(p) => (crate::procfs::kind(p), crate::procfs::ino(p)),
        _ => (FileKind::Regular, 0),
    };
    Stat {
        kind,
        ino: SYNTH_INO_BIT | n,
        size: 0,
        version: 0,
    }
}

/// The kind of `node`.
pub fn kind(node: Node) -> Result<FileKind, Errno> {
    with_tmp(|t| kind_in(t, node, &mut ()))
}

/// `stat` of a tmpfs inode as user space sees it.
pub fn tmp_stat(tmp: &TmpFs, ino: Ino, rec: &mut impl Recorder) -> Result<Stat, Errno> {
    let mut st = tmp.stat(ino, rec)?;
    st.ino |= TMP_INO_BIT;
    Ok(st)
}

fn stat_in(tmp: &TmpFs, node: Node, rec: &mut impl Recorder) -> Result<Stat, Errno> {
    match node {
        Node::Init(ino) => init_fs()?.stat(ino),
        Node::Tmp(ino) | Node::Union { upper: ino, .. } => tmp_stat(tmp, ino, rec),
        Node::Disk(ino) => disk_stat(ino),
        Node::Ns(..) | Node::Dev(_) | Node::Proc(_) => Ok(synth_stat(node)),
    }
}

/// `stat` of `node`.
pub fn stat(node: Node, rec: &mut impl Recorder) -> Result<Stat, Errno> {
    with_tmp(|t| stat_in(t, node, rec))
}

/// Resolve `path` from `start` and `stat` it, atomically with respect to
/// tmpfs writes.
pub fn stat_path(start: Node, path: &str, rec: &mut impl Recorder) -> Result<Stat, Errno> {
    with_tmp(|t| stat_path_in(t, start, path, rec))
}

/// [`stat_path`] with the tmpfs already locked.
pub fn stat_path_in(
    tmp: &TmpFs,
    start: Node,
    path: &str,
    rec: &mut impl Recorder,
) -> Result<Stat, Errno> {
    let node = resolve_in(tmp, start, path, rec)?;
    stat_in(tmp, node, rec)
}

/// `lstat`: [`stat_path`] without following a final link.
pub fn lstat_path(start: Node, path: &str) -> Result<Stat, Errno> {
    with_tmp(|t| {
        let node = ns::resolve(
            &mut Kernel {
                tmp: t,
                rec: &mut (),
            },
            start,
            path,
            how(start, false),
        )?;
        stat_in(t, node, &mut ())
    })
}

/// Read file bytes at `offset` into `buf`.
pub fn read(node: Node, offset: u64, buf: &mut [u8]) -> Result<usize, Errno> {
    match node {
        Node::Init(ino) => init_fs()?.read(ino, offset, buf),
        Node::Tmp(ino) => with_tmp(|t| t.read(ino, offset, buf, &mut ())),
        Node::Disk(ino) => crate::docs::read(ino, offset, buf),
        Node::Ns(..) | Node::Union { .. } => Err(Errno::IsDir),
        Node::Proc(p) => crate::procfs::read(p, offset, buf),
        Node::Dev(Dev::Null) => Ok(0),
        Node::Dev(Dev::Zero) => {
            buf.fill(0);
            Ok(buf.len())
        }
        Node::Dev(Dev::Random | Dev::Urandom) => {
            for chunk in buf.chunks_mut(8) {
                let r = crate::rng::next().to_le_bytes();
                chunk.copy_from_slice(r.get(..chunk.len()).unwrap_or(&[]));
            }
            Ok(buf.len())
        }
    }
}

/// The whole contents of a file: borrowed from the OS image, or copied out
/// of the tmpfs (M9b: programs and libraries to load).
#[derive(Debug)]
pub enum Bytes {
    /// An image file, in place.
    Image(&'static [u8]),
    /// A copy.
    Owned(Vec<u8>),
}

impl core::ops::Deref for Bytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Bytes::Image(b) => b,
            Bytes::Owned(v) => v,
        }
    }
}

/// Largest file [`file_bytes`] copies out of the tmpfs.
pub const MAX_LOAD: u64 = 256 << 20;

/// The whole contents of regular file `node`.
pub fn file_bytes(node: Node) -> Result<Bytes, Errno> {
    match node {
        Node::Init(ino) => init_fs()?.contents(ino).map(Bytes::Image),
        Node::Tmp(ino) => with_tmp(|t| {
            let st = t.stat(ino, &mut ())?;
            if st.kind != FileKind::Regular {
                return Err(Errno::IsDir);
            }
            if st.size > MAX_LOAD {
                return Err(Errno::NoMem);
            }
            let mut v = Vec::new();
            v.try_reserve_exact(st.size as usize)
                .map_err(|_| Errno::NoMem)?;
            v.resize(st.size as usize, 0);
            let n = t.read(ino, 0, &mut v, &mut ())?;
            v.truncate(n);
            Ok(Bytes::Owned(v))
        }),
        Node::Disk(_) | Node::Dev(_) | Node::Proc(_) => Err(Errno::Inval),
        Node::Ns(..) | Node::Union { .. } => Err(Errno::IsDir),
    }
}

/// Write `data` at `offset` of a tmpfs file (or a device).
pub fn write(node: Node, offset: u64, data: &[u8]) -> Result<usize, Errno> {
    match node {
        Node::Init(_) | Node::Disk(_) | Node::Proc(_) => Err(Errno::ReadOnly),
        Node::Ns(..) | Node::Union { .. } => Err(Errno::IsDir),
        Node::Tmp(ino) => with_tmp(|t| t.write(ino, offset, data)),
        Node::Dev(_) => Ok(data.len()),
    }
}

/// The `index`-th entry of directory `dir`: `(stat ino, name, kind)`.
pub fn readdir(dir: Node, index: u64) -> Result<Option<(u64, String, FileKind)>, Errno> {
    with_tmp(|t| {
        let rec = &mut ();
        match dir {
            Node::Init(ino) => Ok(init_fs()?
                .readdir(ino, index)?
                .map(|(i, name, kind)| (i.0, String::from(name), kind))),
            Node::Tmp(ino) => Ok(t
                .readdir(ino, index, rec)?
                .map(|(i, name, kind)| (i.0 | TMP_INO_BIT, String::from(name), kind))),
            Node::Disk(ino) => Ok(disk_fs()?
                .readdir(ino, index)?
                .map(|(i, name, kind)| (i.0 | DOCS_INO_BIT, String::from(name), kind))),
            Node::Ns(id, d) => {
                let entries = namespace::list(id, d)?;
                let Some((name, node)) = usize::try_from(index)
                    .ok()
                    .and_then(|i| entries.into_iter().nth(i))
                else {
                    return Ok(None);
                };
                let st = stat_in(t, node, rec)?;
                Ok(Some((st.ino, name, st.kind)))
            }
            Node::Union { upper, lower } => {
                let list = overlay::list(t, upper, init_fs()?, Some(lower), rec)?;
                let Some((name, e)) = usize::try_from(index)
                    .ok()
                    .and_then(|i| list.into_iter().nth(i))
                else {
                    return Ok(None);
                };
                let node = match e {
                    overlay::Entry::Upper(u) => Node::Tmp(u),
                    overlay::Entry::Lower(l) => Node::Init(l),
                    overlay::Entry::Both { upper, lower } => Node::Union { upper, lower },
                };
                let st = stat_in(t, node, rec)?;
                Ok(Some((st.ino, name, st.kind)))
            }
            Node::Dev(_) => Err(Errno::NotDir),
            Node::Proc(p) => {
                let entries = crate::procfs::list(p)?;
                let Some((name, node)) = usize::try_from(index)
                    .ok()
                    .and_then(|i| entries.into_iter().nth(i))
                else {
                    return Ok(None);
                };
                let st = synth_stat(Node::Proc(node));
                Ok(Some((st.ino, name, st.kind)))
            }
        }
    })
}

/// Create `name` in directory `dir` (a tmpfs or overlay directory).
fn create_in(t: &mut TmpFs, dir: Node, name: &str, kind: FileKind) -> Result<Node, Errno> {
    match dir {
        Node::Tmp(p) => t.create(p, name, kind).map(Node::Tmp),
        Node::Union { upper, .. } => {
            overlay::prepare_create(t, upper, name)?;
            t.create(upper, name, kind).map(Node::Tmp)
        }
        _ => Err(Errno::ReadOnly),
    }
}

/// Open or create `path` from `start` (`flags`: `jako_abi::open_flags`).
/// Returns the node. Creation and truncation happen only in the tmpfs;
/// writing an image file through an overlay directory copies it up first.
pub fn open(start: Node, path: &str, flags: u64) -> Result<Node, Errno> {
    use jako_abi::open_flags as f;
    if path.len() > MAX_PATH {
        return Err(Errno::NameTooLong);
    }
    let create = flags & f::CREATE != 0;
    let writes = flags & (f::WRITE | f::TRUNCATE) != 0;
    with_tmp(|t| {
        let found = resolve_in(t, start, path, &mut ());
        let node = match found {
            Ok(_) if create && flags & f::EXCLUSIVE != 0 => return Err(Errno::Exist),
            Ok(node) => node,
            Err(Errno::NoEnt) if create => {
                let (dir, name) = parent_in(t, start, path)?;
                let kind = if flags & f::DIRECTORY != 0 {
                    FileKind::Directory
                } else {
                    FileKind::Regular
                };
                return create_in(t, dir, name, kind);
            }
            Err(e) => return Err(e),
        };
        let kind = kind_in(t, node, &mut ())?;
        if flags & f::DIRECTORY != 0 && kind != FileKind::Directory {
            return Err(Errno::NotDir);
        }
        if !writes {
            return Ok(node);
        }
        if kind == FileKind::Directory {
            return Err(Errno::IsDir);
        }
        let node = match node {
            Node::Tmp(_) | Node::Dev(_) => node,
            Node::Init(lower_file) => {
                // An image file is writable only through an overlay
                // directory, by copying it up.
                let (dir, name) = parent_in(t, start, path)?;
                let Node::Union { upper, .. } = dir else {
                    return Err(Errno::ReadOnly);
                };
                Node::Tmp(overlay::copy_up(t, upper, init_fs()?, lower_file, name)?)
            }
            _ => return Err(Errno::ReadOnly),
        };
        if let (Node::Tmp(ino), true) = (node, flags & f::TRUNCATE != 0) {
            t.truncate(ino, 0)?;
        }
        Ok(node)
    })
}

/// Remove the file, link or empty directory `path` from `start`. A link is
/// removed, not what it points to.
pub fn unlink(start: Node, path: &str) -> Result<(), Errno> {
    with_tmp(|t| {
        let (dir, name) = parent_in(t, start, path)?;
        match dir {
            Node::Tmp(parent) => t.unlink(parent, name),
            Node::Union { upper, lower } => {
                overlay::remove(t, upper, init_fs()?, Some(lower), name)
            }
            // Namespace entries are mount points; the image and the disk
            // are read-only. Report a missing name first, as Linux does.
            other => {
                ns::resolve(
                    &mut Kernel {
                        tmp: t,
                        rec: &mut (),
                    },
                    other,
                    name,
                    Walk {
                        root: false,
                        follow_last: false,
                    },
                )?;
                Err(Errno::ReadOnly)
            }
        }
    })
}

/// `rename(from, to)` (M9b): within the tmpfs, including overlay
/// directories. Renaming an image file through an overlay copies it up
/// first and leaves a whiteout; anything else on the image is read-only.
pub fn rename(start: Node, from: &str, to_start: Node, to: &str) -> Result<(), Errno> {
    let fs = init_fs()?;
    with_tmp(|t| {
        let (fd, fname) = parent_in(t, start, from)?;
        let (td, tname) = parent_in(t, to_start, to)?;
        let upper = |d: Node| match d {
            Node::Tmp(i) | Node::Union { upper: i, .. } => Ok(i),
            _ => Err(Errno::ReadOnly),
        };
        let (fu, tu) = (upper(fd)?, upper(td)?);
        let mut hide_lower = false;
        if let Node::Union { upper, lower } = fd {
            match overlay::lookup(t, upper, fs, Some(lower), fname, &mut ())? {
                overlay::Entry::Lower(l) => {
                    overlay::copy_up(t, upper, fs, l, fname)?;
                }
                // A directory with image contents would need every entry
                // copied up: not supported.
                overlay::Entry::Both { .. } => return Err(Errno::ReadOnly),
                overlay::Entry::Upper(_) => {}
            }
            hide_lower = fs.lookup(lower, fname).is_ok();
        }
        if let Node::Union { upper, .. } = td {
            overlay::prepare_create(t, upper, tname)?;
        }
        t.rename(fu, fname, tu, tname)?;
        if hide_lower && !(fu == tu && fname == tname) {
            t.create(
                fu,
                &alloc::format!("{}{fname}", overlay::WHITEOUT),
                FileKind::Regular,
            )?;
        }
        Ok(())
    })
}

/// Create a symbolic link at `path` (from `start`) pointing at `target`.
pub fn symlink(start: Node, path: &str, target: &str) -> Result<Node, Errno> {
    with_tmp(|t| {
        let (dir, name) = parent_in(t, start, path)?;
        match dir {
            Node::Tmp(p) => t.symlink(p, name, target).map(Node::Tmp),
            Node::Union { upper, .. } => {
                overlay::prepare_create(t, upper, name)?;
                t.symlink(upper, name, target).map(Node::Tmp)
            }
            _ => Err(Errno::ReadOnly),
        }
    })
}

/// The target of the link at `path` (from `start`).
pub fn readlink(start: Node, path: &str) -> Result<String, Errno> {
    with_tmp(|t| {
        let node = ns::resolve(
            &mut Kernel {
                tmp: t,
                rec: &mut (),
            },
            start,
            path,
            how(start, false),
        )?;
        let mut out = String::new();
        Kernel {
            tmp: t,
            rec: &mut (),
        }
        .readlink(node, &mut out)?;
        Ok(out)
    })
}

/// [`cfg_diff`] as text: `A`, `M` or `D`, a space, the path; one per line.
pub fn cfg_diff_text() -> Result<String, Errno> {
    let mut out = String::new();
    for (path, change) in cfg_diff()? {
        out.push(match change {
            overlay::Change::Added => 'A',
            overlay::Change::Modified => 'M',
            overlay::Change::Removed => 'D',
        });
        out.push(' ');
        out.push_str(&path);
        out.push('\n');
    }
    Ok(out)
}

/// `cfg diff`: what the configuration layer changes in `/etc`, as paths
/// relative to it.
pub fn cfg_diff() -> Result<Vec<(String, overlay::Change)>, Errno> {
    let lower = image_dir(DEFAULTS_ETC);
    with_tmp(|t| {
        let upper = t.lookup(Ino::ROOT, "cfg/system/etc", &mut ())?;
        overlay::diff(t, upper, init_fs()?, lower)
    })
}
