// SPDX-License-Identifier: GPL-2.0-only
//! OS upgrades and rollback (M12b, ADR-0048).
//!
//! An upgrade replaces the OS as a whole: a new generation is staged into
//! a free slot of the boot partition, verified, and booted **on trial**.
//! It becomes the default only once its health check passes; otherwise
//! the previous generation comes back with its `/cfg`.
//!
//! The state lives in two single-sector records on the ESP, each rewritten
//! in place (so a power cut leaves the old sector or the new one): the
//! `limine.conf` header (which slot boots) and [`boot::STATE`] (where the
//! upgrade is). The order of the writes is chosen so that every prefix of
//! them means exactly one thing:
//!
//! | # | Who | Write | A cut after it boots | which then |
//! |---|---|---|---|---|
//! | 1 | old | free the target slot's entry | old | stages again |
//! | 2–4 | old | kernel, initramfs, manifest | old | stages again |
//! | 5 | old | snapshot `/cfg` into `/data/system` | old | stages again |
//! | 6 | old | the slot's `limine.conf` entry | old | stages again |
//! | 7 | old | state `trial` | old | sees `trial` with the default still its own: arms again (8) |
//! | 8 | old | default = new | new | starts its trial |
//! | 9 | new | state `trying` (its first act) | new | is booted twice: fails (13) |
//! | 10 | new | default = old ("revert first") | old | sees `trying`: the trial died; rolls back |
//! | 11 | new | state `idle`, good = new | old | sees itself not good: sets the default (12) |
//! | 12 | new | default = new | new | done |
//! | 13 | new | state `failed` | old | rolls back |
//! | 14 | old | `/cfg` restored from the snapshot | old | rolls back again |
//! | 15 | old | state `idle`, `rolled_back_from` | old | done |
//!
//! Under BIOS a trial that dies before step 9 is booted again and again;
//! UEFI's one-shot `BootNext` closes that gap (not yet implemented).
//!
//! Updates come from a bundle disk ([`jako_disk::bundle`]). Test kernels
//! honour the bundle's cut point: after durable step N they cut the power
//! (QEMU exits with [`arch::qemu::ExitCode::PowerCut`]).

use crate::arch;
use crate::arch::sync::IrqSpinLock;
use crate::bootdisk::{self, Sectors};
use crate::vfs;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use jako_abi::{Errno, FileKind};
use jako_disk::boot::{self, Manifest, Phase, State};
use jako_disk::{Blocks, Error, SECTOR, bundle};
use jako_fs::Ino;
use jako_fs::tmpfs::TmpFs;

/// Where the `/cfg` snapshot of an upgrade is kept (inside the tmpfs, so
/// under `/data/system`).
const SNAPSHOT: &str = "data/system/upgrade/cfg-before";

/// The bundle disk, if one is attached.
static BUNDLE: IrqSpinLock<Option<usize>> = IrqSpinLock::new(None);
/// The power-cut step asked for (tests).
static CUT: AtomicU32 = AtomicU32::new(0);
/// Whether this boot is a trial.
static ON_TRIAL: AtomicBool = AtomicBool::new(false);
/// The generation a rollback came back from (0: none), for the UI.
static ROLLED_BACK_FROM: AtomicU32 = AtomicU32::new(0);

fn e(what: &str) -> impl Fn(Error) -> String + '_ {
    move |err| format!("{what}: {err:?}")
}

/// Whether disk `disk` holds an update bundle; if it does, remember it.
pub fn probe_bundle(disk: usize) -> bool {
    let Some(mut dev) = Sectors::whole(disk) else {
        return false;
    };
    let mut first = [0u8; 2 * SECTOR];
    if dev.read(0, &mut first).is_err() || !bundle::is_bundle(&first[..SECTOR]) {
        return false;
    }
    if cfg!(feature = "test-boot") {
        CUT.store(bundle::cut_of(&first[SECTOR..]), Ordering::Relaxed);
    }
    *BUNDLE.lock() = Some(disk);
    true
}

/// Durable step `n` is done: cut the power here if the test asked to.
fn step(n: u32) {
    if CUT.load(Ordering::Relaxed) == n {
        println!("jako: upgrade: power cut after step {n}");
        arch::qemu::exit(arch::qemu::ExitCode::PowerCut);
    }
}

/// Boot again (into whatever `limine.conf` now says).
pub fn reboot() -> ! {
    println!("jako: upgrade: rebooting");
    // Under QEMU the test harness boots the disk again; elsewhere the
    // debug-exit write is ignored and the machine resets.
    arch::qemu::signal(arch::qemu::ExitCode::Reboot);
    arch::power::reboot()
}

