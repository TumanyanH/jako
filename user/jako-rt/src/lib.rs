// SPDX-License-Identifier: MIT OR Apache-2.0
//! User-space runtime support for native Jako programs: syscalls, entry point, heap, panic handler.
//!
//! This is the user-space counterpart of the kernel's frame layer: all of a
//! native program's `unsafe` (the `syscall` instruction, the allocator, the
//! entry symbol) lives here, so programs can `#![forbid(unsafe_code)]`.
//!
//! A program provides `fn main() -> u64` and writes `jako_rt::entry!(main);`.
//! The return value becomes the exit code.
#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]

extern crate alloc;

pub mod heap;
pub mod sys;

use alloc::string::String;
use alloc::vec;
use core::fmt;

pub use jako_abi::{Errno, Handle, Stat, handles};

/// Console writer for `print!`-style output.
#[derive(Debug, Clone, Copy, Default)]
pub struct Console;

impl fmt::Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let mut rest = s.as_bytes();
        while !rest.is_empty() {
            match sys::write(handles::CONSOLE, rest) {
                Ok(0) | Err(_) => return Err(fmt::Error),
                Ok(n) => rest = rest.get(n..).unwrap_or(&[]),
            }
        }
        Ok(())
    }
}

/// Print to the console.
#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {{
        use core::fmt::Write as _;
        let _ = write!($crate::Console, $($arg)*);
    }};
}

/// Print a line to the console.
#[macro_export]
macro_rules! println {
    () => { $crate::print!("\n") };
    ($($arg:tt)*) => {{
        use core::fmt::Write as _;
        let _ = writeln!($crate::Console, $($arg)*);
    }};
}

/// The process's argument string (`sys::ARGS`).
pub fn args() -> String {
    let mut buf = vec![0u8; 256];
    loop {
        match sys::args(&mut buf) {
            Ok(total) if total <= buf.len() => {
                buf.truncate(total);
                return String::from_utf8(buf).unwrap_or_default();
            }
            Ok(total) => buf.resize(total, 0),
            Err(_) => return String::new(),
        }
    }
}

/// Define the program entry point. `$main: fn() -> u64` returns the exit code.
#[macro_export]
macro_rules! entry {
    ($main:path) => {
        #[unsafe(no_mangle)]
        extern "C" fn _start() -> ! {
            let main: fn() -> u64 = $main;
            $crate::sys::exit(main())
        }
    };
}

#[cfg(target_os = "none")]
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    use core::fmt::Write as _;
    let _ = writeln!(Console, "panic: {info}");
    sys::exit(jako_abi::exit::RUNTIME_ERROR)
}
