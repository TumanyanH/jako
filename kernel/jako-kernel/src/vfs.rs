// SPDX-License-Identifier: GPL-2.0-only
//! The initial filesystem: the read-only initramfs from the boot modules.

use crate::arch;
use crate::arch::sync::IrqSpinLock;
use alloc::boxed::Box;
use jako_fs::{Fs, FsError, Ino};

/// Path suffix of the initramfs boot module (see `limine.conf`).
const MODULE: &str = "initramfs.tar";

static FS: IrqSpinLock<Option<&'static Fs<'static>>> = IrqSpinLock::new(None);

/// Why the initramfs could not be mounted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountError {
    /// The bootloader did not load `initramfs.tar`.
    NoModule,
    /// The archive is malformed.
    Bad(FsError),
}

/// Mount the initramfs. The tree lives for the rest of the kernel's life.
pub fn init() -> Result<usize, MountError> {
    let module = arch::boot::module(MODULE).ok_or(MountError::NoModule)?;
    let fs = Fs::from_tar(module.data).map_err(MountError::Bad)?;
    let nodes = fs.len();
    *FS.lock() = Some(Box::leak(Box::new(fs)));
    Ok(nodes)
}

/// The mounted filesystem, if any.
pub fn get() -> Option<&'static Fs<'static>> {
    *FS.lock()
}

/// Contents of the file at absolute `path`.
pub fn read_file(path: &str) -> Option<&'static [u8]> {
    let fs = get()?;
    fs.contents(fs.lookup(Ino::ROOT, path).ok()?).ok()
}
