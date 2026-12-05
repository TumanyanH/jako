// SPDX-License-Identifier: GPL-2.0-only
//! Overlay directories (M10, ADR-0035): a writable tmpfs directory over a
//! read-only image directory, the way `/etc` is `/os/defaults/etc` under
//! `/cfg/system/etc`.
//!
//! - **Lookup:** the upper (tmpfs) name wins; otherwise the lower (image)
//!   name shows through, unless the upper has a whiteout for it.
//! - **Writes never touch the lower layer.** Writing a lower file copies it
//!   up first ([`copy_up`]); removing a lower name leaves a whiteout
//!   ([`remove`]): an empty upper file named [`WHITEOUT`]`name`, hidden
//!   from lookups and listings.
//! - **Directories:** every lower directory visible through an overlay has
//!   an upper directory ([`mirror_dirs`] creates them up front), so
//!   creating a name anywhere in the overlay is always a plain tmpfs
//!   create.
//! - **What changed** is exactly the upper layer: [`diff`] lists it
//!   against the lower one (`cfg diff`).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use jako_abi::{Errno, FileKind};

use crate::tmpfs::{Recorder, TmpFs};
use crate::{Fs, Ino, MAX_NAME};

/// Prefix of a whiteout entry in an upper directory (the aufs and
/// overlayfs-on-tmpfs convention).
pub const WHITEOUT: &str = ".wh.";

/// What a name in an overlay directory is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    /// Only (or also, for files) in the upper layer.
    Upper(Ino),
    /// Only in the lower layer: a read-only file.
    Lower(Ino),
    /// A directory in both layers: an overlay directory again.
    Both {
        /// The upper directory.
        upper: Ino,
        /// The lower directory.
        lower: Ino,
    },
}

fn whiteout_name(name: &str) -> Result<String, Errno> {
    if name.len() + WHITEOUT.len() > MAX_NAME {
        return Err(Errno::NameTooLong);
    }
    Ok(format!("{WHITEOUT}{name}"))
}

/// Whether `name` is visible at all (whiteouts are internal).
pub fn visible(name: &str) -> bool {
    !name.starts_with(WHITEOUT)
}

fn lower_child(lower: &Fs<'_>, dir: Option<Ino>, name: &str) -> Option<Ino> {
    lower.lookup(dir?, name).ok()
}

