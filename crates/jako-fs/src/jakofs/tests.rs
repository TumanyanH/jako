// SPDX-License-Identifier: GPL-2.0-only
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::expect_used
)]

use super::*;
use crate::tmpfs::Limits;
use alloc::format;
use alloc::vec;

fn tmp() -> TmpFs {
    let mut t = TmpFs::new(Limits::default());
    t.create(Ino::ROOT, "data", FileKind::Directory).unwrap();
    t.create(Ino::ROOT, "scratch", FileKind::Directory).unwrap();
    t
}

/// The digest of what a fresh mount of `dev` shows under `/data`.
fn mounted(dev: MemDevice) -> Result<(u64, u64), FsErr> {
    let (mut fs, loaded) = mount(dev)?;
    let mut t = TmpFs::new(Limits::default());
    let generation = fs.generation();
    fs.load_into(loaded, &mut t)?;
    Ok((generation, t.content_digest()))
}

/// Only the persisted part of `t` (the digest a mount must reproduce).
fn persisted(t: &TmpFs) -> u64 {
    let mut c = t.clone();
    if let Ok(s) = c.lookup_child(Ino::ROOT, "scratch", &mut ()) {
        remove_tree(&mut c, Ino::ROOT, "scratch", s).unwrap();
    }
    c.content_digest()
}

fn write(t: &mut TmpFs, path: &str, data: &[u8]) {
    let (dir, name) = path.rsplit_once('/').unwrap();
    let d = t.lookup(Ino::ROOT, dir, &mut ()).unwrap();
    let f = match t.lookup_child(d, name, &mut ()) {
        Ok(f) => f,
        Err(_) => t.create(d, name, FileKind::Regular).unwrap(),
    };
    t.truncate(f, 0).unwrap();
    t.write(f, 0, data).unwrap();
}

#[test]
fn crc32c_known_values() {
    assert_eq!(crc32c(b""), 0);
    assert_eq!(crc32c(b"123456789"), 0xE306_9283);
}

#[test]
fn a_committed_tree_mounts_identically() {
    let mut dev = MemDevice::new(256);
    format(&mut dev).unwrap();
    let (mut fs, loaded) = mount(dev).unwrap();
    assert_eq!(fs.generation(), 1);
    let mut t = tmp();
    fs.load_into(loaded, &mut t).unwrap();
    let data = t.lookup(Ino::ROOT, "data", &mut ()).unwrap();
    let docs = t.create(data, "docs", FileKind::Directory).unwrap();
    write(&mut t, "data/docs/a.txt", b"hello");
    write(&mut t, "data/big.bin", &vec![7u8; 3 * BLOCK + 100]);
    write(&mut t, "data/empty", b"");
    t.symlink(docs, "link", "a.txt").unwrap();
    // A sparse file: a hole between two written pages.
    let s = t.create(data, "sparse", FileKind::Regular).unwrap();
    t.write(s, 5 * BLOCK as u64, b"end").unwrap();
    write(&mut t, "scratch/gone", b"not persisted");
    assert_eq!(fs.commit(&t, &["data"]).unwrap(), 2);
    let want = persisted(&t);
    let (generation, got) = mounted(fs.into_device()).unwrap();
    assert_eq!((generation, got), (2, want));
}

#[test]
fn a_commit_writes_only_what_changed() {
    let mut dev = MemDevice::new(512);
    format(&mut dev).unwrap();
    let (mut fs, loaded) = mount(dev).unwrap();
    let mut t = tmp();
    fs.load_into(loaded, &mut t).unwrap();
    for i in 0..20 {
        write(&mut t, &format!("data/f{i}"), &vec![i as u8 + 1; 2 * BLOCK]);
    }
    fs.commit(&t, &["data"]).unwrap();
    let before = fs.device_mut().writes;
    // Change one page of one file.
    let f = t.lookup(Ino::ROOT, "data/f3", &mut ()).unwrap();
    t.write(f, 0, b"changed").unwrap();
    fs.commit(&t, &["data"]).unwrap();
    let writes = fs.device_mut().writes - before;
    // One data page, the metadata, one index block, the superblock.
    assert!(writes <= 4, "{writes} writes for a one-page change");
    let want = persisted(&t);
    assert_eq!(mounted(fs.into_device()).unwrap().1, want);
}

