// SPDX-License-Identifier: GPL-2.0-only
//! The boot partition's layout (M12, ADR-0048).
//!
//! The EFI system partition holds Limine and up to [`SLOTS`] OS
//! generations, each in `/jako/gen-N/` ([`kernel_path`],
//! [`initramfs_path`]). `limine.conf` lists them in fixed slots:
//!
//! | Sector | What |
//! |---|---|
//! | 0 | Global options: `timeout`, `default_entry` (the slot booted) |
//! | 1 ..= [`SLOTS`] | One Limine entry per slot; a free slot holds a placeholder entry, so entry numbers never shift |
//!
//! Each part is padded to one 512-byte sector, so changing the default
//! or filling a slot is a single-sector write ([`crate::fat::Fat::overwrite`]):
//! a power cut leaves the old sector or the new one, never a mix.

use crate::{Error, SECTOR};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// How many generations the partition keeps.
pub const SLOTS: usize = 3;
/// Where `limine.conf` is on the partition.
pub const CONF: &str = "/boot/limine/limine.conf";
/// Its size: the header sector and one sector per slot.
pub const CONF_SIZE: usize = SECTOR * (1 + SLOTS);

/// A generation in a slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot {
    /// Its number (1, 2, ...).
    pub generation: u32,
    /// The kernel command line (it includes `gen=N`).
    pub cmdline: String,
}

/// The directory of generation `generation`.
pub fn gen_dir(generation: u32) -> String {
    format!("/jako/gen-{generation}")
}

/// Generation `generation`'s kernel.
pub fn kernel_path(generation: u32) -> String {
    format!("{}/kernel", gen_dir(generation))
}

/// Generation `generation`'s initramfs.
pub fn initramfs_path(generation: u32) -> String {
    format!("{}/initramfs.tar", gen_dir(generation))
}

/// `text` padded to a sector: a comment of `#`s, ending in a newline.
fn pad(mut text: String) -> Result<[u8; SECTOR], Error> {
    if text.len() > SECTOR - 2 {
        return Err(Error::Invalid);
    }
    while text.len() < SECTOR - 1 {
        text.push('#');
    }
    text.push('\n');
    let mut s = [0u8; SECTOR];
    s.copy_from_slice(text.as_bytes());
    Ok(s)
}

/// The header sector, booting slot `default` (1-based) after `timeout`
/// seconds.
pub fn header(default: usize, timeout: u32) -> [u8; SECTOR] {
    let text = format!(
        "# Jako boot configuration (M12): slot sectors below, one per OS generation.\n\
         # Written by Jako; edit with care.\ntimeout: {timeout}\ndefault_entry: {default}\n#"
    );
    pad(text).unwrap_or([b'#'; SECTOR])
}

/// The sector of slot `k` (1-based) holding `slot`.
/// [`Error::Invalid`] if the command line holds a newline or `#`, or
/// doesn't fit.
pub fn slot_sector(k: usize, slot: Option<&Slot>) -> Result<[u8; SECTOR], Error> {
    let text = match slot {
        Some(s) => {
            if s.cmdline.contains(['\n', '\r', '#']) {
                return Err(Error::Invalid);
            }
            format!(
                "/Jako generation {generation}\n    protocol: limine\n    path: boot():{k_}\n    module_path: boot():{i}\n    cmdline: {c}\n#",
                generation = s.generation,
                k_ = kernel_path(s.generation),
                i = initramfs_path(s.generation),
                c = s.cmdline
            )
        }
        None => {
            format!("/(free slot {k})\n    protocol: limine\n    path: boot():/jako/free-slot\n#")
        }
    };
    pad(text)
}

/// The whole file.
pub fn conf(default: usize, timeout: u32, slots: &[Option<Slot>; SLOTS]) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(CONF_SIZE);
    out.extend_from_slice(&header(default, timeout));
    for (i, s) in slots.iter().enumerate() {
        out.extend_from_slice(&slot_sector(i + 1, s.as_ref())?);
    }
    Ok(out)
}

