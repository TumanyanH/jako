// SPDX-License-Identifier: GPL-2.0-only
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

extern crate std;

use super::*;
use std::collections::BTreeMap;
use std::format;
use std::string::{String, ToString};
use std::vec;
use std::vec::Vec;

fn fs() -> TmpFs {
    TmpFs::new(Limits::default())
}

/// Collects a read-set.
#[derive(Default, Debug, Clone)]
struct Set(Vec<(Object, u64)>);

impl Recorder for Set {
    fn read(&mut self, o: Object, v: u64) {
        self.0.push((o, v));
    }
}

impl Set {
    fn valid(&self, fs: &TmpFs) -> bool {
        self.0.iter().all(|&(o, v)| fs.version(o) == Some(v))
    }
}

#[test]
fn create_write_read_unlink() {
    let mut f = fs();
    let docs = f.create(Ino::ROOT, "docs", FileKind::Directory).unwrap();
    let a = f.create(docs, "a.md", FileKind::Regular).unwrap();
    assert_eq!(f.write(a, 0, b"hello").unwrap(), 5);
    assert_eq!(f.write(a, 8, b"!").unwrap(), 1); // gap is zero-filled
    let mut buf = [0xFFu8; 16];
    let n = f.read(a, 0, &mut buf, &mut ()).unwrap();
    assert_eq!(&buf[..n], b"hello\0\0\0!");
    assert_eq!(f.lookup(Ino::ROOT, "/docs/a.md", &mut ()).unwrap(), a);
    assert_eq!(f.stat(a, &mut ()).unwrap().size, 9);
    assert_eq!(f.used_bytes(), 9);
    assert_eq!(f.create(docs, "a.md", FileKind::Regular), Err(Errno::Exist));
    assert_eq!(f.unlink(Ino::ROOT, "docs"), Err(Errno::NotEmpty));
    f.unlink(docs, "a.md").unwrap();
    assert_eq!(f.lookup(docs, "a.md", &mut ()), Err(Errno::NoEnt));
    assert_eq!(f.read(a, 0, &mut buf, &mut ()), Err(Errno::BadHandle));
    assert_eq!(f.used_bytes(), 0);
    f.unlink(Ino::ROOT, "docs").unwrap();
    assert_eq!(f.inodes(), 1);
}

#[test]
fn errors_and_capabilities() {
    let mut f = fs();
    let d = f.create(Ino::ROOT, "d", FileKind::Directory).unwrap();
    let x = f.create(d, "x", FileKind::Regular).unwrap();
    for bad in ["", ".", "..", "a/b"] {
        assert_eq!(f.create(d, bad, FileKind::Regular), Err(Errno::Inval));
    }
    assert_eq!(f.lookup(d, "..", &mut ()), Err(Errno::NotCapable));
    assert_eq!(f.lookup(d, "x/..", &mut ()), Ok(d));
    assert_eq!(f.lookup(d, "x/y", &mut ()), Err(Errno::NotDir));
    assert_eq!(f.create(x, "y", FileKind::Regular), Err(Errno::NotDir));
    assert_eq!(f.write(d, 0, b"z"), Err(Errno::IsDir));
    assert_eq!(f.write(x, 10, b""), Ok(0));
    assert_eq!(
        f.stat(x, &mut ()).unwrap().size,
        0,
        "empty writes don't extend"
    );
    let long = "n".repeat(MAX_NAME + 1);
    assert_eq!(
        f.create(d, &long, FileKind::Regular),
        Err(Errno::NameTooLong)
    );
}

#[test]
fn limits_are_errors() {
    let mut f = TmpFs::new(Limits {
        max_bytes: 10,
        max_inodes: 3,
    });
    let a = f.create(Ino::ROOT, "a", FileKind::Regular).unwrap();
    f.create(Ino::ROOT, "b", FileKind::Regular).unwrap();
    assert_eq!(
        f.create(Ino::ROOT, "c", FileKind::Regular),
        Err(Errno::NoSpace)
    );
    assert_eq!(f.write(a, 0, b"0123456789"), Ok(10));
    let before = f.stat(a, &mut ()).unwrap();
    assert_eq!(f.write(a, 10, b"x"), Err(Errno::NoSpace));
    assert_eq!(f.truncate(a, 11), Err(Errno::NoSpace));
    assert_eq!(
        f.stat(a, &mut ()).unwrap(),
        before,
        "a failed write changes nothing"
    );
    f.truncate(a, 4).unwrap();
    assert_eq!(f.used_bytes(), 4);
    f.unlink(Ino::ROOT, "b").unwrap();
    assert!(
        f.create(Ino::ROOT, "c", FileKind::Regular).is_ok(),
        "slot reused"
    );
}

