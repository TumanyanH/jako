// SPDX-License-Identifier: GPL-2.0-only
//! Limine boot protocol handoff.
//!
//! The request statics live in dedicated linker sections (see
//! `kernel/jako-kernel/linker-x86_64.ld`) so Limine can find them.

use limine::BaseRevision;
use limine::firmware_type::FirmwareType;
use limine::request::{
    BootloaderInfoRequest, ExecutableCmdlineRequest, ExecutableFileRequest, FirmwareTypeRequest,
    HhdmRequest, MemoryMapRequest, ModuleRequest, MpRequest, RequestsEndMarker,
    RequestsStartMarker, RsdpRequest, StackSizeRequest,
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
#[unsafe(link_section = ".requests")]
static MODULES: ModuleRequest = ModuleRequest::new();

/// The kernel's own file (M13b: the installer copies it).
#[used]
#[unsafe(link_section = ".requests")]
static EXECUTABLE: ExecutableFileRequest = ExecutableFileRequest::new();

/// The kernel command line (`cmdline:` in `limine.conf`).
#[used]
#[unsafe(link_section = ".requests")]
static CMDLINE: ExecutableCmdlineRequest = ExecutableCmdlineRequest::new();

/// Other CPUs: Limine parks them until `smp::start_aps` writes their
/// `goto_address`.
#[used]
#[unsafe(link_section = ".requests")]
static MP: MpRequest = MpRequest::new().with_flags(limine::mp::RequestFlags::X2APIC);

/// The ACPI root pointer (U2: the MADT for the I/O APIC).
#[used]
#[unsafe(link_section = ".requests")]
static RSDP: RsdpRequest = RsdpRequest::new();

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
/// 3. per-CPU data and CPU tables (GS base, GDT/TSS, IDT), so faults are
///    reported from here on;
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

    crate::percpu::init(0, mp_bsp_lapic_id().unwrap_or(0));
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
    crate::fpu::init_cpu();
    crate::task::init();

    if let Err(e) = crate::apic::init() {
        fatal(format_args!("mapping the local APIC failed: {e:?}"));
    }
    crate::timer::init();
    crate::smp::bsp_online();
    crate::fb::init();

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

/// A file loaded by the bootloader next to the kernel (e.g. the initramfs).
#[derive(Debug, Clone, Copy)]
pub struct BootModule {
    /// Path the bootloader loaded it from, e.g. `/boot/initramfs.tar`.
    pub path: &'static str,
    /// The file contents.
    pub data: &'static [u8],
}

/// The kernel's ELF file as the boot loader read it.
pub fn kernel_file() -> Option<&'static [u8]> {
    let file = EXECUTABLE.get_response()?.file();
    let len = usize::try_from(file.size()).ok()?;
    // SAFETY: as for modules (see `module`): Limine loaded the file at
    // `addr` with `size` bytes, in memory nothing hands out or writes.
    Some(unsafe { core::slice::from_raw_parts(file.addr().cast_const(), len) })
}

/// Find a boot module whose path ends with `suffix`.
pub fn module(suffix: &str) -> Option<BootModule> {
    let response = MODULES.get_response()?;
    response.modules().iter().find_map(|file| {
        let path = file.path().to_str().ok()?;
        if !path.ends_with(suffix) {
            return None;
        }
        let len = usize::try_from(file.size()).ok()?;
        // SAFETY: Limine loaded the module at `addr` (an HHDM virtual address)
        // with `size` bytes, in memory the memory map marks as
        // EXECUTABLE_AND_MODULES. The frame allocator never hands that memory
        // out and nothing writes to it, so a shared 'static slice is valid.
        let data = unsafe { core::slice::from_raw_parts(file.addr().cast_const(), len) };
        Some(BootModule { path, data })
    })
}

/// The CPUs Limine found (including the bootstrap CPU), if it answered.
pub(crate) fn mp_cpus() -> Option<&'static [&'static limine::mp::Cpu]> {
    MP.get_response().map(|r| r.cpus())
}

/// The bootstrap CPU's APIC id, if Limine answered the MP request.
pub(crate) fn mp_bsp_lapic_id() -> Option<u32> {
    MP.get_response().map(|r| r.bsp_lapic_id())
}

/// The physical address of the ACPI RSDP (base revision 3 gives a
/// physical address), if the firmware has ACPI.
pub fn rsdp() -> Option<u64> {
    RSDP.get_response()
        .map(|r| r.address() as u64)
        .filter(|&a| a != 0)
}

/// The kernel command line, or `""` if there is none or it is not UTF-8.
pub fn cmdline() -> &'static str {
    CMDLINE
        .get_response()
        .and_then(|r| r.cmdline().to_str().ok())
        .unwrap_or("")
}