/// A crash after every possible write of a commit, with every unflushed
/// write either lost, kept, or kept at random: the device always mounts,
/// and shows exactly the last durable generation or the new one.
#[test]
fn a_crash_at_any_write_leaves_a_committed_generation() {
    let mut dev = MemDevice::new(256);
    format(&mut dev).unwrap();
    let (mut fs, loaded) = mount(dev).unwrap();
    let mut t = tmp();
    fs.load_into(loaded, &mut t).unwrap();
    let mut seed = 0x1234_5678_9ABC_DEF1u64;
    let mut rnd = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for round in 0..12u64 {
        // A random batch of changes.
        for _ in 0..4 {
            let i = rnd() % 6;
            match rnd() % 3 {
                0 => write(
                    &mut t,
                    &format!("data/f{i}"),
                    &vec![(round + i) as u8; (rnd() % 9000) as usize],
                ),
                1 => {
                    let d = t.lookup(Ino::ROOT, "data", &mut ()).unwrap();
                    let _ = t.unlink(d, &format!("f{i}"));
                }
                _ => {
                    let d = t.lookup(Ino::ROOT, "data", &mut ()).unwrap();
                    let _ = t.rename(d, &format!("f{i}"), d, &format!("f{}", (i + 1) % 6));
                }
            }
        }
        let old = persisted(&{
            let (mut f2, l2) = mount(fs.device_mut().clone()).unwrap();
            let mut x = TmpFs::new(Limits::default());
            f2.load_into(l2, &mut x).unwrap();
            x.create(Ino::ROOT, "scratch", FileKind::Directory).unwrap();
            x
        });
        let new = persisted(&t);
        let base = fs.device_mut().clone();
        // Count the writes this commit makes.
        let total = {
            let mut probe = mount(base.clone()).unwrap().0;
            probe.pages = fs.pages.clone();
            probe.last = fs.last.clone();
            probe.current = fs.current.clone();
            probe.previous = fs.previous.clone();
            probe.hand = fs.hand;
            let w0 = probe.device_mut().writes;
            probe.commit(&t, &["data"]).unwrap();
            probe.device_mut().writes - w0
        };
        for k in 0..=total {
            for mode in 0..3 {
                let mut probe = mount(base.clone()).unwrap().0;
                probe.pages = fs.pages.clone();
                probe.last = fs.last.clone();
                probe.current = fs.current.clone();
                probe.previous = fs.previous.clone();
                probe.hand = fs.hand;
                let w0 = probe.device_mut().writes;
                probe.device_mut().cut_after = Some(w0 + k);
                let _ = probe.commit(&t, &["data"]);
                let mut pick = |i: usize| match mode {
                    0 => false,
                    1 => true,
                    _ => (rnd() >> (i % 60)) & 1 == 1,
                };
                let after = probe.device_mut().after_crash(&mut pick);
                let (_, got) = mounted(after).expect("a crashed device must mount");
                assert!(
                    got == old || got == new,
                    "round {round}: crash after {k} of {total} writes (mode {mode}) mounted neither state"
                );
            }
        }
        fs.commit(&t, &["data"]).unwrap();
        assert_eq!(
            mounted(fs.device_mut().clone()).unwrap().1,
            new,
            "round {round}"
        );
    }
}

/// Any single flipped bit in any block is detected: the mount falls back
/// to the previous generation or refuses, and never shows other contents.
#[test]
fn a_flipped_bit_is_never_returned_as_data() {
    let mut dev = MemDevice::new(128);
    format(&mut dev).unwrap();
    let (mut fs, loaded) = mount(dev).unwrap();
    let mut t = tmp();
    fs.load_into(loaded, &mut t).unwrap();
    write(&mut t, "data/a", &vec![1u8; 2 * BLOCK]);
    fs.commit(&t, &["data"]).unwrap();
    let first = persisted(&t);
    write(&mut t, "data/b", b"second generation");
    fs.commit(&t, &["data"]).unwrap();
    let second = persisted(&t);
    let dev = fs.into_device();
    let mut detected = 0;
    for b in 0..dev.blocks() {
        for bit in [0usize, 9, 4095 * 8 + 7] {
            let mut d = dev.clone();
            if d.durable[b as usize].iter().all(|&x| x == 0) {
                continue;
            }
            d.durable[b as usize][bit / 8] ^= 1 << (bit % 8);
            match mounted(d) {
                Ok((_, got)) => {
                    assert!(
                        got == second || got == first,
                        "block {b} bit {bit}: wrong contents"
                    );
                    if got != second {
                        detected += 1;
                    }
                }
                Err(FsErr::Corrupt(_)) => detected += 1,
                Err(e) => panic!("block {b}: {e:?}"),
            }
        }
    }
    assert!(detected > 0);
}

#[test]
fn the_ring_wraps_and_space_is_reused() {
    let mut dev = MemDevice::new(SLOTS + 24);
    format(&mut dev).unwrap();
    let (mut fs, loaded) = mount(dev).unwrap();
    let mut t = tmp();
    fs.load_into(loaded, &mut t).unwrap();
    // Each round rewrites a 4-page file: far more than the device holds in
    // total, so freed blocks must be reused.
    for round in 0..40u8 {
        write(&mut t, "data/file", &vec![round + 1; 4 * BLOCK]);
        fs.commit(&t, &["data"]).unwrap();
    }
    assert_eq!(fs.generation(), 41);
    let want = persisted(&t);
    let (generation, got) = mounted(fs.into_device()).unwrap();
    assert_eq!((generation, got), (41, want));
}

#[test]
fn a_blank_or_tiny_device_is_refused() {
    assert!(matches!(
        mounted(MemDevice::new(64)),
        Err(FsErr::Corrupt(_))
    ));
    assert_eq!(format(&mut MemDevice::new(SLOTS + 1)), Err(FsErr::NoSpace));
    let mut dev = MemDevice::new(SLOTS + 10);
    format(&mut dev).unwrap();
    let (mut fs, loaded) = mount(dev).unwrap();
    let mut t = tmp();
    fs.load_into(loaded, &mut t).unwrap();
    write(&mut t, "data/huge", &vec![9u8; 64 * BLOCK]);
    assert_eq!(fs.commit(&t, &["data"]), Err(FsErr::NoSpace));
}