#[test]
fn versions_are_page_granular() {
    let mut f = fs();
    let a = f.create(Ino::ROOT, "a", FileKind::Regular).unwrap();
    f.write(a, 0, &vec![1u8; 6 * PAGE]).unwrap();
    // Read page 0 only.
    let mut rs = Set::default();
    let mut buf = vec![0u8; PAGE];
    f.read(a, 0, &mut buf, &mut rs).unwrap();
    assert_eq!(
        rs.0.iter().map(|(o, _)| *o).collect::<Vec<_>>(),
        [Object::Size(a), Object::Page(a, 0)]
    );
    // A write inside page 5 leaves the read valid.
    f.write(a, 5 * PAGE as u64 + 7, b"x").unwrap();
    assert!(rs.valid(&f));
    // Growing the file changes its size: the read is stale.
    f.write(a, 6 * PAGE as u64, b"y").unwrap();
    assert!(!rs.valid(&f));
    // A read near the end depends on the size too.
    let mut rs = Set::default();
    f.read(a, 0, &mut buf, &mut rs).unwrap();
    f.write(a, 1, b"z").unwrap();
    assert!(!rs.valid(&f), "page 0 changed");
}

#[test]
fn lookups_record_directories_and_removal_is_gone() {
    let mut f = fs();
    let d = f.create(Ino::ROOT, "d", FileKind::Directory).unwrap();
    let mut rs = Set::default();
    assert_eq!(f.lookup(Ino::ROOT, "d/missing", &mut rs), Err(Errno::NoEnt));
    assert!(rs.valid(&f));
    // Creating the missing name makes the failed lookup stale.
    f.create(d, "missing", FileKind::Regular).unwrap();
    assert!(!rs.valid(&f));
    let mut rs = Set::default();
    let x = f.lookup(Ino::ROOT, "d/missing", &mut rs).unwrap();
    let mut st = Set::default();
    f.stat(x, &mut st).unwrap();
    f.unlink(d, "missing").unwrap();
    assert!(!rs.valid(&f));
    assert_eq!(f.version(Object::Meta(x)), None);
    assert!(!st.valid(&f));
    // A new file in the reused slot never matches the old versions.
    let y = f.create(d, "missing", FileKind::Regular).unwrap();
    assert_ne!(x, y);
    assert!(!st.valid(&f));
}

#[test]
fn truncate_bumps_the_tail() {
    let mut f = fs();
    let a = f.create(Ino::ROOT, "a", FileKind::Regular).unwrap();
    f.write(a, 0, &vec![7u8; 3 * PAGE]).unwrap();
    let (mut p0, mut p2) = (Set::default(), Set::default());
    let mut buf = [0u8; 8];
    f.read(a, 0, &mut buf, &mut p0).unwrap();
    f.read(a, 2 * PAGE as u64, &mut buf, &mut p2).unwrap();
    f.truncate(a, PAGE as u64 + 1).unwrap();
    assert_eq!(f.version(Object::Page(a, 2)), None);
    assert!(!p2.valid(&f));
    assert!(!p0.valid(&f), "size changed");
    assert!(f.version(Object::Page(a, 0)).is_some());
}

/// A read the property test can repeat.
#[derive(Debug, Clone)]
enum Read {
    File {
        path: String,
        offset: u64,
        len: usize,
    },
    Stat {
        path: String,
    },
    Dir {
        path: String,
        index: u64,
    },
}

fn run(f: &TmpFs, r: &Read, rec: &mut impl Recorder) -> String {
    match r {
        Read::File { path, offset, len } => match f.lookup(Ino::ROOT, path, rec) {
            Ok(ino) => {
                let mut buf = vec![0u8; *len];
                match f.read(ino, *offset, &mut buf, rec) {
                    Ok(n) => format!("data {:?}", &buf[..n]),
                    Err(e) => format!("{e:?}"),
                }
            }
            Err(e) => format!("{e:?}"),
        },
        Read::Stat { path } => match f.lookup(Ino::ROOT, path, rec) {
            Ok(ino) => match f.stat(ino, rec) {
                Ok(s) => format!("stat {:?} {} {}", s.kind, s.size, s.version),
                Err(e) => format!("{e:?}"),
            },
            Err(e) => format!("{e:?}"),
        },
        Read::Dir { path, index } => match f.lookup(Ino::ROOT, path, rec) {
            Ok(ino) => match f.readdir(ino, *index, rec) {
                Ok(Some((child, name, kind))) => format!("entry {} {name} {kind:?}", child.0),
                Ok(None) => "end".to_string(),
                Err(e) => format!("{e:?}"),
            },
            Err(e) => format!("{e:?}"),
        },
    }
}