fn tmp_child(
    upper: &TmpFs,
    dir: Ino,
    name: &str,
    rec: &mut impl Recorder,
) -> Result<Option<Ino>, Errno> {
    match upper.lookup_child(dir, name, rec) {
        Ok(i) => Ok(Some(i)),
        Err(Errno::NoEnt) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Look `name` up in the overlay directory (`up`, `lo`).
pub fn lookup(
    upper: &TmpFs,
    up: Ino,
    lower: &Fs<'_>,
    lo: Option<Ino>,
    name: &str,
    rec: &mut impl Recorder,
) -> Result<Entry, Errno> {
    if !visible(name) {
        return Err(Errno::NoEnt);
    }
    if let Some(u) = tmp_child(upper, up, name, rec)? {
        let is_dir = upper.stat(u, rec)?.kind == FileKind::Directory;
        return Ok(match lower_child(lower, lo, name) {
            Some(l) if is_dir && lower.kind(l)? == FileKind::Directory => {
                Entry::Both { upper: u, lower: l }
            }
            _ => Entry::Upper(u),
        });
    }
    if tmp_child(upper, up, &whiteout_name(name)?, rec)?.is_some() {
        return Err(Errno::NoEnt);
    }
    match lower_child(lower, lo, name) {
        Some(l) => Ok(Entry::Lower(l)),
        None => Err(Errno::NoEnt),
    }
}

/// The merged, sorted listing of the overlay directory: `(name, entry)`.
pub fn list(
    upper: &TmpFs,
    up: Ino,
    lower: &Fs<'_>,
    lo: Option<Ino>,
    rec: &mut impl Recorder,
) -> Result<Vec<(String, Entry)>, Errno> {
    let mut names: Vec<String> = Vec::new();
    let mut i = 0;
    while let Some((_, name, _)) = upper.readdir(up, i, rec)? {
        if visible(name) {
            names.push(String::from(name));
        }
        i += 1;
    }
    if let Some(lo) = lo {
        let mut i = 0;
        while let Some((_, name, _)) = lower.readdir(lo, i)? {
            names.push(String::from(name));
            i += 1;
        }
    }
    names.sort();
    names.dedup();
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        match lookup(upper, up, lower, lo, &name, rec) {
            Ok(e) => out.push((name, e)),
            Err(Errno::NoEnt) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

/// Make `name` creatable in the upper directory: drop its whiteout.
pub fn prepare_create(upper: &mut TmpFs, up: Ino, name: &str) -> Result<(), Errno> {
    match upper.unlink(up, &whiteout_name(name)?) {
        Ok(()) | Err(Errno::NoEnt) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Copy the lower file `lo_file` into the upper directory as `name`, and
/// return the new upper file. The lower file is unchanged.
pub fn copy_up(
    upper: &mut TmpFs,
    up: Ino,
    lower: &Fs<'_>,
    lo_file: Ino,
    name: &str,
) -> Result<Ino, Errno> {
    if lower.kind(lo_file)? != FileKind::Regular {
        return Err(Errno::IsDir);
    }
    let data = lower.contents(lo_file)?;
    prepare_create(upper, up, name)?;
    let ino = upper.create(up, name, FileKind::Regular)?;
    if let Err(e) = upper.write(ino, 0, data) {
        let _ = upper.unlink(up, name);
        return Err(e);
    }
    Ok(ino)
}

/// Remove `name` from the overlay directory: the upper entry goes, and a
/// lower one is hidden by a whiteout. A directory must be empty in the
/// merged view (`NotEmpty`).
pub fn remove(
    upper: &mut TmpFs,
    up: Ino,
    lower: &Fs<'_>,
    lo: Option<Ino>,
    name: &str,
) -> Result<(), Errno> {
    let entry = lookup(upper, up, lower, lo, name, &mut ())?;
    if let Entry::Both { upper: u, lower: l } = entry
        && !list(upper, u, lower, Some(l), &mut ())?.is_empty()
    {
        return Err(Errno::NotEmpty);
    }
    if let Entry::Upper(u) | Entry::Both { upper: u, .. } = entry {
        // An emptied merged directory may still hold whiteouts.
        if upper.stat(u, &mut ())?.kind == FileKind::Directory {
            let mut wh = Vec::new();
            let mut i = 0;
            while let Some((_, n, _)) = upper.readdir(u, i, &mut ())? {
                if !visible(n) {
                    wh.push(String::from(n));
                }
                i += 1;
            }
            for n in wh {
                upper.unlink(u, &n)?;
            }
        }
        upper.unlink(up, name)?;
    }
    if lower_child(lower, lo, name).is_some() {
        upper.create(up, &whiteout_name(name)?, FileKind::Regular)?;
    }
    Ok(())
}

/// Create an upper directory for every lower directory under (`up`,
/// `lo`), recursively, unless a whiteout or an upper file hides it.
pub fn mirror_dirs(upper: &mut TmpFs, up: Ino, lower: &Fs<'_>, lo: Ino) -> Result<(), Errno> {
    let mut i = 0;
    let mut dirs = Vec::new();
    while let Some((l, name, kind)) = lower.readdir(lo, i)? {
        if kind == FileKind::Directory {
            dirs.push((l, String::from(name)));
        }
        i += 1;
    }
    for (l, name) in dirs {
        match lookup(upper, up, lower, Some(lo), &name, &mut ())? {
            Entry::Both { upper: u, .. } => mirror_dirs(upper, u, lower, l)?,
            Entry::Lower(_) => {
                let u = upper.create(up, &name, FileKind::Directory)?;
                mirror_dirs(upper, u, lower, l)?;
            }
            Entry::Upper(_) => {}
        }
    }
    Ok(())
}

/// A change in the upper layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Change {
    /// The name exists only in the upper layer.
    Added,
    /// A lower file replaced by different contents (or a different kind).
    Modified,
    /// A lower name hidden by a whiteout.
    Removed,
}

/// Everything the upper layer changes relative to the lower one, as
/// `(path relative to the overlay root, change)`, sorted by path.
/// Directories that only mirror a lower directory are not changes; a copied
/// up file whose bytes equal the lower file's is not one either.
pub fn diff(
    upper: &TmpFs,
    up: Ino,
    lower: &Fs<'_>,
    lo: Option<Ino>,
) -> Result<Vec<(String, Change)>, Errno> {
    let mut out = Vec::new();
    diff_into(upper, up, lower, lo, "", &mut out)?;
    out.sort();
    Ok(out)
}

fn diff_into(
    upper: &TmpFs,
    up: Ino,
    lower: &Fs<'_>,
    lo: Option<Ino>,
    prefix: &str,
    out: &mut Vec<(String, Change)>,
) -> Result<(), Errno> {
    let mut i = 0;
    let mut entries = Vec::new();
    while let Some((ino, name, kind)) = upper.readdir(up, i, &mut ())? {
        entries.push((ino, String::from(name), kind));
        i += 1;
    }
    for (ino, name, kind) in entries {
        if let Some(hidden) = name.strip_prefix(WHITEOUT) {
            if lower_child(lower, lo, hidden).is_some() {
                out.push((format!("{prefix}{hidden}"), Change::Removed));
            }
            continue;
        }
        let path = format!("{prefix}{name}");
        let below = lower_child(lower, lo, &name);
        let below_kind = below.map(|l| lower.kind(l)).transpose()?;
        match (kind, below, below_kind) {
            (FileKind::Directory, Some(l), Some(FileKind::Directory)) => {
                diff_into(upper, ino, lower, Some(l), &format!("{path}/"), out)?;
            }
            (FileKind::Directory, None, _) => {
                out.push((format!("{path}/"), Change::Added));
                diff_into(upper, ino, lower, None, &format!("{path}/"), out)?;
            }
            (_, None, _) => out.push((path, Change::Added)),
            (FileKind::Regular, Some(l), Some(FileKind::Regular)) => {
                let size = upper.stat(ino, &mut ())?.size as usize;
                let mut mine = alloc::vec![0u8; size];
                let n = upper.read(ino, 0, &mut mine, &mut ())?;
                if mine.get(..n) != Some(lower.contents(l)?) {
                    out.push((path, Change::Modified));
                }
            }
            _ => out.push((path, Change::Modified)),
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use super::*;
    use crate::tar::{self, Entry as TarEntry};
    use crate::tmpfs::Limits;

    fn image() -> Vec<u8> {
        tar::write(&[
            TarEntry::dir("etc"),
            TarEntry::file("etc/motd", b"hello\n"),
            TarEntry::file("etc/hosts", b"127.0.0.1 localhost\n"),
            TarEntry::dir("etc/ssl"),
            TarEntry::file("etc/ssl/cert.pem", b"PEM"),
        ])
        .unwrap()
    }

    fn setup(archive: &[u8]) -> (Fs<'_>, Ino, TmpFs, Ino) {
        let fs = Fs::from_tar(archive).unwrap();
        let lo = fs.lookup(Ino::ROOT, "etc").unwrap();
        let mut t = TmpFs::new(Limits::default());
        let up = t.create(Ino::ROOT, "etc", FileKind::Directory).unwrap();
        mirror_dirs(&mut t, up, &fs, lo).unwrap();
        (fs, lo, t, up)
    }

    fn read(t: &TmpFs, ino: Ino) -> Vec<u8> {
        let mut b = alloc::vec![0u8; 256];
        let n = t.read(ino, 0, &mut b, &mut ()).unwrap();
        b.truncate(n);
        b
    }

    fn names(l: &[(String, Entry)]) -> Vec<&str> {
        l.iter().map(|(n, _)| n.as_str()).collect()
    }

    #[test]
    fn lower_names_show_through_and_dirs_are_mirrored() {
        let a = image();
        let (fs, lo, t, up) = setup(&a);
        assert!(matches!(
            lookup(&t, up, &fs, Some(lo), "motd", &mut ()),
            Ok(Entry::Lower(_))
        ));
        assert!(matches!(
            lookup(&t, up, &fs, Some(lo), "ssl", &mut ()),
            Ok(Entry::Both { .. })
        ));
        assert_eq!(
            lookup(&t, up, &fs, Some(lo), "nope", &mut ()),
            Err(Errno::NoEnt)
        );
        assert_eq!(
            names(&list(&t, up, &fs, Some(lo), &mut ()).unwrap()),
            ["hosts", "motd", "ssl"]
        );
        assert!(
            diff(&t, up, &fs, Some(lo)).unwrap().is_empty(),
            "mirroring changes nothing"
        );
    }

    #[test]
    fn copy_up_writes_the_upper_layer_only() {
        let a = image();
        let (fs, lo, mut t, up) = setup(&a);
        let Entry::Lower(l) = lookup(&t, up, &fs, Some(lo), "motd", &mut ()).unwrap() else {
            panic!()
        };
        let u = copy_up(&mut t, up, &fs, l, "motd").unwrap();
        assert_eq!(read(&t, u), b"hello\n");
        assert!(
            diff(&t, up, &fs, Some(lo)).unwrap().is_empty(),
            "an identical copy is no change"
        );
        t.truncate(u, 0).unwrap();
        t.write(u, 0, b"welcome\n").unwrap();
        assert_eq!(
            lookup(&t, up, &fs, Some(lo), "motd", &mut ()),
            Ok(Entry::Upper(u))
        );
        assert_eq!(
            fs.contents(l).unwrap(),
            b"hello\n",
            "the image is untouched"
        );
        assert_eq!(
            diff(&t, up, &fs, Some(lo)).unwrap(),
            [(String::from("motd"), Change::Modified)]
        );
    }

    #[test]
    fn removing_leaves_a_hidden_whiteout_and_recreating_drops_it() {
        let a = image();
        let (fs, lo, mut t, up) = setup(&a);
        remove(&mut t, up, &fs, Some(lo), "hosts").unwrap();
        assert_eq!(
            lookup(&t, up, &fs, Some(lo), "hosts", &mut ()),
            Err(Errno::NoEnt)
        );
        assert_eq!(
            names(&list(&t, up, &fs, Some(lo), &mut ()).unwrap()),
            ["motd", "ssl"]
        );
        assert_eq!(
            lookup(&t, up, &fs, Some(lo), ".wh.hosts", &mut ()),
            Err(Errno::NoEnt)
        );
        assert_eq!(
            diff(&t, up, &fs, Some(lo)).unwrap(),
            [(String::from("hosts"), Change::Removed)]
        );
        prepare_create(&mut t, up, "hosts").unwrap();
        let n = t.create(up, "hosts", FileKind::Regular).unwrap();
        assert_eq!(
            lookup(&t, up, &fs, Some(lo), "hosts", &mut ()),
            Ok(Entry::Upper(n))
        );
        assert_eq!(
            diff(&t, up, &fs, Some(lo)).unwrap(),
            [(String::from("hosts"), Change::Modified)]
        );
    }

    #[test]
    fn directories_must_be_empty_in_the_merged_view() {
        let a = image();
        let (fs, lo, mut t, up) = setup(&a);
        assert_eq!(
            remove(&mut t, up, &fs, Some(lo), "ssl"),
            Err(Errno::NotEmpty)
        );
        let Entry::Both {
            upper: su,
            lower: sl,
        } = lookup(&t, up, &fs, Some(lo), "ssl", &mut ()).unwrap()
        else {
            panic!()
        };
        remove(&mut t, su, &fs, Some(sl), "cert.pem").unwrap();
        remove(&mut t, up, &fs, Some(lo), "ssl").unwrap();
        assert_eq!(
            lookup(&t, up, &fs, Some(lo), "ssl", &mut ()),
            Err(Errno::NoEnt)
        );
        assert_eq!(
            diff(&t, up, &fs, Some(lo)).unwrap(),
            [(String::from("ssl"), Change::Removed)]
        );
    }

    #[test]
    fn new_files_and_dirs_are_additions() {
        let a = image();
        let (fs, lo, mut t, up) = setup(&a);
        let d = t.create(up, "app", FileKind::Directory).unwrap();
        t.create(d, "app.conf", FileKind::Regular).unwrap();
        t.create(up, "new", FileKind::Regular).unwrap();
        assert_eq!(
            diff(&t, up, &fs, Some(lo)).unwrap(),
            [
                (String::from("app/"), Change::Added),
                (String::from("app/app.conf"), Change::Added),
                (String::from("new"), Change::Added),
            ]
        );
        // The image itself has no whiteouts to show.
        assert!(visible("motd") && !visible(".wh.motd"));
    }
}
