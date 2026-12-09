// SPDX-License-Identifier: GPL-2.0-only
//! Namespaces (M10, ADR-0035, ARCHITECTURE §15).
//!
//! A namespace is a small tree of synthetic directories whose entries are
//! nodes of the real filesystems ([`crate::vfs`]). It is what a process's
//! root handle names, so a process can reach only what its namespace
//! holds: there is no ambient root.
//!
//! Two views are built per session:
//! - **native**: `/os` (the OS image), `/cfg`, `/data`, `/scratch` (tmpfs
//!   domains), and `/docs` when a document disk is attached;
//! - **Linux**: a classic tree projected onto the same objects (the table
//!   in ARCHITECTURE §15.3). `/etc` is the overlay of the image's
//!   `defaults/etc` under `/cfg/system/etc`, `/tmp` is the session's
//!   scratch `tmp`, `/dev` holds devices, `/proc` is the synthetic one
//!   of [`crate::procfs`] (U5), `/sys` is empty.
//!
//! Namespaces are immutable once built and are shared: a process's
//! handles name its namespace by id, and a child that inherits the
//! handles inherits the namespace. They are kept in a registry; ids are
//! never reused. A [`reset`] (a fresh tmpfs) forgets which namespace
//! belongs to which session.

use crate::arch::sync::IrqSpinLock;
use crate::vfs::{self, Dev, Node};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use jako_abi::Errno;
use jako_fs::Ino;

/// A namespace's id in the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NsId(pub u32);

/// Which view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    /// The four domains.
    Native,
    /// The classic Linux tree.
    Linux,
}

/// One synthetic directory: sorted `(name, node)` entries.
type Dir = Vec<(String, Node)>;

/// A namespace.
#[derive(Debug)]
#[allow(dead_code)]
pub struct Namespace {
    /// The session it was built for.
    pub session: u32,
    /// Its view.
    pub view: View,
    /// Directory 0 is the root.
    dirs: Vec<Dir>,
}

struct Registry {
    all: Vec<Arc<Namespace>>,
    /// `(session, view) -> id` for namespaces built on the current tmpfs.
    by_session: Vec<(u32, View, NsId)>,
}

static REGISTRY: IrqSpinLock<Registry> = IrqSpinLock::new(Registry {
    all: Vec::new(),
    by_session: Vec::new(),
});

/// The boot session: kernel-started programs join it unless told
/// otherwise.
pub const BOOT_SESSION: u32 = 0;

static NEXT_SESSION: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);

/// A new session id (never reused).
pub fn new_session() -> u32 {
    NEXT_SESSION.fetch_add(1, core::sync::atomic::Ordering::Relaxed)
}

/// Forget the session-to-namespace map (the tmpfs was replaced).
pub fn reset() {
    REGISTRY.lock().by_session.clear();
}

fn get(id: NsId) -> Result<Arc<Namespace>, Errno> {
    REGISTRY
        .lock()
        .all
        .get(id.0 as usize)
        .cloned()
        .ok_or(Errno::BadHandle)
}

/// Whether an entry is there now: the document disk may be attached
/// after the namespace was built (or never).
fn present(node: Node) -> bool {
    !matches!(node, Node::Disk(_)) || crate::docs::get().is_some()
}

/// Look `name` up in synthetic directory `dir` of `id`.
pub fn lookup(id: NsId, dir: u16, name: &str) -> Result<Node, Errno> {
    let ns = get(id)?;
    let d = ns.dirs.get(usize::from(dir)).ok_or(Errno::BadHandle)?;
    d.iter()
        .find(|(n, node)| n == name && present(*node))
        .map(|(_, node)| *node)
        .ok_or(Errno::NoEnt)
}

/// The entries of synthetic directory `dir` of `id`, sorted by name.
pub fn list(id: NsId, dir: u16) -> Result<Vec<(String, Node)>, Errno> {
    let ns = get(id)?;
    let d = ns.dirs.get(usize::from(dir)).ok_or(Errno::BadHandle)?;
    Ok(d.iter().filter(|(_, n)| present(*n)).cloned().collect())
}

/// The session and view of `id`.
#[allow(dead_code)]
pub fn info(id: NsId) -> Option<(u32, View)> {
    get(id).ok().map(|n| (n.session, n.view))
}

/// The namespace of `session` in `view`, built on first use.
pub fn for_session(session: u32, view: View) -> Result<NsId, Errno> {
    if let Some(&(_, _, id)) = REGISTRY
        .lock()
        .by_session
        .iter()
        .find(|(s, v, _)| *s == session && *v == view)
    {
        return Ok(id);
    }
    let ns = build(session, view)?;
    let mut r = REGISTRY.lock();
    // Another CPU may have built it meanwhile.
    if let Some(&(_, _, id)) = r
        .by_session
        .iter()
        .find(|(s, v, _)| *s == session && *v == view)
    {
        return Ok(id);
    }
    let id = NsId(u32::try_from(r.all.len()).map_err(|_| Errno::NoSpace)?);
    r.all.try_reserve(1).map_err(|_| Errno::NoMem)?;
    r.by_session.try_reserve(1).map_err(|_| Errno::NoMem)?;
    // The synthetic nodes inside `ns` were built with the id it gets now.
    r.all.push(Arc::new(ns.with_id(id)));
    r.by_session.push((session, view, id));
    Ok(id)
}