/// Soundness for speculation: after every random mutation, every earlier
/// read whose recorded versions are all unchanged gives the same result
/// when run again. Contents are also checked against a model.
#[test]
fn reads_with_valid_versions_are_repeatable() {
    let mut seed: u64 = 0xDEAD_BEEF_1234_5679;
    let mut next = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let mut f = TmpFs::new(Limits {
        max_bytes: 64 * PAGE,
        max_inodes: 16,
    });
    let dirs = ["", "a", "b"];
    let names = ["x", "y", "z"];
    for d in &dirs[1..] {
        f.create(Ino::ROOT, d, FileKind::Directory).unwrap();
    }
    let mut model: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut reads: Vec<(Read, Set, String)> = Vec::new();
    let (mut kept, mut invalidated) = (0u64, 0u64);
    for step in 0..20_000 {
        let dir = dirs[next(3) as usize];
        let name = names[next(3) as usize];
        let path = if dir.is_empty() {
            name.to_string()
        } else {
            format!("{dir}/{name}")
        };
        let dino = if dir.is_empty() {
            Ino::ROOT
        } else {
            f.lookup(Ino::ROOT, dir, &mut ()).unwrap()
        };
        match next(10) {
            0 => {
                if f.create(dino, name, FileKind::Regular).is_ok() {
                    model.insert(path, Vec::new());
                }
            }
            1 => {
                if f.unlink(dino, name).is_ok() {
                    model.remove(&path);
                }
            }
            2..=4 => {
                if let Ok(ino) = f.lookup(Ino::ROOT, &path, &mut ()) {
                    let offset = next(6 * PAGE as u64);
                    let data = vec![(step % 251) as u8; 1 + next(2 * PAGE as u64) as usize];
                    if f.write(ino, offset, &data).is_ok() {
                        let m = model.get_mut(&path).unwrap();
                        let end = offset as usize + data.len();
                        if m.len() < end {
                            m.resize(end, 0);
                        }
                        m[offset as usize..end].copy_from_slice(&data);
                    }
                }
            }
            5 => {
                if let Ok(ino) = f.lookup(Ino::ROOT, &path, &mut ()) {
                    let len = next(6 * PAGE as u64);
                    if f.truncate(ino, len).is_ok() {
                        model.get_mut(&path).unwrap().resize(len as usize, 0);
                    }
                }
            }
            _ => {
                let r = match next(3) {
                    0 => Read::File {
                        path,
                        offset: next(7 * PAGE as u64),
                        len: 1 + next(3 * PAGE as u64) as usize,
                    },
                    1 => Read::Stat { path },
                    _ => Read::Dir {
                        path: dir.to_string(),
                        index: next(4),
                    },
                };
                let mut rs = Set::default();
                let out = run(&f, &r, &mut rs);
                if let Read::File { path, offset, len } = &r
                    && let Some(m) = model.get(path)
                {
                    let start = (*offset as usize).min(m.len());
                    let end = (start + len).min(m.len());
                    assert_eq!(out, format!("data {:?}", &m[start..end]), "step {step}");
                }
                if reads.len() < 64 {
                    reads.push((r, rs, out));
                } else {
                    reads[next(64) as usize] = (r, rs, out);
                }
            }
        }
        // Every read whose versions all still hold must repeat exactly.
        reads.retain(|(r, rs, out)| {
            if rs.valid(&f) {
                assert_eq!(
                    &run(&f, r, &mut ()),
                    out,
                    "step {step}: {r:?} changed under valid versions"
                );
                kept += 1;
                true
            } else {
                invalidated += 1;
                false
            }
        });
    }
    assert!(
        kept > 10_000 && invalidated > 1_000,
        "kept {kept}, invalidated {invalidated}"
    );
}

