// SPDX-License-Identifier: GPL-2.0-only
//! Passes the per-architecture linker script to the kernel binary.

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".into());
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    // Only bare-metal builds use our linker script; host `cargo check` does not link.
    if os == "none" {
        println!("cargo:rustc-link-arg-bins=-T{dir}/linker-{arch}.ld");
        println!("cargo:rerun-if-changed={dir}/linker-{arch}.ld");
    }
    println!("cargo:rerun-if-changed=build.rs");
}