fn read_state() -> Result<Option<State>, String> {
    bootdisk::with_esp(|fs| match fs.read_file(boot::STATE) {
        Ok(b) => Ok(State::decode(&b)),
        Err(Error::NotFound) => Ok(None),
        Err(err) => Err(err),
    })
    .map_err(e("read the upgrade state"))
}

/// Write the state sector (`n`: its step number).
fn write_state(s: &State, n: u32) -> Result<(), String> {
    bootdisk::with_esp(|fs| {
        if fs.exists(boot::STATE) {
            fs.overwrite(boot::STATE, 0, &s.encode())
        } else {
            fs.mkdir_all("/jako")?;
            fs.write_file(boot::STATE, &s.encode())
        }
    })
    .map_err(e("write the upgrade state"))?;
    step(n);
    Ok(())
}

/// Make slot `slot` the default (`n`: its step number).
fn set_default(slot: usize, n: u32) -> Result<(), String> {
    bootdisk::with_esp(|fs| fs.overwrite(boot::CONF, 0, &boot::header(slot, TIMEOUT)))
        .map_err(e("set the boot default"))?;
    step(n);
    Ok(())
}

/// Seconds Limine waits before booting the default.
const TIMEOUT: u32 = 2;

fn write_slot(k: usize, slot: Option<&boot::Slot>, n: u32) -> Result<(), String> {
    let sector = boot::slot_sector(k, slot).map_err(|_| String::from("slot entry too long"))?;
    bootdisk::with_esp(|fs| fs.overwrite(boot::CONF, (k * SECTOR) as u32, &sector))
        .map_err(e("write a slot entry"))?;
    step(n);
    Ok(())
}

fn slot_of(slots: &[Option<boot::Slot>; boot::SLOTS], generation: u32) -> Option<usize> {
    slots
        .iter()
        .position(|s| s.as_ref().is_some_and(|s| s.generation == generation))
        .map(|i| i + 1)
}

fn gen_in(slots: &[Option<boot::Slot>; boot::SLOTS], slot: usize) -> u32 {
    slots
        .get(slot.wrapping_sub(1))
        .and_then(Option::as_ref)
        .map_or(0, |s| s.generation)
}

/// What the boot path does with the upgrade state. Runs once the boot
/// disk and `/data` are attached. Returns a line for the boot log; may
/// not return (it reboots to finish a step).
pub fn on_boot() -> Option<String> {
    if !bootdisk::attached() {
        return None;
    }
    match on_boot_inner() {
        Ok(line) => Some(line),
        Err(err) => Some(format!("upgrade state not handled: {err}")),
    }
}

fn on_boot_inner() -> Result<String, String> {
    let current = bootdisk::current().ok_or("no gen= on the command line")?;
    let (default, slots) = bootdisk::generations().map_err(e("limine.conf"))?;
    let me = slot_of(&slots, current).ok_or("the running generation has no slot")?;
    let s = read_state()?.unwrap_or(State {
        good: default,
        ..State::default()
    });
    ROLLED_BACK_FROM.store(s.rolled_back_from, Ordering::Relaxed);
    let trial_gen = gen_in(&slots, s.trial);
    match s.phase {
        Phase::Idle if me != s.good && default != s.good => {
            // A confirmed trial whose default switch was cut off (11).
            set_default(s.good, 12)?;
            reboot()
        }
        Phase::Idle => Ok(format!("generation {current}, nothing in progress")),
        Phase::Trial if me == s.trial => {
            // Our one trial starts: say so first (9), then revert the
            // default (10), so any failure from here boots the old one.
            write_state(
                &State {
                    phase: Phase::Trying,
                    ..s
                },
                9,
            )?;
            set_default(s.good, 10)?;
            ON_TRIAL.store(true, Ordering::Relaxed);
            Ok(format!(
                "generation {current} on trial (fallback: generation {})",
                gen_in(&slots, s.good)
            ))
        }
        Phase::Trial => {
            // Armed, but the default switch was cut off (7): arm again.
            set_default(s.trial, 8)?;
            reboot()
        }
        Phase::Trying if me == s.trial => {
            // Booted a second time on trial: the first attempt died
            // between steps 9 and 10.
            set_default(s.good, 10)?;
            write_state(
                &State {
                    phase: Phase::Failed,
                    ..s
                },
                13,
            )?;
            reboot()
        }
        Phase::Trying | Phase::Failed if me == s.good => {
            roll_back(&s, trial_gen)?;
            Ok(format!(
                "generation {current}: rolled back from generation {trial_gen}"
            ))
        }
        Phase::Trying | Phase::Failed => {
            // Neither the trial nor the fallback: someone picked this
            // entry by hand. Leave the state alone.
            Ok(format!(
                "generation {current} (an upgrade to {trial_gen} is unresolved)"
            ))
        }
    }
}