#[test]
fn version_by_id_matches_version_and_survives_slot_reuse() {
    let mut f = fs();
    let a = f.create(Ino::ROOT, "a", FileKind::Regular).unwrap();
    f.write(a, 0, &[1u8; PAGE + 1]).unwrap();
    for o in [
        Object::Meta(a),
        Object::Size(a),
        Object::Page(a, 0),
        Object::Page(a, 1),
        Object::Entries(Ino::ROOT),
    ] {
        assert_eq!(f.version_by_id(o.id()), f.version(o), "{o:?}");
    }
    assert_eq!(f.version_by_id(Object::Page(a, 2).id()), None);
    let old = f.version(Object::Meta(a)).unwrap();
    f.unlink(Ino::ROOT, "a").unwrap();
    assert_eq!(f.version_by_id(Object::Meta(a).id()), None);
    // A new inode in the same slot answers with its own, newer version.
    let b = f.create(Ino::ROOT, "b", FileKind::Regular).unwrap();
    assert_eq!(b.0 & 0xFFFF_FFFF, a.0 & 0xFFFF_FFFF);
    let now = f.version_by_id(Object::Meta(a).id()).unwrap();
    assert_ne!(now, old);
    assert_eq!(Some(now), f.version(Object::Meta(b)));
}

// ---- M8b: snapshots ------------------------------------------------------

/// Every file's path and bytes, read through the public API.
fn files(f: &TmpFs) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![(Ino::ROOT, String::new())];
    while let Some((dir, path)) = stack.pop() {
        let mut i = 0;
        while let Some((ino, name, kind)) = f.readdir(dir, i, &mut ()).unwrap() {
            let p = format!("{path}/{name}");
            match kind {
                FileKind::Directory => stack.push((ino, p.clone())),
                _ => {
                    let size = f.stat(ino, &mut ()).unwrap().size as usize;
                    let mut buf = vec![0u8; size];
                    assert_eq!(f.read(ino, 0, &mut buf, &mut ()).unwrap(), size);
                    out.insert(p.clone(), buf);
                }
            }
            out.entry(format!("{p}#kind"))
                .or_insert_with(|| vec![kind as u8]);
            i += 1;
        }
    }
    out
}

fn distinct_allocations(a: &TmpFs, b: &TmpFs) -> usize {
    let mut seen = std::collections::BTreeSet::new();
    a.for_each_allocation(|id, _| {
        seen.insert(id);
    });
    let mut new = 0;
    b.for_each_allocation(|id, _| {
        if !seen.contains(&id) {
            new += 1;
        }
    });
    new
}

#[test]
fn snapshots_are_isolated_and_share_unwritten_pages() {
    let mut f = fs();
    let d = f.create(Ino::ROOT, "notes", FileKind::Directory).unwrap();
    let a = f.create(d, "a.md", FileKind::Regular).unwrap();
    let big: Vec<u8> = (0..64 * PAGE).map(|i| (i % 251) as u8).collect();
    f.write(a, 0, &big).unwrap();
    let snap = f.clone();
    let before = files(&f);
    assert_eq!(
        distinct_allocations(&snap, &f),
        0,
        "a snapshot copies nothing"
    );

    // One byte in page 10: one node and one page are copied, nothing else.
    f.write(a, (10 * PAGE + 3) as u64, b"X").unwrap();
    assert_eq!(distinct_allocations(&snap, &f), 2);
    let mut buf = [0u8; 1];
    snap.read(a, (10 * PAGE + 3) as u64, &mut buf, &mut ())
        .unwrap();
    assert_eq!(buf[0], big[10 * PAGE + 3], "the snapshot saw the write");

    // Structural changes don't reach the snapshot either.
    f.unlink(d, "a.md").unwrap();
    f.create(Ino::ROOT, "new.txt", FileKind::Regular).unwrap();
    assert_eq!(files(&snap), before);
    assert_eq!(snap.content_digest(), {
        let mut g = fs();
        let d = g.create(Ino::ROOT, "notes", FileKind::Directory).unwrap();
        let a = g.create(d, "a.md", FileKind::Regular).unwrap();
        g.write(a, 0, &big).unwrap();
        g.content_digest()
    });
}

