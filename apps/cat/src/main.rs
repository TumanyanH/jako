// SPDX-License-Identifier: MIT OR Apache-2.0
//! Copies files to standard output, like `cat`. On error it prints the raw WASI errno and exits with status 1.
#![forbid(unsafe_code)]

use std::io::Write;

fn main() {
    let mut status = 0;
    let mut out = std::io::stdout().lock();
    for path in std::env::args().skip(1) {
        match std::fs::read(&path) {
            Ok(data) => {
                let _ = out.write_all(&data);
            }
            Err(e) => {
                let _ = out.flush();
                eprintln!("cat: {path}: errno {}", e.raw_os_error().unwrap_or(-1));
                status = 1;
            }
        }
    }
    let _ = out.flush();
    std::process::exit(status);
}
