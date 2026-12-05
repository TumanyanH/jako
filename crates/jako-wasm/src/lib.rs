// SPDX-License-Identifier: GPL-2.0-only
//! WebAssembly runtime adapter: engine wrapper with fuel metering and snapshot-able instances.
//!
//! [`run`] executes a WASI (preview 1) command module on the `wasmi`
//! interpreter (OPEN-01 → ADR-0013). All system access goes through the
//! [`Platform`] trait, whose methods mirror Jako's native syscalls:
//! - on Jako, `jako-wasmrt` implements it with real syscalls;
//! - on a Linux host, tests implement it in memory.
//!
//! The same WASI code is therefore tested with `cargo test` and run in ring 3.
//!
//! Every run has a fuel budget (bounded execution, ARCHITECTURE §9) and a
//! memory cap. A module can never exceed them, only stop with `OutOfFuel`
//! or a failed `memory.grow`.
#![no_std]
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

extern crate alloc;

mod wasi;

use alloc::string::String;
use alloc::vec::Vec;
use jako_abi::{ClockId, DirEntryHeader, Errno, Handle, Stat};
use wasmi::{
    Config, Engine, ExternType, Linker, Module, Store, StoreLimits, StoreLimitsBuilder, TrapCode,
};

pub use wasi::{JAKO_MODULE, WASI_MODULE, wasi_errno};

/// System services a WASI module may use. Each method mirrors one Jako
/// syscall (see `docs/SYSCALLS.md`).
pub trait Platform {
    /// `sys::WRITE`
    fn write(&mut self, h: Handle, data: &[u8]) -> Result<usize, Errno>;
    /// `sys::READ`
    fn read(&mut self, h: Handle, buf: &mut [u8]) -> Result<usize, Errno>;
    /// `sys::OPEN` (`flags`: `jako_abi::open_flags`)
    fn open(&mut self, dir: Handle, path: &str, flags: u64) -> Result<Handle, Errno>;
    /// `sys::CLOSE`
    fn close(&mut self, h: Handle) -> Result<(), Errno>;
    /// `sys::STAT`
    fn stat(&mut self, dir: Handle, path: &str) -> Result<Stat, Errno>;
    /// `sys::FSTAT`
    fn fstat(&mut self, h: Handle) -> Result<Stat, Errno>;
    /// `sys::READDIR`: the entry at `index`, or `None` past the end.
    fn readdir(
        &mut self,
        dir: Handle,
        index: u64,
    ) -> Result<Option<(DirEntryHeader, String)>, Errno>;
    /// `sys::SEEK` (`whence`: 0 set, 1 current, 2 end)
    fn seek(&mut self, h: Handle, offset: i64, whence: u8) -> Result<u64, Errno>;
    /// `sys::CLOCK`
    fn clock_ns(&mut self, clock: ClockId) -> Result<u64, Errno>;
    /// `sys::RANDOM`
    fn random(&mut self, buf: &mut [u8]) -> Result<(), Errno>;
    /// `sys::UNLINK`
    fn unlink(&mut self, _dir: Handle, _path: &str) -> Result<(), Errno> {
        Err(Errno::NoSys)
    }
    /// `sys::SLEEP`
    fn sleep_ns(&mut self, _ns: u64) -> Result<(), Errno> {
        Err(Errno::NoSys)
    }
    /// `sys::INPUT_READ`
    fn input_read(&mut self) -> Result<u16, Errno> {
        Err(Errno::NoSys)
    }
    /// `sys::MARK`
    fn mark(&mut self, _kind: u64, _value: u64) -> Result<(), Errno> {
        Err(Errno::NoSys)
    }
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// `proc_exit(code)` was called, or `_start` returned (code 0).
    Exited(i32),
    /// The fuel budget was used up.
    OutOfFuel,
    /// The module trapped (`unreachable`, out-of-bounds access, ...).
    Trap(String),
}

/// Why a module could not be run at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunError {
    /// Not a valid WebAssembly module.
    Invalid(String),
    /// Imports from a module other than `wasi_snapshot_preview1`.
    UnsupportedImport(String),
    /// Instantiation failed (bad import types, start-function trap, memory limits).
    Link(String),
    /// No `_start` export of type `() -> ()`.
    NoStart,
}

