// SPDX-License-Identifier: GPL-2.0-only
//! Global descriptor tables and task-state segments, one pair per CPU.
//!
//! Layout (selectors), chosen for `syscall`/`sysret` in M2:
//! 0x08 kernel code, 0x10 kernel data, 0x18 user data, 0x20 user code,
//! 0x28 TSS (two slots).

use crate::percpu::PerCpu;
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
pub(crate) const IST_STACK_SIZE: usize = 16 * 1024;

#[repr(C, align(16))]
pub(crate) struct IstStack(pub(crate) [u8; IST_STACK_SIZE]);

#[repr(C, packed(4))]
pub(crate) struct Tss {
    _reserved0: u32,
    rsp: [u64; 3],
    _reserved1: u64,
    ist: [u64; 7],
    _reserved2: u64,
    _reserved3: u16,
    iomap_base: u16,
}

const GDT_TEMPLATE: [u64; 7] = [
    0,
    0x00AF_9A00_0000_FFFF, // kernel code: present, ring 0, exec/read, long mode
    0x00CF_9200_0000_FFFF, // kernel data: present, ring 0, read/write
    0x00CF_F200_0000_FFFF, // user data:   present, ring 3, read/write
    0x00AF_FA00_0000_FFFF, // user code:   present, ring 3, exec/read, long mode
    0,                     // TSS low  (filled in by `init_cpu`)
    0,                     // TSS high
];

/// One CPU's descriptor tables and double-fault stack (in its `PerCpu`).
#[repr(C, align(16))]
pub(crate) struct CpuTables {
    gdt: [u64; 7],
    tss: Tss,
    pub(crate) df_stack: IstStack,
}

impl CpuTables {
    pub(crate) const fn new() -> Self {
        Self {
            gdt: GDT_TEMPLATE,
            tss: Tss {
                _reserved0: 0,
                rsp: [0; 3],
                _reserved1: 0,
                ist: [0; 7],
                _reserved2: 0,
                _reserved3: 0,
                iomap_base: size_of::<Tss>() as u16, // no I/O permission bitmap
            },
            df_stack: IstStack([0; IST_STACK_SIZE]),
        }
    }
}

#[repr(C, packed)]
pub(crate) struct DescriptorTablePointer {
    pub(crate) limit: u16,
    pub(crate) base: u64,
}

/// Build and load the calling CPU's GDT and TSS (from `percpu::init`).
pub(crate) fn init_cpu(cpu: &'static PerCpu) {
    let tables = cpu.tables.get().cast::<u8>();
    // Field addresses by offset: no references into the tables are created.
    let tss = tables.wrapping_add(core::mem::offset_of!(CpuTables, tss));
    let gdt = tables
        .wrapping_add(core::mem::offset_of!(CpuTables, gdt))
        .cast::<u64>();
    let ist = tss
        .wrapping_add(core::mem::offset_of!(Tss, ist))
        .cast::<u64>()
        .wrapping_add(usize::from(DOUBLE_FAULT_IST - 1));
    let tss_base = tss as u64;
    let tss_limit = (size_of::<Tss>() - 1) as u64;
    let low = (tss_limit & 0xFFFF)
        | ((tss_base & 0xFF_FFFF) << 16)
        | (0x89 << 40) // present, 64-bit TSS (available)
        | (((tss_limit >> 16) & 0xF) << 48)
        | (((tss_base >> 24) & 0xFF) << 56);
    let high = tss_base >> 32;
    let (_, df_top) = cpu.df_stack();

    // SAFETY: this CPU's tables are written only here,
    // by this CPU, during its bring-up (see `PerCpu`), before they are
    // loaded. The pointers are in bounds of the static `CpuTables`. The IST
    // write is unaligned-safe, because the TSS is packed.
    unsafe { ist.write_unaligned(df_top) };
    // SAFETY: as above; GDT slot 5 (u64-aligned, in bounds).
    unsafe { gdt.wrapping_add(5).write(low) };
    // SAFETY: as above; GDT slot 6.
    unsafe { gdt.wrapping_add(6).write(high) };

    let pointer = DescriptorTablePointer {
        limit: (size_of::<[u64; 7]>() - 1) as u16,
        base: gdt as u64,
    };
    // SAFETY: the GDT lives in a static `PerCpu` (forever) with valid
    // descriptors for the selectors loaded here. The far return reloads CS
    // with the kernel code selector, and execution continues at label 2.
    // The TSS descriptor is this CPU's own, so `ltr` finds it available.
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

/// Set the stack the calling CPU switches to when an interrupt arrives in
/// user mode (its TSS.RSP0).
pub(crate) fn set_kernel_stack(top: u64) {
    let rsp0 = crate::percpu::this()
        .tables
        .get()
        .cast::<u8>()
        .wrapping_add(core::mem::offset_of!(CpuTables, tss) + core::mem::offset_of!(Tss, rsp))
        .cast::<u64>();
    // SAFETY: `rsp0` points at TSS.RSP0 inside this CPU's own TSS, which only
    // this CPU writes. Called with interrupts disabled (from
    // `task::switch_to`). The CPU reads RSP0 only when entering ring 0 from
    // ring 3, which can't happen while we run in ring 0 with IF=0. The write
    // is unaligned-safe and creates no reference into the packed struct.
    unsafe { rsp0.write_unaligned(top) };
}