#[test]
fn restore_brings_contents_back_and_never_reuses_versions() {
    let mut f = fs();
    let a = f.create(Ino::ROOT, "a", FileKind::Regular).unwrap();
    f.write(a, 0, b"step one").unwrap();
    let snap = f.clone();
    let mut set = Set::default();
    f.read(a, 0, &mut [0u8; 8], &mut set).unwrap();

    f.write(a, 0, b"step two, longer").unwrap();
    let b = f.create(Ino::ROOT, "b", FileKind::Regular).unwrap();
    f.write(b, 0, b"later").unwrap();
    let clock_before = f.clock();
    let mut after = Set::default();
    f.read(a, 0, &mut [0u8; 16], &mut after).unwrap();

    f.restore(&snap);
    assert_eq!(files(&f), files(&snap));
    assert_eq!(f.content_digest(), snap.content_digest());
    assert_eq!(f.lookup(Ino::ROOT, "b", &mut ()), Err(Errno::NoEnt));
    assert!(
        f.clock() >= clock_before,
        "the version clock went backwards"
    );
    // A read-set from before the snapshot is valid again (same state); one
    // from after it is not.
    assert!(set.valid(&f));
    assert!(!after.valid(&f));
    // New versions are fresh: larger than anything issued before.
    f.write(a, 0, b"S").unwrap();
    assert!(f.version(Object::Meta(a)).unwrap() > clock_before);
}

#[test]
fn truncate_keeps_the_tail_zero_across_snapshots() {
    let mut f = fs();
    let a = f.create(Ino::ROOT, "a", FileKind::Regular).unwrap();
    f.write(a, 0, &[7u8; PAGE + 100]).unwrap();
    let snap = f.clone();
    f.truncate(a, (PAGE + 10) as u64).unwrap();
    f.truncate(a, (PAGE + 50) as u64).unwrap();
    let mut buf = [1u8; 40];
    f.read(a, (PAGE + 10) as u64, &mut buf, &mut ()).unwrap();
    assert_eq!(buf, [0u8; 40], "bytes past a cut came back");
    let mut old = [0u8; 100];
    snap.read(a, PAGE as u64, &mut old, &mut ()).unwrap();
    assert_eq!(old, [7u8; 100], "the snapshot's tail was zeroed");
}

/// Random operations with snapshots at random points: restoring any
/// snapshot gives exactly the files a model recorded at that point.
#[test]
fn random_snapshots_restore_to_the_model() {
    let mut seed = 0x4A41_4B4F_4D38u64;
    let mut rnd = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    for _round in 0..20 {
        let mut f = fs();
        let mut snaps: Vec<(TmpFs, BTreeMap<String, Vec<u8>>)> = Vec::new();
        let names = ["a", "b", "c", "d"];
        for _ in 0..200 {
            let name = names[rnd(4) as usize];
            match rnd(10) {
                0..=4 => {
                    let ino = match f.lookup(Ino::ROOT, name, &mut ()) {
                        Ok(i) => i,
                        Err(_) => f.create(Ino::ROOT, name, FileKind::Regular).unwrap(),
                    };
                    let off = rnd(3 * PAGE as u64);
                    let data: Vec<u8> = (0..rnd(PAGE as u64 * 2) + 1)
                        .map(|_| rnd(256) as u8)
                        .collect();
                    f.write(ino, off, &data).unwrap();
                }
                5 => {
                    if let Ok(ino) = f.lookup(Ino::ROOT, name, &mut ()) {
                        f.truncate(ino, rnd(4 * PAGE as u64)).unwrap();
                    }
                }
                6 => {
                    let _ = f.unlink(Ino::ROOT, name);
                }
                7 | 8 => snaps.push((f.clone(), files(&f))),
                _ => {
                    if !snaps.is_empty() {
                        let (snap, model) = &snaps[rnd(snaps.len() as u64) as usize];
                        let clock = f.clock();
                        f.restore(snap);
                        assert_eq!(&files(&f), model);
                        assert!(f.clock() >= clock);
                    }
                }
            }
        }
        // Every snapshot still holds its own contents.
        for (snap, model) in &snaps {
            assert_eq!(&files(snap), model);
        }
    }
}