/// Limits for one run.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Fuel budget, roughly one unit per executed instruction.
    pub fuel: u64,
    /// Maximum linear-memory size in bytes.
    pub memory_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            fuel: 1_000_000_000,
            memory_bytes: 64 * 1024 * 1024,
        }
    }
}

/// Per-run host state, owned by the wasmi `Store`.
pub struct Host<P> {
    /// The system services.
    pub platform: P,
    fds: wasi::FdTable,
    args: Vec<String>,
    limits: StoreLimits,
}

impl<P> core::fmt::Debug for Host<P> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Host")
            .field("args", &self.args)
            .finish_non_exhaustive()
    }
}

fn display(e: &impl core::fmt::Display) -> String {
    use core::fmt::Write;
    let mut s = String::new();
    let _ = write!(s, "{e}");
    s
}

/// Run the WASI command `wasm` with `args` (`args[0]` is the program name).
/// The platform is handed back so callers can inspect its state.
pub fn run<P: Platform + 'static>(
    wasm: &[u8],
    args: Vec<String>,
    limits: &Limits,
    platform: P,
) -> (Result<Outcome, RunError>, P) {
    let mut config = Config::default();
    config.consume_fuel(true);
    let engine = Engine::new(&config);
    let host = Host {
        platform,
        fds: wasi::FdTable::with_stdio(),
        args,
        limits: StoreLimitsBuilder::new()
            .memory_size(limits.memory_bytes)
            .instances(1)
            .build(),
    };
    let mut store = Store::new(&engine, host);
    store.limiter(|h| &mut h.limits);
    let result = instantiate_and_run(&engine, &mut store, wasm, limits.fuel);
    (result, store.into_data().platform)
}

fn instantiate_and_run<P: Platform + 'static>(
    engine: &Engine,
    store: &mut Store<Host<P>>,
    wasm: &[u8],
    fuel: u64,
) -> Result<Outcome, RunError> {
    let module = Module::new(engine, wasm).map_err(|e| RunError::Invalid(display(&e)))?;
    let mut linker = Linker::<Host<P>>::new(engine);
    wasi::add_to_linker(&mut linker).map_err(|e| RunError::Link(display(&e)))?;
    wasi::add_jako_to_linker(&mut linker).map_err(|e| RunError::Link(display(&e)))?;
    for import in module.imports() {
        if import.module() == JAKO_MODULE && wasi::JAKO_IMPLEMENTED.contains(&import.name()) {
            continue;
        }
        if import.module() != WASI_MODULE {
            let mut what = String::from(import.module());
            what.push_str("::");
            what.push_str(import.name());
            return Err(RunError::UnsupportedImport(what));
        }
        if let ExternType::Func(ty) = import.ty()
            && !wasi::IMPLEMENTED.contains(&import.name())
        {
            // Unknown WASI function: link a stub that reports ENOSYS, so
            // modules that merely import it still run.
            wasi::add_enosys_stub(&mut linker, import.name(), ty.clone())
                .map_err(|e| RunError::Link(display(&e)))?;
        }
    }
    store
        .set_fuel(fuel)
        .map_err(|e| RunError::Link(display(&e)))?;
    let instance = match linker.instantiate_and_start(&mut *store, &module) {
        Ok(i) => i,
        // A `start` function may exit or run out of fuel; anything else is a link failure.
        Err(e) => {
            return match classify(&e) {
                Outcome::Trap(_) => Err(RunError::Link(display(&e))),
                other => Ok(other),
            };
        }
    };
    let start = instance
        .get_typed_func::<(), ()>(&*store, "_start")
        .map_err(|_| RunError::NoStart)?;
    Ok(match start.call(&mut *store, ()) {
        Ok(()) => Outcome::Exited(0),
        Err(e) => classify(&e),
    })
}

fn classify(e: &wasmi::Error) -> Outcome {
    if let Some(code) = e.i32_exit_status() {
        Outcome::Exited(code)
    } else if e.as_trap_code() == Some(TrapCode::OutOfFuel) {
        Outcome::OutOfFuel
    } else {
        Outcome::Trap(display(e))
    }
}

#[cfg(test)]
mod tests;
