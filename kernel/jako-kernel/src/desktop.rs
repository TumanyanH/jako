// SPDX-License-Identifier: GPL-2.0-only
//! The desktop session (M8c): the compositor and its clients, with every
//! key a step boundary for undo.
//!
//! - `/sbin/jwm`, the compositor, gets the display handle and reads input
//!   events (and its clients' window updates) from the pipe `wm`.
//! - `/bin/jsh` (a shell) and `/bin/jnote` (a notepad that saves to
//!   `/tmp/note.txt`) are its clients; each reads its keys from its own
//!   pipe and sends its window's text to `wm`.
//! - Keys come from the PS/2 keyboard (or [`crate::input::inject`] in
//!   tests). F12 is the undo hotkey: it goes back one step, and the
//!   compositor redraws the screen from its restored state.
//!
//! `MARK` with kind 1 is the compositor saying "this frame is on screen";
//! tests wait for it before they look at the screen.

use crate::arch;
use crate::arch::sync::IrqSpinLock;
use crate::arch::task::ThreadId;
use crate::proc;
use crate::vfs;
use alloc::vec::Vec;
use jako_abi::keys;
use jako_core::sched::Class;

struct Marks {
    count: u64,
    last: u64,
}

static MARKS: IrqSpinLock<Marks> = IrqSpinLock::new(Marks { count: 0, last: 0 });

/// `MARK(1, value)`: the compositor presented a frame.
pub fn mark(value: u64) {
    arch::cpu::without_interrupts(|| {
        let mut m = MARKS.lock();
        m.count += 1;
        m.last = value;
    });
}

/// Frames marked so far, and the last frame's value.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn marks() -> (u64, u64) {
    arch::cpu::without_interrupts(|| {
        let m = MARKS.lock();
        (m.count, m.last)
    })
}

/// The desktop's programs: `(image path, argument string, display?)`. The
/// compositor's arguments get the theme name appended (U1).
pub const PROGRAMS: &[(&str, &str, bool)] = &[
    ("/sbin/jwm", "jwm", true),
    ("/bin/jsh", "jsh 1", false),
    ("/bin/jnote", "jnote 2", false),
];

/// Why the desktop did not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopError {
    /// A program is missing from the initramfs.
    Missing(&'static str),
    /// Spawning it failed.
    Spawn(proc::SpawnError),
    /// The undo worker could not start.
    Worker,
    /// The compositor's pipe could not be created.
    Pipe,
    /// Not a valid theme name.
    Theme,
}

/// The desktop's session (M10): its programs share one namespace and one
/// `/tmp`.
static SESSION: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// The session of the running desktop (0 if none was started).
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn session() -> u32 {
    SESSION.load(core::sync::atomic::Ordering::Relaxed)
}

/// Start the session: undo on, the worker, the compositor (with `theme`,
/// or its default) and its clients. Returns their threads in [`PROGRAMS`]
/// order.
pub fn start_with(theme: Option<&str>) -> Result<Vec<ThreadId>, DesktopError> {
    if theme.is_some_and(|t| !jako_theme::theme_name_ok(t)) {
        return Err(DesktopError::Theme);
    }
    let session = crate::namespace::new_session();
    SESSION.store(session, core::sync::atomic::Ordering::Relaxed);
    NEXT_WINDOW.store(3, core::sync::atomic::Ordering::Relaxed);
    crate::pipe::open(keys::WM_PIPE).map_err(|_| DesktopError::Pipe)?;
    crate::undo::start_worker().map_err(|_| DesktopError::Worker)?;
    crate::undo::set_enabled(true);
    let before = proc::default_session();
    proc::set_default_session(session);
    let spawned = spawn_programs(theme);
    proc::set_default_session(before);
    let threads = spawned?;
    crate::input::set_desktop(true);
    Ok(threads)
}

/// The next window number an app gets (the boot programs use 1 and 2).
static NEXT_WINDOW: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(3);

/// Start desktop app `name` (`jako_abi::keys::APPS`) in the desktop
/// session, in a new window (U4). Returns the window number.
pub fn launch(name: &str) -> Result<u8, jako_abi::Errno> {
    use jako_abi::Errno;
    let &(_, path) = keys::APPS
        .iter()
        .find(|(n, _)| *n == name)
        .ok_or(Errno::NoEnt)?;
    let session = session();
    if session == 0 {
        return Err(Errno::Inval);
    }
    let win = NEXT_WINDOW.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    if win == 0 || win >= 0xF0 {
        return Err(Errno::NoMem);
    }
    let image = vfs::read_file(path).ok_or(Errno::NoEnt)?;
    let prog = path.rsplit('/').next().unwrap_or(path);
    let args = alloc::format!("{prog} {win}");
    let before = proc::default_session();
    proc::set_default_session(session);
    let r = proc::spawn_elf_with(image, &args, Class::Normal, false);
    proc::set_default_session(before);
    r.map(|_| win).map_err(|_| Errno::NoMem)
}

fn spawn_programs(theme: Option<&str>) -> Result<Vec<ThreadId>, DesktopError> {
    let mut threads = Vec::new();
    for &(path, args, display) in PROGRAMS {
        let image = vfs::read_file(path).ok_or(DesktopError::Missing(path))?;
        let args = match (display, theme) {
            (true, Some(t)) => alloc::format!("{args} {t}"),
            _ => alloc::string::String::from(args),
        };
        let t = proc::spawn_elf_with(image, &args, Class::Normal, display)
            .map_err(DesktopError::Spawn)?;
        threads.push(t);
    }
    Ok(threads)
}
