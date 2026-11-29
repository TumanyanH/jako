// SPDX-License-Identifier: MIT OR Apache-2.0
//! Loops forever: used to check that the runtime's fuel budget stops runaway modules.
#![forbid(unsafe_code)]

fn main() {
    let mut x: u64 = 0;
    loop {
        x = std::hint::black_box(x.wrapping_add(1));
    }
}
