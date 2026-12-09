// SPDX-License-Identifier: GPL-2.0-only
//! Named pipes (M8): byte streams between processes, opened by name.
//!
//! A pipe is a kernel object with state (its buffered bytes), so undo
//! checkpoints it ([`snapshot`] / [`restore`], ARCHITECTURE §14 rule 2).
//! Who is waiting to read is not state that matters: it is rebuilt when a
//! restored reader re-executes its blocked `read`.
//!
//! - `read` blocks until at least one byte is there. It blocks *before*
//!   taking anything, so a reader restored while blocked can simply
//!   re-execute the call.
//! - `write` is all-or-nothing: a message either fits whole or fails with
//!   `Again`, so readers never see half a message.
//!
//! Pipes never disappear: with at most [`MAX_PIPES`] names, a table of all
//! of them is small.
//!
//! # Anonymous pipes (M9b, Linux `pipe2`)
//! An anonymous pipe has no name. Its ends are Linux descriptors, so who
//! holds an end is found by looking at the live processes' descriptor
//! tables (the caller passes that check in), never by counting opens and
//! closes. That stays right across `fork`, `exec`, crashes and undo
//! restores, which rebuild descriptor tables wholesale.
//! - A read of an empty pipe with no writer left is end-of-file (0).
//! - A write with no reader left is [`PipeError::Broken`] (`EPIPE`).
//! - Writes may be partial, as on Linux for more than `PIPE_BUF` bytes; a
//!   write blocks while the pipe is full.
//! - Closing an end, or a process ending, wakes the pipe's waiters
//!   ([`wake_all`]) so they look again.
//!
//! A slot whose ends nobody holds any more is reused.

use crate::arch;
use crate::arch::sync::IrqSpinLock;
use crate::arch::task::ThreadId;
use crate::proc;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use jako_abi::Errno;

/// Bytes a pipe holds at most.
pub const CAPACITY: usize = 64 * 1024;
/// Number of pipes at most (named and anonymous).
pub const MAX_PIPES: usize = 256;
/// Longest pipe name.
pub const MAX_NAME: usize = 32;

/// A pipe, by index in the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PipeId(pub u32);

#[derive(Debug, Clone)]
struct Pipe {
    /// Empty for an anonymous pipe.
    name: String,
    buf: VecDeque<u8>,
    anon: bool,
}

/// The state of every pipe at a checkpoint.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pipes: Vec<Pipe>,
}

impl Snapshot {
    /// Bytes buffered in all pipes.
    pub fn bytes(&self) -> usize {
        self.pipes.iter().map(|p| p.buf.len()).sum()
    }
}

struct Pipes {
    pipes: Vec<Pipe>,
    /// Threads blocked in `read`, with the pipe they wait on.
    readers: Vec<(PipeId, ThreadId)>,
    /// Threads blocked in a write to a full anonymous pipe.
    writers: Vec<(PipeId, ThreadId)>,
}

static PIPES: IrqSpinLock<Pipes> = IrqSpinLock::new(Pipes {
    pipes: Vec::new(),
    readers: Vec::new(),
    writers: Vec::new(),
});

/// Open the pipe `name`, creating it if it does not exist.
pub fn open(name: &str) -> Result<PipeId, Errno> {
    if name.is_empty() || name.len() > MAX_NAME {
        return Err(Errno::Inval);
    }
    arch::cpu::without_interrupts(|| {
        let mut p = PIPES.lock();
        if let Some(i) = p.pipes.iter().position(|x| x.name == name) {
            return Ok(PipeId(i as u32));
        }
        if p.pipes.len() >= MAX_PIPES {
            return Err(Errno::NoSpace);
        }
        p.pipes.try_reserve(1).map_err(|_| Errno::NoMem)?;
        p.pipes.push(Pipe {
            name: String::from(name),
            buf: VecDeque::new(),
            anon: false,
        });
        Ok(PipeId(p.pipes.len() as u32 - 1))
    })
}

