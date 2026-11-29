// SPDX-License-Identifier: GPL-2.0-only
//! Limine boot protocol handoff.
//!
//! The request statics live in dedicated linker sections (see
//! `kernel/jako-kernel/linker-x86_64.ld`) so Limine can find them.

use limine::BaseRevision;
use limine::firmware_type::FirmwareType;
use limine::request::{
    BootloaderInfoRequest, FirmwareTypeRequest, HhdmRequest, MemoryMapRequest, RequestsEndMarker,
    RequestsStartMarker, StackSizeRequest,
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
#[unsafe(link_section = ".requests")]
static HHDM: HhdmRequest = HhdmRequest::new();

#[used]
#[unsafe(link_section = ".requests")]
static MEMORY_MAP: MemoryMapRequest = MemoryMapRequest::new();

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
    /// Physical memory after the frame allocator came up.
    pub memory: crate::mm::MemoryInfo,
    /// Measured TSC frequency in Hz.
    pub tsc_hz: u64,
}

fn fatal(message: core::fmt::Arguments<'_>) -> ! {
    use core::fmt::Write;
    let _ = writeln!(crate::serial::Serial, "jako: fatal boot error: {message}");
    crate::qemu::exit(crate::qemu::ExitCode::Failure);
}

/// Early boot, called exactly once from `_start` (see [`crate::entry_point`]).
///
/// Order matters:
/// 1. console;
/// 2. protocol check;
/// 3. CPU tables (GDT/TSS, IDT), so faults are reported from here on;
/// 4. legacy PIC off;
/// 5. memory (frames, refcounts, heap, NX, shared kernel half);
/// 6. `syscall` and the boot thread;
/// 7. LAPIC;
/// 8. time calibration.
///
/// Interrupts stay disabled; the kernel enables them.
#[doc(hidden)]
pub fn init() -> BootInfo {
    crate::cpu::disable_interrupts();
    crate::serial::init();

    if !BASE_REVISION.is_supported() {
        fatal(format_args!(
            "bootloader does not support Limine base revision 3"
        ));
    }

    crate::gdt::init();
    crate::trap::init();
    crate::pic::disable();

    let Some(hhdm) = HHDM.get_response() else {
        fatal(format_args!("no HHDM response from the bootloader"));
    };
    let Some(memory_map) = MEMORY_MAP.get_response() else {
        fatal(format_args!("no memory map from the bootloader"));
    };
    crate::mm::paging::init();
    let memory = match crate::mm::init(memory_map.entries(), hhdm.offset()) {
        Ok(memory) => memory,
        Err(e) => fatal(format_args!("memory init failed: {e:?}")),
    };

    if let Err(e) = crate::mm::paging::prepopulate_kernel_half() {
        fatal(format_args!(
            "preparing shared kernel page tables failed: {e:?}"
        ));
    }
    crate::syscall::init();
    crate::task::init();

    if let Err(e) = crate::apic::init() {
        fatal(format_args!("mapping the local APIC failed: {e:?}"));
    }
    crate::timer::init();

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
        memory,
        tsc_hz: crate::timer::tsc_hz(),
    }
}