/// The root node of `session`'s namespace in `view`.
pub fn root(session: u32, view: View) -> Result<Node, Errno> {
    Ok(Node::Ns(for_session(session, view)?, 0))
}

/// Where the Linux userland lives in the OS image (usr-merged).
pub const LINUX_USR: &str = "linux/usr";

/// A synthetic node before the namespace has its id.
const PENDING: NsId = NsId(u32::MAX);

impl Namespace {
    fn with_id(mut self, id: NsId) -> Namespace {
        for d in &mut self.dirs {
            for (_, node) in d.iter_mut() {
                if let Node::Ns(n, i) = *node
                    && n == PENDING
                {
                    *node = Node::Ns(id, i);
                }
            }
        }
        self
    }
}

/// Builds the directories of one namespace.
struct Builder {
    dirs: Vec<Dir>,
}

impl Builder {
    fn new() -> Self {
        Builder {
            dirs: alloc::vec![Vec::new()],
        }
    }

    /// A new synthetic directory; returns its node.
    fn dir(&mut self) -> Node {
        self.dirs.push(Vec::new());
        Node::Ns(PENDING, (self.dirs.len() - 1) as u16)
    }

    fn put(&mut self, dir: Node, name: &str, node: Node) {
        let Node::Ns(_, d) = dir else { return };
        if let Some(entries) = self.dirs.get_mut(usize::from(d)) {
            entries.push((String::from(name), node));
            entries.sort_by(|a, b| a.0.cmp(&b.0));
        }
    }

    fn root(&self) -> Node {
        Node::Ns(PENDING, 0)
    }
}

fn tmp(path: &str) -> Result<Node, Errno> {
    vfs::tmp_dir(path).map(Node::Tmp)
}

fn build(session: u32, view: View) -> Result<Namespace, Errno> {
    let session_tmp = Node::Tmp(vfs::session_tmp(session)?);
    let image = |p: &str| vfs::image_dir(p).map(Node::Init);
    let mut b = Builder::new();
    let root = b.root();
    match view {
        View::Native => {
            b.put(root, "os", Node::ROOT);
            b.put(root, "cfg", tmp("cfg")?);
            b.put(root, "data", tmp("data")?);
            b.put(root, "scratch", tmp("scratch")?);
            // Listed only while a document disk is attached (`present`).
            b.put(root, "docs", Node::Disk(Ino::ROOT));
        }
        View::Linux => {
            // Usr-merged (ARCHITECTURE §15.3): `/bin`, `/sbin`, `/lib` and
            // `/lib64` are the image's `linux/usr/bin` and `linux/usr/lib`.
            for (name, sub) in [
                ("bin", "bin"),
                ("sbin", "bin"),
                ("lib", "lib"),
                ("lib64", "lib"),
            ] {
                if let Some(n) = image(&alloc::format!("{LINUX_USR}/{sub}")) {
                    b.put(root, name, n);
                }
            }
            let usr = b.dir();
            b.put(root, "usr", usr);
            for (name, node) in vfs::image_children(LINUX_USR) {
                if name != "local" {
                    b.put(usr, &name, node);
                }
            }
            b.put(usr, "local", tmp("data/local")?);
            let etc_upper = vfs::tmp_dir("cfg/system/etc")?;
            let etc = match vfs::image_dir(vfs::DEFAULTS_ETC) {
                Some(lower) => Node::Union {
                    upper: etc_upper,
                    lower,
                },
                None => Node::Tmp(etc_upper),
            };
            b.put(root, "etc", etc);
            b.put(root, "home", tmp("data/users")?);
            b.put(root, "root", tmp("data/users/root")?);
            b.put(root, "tmp", session_tmp);
            b.put(root, "opt", tmp("data/opt")?);
            b.put(root, "srv", tmp("data/srv")?);
            let run = tmp("scratch/boot/run")?;
            b.put(root, "run", run);
            let mnt = tmp("scratch/boot/mnt")?;
            b.put(root, "mnt", mnt);
            b.put(root, "media", mnt);
            let var = b.dir();
            b.put(root, "var", var);
            for name in ["lib", "log", "spool", "mail"] {
                b.put(var, name, tmp(&alloc::format!("data/system/var/{name}"))?);
            }
            b.put(var, "cache", tmp("scratch/cache/system")?);
            b.put(var, "tmp", tmp("scratch/boot/vartmp")?);
            b.put(var, "run", run);
            let dev = b.dir();
            b.put(root, "dev", dev);
            for (name, d) in Dev::ALL {
                b.put(dev, name, Node::Dev(d));
            }
            b.put(root, "proc", Node::Proc(crate::procfs::P::ROOT));
            let sys = b.dir();
            b.put(root, "sys", sys);
        }
    }
    Ok(Namespace {
        session,
        view,
        dirs: b.dirs,
    })
}