/// Append `data` whole, or fail with `Again` if it doesn't fit. Wakes the
/// pipe's readers. Callable from interrupt context.
pub fn write(id: PipeId, data: &[u8]) -> Result<usize, Errno> {
    let woken = arch::cpu::without_interrupts(|| {
        let mut p = PIPES.lock();
        let pipe = p.pipes.get_mut(id.0 as usize).ok_or(Errno::BadHandle)?;
        if data.is_empty() {
            return Ok(Vec::new());
        }
        if CAPACITY - pipe.buf.len() < data.len() {
            return Err(Errno::Again);
        }
        pipe.buf.try_reserve(data.len()).map_err(|_| Errno::NoMem)?;
        pipe.buf.extend(data);
        let mut woken = Vec::new();
        p.readers.retain(|&(pid, t)| {
            if pid == id {
                woken.push(t);
                false
            } else {
                true
            }
        });
        Ok(woken)
    })?;
    for t in woken {
        proc::wake(t);
    }
    Ok(data.len())
}

/// Write `data` to the pipe called `name`, if it exists (the kernel's
/// input path into the compositor's pipe).
pub fn write_named(name: &str, data: &[u8]) -> Result<usize, Errno> {
    let id = arch::cpu::without_interrupts(|| {
        PIPES
            .lock()
            .pipes
            .iter()
            .position(|x| x.name == name)
            .map(|i| PipeId(i as u32))
    })
    .ok_or(Errno::NoEnt)?;
    write(id, data)
}

/// Move up to `buf.len()` bytes out of the pipe, blocking the caller until
/// there is at least one.
pub fn read(id: PipeId, buf: &mut [u8]) -> Result<usize, Errno> {
    if buf.is_empty() {
        return Ok(0);
    }
    let me = arch::task::current();
    loop {
        let got = arch::cpu::without_interrupts(|| {
            let mut p = PIPES.lock();
            let pipe = p.pipes.get_mut(id.0 as usize).ok_or(Errno::BadHandle)?;
            if pipe.buf.is_empty() {
                if !p.readers.contains(&(id, me)) {
                    p.readers.try_reserve(1).map_err(|_| Errno::NoMem)?;
                    p.readers.push((id, me));
                }
                return Ok(None);
            }
            let n = buf.len().min(pipe.buf.len());
            for (dst, src) in buf.iter_mut().zip(pipe.buf.drain(..n)) {
                *dst = src;
            }
            Ok(Some(n))
        })?;
        match got {
            Some(n) => return Ok(n),
            None => proc::block_current(),
        }
    }
}

/// Bytes waiting in the pipe.
pub fn len(id: PipeId) -> Result<usize, Errno> {
    arch::cpu::without_interrupts(|| {
        PIPES
            .lock()
            .pipes
            .get(id.0 as usize)
            .map(|p| p.buf.len())
            .ok_or(Errno::BadHandle)
    })
}

/// Forget a killed thread's pending read or write.
pub fn cancel_waiter(t: ThreadId) {
    arch::cpu::without_interrupts(|| {
        let mut p = PIPES.lock();
        p.readers.retain(|&(_, x)| x != t);
        p.writers.retain(|&(_, x)| x != t);
    });
}

/// Why an anonymous-pipe operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipeError {
    /// No reader holds the pipe any more (`EPIPE`).
    Broken,
    /// It would block, and the caller asked not to.
    Again,
    /// A signal arrived while it waited (`EINTR`, M9c).
    Interrupted,
    /// Another error.
    Other(Errno),
}

/// A new anonymous pipe. A slot whose ends `in_use` says nobody holds is
/// reused.
pub fn create_anon(in_use: &dyn Fn(PipeId) -> bool) -> Result<PipeId, Errno> {
    let candidates: Vec<PipeId> = arch::cpu::without_interrupts(|| {
        PIPES
            .lock()
            .pipes
            .iter()
            .enumerate()
            .filter(|(_, p)| p.anon)
            .map(|(i, _)| PipeId(i as u32))
            .collect()
    });
    let free = candidates.into_iter().find(|&id| !in_use(id));
    arch::cpu::without_interrupts(|| {
        let mut p = PIPES.lock();
        if let Some(id) = free
            && let Some(pipe) = p.pipes.get_mut(id.0 as usize)
        {
            pipe.buf.clear();
            return Ok(id);
        }
        if p.pipes.len() >= MAX_PIPES {
            return Err(Errno::NoSpace);
        }
        p.pipes.try_reserve(1).map_err(|_| Errno::NoMem)?;
        p.pipes.push(Pipe {
            name: String::new(),
            buf: VecDeque::new(),
            anon: true,
        });
        Ok(PipeId(p.pipes.len() as u32 - 1))
    })
}

