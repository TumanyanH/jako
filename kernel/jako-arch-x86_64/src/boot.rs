// SPDX-License-Identifier: GPL-2.0-only
//! Limine boot protocol handoff.
//!
//! The request statics live in dedicated linker sections (see
//! `kernel/jako-kernel/linker-x86_64.ld`) so Limine can find them.

use limine::BaseRevision;
use limine::firmware_type::FirmwareType;
use limine::request::{
    BootloaderInfoRequest, FirmwareTypeRequest, RequestsEndMarker, RequestsStartMarker,
    StackSizeRequest,
};

/// Kernel stack size requested from Limine. Debug builds need more than the
/// 64 KiB default.
const STACK_SIZE: u64 = 256 * 1024;

#[used]
#[unsafe(link_section = ".requests_start_marker")]
static REQUESTS_START: RequestsStartMarker = RequestsStartMarker::new();

#[used]
#[unsafe(link_section = ".requests")]
static BASE_REVISION: BaseRevision = BaseRevision::new();

#[used]
#[unsafe(link_section = ".requests")]
static STACK_SIZE_REQUEST: StackSizeRequest = StackSizeRequest::new().with_size(STACK_SIZE);

#[used]
#[unsafe(link_section = ".requests")]
static BOOTLOADER_INFO: BootloaderInfoRequest = BootloaderInfoRequest::new();

#[used]
#[unsafe(link_section = ".requests")]
static FIRMWARE_TYPE: FirmwareTypeRequest = FirmwareTypeRequest::new();

#[used]
#[unsafe(link_section = ".requests_end_marker")]
static REQUESTS_END: RequestsEndMarker = RequestsEndMarker::new();

/// Firmware the machine booted through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Firmware {
    /// Legacy PC BIOS.
    Bios,
    /// UEFI (32- or 64-bit).
    Uefi,
    /// Anything else Limine reports, or no response.
    Unknown,
}

/// What the frame layer learned at boot, handed to the safe kernel.
#[derive(Debug, Clone, Copy)]
pub struct BootInfo {
    /// Bootloader name and version, if Limine answered the request.
    pub bootloader: Option<(&'static str, &'static str)>,
    /// Limine base revision actually in use.
    pub base_revision: Option<u64>,
    /// Firmware type.
    pub firmware: Firmware,
}

/// Early boot: bring up the console and check the protocol revision.
/// Called exactly once, from `_start` (see [`crate::entry_point`]).
#[doc(hidden)]
pub fn init() -> BootInfo {
    crate::serial::init();

    if !BASE_REVISION.is_supported() {
        use core::fmt::Write;
        let _ = writeln!(
            crate::serial::Serial,
            "jako: bootloader does not support Limine base revision 3"
        );
        crate::qemu::exit(crate::qemu::ExitCode::Failure);
    }

    let firmware = match FIRMWARE_TYPE.get_response().map(|r| r.firmware_type()) {
        Some(FirmwareType::X86_BIOS) => Firmware::Bios,
        Some(FirmwareType::UEFI_32 | FirmwareType::UEFI_64) => Firmware::Uefi,
        _ => Firmware::Unknown,
    };

    BootInfo {
        bootloader: BOOTLOADER_INFO
            .get_response()
            .map(|r| (r.name(), r.version())),
        base_revision: BASE_REVISION.loaded_revision(),
        firmware,
    }
}
