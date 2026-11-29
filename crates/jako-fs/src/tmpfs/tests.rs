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