/// Whether `id` is an anonymous pipe.
pub fn is_anon(id: PipeId) -> bool {
    arch::cpu::without_interrupts(|| {
        PIPES
            .lock()
            .pipes
            .get(id.0 as usize)
            .is_some_and(|p| p.anon)
    })
}

fn take_waiters(list: &mut Vec<(PipeId, ThreadId)>, id: PipeId) -> Vec<ThreadId> {
    let mut woken = Vec::new();
    list.retain(|&(p, t)| {
        if p == id {
            woken.push(t);
            false
        } else {
            true
        }
    });
    woken
}

/// Wake everyone waiting on `id`: an end was closed, so they look again.
pub fn wake_all(id: PipeId) {
    let woken = arch::cpu::without_interrupts(|| {
        let mut p = PIPES.lock();
        let mut w = take_waiters(&mut p.readers, id);
        w.extend(take_waiters(&mut p.writers, id));
        w
    });
    for t in woken {
        proc::wake(t);
    }
}

/// Read from an anonymous pipe: blocks while it is empty and
/// `writers_alive()` says some process still holds the write end; 0 at
/// end-of-file.
pub fn read_anon(
    id: PipeId,
    buf: &mut [u8],
    nonblock: bool,
    writers_alive: &dyn Fn() -> bool,
) -> Result<usize, PipeError> {
    if buf.is_empty() {
        return Ok(0);
    }
    let me = arch::task::current();
    loop {
        let got = arch::cpu::without_interrupts(|| {
            let mut p = PIPES.lock();
            let pipe = p
                .pipes
                .get_mut(id.0 as usize)
                .ok_or(PipeError::Other(Errno::BadHandle))?;
            if pipe.buf.is_empty() {
                if !p.readers.contains(&(id, me)) {
                    p.readers
                        .try_reserve(1)
                        .map_err(|_| PipeError::Other(Errno::NoMem))?;
                    p.readers.push((id, me));
                }
                return Ok((None, Vec::new()));
            }
            let n = buf.len().min(pipe.buf.len());
            for (dst, src) in buf.iter_mut().zip(pipe.buf.drain(..n)) {
                *dst = src;
            }
            let woken = take_waiters(&mut p.writers, id);
            Ok((Some(n), woken))
        })?;
        match got {
            (Some(n), woken) => {
                for t in woken {
                    proc::wake(t);
                }
                return Ok(n);
            }
            (None, _) => {
                if !writers_alive() || nonblock {
                    let data = arch::cpu::without_interrupts(|| {
                        let mut p = PIPES.lock();
                        p.readers.retain(|&(x, t)| !(x == id && t == me));
                        p.pipes
                            .get(id.0 as usize)
                            .is_some_and(|x| !x.buf.is_empty())
                    });
                    if data {
                        continue;
                    }
                    return if nonblock && writers_alive() {
                        Err(PipeError::Again)
                    } else {
                        Ok(0)
                    };
                }
                if crate::linux::signal_pending() {
                    arch::cpu::without_interrupts(|| {
                        PIPES.lock().readers.retain(|&(x, t)| !(x == id && t == me));
                    });
                    return Err(PipeError::Interrupted);
                }
                proc::block_current();
            }
        }
    }
}