/// Bring back `/cfg` as it was before the upgrade, and record that.
fn roll_back(s: &State, from: u32) -> Result<(), String> {
    restore_cfg()?;
    step(14);
    write_state(
        &State {
            phase: Phase::Idle,
            good: s.good,
            trial: 0,
            rolled_back_from: from,
        },
        15,
    )?;
    ROLLED_BACK_FROM.store(from, Ordering::Relaxed);
    Ok(())
}

/// Whether this boot is a trial (its health check decides).
pub fn on_trial() -> bool {
    ON_TRIAL.load(Ordering::Relaxed)
}

/// The generation the last rollback came back from (0: none).
pub fn rolled_back_from() -> u32 {
    ROLLED_BACK_FROM.load(Ordering::Relaxed)
}

/// The OS part of the status bar (M12): the generation running, and a
/// rollback notice. Empty without a boot disk.
pub fn status_text() -> String {
    let Some(generation) = bootdisk::current().filter(|_| bootdisk::attached()) else {
        return String::new();
    };
    match rolled_back_from() {
        0 if on_trial() => format!("gen {generation} (trial) | "),
        0 => format!("gen {generation} | "),
        from => format!("gen {generation} (rolled back from {from}) | "),
    }
}

/// The health check of a trial: `/data` is mounted, the initramfs is,
/// and this generation's files on the ESP are the ones its manifest
/// names. (The desktop and services join the check as they gain one.)
pub fn healthy() -> Result<(), String> {
    if arch::boot::cmdline()
        .split_whitespace()
        .any(|w| w == "m12.unhealthy")
    {
        return Err(String::from("told to fail (m12.unhealthy)"));
    }
    if !crate::data::attached() {
        return Err(String::from("/data is not mounted"));
    }
    if vfs::get().is_none() {
        return Err(String::from("no initramfs"));
    }
    verify_running()
}

/// Check this generation's kernel and initramfs on the ESP against its
/// manifest.
pub fn verify_running() -> Result<(), String> {
    let generation = bootdisk::current().ok_or("no gen= on the command line")?;
    bootdisk::with_esp(|fs| {
        let text = fs.read_file(&boot::manifest_path(generation))?;
        let m = core::str::from_utf8(&text)
            .ok()
            .and_then(Manifest::decode)
            .ok_or(Error::Corrupt)?;
        for (path, (sum, size)) in [
            (boot::kernel_path(generation), m.kernel),
            (boot::initramfs_path(generation), m.initramfs),
        ] {
            let mut h = boot::Hasher::default();
            let n = fs.read_file_with(&path, &mut |b| h.update(b))?;
            if n != size || h.finish() != sum {
                return Err(Error::Corrupt);
            }
        }
        Ok(())
    })
    .map_err(e("verify this generation's files"))
}

/// The trial passed: make it the default.
pub fn confirm() -> Result<(), String> {
    let (_, slots) = bootdisk::generations().map_err(e("limine.conf"))?;
    let me = bootdisk::current()
        .and_then(|g| slot_of(&slots, g))
        .ok_or("the running generation has no slot")?;
    write_state(
        &State {
            phase: Phase::Idle,
            good: me,
            trial: 0,
            rolled_back_from: 0,
        },
        11,
    )?;
    set_default(me, 12)?;
    ON_TRIAL.store(false, Ordering::Relaxed);
    Ok(())
}

/// The trial failed: ask for the rollback, and boot the old generation.
pub fn fail(why: &str) -> ! {
    println!("jako: upgrade: the trial failed its health check: {why}");
    if let Ok(Some(s)) = read_state() {
        let _ = write_state(
            &State {
                phase: Phase::Failed,
                ..s
            },
            13,
        );
    }
    reboot()
}

/// The health check of a trial boot, then confirm or fail (which
/// reboots). Does nothing on other boots.
pub fn check_trial() {
    if !on_trial() {
        return;
    }
    match healthy() {
        Ok(()) => match confirm() {
            Ok(()) => {
                println!("jako: upgrade: the trial passed; this generation is the default now")
            }
            Err(err) => fail(&err),
        },
        Err(err) => fail(&err),
    }
}

