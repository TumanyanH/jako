// SPDX-License-Identifier: GPL-2.0-only
//! Kernel console macros over the arch serial port.

/// Print to the kernel console.
#[allow(unused_macros)]
macro_rules! print {
    ($($arg:tt)*) => {{
        use core::fmt::Write as _;
        // Serial writes cannot fail; ignore the fmt::Result.
        let _ = write!(crate::arch::serial::Serial, $($arg)*);
    }};
}

/// Print a line to the kernel console.
macro_rules! println {
    () => { print!("\n") };
    ($($arg:tt)*) => {{
        use core::fmt::Write as _;
        let _ = writeln!(crate::arch::serial::Serial, $($arg)*);
    }};
}