/// Write to an anonymous pipe: as much as fits (at least one byte),
/// blocking while it is full. `Broken` once `readers_alive()` says no
/// process holds the read end.
pub fn write_anon(
    id: PipeId,
    data: &[u8],
    nonblock: bool,
    readers_alive: &dyn Fn() -> bool,
) -> Result<usize, PipeError> {
    if data.is_empty() {
        return Ok(0);
    }
    let me = arch::task::current();
    loop {
        if !readers_alive() {
            return Err(PipeError::Broken);
        }
        let done = arch::cpu::without_interrupts(|| {
            let mut p = PIPES.lock();
            let pipe = p
                .pipes
                .get_mut(id.0 as usize)
                .ok_or(PipeError::Other(Errno::BadHandle))?;
            let room = CAPACITY - pipe.buf.len();
            if room == 0 {
                if !p.writers.contains(&(id, me)) {
                    p.writers
                        .try_reserve(1)
                        .map_err(|_| PipeError::Other(Errno::NoMem))?;
                    p.writers.push((id, me));
                }
                return Ok((None, Vec::new()));
            }
            let n = room.min(data.len());
            pipe.buf
                .try_reserve(n)
                .map_err(|_| PipeError::Other(Errno::NoMem))?;
            pipe.buf.extend(data.get(..n).unwrap_or(&[]));
            Ok((Some(n), take_waiters(&mut p.readers, id)))
        })?;
        match done {
            (Some(n), woken) => {
                for t in woken {
                    proc::wake(t);
                }
                return Ok(n);
            }
            (None, _) if nonblock => {
                arch::cpu::without_interrupts(|| {
                    PIPES.lock().writers.retain(|&(x, t)| !(x == id && t == me));
                });
                return Err(PipeError::Again);
            }
            (None, _) if crate::linux::signal_pending() => {
                arch::cpu::without_interrupts(|| {
                    PIPES.lock().writers.retain(|&(x, t)| !(x == id && t == me));
                });
                return Err(PipeError::Interrupted);
            }
            (None, _) => proc::block_current(),
        }
    }
}

/// Copy the state of every pipe (undo checkpoint).
pub fn snapshot() -> Snapshot {
    arch::cpu::without_interrupts(|| Snapshot {
        pipes: PIPES.lock().pipes.clone(),
    })
}

/// Go back to `snap` (undo restore). Pipes created since keep existing,
/// empty, so handles to them stay valid.
pub fn restore(snap: &Snapshot) {
    arch::cpu::without_interrupts(|| {
        let mut p = PIPES.lock();
        for (i, pipe) in p.pipes.iter_mut().enumerate() {
            match snap.pipes.get(i) {
                Some(old) => pipe.buf.clone_from(&old.buf),
                None => pipe.buf.clear(),
            }
        }
        p.readers.clear();
        p.writers.clear();
    });
}

/// Bytes waiting in named pipes (tests: is the desktop quiet?): the
/// desktop's, not Linux programs' anonymous ones, where a program may leave a byte for itself (a
/// self-pipe) as long as it likes.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn buffered_named() -> usize {
    arch::cpu::without_interrupts(|| {
        PIPES
            .lock()
            .pipes
            .iter()
            .filter(|p| !p.anon)
            .map(|p| p.buf.len())
            .sum()
    })
}

/// The pipes holding bytes: `name (or #id): bytes` (test diagnostics).
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn debug_buffered() -> String {
    arch::cpu::without_interrupts(|| {
        let p = PIPES.lock();
        let mut out = String::new();
        for (i, pipe) in p.pipes.iter().enumerate() {
            if !pipe.buf.is_empty() {
                let head: Vec<u8> = pipe.buf.iter().take(8).copied().collect();
                out.push_str(&alloc::format!("{}#{i}: {:?}; ", pipe.name, head));
            }
        }
        out
    })
}

/// Empty every pipe (tests: a fresh desktop).
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn reset() {
    arch::cpu::without_interrupts(|| {
        let mut p = PIPES.lock();
        for pipe in &mut p.pipes {
            pipe.buf.clear();
        }
    });
}

/// Print the pipes with bytes or waiters (tests: a hung case).
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn debug_dump() {
    arch::cpu::without_interrupts(|| {
        let p = PIPES.lock();
        for (i, pipe) in p.pipes.iter().enumerate() {
            let r: Vec<u32> = p
                .readers
                .iter()
                .filter(|x| x.0.0 as usize == i)
                .map(|x| x.1.0)
                .collect();
            let w: Vec<u32> = p
                .writers
                .iter()
                .filter(|x| x.0.0 as usize == i)
                .map(|x| x.1.0)
                .collect();
            if !pipe.buf.is_empty() || !r.is_empty() || !w.is_empty() {
                println!(
                    "  pipe {i} anon {} {} bytes readers {r:?} writers {w:?}",
                    pipe.anon,
                    pipe.buf.len()
                );
            }
        }
    });
}