/// Stage the bundle's generation, if there is a bundle with a generation
/// worth staging. `Ok(true)`: staged and armed, reboot to try it.
pub fn stage() -> Result<bool, String> {
    let Some(disk) = *BUNDLE.lock() else {
        return Ok(false);
    };
    if !bootdisk::attached() || on_trial() {
        return Ok(false);
    }
    let current = bootdisk::current().ok_or("no gen= on the command line")?;
    let s = read_state()?.unwrap_or_default();
    if s.phase != Phase::Idle {
        return Ok(false);
    }
    let mut src = Sectors::whole(disk).ok_or("bundle disk")?;
    let entries = bundle::index(&mut src).map_err(e("read the bundle"))?;
    let entry = |name: &str| {
        bundle::find(&entries, name)
            .cloned()
            .ok_or_else(|| format!("the bundle has no {name}"))
    };
    let (m_entry, k_entry, i_entry) = (
        entry(bundle::MANIFEST)?,
        entry(bundle::KERNEL)?,
        entry(bundle::INITRAMFS)?,
    );
    let text = read_bytes(&mut src, &m_entry)?;
    let m = core::str::from_utf8(&text)
        .ok()
        .and_then(Manifest::decode)
        .ok_or("the bundle's manifest is not valid")?;
    if m.kernel.1 != k_entry.size || m.initramfs.1 != i_entry.size {
        return Err(String::from(
            "the bundle's files are not the size its manifest says",
        ));
    }
    let (_, slots) = bootdisk::generations().map_err(e("limine.conf"))?;
    // Only newer generations, and never one that was rolled back. One
    // that is listed already but not running was staged without being
    // armed (a cut after step 6): it is staged again, into its own slot.
    if m.generation <= current || m.generation == s.rolled_back_from {
        return Ok(false);
    }
    let me = slot_of(&slots, current).ok_or("the running generation has no slot")?;
    let good = if s.good == 0 { me } else { s.good };
    let k = slot_of(&slots, m.generation)
        .filter(|&k| k != good && k != me)
        .or_else(|| boot::slot_for_new(&slots, good, me))
        .ok_or("no slot to stage into")?;
    println!(
        "jako: upgrade: staging generation {} into slot {k} (from generation {current})",
        m.generation
    );
    // 1: the slot no longer lists what is about to be replaced.
    if let Some(old) = slots.get(k - 1).and_then(Option::as_ref) {
        let old_gen = old.generation;
        write_slot(k, None, 1)?;
        bootdisk::with_esp(|fs| {
            for p in [
                boot::kernel_path(old_gen),
                boot::initramfs_path(old_gen),
                boot::manifest_path(old_gen),
            ] {
                match fs.remove(&p) {
                    Ok(()) | Err(Error::NotFound) => {}
                    Err(err) => return Err(err),
                }
            }
            match fs.remove(&boot::gen_dir(old_gen)) {
                Ok(()) | Err(Error::NotFound) => Ok(()),
                Err(err) => Err(err),
            }
        })
        .map_err(e("remove the old generation"))?;
    }
    // 2–4: the files, streamed from the bundle, then the manifest; each
    // is read back and checked before anything points at it.
    let dir = boot::gen_dir(m.generation);
    bootdisk::with_esp(|fs| fs.mkdir_all(&dir)).map_err(e("make the generation directory"))?;
    for (n, path, ent, want) in [
        (2, boot::kernel_path(m.generation), &k_entry, m.kernel),
        (3, boot::initramfs_path(m.generation), &i_entry, m.initramfs),
    ] {
        copy_in(&mut src, ent, &path)?;
        let mut h = boot::Hasher::default();
        let got = bootdisk::with_esp(|fs| fs.read_file_with(&path, &mut |b| h.update(b)))
            .map_err(e("read back"))?;
        if got != want.1 || h.finish() != want.0 {
            return Err(format!("{path} does not match the manifest"));
        }
        step(n);
    }
    bootdisk::with_esp(|fs| {
        fs.write_file(&boot::manifest_path(m.generation), m.encode().as_bytes())
    })
    .map_err(e("write the manifest"))?;
    step(4);
    // 5: /cfg as it is now, for a rollback. (Migrations would run against
    // a copy here; there are none yet.)
    snapshot_cfg()?;
    step(5);
    // 6–8: list it, arm the trial, make it the default.
    let slot = boot::Slot {
        generation: m.generation,
        cmdline: m.cmdline.clone(),
    };
    write_slot(k, Some(&slot), 6)?;
    write_state(
        &State {
            phase: Phase::Trial,
            good,
            trial: k,
            rolled_back_from: 0,
        },
        7,
    )?;
    set_default(k, 8)?;
    println!(
        "jako: upgrade: generation {} staged and armed",
        m.generation
    );
    Ok(true)
}

