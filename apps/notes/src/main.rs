// SPDX-License-Identifier: MIT OR Apache-2.0
//! Scripted workload for the M6 speculation tests: a notes directory in
//! `/tmp`, browsed in a fixed order by `stat`, with writes in between.
//!
//! Usage: `notes [ROUNDS] [THINK_MS]` (defaults: 12 rounds, 2 ms).
//!
//! Each round stats every note in the same order (plus one missing name),
//! pausing `THINK_MS` between calls like a user would. Some rounds change
//! files between the stats:
//! - every 3rd round appends to `beta.md` through a handle kept open since
//!   setup, so its size changes and no handle is opened or closed. It does
//!   so right before the second `stat` of `beta.md` in the round: after a
//!   speculative `stat` of it could have parked, and before the real one;
//! - every 4th round removes `delta.md` (that closes no handle either), and
//!   the next round recreates it.
//!
//! Changes that leave the handle table alone matter for the kernel test:
//! only read-set validation can catch a `stat` that went stale through
//! them. Opening and closing a handle bumps the capability generation,
//! which aborts every parked branch anyway.
//!
//! Every result goes to stdout. The output depends only on the script, so
//! a run with speculation on must print exactly what a run with
//! speculation off prints.
#![forbid(unsafe_code)]

use std::fmt::Write as _;
use std::fs::File;
use std::io::Write as _;
use std::time::Duration;

const DIR: &str = "/tmp/notes";
const NOTES: [&str; 6] = [
    "alpha.md",
    "beta.md",
    "gamma.md",
    "delta.md",
    "epsilon.md",
    "zeta.md",
];
/// Browsing order: a fixed walk that revisits some notes.
const ORDER: [&str; 9] = [
    "alpha.md",
    "beta.md",
    "gamma.md",
    "missing.md",
    "delta.md",
    "beta.md",
    "epsilon.md",
    "zeta.md",
    "alpha.md",
];

fn path(name: &str) -> String {
    format!("{DIR}/{name}")
}

fn body(name: &str, extra: usize) -> Vec<u8> {
    let mut b = format!("# {name}\n").into_bytes();
    b.resize(b.len() + name.len() * 37 + extra, b'.');
    b
}

fn main() {
    let mut args = std::env::args().skip(1);
    let rounds: u32 = args.next().and_then(|a| a.parse().ok()).unwrap_or(12);
    let think = Duration::from_millis(args.next().and_then(|a| a.parse().ok()).unwrap_or(2));
    let mut out = String::new();

    if let Err(e) = std::fs::create_dir(DIR) {
        println!(
            "notes: mkdir {DIR}: errno {}",
            e.raw_os_error().unwrap_or(-1)
        );
        std::process::exit(1);
    }
    for name in NOTES {
        if let Err(e) = std::fs::write(path(name), body(name, 0)) {
            println!(
                "notes: write {name}: errno {}",
                e.raw_os_error().unwrap_or(-1)
            );
            std::process::exit(1);
        }
    }

    // Writes continue at the handle's offset, which starts at the end.
    let mut beta = match File::options().append(true).open(path("beta.md")) {
        Ok(f) => f,
        Err(e) => {
            println!(
                "notes: open beta.md: errno {}",
                e.raw_os_error().unwrap_or(-1)
            );
            std::process::exit(1);
        }
    };
    let mut end = std::io::Seek::seek(&mut beta, std::io::SeekFrom::End(0)).is_ok();
    for round in 0..rounds {
        if round % 4 == 0 && round > 0 {
            let r = std::fs::remove_file(path("delta.md"));
            let _ = writeln!(out, "r{round} rm delta.md {}", r.is_ok());
        } else if round % 4 == 1 && round > 1 {
            let r = std::fs::write(path("delta.md"), body("delta.md", round as usize));
            let _ = writeln!(out, "r{round} create delta.md {}", r.is_ok());
        }
        for (i, name) in ORDER.iter().enumerate() {
            if i == 5 && round % 3 == 2 {
                end &= beta.write_all(&[b'+'; 100]).is_ok();
                let _ = writeln!(out, "r{round} grow beta.md {end}");
            }
            match std::fs::metadata(path(name)) {
                Ok(m) => {
                    let kind = if m.is_dir() { "dir" } else { "file" };
                    let _ = writeln!(out, "r{round} {name} {kind} {}", m.len());
                }
                Err(e) => {
                    let errno = e.raw_os_error().unwrap_or(-1);
                    let _ = writeln!(out, "r{round} {name} errno {errno}");
                }
            }
            std::thread::sleep(think);
        }
    }
    let _ = writeln!(out, "notes: {rounds} rounds done");
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(out.as_bytes());
    let _ = stdout.flush();
}
