// SPDX-License-Identifier: GPL-2.0-only
//! The ring-3 WebAssembly runtime: runs WASI modules from the filesystem on wasmi via jako-wasm.
//!
//! Usage (the process argument string): `[--fuel=N] /path/module.wasm [args...]`.
//! Exit status: the module's own exit code, or one of `jako_abi::exit`:
//! - `RUNTIME_ERROR` (125): bad usage;
//! - `BAD_MODULE` (126): the module can't be read, validated or linked;
//! - `TRAP` (134): the module trapped;
//! - `OUT_OF_FUEL` (137): the fuel budget ran out.
#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use jako_abi::{ClockId, DirEntryHeader, Errno, Handle, Stat, exit, handles};
use jako_rt::{println, sys};
use jako_wasm::{Limits, Outcome, Platform};

jako_rt::entry!(main);

/// [`Platform`] on real Jako syscalls.
struct Jako;

impl Platform for Jako {
    fn write(&mut self, h: Handle, data: &[u8]) -> Result<usize, Errno> {
        sys::write(h, data)
    }
    fn read(&mut self, h: Handle, buf: &mut [u8]) -> Result<usize, Errno> {
        sys::read(h, buf)
    }
    fn open(&mut self, dir: Handle, path: &str, flags: u64) -> Result<Handle, Errno> {
        sys::open(dir, path, flags)
    }
    fn close(&mut self, h: Handle) -> Result<(), Errno> {
        sys::close(h)
    }
    fn stat(&mut self, dir: Handle, path: &str) -> Result<Stat, Errno> {
        sys::stat(dir, path)
    }
    fn fstat(&mut self, h: Handle) -> Result<Stat, Errno> {
        sys::fstat(h)
    }
    fn readdir(
        &mut self,
        dir: Handle,
        index: u64,
    ) -> Result<Option<(DirEntryHeader, String)>, Errno> {
        let mut buf = [0u8; DirEntryHeader::SIZE + 256];
        Ok(sys::readdir(dir, index, &mut buf)?.map(|(h, name)| (h, name.to_string())))
    }
    fn seek(&mut self, h: Handle, offset: i64, whence: u8) -> Result<u64, Errno> {
        sys::seek(h, offset, whence)
    }
    fn clock_ns(&mut self, clock: ClockId) -> Result<u64, Errno> {
        sys::clock(clock as u64)
    }
    fn random(&mut self, buf: &mut [u8]) -> Result<(), Errno> {
        sys::random(buf)
    }
    fn unlink(&mut self, dir: Handle, path: &str) -> Result<(), Errno> {
        sys::unlink(dir, path)
    }
    fn sleep_ns(&mut self, ns: u64) -> Result<(), Errno> {
        sys::sleep(ns)
    }
    fn input_read(&mut self) -> Result<u16, Errno> {
        sys::input_read()
    }
    fn mark(&mut self, kind: u64, value: u64) -> Result<(), Errno> {
        sys::mark(kind, value)
    }
}

/// Read a module. A program path is looked up in the namespace, then in
/// the OS image (`/os`, M10), so `/bin/hello.wasm` names the shipped one.
fn read_file(path: &str) -> Result<Vec<u8>, Errno> {
    let h = match sys::open(handles::ROOT, path, 0) {
        Err(Errno::NoEnt) if path.starts_with('/') => {
            sys::open(handles::ROOT, &alloc::format!("/os{path}"), 0)?
        }
        r => r?,
    };
    let size = usize::try_from(sys::fstat(h)?.size).map_err(|_| Errno::NoMem)?;
    let mut data = Vec::new();
    data.try_reserve_exact(size).map_err(|_| Errno::NoMem)?;
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        match sys::read(h, &mut chunk)? {
            0 => break,
            n => data.extend_from_slice(chunk.get(..n).unwrap_or(&[])),
        }
    }
    let _ = sys::close(h);
    Ok(data)
}

fn main() -> u64 {
    let args = jako_rt::args();
    let mut words = args.split_whitespace().peekable();
    let mut limits = Limits::default();
    if let Some(fuel) = words.peek().and_then(|w| w.strip_prefix("--fuel=")) {
        match fuel.parse() {
            Ok(n) => limits.fuel = n,
            Err(_) => {
                println!("wasmrt: bad --fuel value {fuel:?}");
                return exit::RUNTIME_ERROR;
            }
        }
        words.next();
    }
    let Some(path) = words.next() else {
        println!("usage: wasmrt [--fuel=N] /path/module.wasm [args...]");
        return exit::RUNTIME_ERROR;
    };
    let module = match read_file(path) {
        Ok(m) => m,
        Err(e) => {
            println!("wasmrt: {path}: cannot read: {e:?}");
            return exit::BAD_MODULE;
        }
    };
    let mut argv = vec![path.to_string()];
    argv.extend(words.map(ToString::to_string));

    match jako_wasm::run(&module, argv, &limits, Jako).0 {
        Ok(Outcome::Exited(code)) => u64::from(code as u32),
        Ok(Outcome::OutOfFuel) => {
            println!("wasmrt: {path}: out of fuel");
            exit::OUT_OF_FUEL
        }
        Ok(Outcome::Trap(msg)) => {
            println!("wasmrt: {path}: trap: {msg}");
            exit::TRAP
        }
        Err(e) => {
            println!("wasmrt: {path}: cannot run: {e:?}");
            exit::BAD_MODULE
        }
    }
}