/// What a `limine.conf` in this layout says: the default slot and the
/// slots. `None` if it isn't in this layout.
pub fn parse(conf: &[u8]) -> Option<(usize, [Option<Slot>; SLOTS])> {
    if conf.len() != CONF_SIZE {
        return None;
    }
    let text = |i: usize| core::str::from_utf8(conf.get(i * SECTOR..(i + 1) * SECTOR)?).ok();
    let head = text(0)?;
    let default = head
        .lines()
        .find_map(|l| l.strip_prefix("default_entry:"))?
        .trim()
        .parse()
        .ok()?;
    let mut slots: [Option<Slot>; SLOTS] = Default::default();
    for (i, slot) in slots.iter_mut().enumerate() {
        let t = text(i + 1)?;
        let generation = t
            .lines()
            .next()?
            .strip_prefix("/Jako generation ")
            .and_then(|g| g.trim().parse().ok());
        if let Some(generation) = generation {
            let cmdline = t
                .lines()
                .find_map(|l| l.trim().strip_prefix("cmdline:"))
                .map(|c| String::from(c.trim()))
                .unwrap_or_default();
            *slot = Some(Slot {
                generation,
                cmdline,
            });
        }
    }
    Some((default, slots))
}

/// The generation a kernel command line names (`gen=N`).
pub fn gen_of(cmdline: &str) -> Option<u32> {
    cmdline
        .split_whitespace()
        .find_map(|a| a.strip_prefix("gen="))
        .and_then(|g| g.parse().ok())
}

// ---- Upgrades (M12b) -------------------------------------------------------

/// The upgrade state file on the boot partition: one sector, rewritten in
/// place, so each change is atomic.
pub const STATE: &str = "/jako/state";

/// Where an upgrade is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    /// Nothing in progress: `good` is the slot booted by default.
    #[default]
    Idle,
    /// Slot `trial` is staged and armed: the next boot of it is its one
    /// trial; `good` is the fallback. The trial has not started yet.
    Trial,
    /// The trial kernel has started (its first durable act). Seen by the
    /// good generation, it means the trial died; seen by the trial itself,
    /// that it is being booted a second time. Either way: roll back.
    Trying,
    /// The trial of slot `trial` failed its health check (it reverted
    /// the default to `good` and asked for the rollback).
    Failed,
}

/// The upgrade state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct State {
    /// What is happening.
    pub phase: Phase,
    /// The slot known to work.
    pub good: usize,
    /// The slot on trial (0 for none).
    pub trial: usize,
    /// The generation a rollback came back from (0: none), so the user is
    /// told.
    pub rolled_back_from: u32,
}

impl State {
    /// The sector form.
    pub fn encode(&self) -> [u8; SECTOR] {
        let phase = match self.phase {
            Phase::Idle => "idle",
            Phase::Trial => "trial",
            Phase::Trying => "trying",
            Phase::Failed => "failed",
        };
        let text = format!(
            "# Jako upgrade state (M12)\nphase = {phase}\ngood = {}\ntrial = {}\nrolled_back_from = {}\n#",
            self.good, self.trial, self.rolled_back_from
        );
        pad(text).unwrap_or([b'#'; SECTOR])
    }

    /// From the sector form (`None` if it isn't one).
    pub fn decode(b: &[u8]) -> Option<State> {
        let text = core::str::from_utf8(b).ok()?;
        let field = |k: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(k)?.trim().strip_prefix('='))
                .map(str::trim)
        };
        let phase = match field("phase")? {
            "idle" => Phase::Idle,
            "trial" => Phase::Trial,
            "trying" => Phase::Trying,
            "failed" => Phase::Failed,
            _ => return None,
        };
        Some(State {
            phase,
            good: field("good")?.parse().ok()?,
            trial: field("trial")?.parse().ok()?,
            rolled_back_from: field("rolled_back_from")?.parse().ok()?,
        })
    }
}