/// The bytes of a (small) bundle entry.
fn read_bytes(src: &mut Sectors, ent: &bundle::Entry) -> Result<Vec<u8>, String> {
    if ent.size > 1 << 20 {
        return Err(format!("{} is too big", ent.name));
    }
    let mut buf = alloc::vec![0u8; bundle::padded(ent.size) as usize];
    src.read(ent.offset / SECTOR as u64, &mut buf)
        .map_err(e("read the bundle"))?;
    buf.truncate(ent.size as usize);
    Ok(buf)
}

/// Copy bundle entry `ent` to `path` on the ESP, a cluster at a time.
fn copy_in(src: &mut Sectors, ent: &bundle::Entry, path: &str) -> Result<(), String> {
    let mut scratch = Vec::new();
    bootdisk::with_esp(|fs| {
        fs.write_file_with(path, ent.size, &mut |at, buf| {
            scratch.resize(bundle::padded(buf.len() as u64) as usize, 0);
            src.read((ent.offset + at) / SECTOR as u64, &mut scratch)?;
            buf.copy_from_slice(scratch.get(..buf.len()).ok_or(Error::Io)?);
            Ok(())
        })
    })
    .map_err(e(path))
}

// ---- /cfg snapshots --------------------------------------------------------

fn snapshot_cfg() -> Result<(), String> {
    vfs::with_tmp(|t| {
        let root = Ino::ROOT;
        let cfg = t.lookup_child(root, "cfg", &mut ())?;
        let parent = make_dirs(t, "data/system/upgrade")?;
        if t.lookup_child(parent, "cfg-before", &mut ()).is_ok() {
            remove_tree(t, parent, "cfg-before")?;
        }
        let to = t.create(parent, "cfg-before", FileKind::Directory)?;
        copy_children(t, cfg, to)
    })
    .map_err(|err| format!("snapshot /cfg: {err:?}"))?;
    commit()
}

fn restore_cfg() -> Result<(), String> {
    let restored = vfs::with_tmp(|t| {
        let Ok(from) = t.lookup(Ino::ROOT, SNAPSHOT, &mut ()) else {
            return Ok(false);
        };
        let cfg = t.lookup_child(Ino::ROOT, "cfg", &mut ())?;
        while let Some((_, name, _)) = t.readdir(cfg, 0, &mut ())? {
            let name = String::from(name);
            remove_tree(t, cfg, &name)?;
        }
        copy_children(t, from, cfg)?;
        Ok(true)
    })
    .map_err(|err| format!("restore /cfg: {err:?}"))?;
    if !restored {
        println!("jako: upgrade: no /cfg snapshot to restore");
    }
    commit()
}

fn commit() -> Result<(), String> {
    crate::data::commit()
        .map(|_| ())
        .map_err(|err| format!("commit /cfg and /data: {err:?}"))
}

fn make_dirs(t: &mut TmpFs, path: &str) -> Result<Ino, Errno> {
    let mut at = Ino::ROOT;
    for part in path.split('/').filter(|p| !p.is_empty()) {
        at = match t.lookup_child(at, part, &mut ()) {
            Ok(i) => i,
            Err(Errno::NoEnt) => t.create(at, part, FileKind::Directory)?,
            Err(err) => return Err(err),
        };
    }
    Ok(at)
}

/// Copy everything in directory `from` into directory `to`.
fn copy_children(t: &mut TmpFs, from: Ino, to: Ino) -> Result<(), Errno> {
    let mut children = Vec::new();
    let mut i = 0;
    while let Some((ino, name, kind)) = t.readdir(from, i, &mut ())? {
        children.push((ino, String::from(name), kind));
        i += 1;
    }
    for (ino, name, kind) in children {
        match kind {
            FileKind::Directory => {
                let d = t.create(to, &name, FileKind::Directory)?;
                copy_children(t, ino, d)?;
            }
            FileKind::Symlink => {
                let target = String::from(t.readlink(ino, &mut ())?);
                t.symlink(to, &name, &target)?;
            }
            _ => {
                let size = t.stat(ino, &mut ())?.size as usize;
                let mut data = alloc::vec![0u8; size];
                let n = t.read(ino, 0, &mut data, &mut ())?;
                let f = t.create(to, &name, FileKind::Regular)?;
                t.write(f, 0, data.get(..n).unwrap_or(&[]))?;
            }
        }
    }
    Ok(())
}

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
