// SPDX-License-Identifier: GPL-2.0-only
//! The portable half of Jako's Linux x86_64 personality (ADR-0020, ADR-0034).
//!
//! The kernel (`jako-kernel::linux`) executes Linux system calls against
//! its own objects. Everything here is plain data and logic, so it builds
//! and tests on the host:
//! - [`nr`]: every system call the personality knows, with its effect
//!   class (the role `jako-analyzer::wasi` plays for WASI). A number
//!   missing from the table is `EffectfulSkip`.
//! - [`errno`]: Linux error numbers and the mapping from `jako_abi::Errno`.
//! - [`abi`]: flag constants and the binary layouts user space reads
//!   (`struct stat`, `linux_dirent64`, `utsname`, ...).
//! - [`stack`]: the initial process stack (argv, envp, auxv).
//! - [`fd`]: the file-descriptor table, with shared open file descriptions.
//! - [`path`]: lexical path normalization against the working directory.
//! - [`vm`]: the process memory map (`brk`, `mmap`, `munmap`, `mprotect`);
//! - [`cases`]: the M9a acceptance-case format (boot test and host check).
//! - [`signal`]: signal frames and actions (M9c).
//! - [`tty`]: the terminal line discipline (M9d).
//!
//! It is a clean-room implementation of the documented ABI (the man pages
//! and the x86_64 psABI); no Linux source is used.
#![no_std]
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

extern crate alloc;

pub mod abi;
pub mod cases;
pub mod elf;
pub mod errno;
pub mod fd;
pub mod nr;
pub mod path;
pub mod signal;
pub mod stack;
pub mod tty;
pub mod vm;

/// Page size.
pub const PAGE: u64 = 4096;