/// What an update bundle says about the generation in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// The generation number.
    pub generation: u32,
    /// Its kernel command line.
    pub cmdline: String,
    /// SHA-256 and size of the kernel.
    pub kernel: ([u8; 32], u64),
    /// SHA-256 and size of the initramfs.
    pub initramfs: ([u8; 32], u64),
}

/// SHA-256 of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    use sha2::Digest as _;
    let mut out = [0u8; 32];
    out.copy_from_slice(&sha2::Sha256::digest(data));
    out
}

pub(crate) fn hex(b: &[u8]) -> String {
    let mut s = String::new();
    for x in b {
        let _ = core::fmt::Write::write_fmt(&mut s, format_args!("{x:02x}"));
    }
    s
}

fn unhex(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

impl Manifest {
    /// The manifest for `kernel` and `initramfs`.
    pub fn of(generation: u32, cmdline: &str, kernel: &[u8], initramfs: &[u8]) -> Manifest {
        Manifest {
            generation,
            cmdline: String::from(cmdline),
            kernel: (sha256(kernel), kernel.len() as u64),
            initramfs: (sha256(initramfs), initramfs.len() as u64),
        }
    }

    /// The text form (`manifest` in a bundle).
    pub fn encode(&self) -> String {
        format!(
            "generation = {}\ncmdline = {}\nkernel = {} {}\ninitramfs = {} {}\n",
            self.generation,
            self.cmdline,
            hex(&self.kernel.0),
            self.kernel.1,
            hex(&self.initramfs.0),
            self.initramfs.1
        )
    }

    /// From the text form.
    pub fn decode(text: &str) -> Option<Manifest> {
        let field = |k: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(k)?.trim_start().strip_prefix('='))
                .map(str::trim)
        };
        let file = |k: &str| -> Option<([u8; 32], u64)> {
            let (h, n) = field(k)?.split_once(' ')?;
            Some((unhex(h)?, n.trim().parse().ok()?))
        };
        let m = Manifest {
            generation: field("generation")?.parse().ok()?,
            cmdline: String::from(field("cmdline")?),
            kernel: file("kernel")?,
            initramfs: file("initramfs")?,
        };
        (gen_of(&m.cmdline) == Some(m.generation) && !m.cmdline.contains(['#', '\r'])).then_some(m)
    }

    /// Whether `data` is the kernel this manifest names.
    pub fn kernel_ok(&self, data: &[u8]) -> bool {
        data.len() as u64 == self.kernel.1 && sha256(data) == self.kernel.0
    }

    /// Whether `data` is the initramfs this manifest names.
    pub fn initramfs_ok(&self, data: &[u8]) -> bool {
        data.len() as u64 == self.initramfs.1 && sha256(data) == self.initramfs.0
    }
}

/// The manifest of the generation in a slot, kept next to its files
/// (`/jako/gen-N/manifest`), so a booted generation can check its own
/// files.
pub fn manifest_path(generation: u32) -> String {
    format!("{}/manifest", gen_dir(generation))
}

/// The slot a new generation goes to: a free one, else the oldest that is
/// neither `keep_a` nor `keep_b` (the good and the running slots).
pub fn slot_for_new(slots: &[Option<Slot>; SLOTS], keep_a: usize, keep_b: usize) -> Option<usize> {
    if let Some(i) = slots.iter().position(Option::is_none) {
        return Some(i + 1);
    }
    slots
        .iter()
        .enumerate()
        .filter(|(i, _)| i + 1 != keep_a && i + 1 != keep_b)
        .min_by_key(|(_, s)| s.as_ref().map_or(0, |s| s.generation))
        .map(|(i, _)| i + 1)
}

/// SHA-256 over data given in pieces.
#[derive(Debug, Clone, Default)]
pub struct Hasher(sha2::Sha256);

impl Hasher {
    /// Add `data`.
    pub fn update(&mut self, data: &[u8]) {
        use sha2::Digest as _;
        self.0.update(data);
    }

    /// The digest.
    pub fn finish(self) -> [u8; 32] {
        use sha2::Digest as _;
        let mut out = [0u8; 32];
        out.copy_from_slice(&self.0.finalize());
        out
    }
}
