// SPDX-License-Identifier: GPL-2.0-only
//! Links the desktop programs with the user-space linker script on bare-metal targets.

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".into());
    if std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default() == "none" {
        println!("cargo:rustc-link-arg-bins=-T{dir}/user.ld");
        println!("cargo:rerun-if-changed={dir}/user.ld");
    }
    println!("cargo:rerun-if-changed=build.rs");
}
