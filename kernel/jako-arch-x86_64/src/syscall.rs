// SPDX-License-Identifier: GPL-2.0-only
//! `syscall` entry.
//!
//! The entry stub switches to the current thread's kernel stack. It then
//! pushes a frame laid out exactly like an interrupt frame and joins the
//! common trap path. That path calls the kernel's syscall hook and returns
//! to user mode with `iretq`. We return with `iretq` rather than `sysret`
//! because it is simpler, and it avoids `sysret`'s non-canonical-RIP pitfall
//! on Intel CPUs.
//!
//! The stub first runs `swapgs`, which makes GS point at this CPU's
//! `PerCpu`. It then saves the user stack pointer in a per-CPU scratch slot
//! and loads the per-CPU kernel stack (ADR-0023). IF is cleared on entry
//! (FMASK), so nothing can interrupt the stub before it is on the kernel
//! stack. It joins the trap path *after* that path's own `swapgs` check. The
//! return path sees a user CS and `swapgs`es back.

use crate::cpu::{Msr, read_msr, write_msr};
use crate::gdt::{KERNEL_CS, USER_CS, USER_DS};
use crate::percpu::{SYSCALL_KERNEL_RSP, SYSCALL_USER_RSP};
use crate::trap::SYSCALL_VECTOR;
use core::arch::global_asm;
use core::sync::atomic::Ordering;

global_asm!(
    r#"
    .section .text.jako_syscall, "ax"
    .global jako_syscall_entry
    jako_syscall_entry:
        swapgs
        mov gs:[{user_rsp}], rsp
        mov rsp, gs:[{kernel_rsp}]
        push {user_ds}
        push qword ptr gs:[{user_rsp}]
        push r11
        push {user_cs}
        push rcx
        push 0
        push {vector}
        jmp jako_trap_common_kernel_gs
    .text
    "#,
    user_rsp = const SYSCALL_USER_RSP,
    kernel_rsp = const SYSCALL_KERNEL_RSP,
    user_ds = const USER_DS,
    user_cs = const USER_CS,
    vector = const SYSCALL_VECTOR,
);

unsafe extern "C" {
    fn jako_syscall_entry();
}

const EFER_SCE: u64 = 1 << 0;
/// RFLAGS bits cleared on entry: TF, IF, DF, NT, AC.
const FMASK: u64 = (1 << 8) | (1 << 9) | (1 << 10) | (1 << 14) | (1 << 18);

/// Enable `syscall` on the calling CPU and point it at the entry stub.
pub(crate) fn init() {
    let efer = read_msr(Msr::Efer);
    // `sysret` base: CS = base + 16, SS = base + 8 (with RPL 3).
    let star = (u64::from(KERNEL_CS) << 32) | (u64::from(USER_DS - 8) << 48);
    // SAFETY: these MSRs configure `syscall`. STAR holds our GDT selectors,
    // LSTAR the entry stub above, and FMASK masks interrupts on entry. None
    // of this affects code running now.
    unsafe {
        write_msr(Msr::Star, star);
    }
    // SAFETY: as above.
    unsafe { write_msr(Msr::Lstar, jako_syscall_entry as *const () as u64) };
    // SAFETY: as above.
    unsafe { write_msr(Msr::Fmask, FMASK) };
    // SAFETY: as above; SCE only enables the `syscall` instruction.
    unsafe { write_msr(Msr::Efer, efer | EFER_SCE) };
}

/// Set the kernel stack the calling CPU uses for its next `syscall` (the
/// current thread's).
pub(crate) fn set_kernel_stack(top: u64) {
    crate::percpu::this()
        .syscall_kernel_rsp
        .store(top, Ordering::Relaxed);
}
