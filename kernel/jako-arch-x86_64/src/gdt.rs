// SPDX-License-Identifier: GPL-2.0-only
//! Global descriptor table and task-state segment.
//!
//! Layout (selectors), chosen for `syscall`/`sysret` in M2:
//! 0x08 kernel code, 0x10 kernel data, 0x18 user data, 0x20 user code,
//! 0x28 TSS (two slots).

use crate::sync::BootCell;
use core::arch::asm;
use core::mem::size_of;

/// Kernel code segment selector.
pub const KERNEL_CS: u16 = 0x08;
/// Kernel data segment selector.
pub const KERNEL_DS: u16 = 0x10;
/// User data segment selector (RPL 3).
pub const USER_DS: u16 = 0x18 | 3;
/// User code segment selector (RPL 3).
pub const USER_CS: u16 = 0x20 | 3;
const TSS_SELECTOR: u16 = 0x28;

/// IST slot used by the double-fault handler (1-based, as in the IDT).
pub(crate) const DOUBLE_FAULT_IST: u8 = 1;
const IST_STACK_SIZE: usize = 16 * 1024;

#[repr(C, align(16))]
pub(crate) struct IstStack(pub(crate) [u8; IST_STACK_SIZE]);

pub(crate) static DOUBLE_FAULT_STACK: BootCell<IstStack> =
    BootCell::new(IstStack([0; IST_STACK_SIZE]));

#[repr(C, packed(4))]
struct Tss {
    _reserved0: u32,
    rsp: [u64; 3],
    _reserved1: u64,
    ist: [u64; 7],
    _reserved2: u64,
    _reserved3: u16,
    iomap_base: u16,
}

static TSS: BootCell<Tss> = BootCell::new(Tss {
    _reserved0: 0,
    rsp: [0; 3],
    _reserved1: 0,
    ist: [0; 7],
    _reserved2: 0,
    _reserved3: 0,
    iomap_base: size_of::<Tss>() as u16, // no I/O permission bitmap
});

static GDT: BootCell<[u64; 7]> = BootCell::new([
    0,
    0x00AF_9A00_0000_FFFF, // kernel code: present, ring 0, exec/read, long mode
    0x00CF_9200_0000_FFFF, // kernel data: present, ring 0, read/write
    0x00CF_F200_0000_FFFF, // user data:   present, ring 3, read/write
    0x00AF_FA00_0000_FFFF, // user code:   present, ring 3, exec/read, long mode
    0,                     // TSS low  (filled in by `init`)
    0,                     // TSS high
]);

#[repr(C, packed)]
pub(crate) struct DescriptorTablePointer {
    pub(crate) limit: u16,
    pub(crate) base: u64,
}

/// Address one past the end of an IST stack (stacks grow down).
pub(crate) fn stack_top(stack: &BootCell<IstStack>) -> u64 {
    stack.as_ptr() as u64 + IST_STACK_SIZE as u64
}

/// Load the GDT and TSS. Called once from `boot::init`, before the IDT.
pub(crate) fn init() {
    let tss = TSS.as_ptr();
    let tss_base = tss as u64;
    let tss_limit = (size_of::<Tss>() - 1) as u64;
    let low = (tss_limit & 0xFFFF)
        | ((tss_base & 0xFF_FFFF) << 16)
        | (0x89 << 40) // present, 64-bit TSS (available)
        | (((tss_limit >> 16) & 0xF) << 48)
        | (((tss_base >> 24) & 0xFF) << 56);
    let high = tss_base >> 32;

    // SAFETY: single-threaded early boot (`BootCell` contract); nothing else
    // references TSS or GDT yet.
    unsafe {
        (*tss).ist[usize::from(DOUBLE_FAULT_IST - 1)] = stack_top(&DOUBLE_FAULT_STACK);
    }
    let gdt = GDT.as_ptr();
    // SAFETY: as above; the GDT is not loaded yet.
    unsafe { (*gdt)[5] = low };
    // SAFETY: as above.
    unsafe { (*gdt)[6] = high };

    let pointer = DescriptorTablePointer {
        limit: (size_of::<[u64; 7]>() - 1) as u16,
        base: gdt as u64,
    };
    // SAFETY: the GDT is a static (lives forever) with valid descriptors for
    // the selectors loaded here. The far return reloads CS with the kernel
    // code selector, and execution continues at label 2.
    unsafe {
        asm!(
            "lgdt [{ptr}]",
            "push {cs}",
            "lea {tmp}, [rip + 2f]",
            "push {tmp}",
            "retfq",
            "2:",
            "mov ds, {ds:x}",
            "mov es, {ds:x}",
            "mov ss, {ds:x}",
            "xor {tmp:e}, {tmp:e}",
            "mov fs, {tmp:x}",
            "mov gs, {tmp:x}",
            "ltr {tss:x}",
            ptr = in(reg) &pointer,
            cs = in(reg) u64::from(KERNEL_CS),
            ds = in(reg) u64::from(KERNEL_DS),
            tss = in(reg) u64::from(TSS_SELECTOR),
            tmp = out(reg) _,
        );
    }
}

/// Set the stack the CPU switches to when an interrupt arrives in user mode
/// (TSS.RSP0).
pub(crate) fn set_kernel_stack(top: u64) {
    let rsp0 = TSS
        .as_ptr()
        .cast::<u8>()
        .wrapping_add(core::mem::offset_of!(Tss, rsp))
        .cast::<u64>();
    // SAFETY: `rsp0` points at TSS.RSP0 inside the static TSS. Single CPU,
    // called with interrupts disabled (from `task::switch_to`). The CPU reads
    // RSP0 only when entering ring 0 from ring 3, which can't happen while we
    // run in ring 0 with IF=0. The write is unaligned-safe and creates no
    // reference into the packed struct.
    unsafe { rsp0.write_unaligned(top) };
}