#[test]
fn wiping_a_snapshot_spares_shared_pages() {
    let mut f = fs();
    let a = f.create(Ino::ROOT, "a", FileKind::Regular).unwrap();
    f.write(a, 0, &[9u8; 3 * PAGE]).unwrap();
    let mut snap = f.clone();
    // Nothing is private to the snapshot yet.
    assert_eq!(snap.wipe_unshared(), 0);
    f.write(a, 0, &[1u8; PAGE]).unwrap();
    // Page 0 of the snapshot is now its own; its node too.
    assert_eq!(snap.wipe_unshared(), 1);
    let mut buf = vec![0u8; 3 * PAGE];
    f.read(a, 0, &mut buf, &mut ()).unwrap();
    assert!(buf[..PAGE].iter().all(|&b| b == 1));
    assert!(
        buf[PAGE..].iter().all(|&b| b == 9),
        "a shared page was wiped"
    );
}

#[test]
fn symlinks_are_stored_not_followed() {
    let mut t = TmpFs::new(Limits::default());
    let d = t.create(Ino::ROOT, "d", FileKind::Directory).unwrap();
    let before = t.content_digest();
    let l = t.symlink(d, "link", "../target").unwrap();
    assert_ne!(t.content_digest(), before);
    assert_eq!(t.readlink(l, &mut ()).unwrap(), "../target");
    let st = t.stat(l, &mut ()).unwrap();
    assert_eq!((st.kind, st.size), (FileKind::Symlink, 9));
    assert_eq!(
        t.readdir(d, 0, &mut ()).unwrap().unwrap().2,
        FileKind::Symlink
    );
    assert_eq!(t.lookup_child(d, "link", &mut ()), Ok(l));
    assert_eq!(t.lookup(Ino::ROOT, "d/link/x", &mut ()), Err(Errno::NotDir));
    assert_eq!(t.symlink(d, "link", "x"), Err(Errno::Exist));
    assert_eq!(t.symlink(d, "empty", ""), Err(Errno::NoEnt));
    assert_eq!(t.readlink(d, &mut ()), Err(Errno::Inval));
    assert_eq!(t.write(l, 0, b"x"), Err(Errno::IsDir));
    t.unlink(d, "link").unwrap();
    assert_eq!(t.content_digest(), before);
}

#[test]
fn rename_moves_and_replaces_atomically() {
    let mut t = TmpFs::new(Limits::default());
    let a = t.create(Ino::ROOT, "a", FileKind::Directory).unwrap();
    let b = t.create(Ino::ROOT, "b", FileKind::Directory).unwrap();
    let f = t.create(a, "f", FileKind::Regular).unwrap();
    t.write(f, 0, b"one").unwrap();
    let g = t.create(b, "g", FileKind::Regular).unwrap();
    t.write(g, 0, b"two").unwrap();
    let before = t.version(Object::Entries(b)).unwrap();
    // Replace b/g with a/f.
    t.rename(a, "f", b, "g").unwrap();
    assert_eq!(t.lookup(Ino::ROOT, "a/f", &mut ()), Err(Errno::NoEnt));
    let moved = t.lookup(Ino::ROOT, "b/g", &mut ()).unwrap();
    assert_eq!(moved, f);
    let mut buf = [0u8; 8];
    assert_eq!(t.read(moved, 0, &mut buf, &mut ()).unwrap(), 3);
    assert_eq!(&buf[..3], b"one");
    assert!(
        t.version(Object::Entries(b)).unwrap() > before,
        "the target dir changed"
    );
    assert_eq!(
        t.version(Object::Meta(g)),
        None,
        "the replaced file is gone"
    );
    // Directories: not into themselves; only over empty directories.
    let c = t.create(a, "c", FileKind::Directory).unwrap();
    assert_eq!(t.rename(Ino::ROOT, "a", c, "x"), Err(Errno::Inval));
    assert_eq!(
        t.rename(Ino::ROOT, "a", Ino::ROOT, "b"),
        Err(Errno::NotEmpty)
    );
    assert_eq!(t.rename(b, "g", Ino::ROOT, "a"), Err(Errno::IsDir));
    t.rename(a, "c", Ino::ROOT, "c2").unwrap();
    assert_eq!(t.lookup(Ino::ROOT, "c2", &mut ()), Ok(c));
    assert_eq!(
        t.rename(Ino::ROOT, "nope", Ino::ROOT, "x"),
        Err(Errno::NoEnt)
    );
    // Renaming onto itself is a no-op.
    t.rename(b, "g", b, "g").unwrap();
    let names: Vec<String> = (0..)
        .map_while(|i| {
            t.readdir(Ino::ROOT, i, &mut ())
                .unwrap()
                .map(|e| e.1.to_string())
        })
        .collect();
    assert_eq!(names, ["a", "b", "c2"], "sorted after a rename");
}
