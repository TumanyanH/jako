// SPDX-License-Identifier: GPL-2.0-only
//! Interrupt descriptor table, trap entry stubs and dispatch.
//!
//! Every vector 0..=255 gets an assembly stub. The stub pushes a uniform
//! [`TrapFrame`] and calls [`trap_dispatch`]. Unhandled exceptions become
//! `panic!`, which ends in the kernel's panic handler.

use crate::gdt::{DOUBLE_FAULT_IST, DescriptorTablePointer, KERNEL_CS};
use crate::sync::{BootCell, IrqSpinLock, Once};
use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicU64, Ordering};

/// Vector of the LAPIC timer interrupt.
pub const TIMER_VECTOR: u8 = 0x20;
/// Vector of LAPIC spurious interrupts (no EOI).
pub const SPURIOUS_VECTOR: u8 = 0xFF;
/// The legacy PICs are remapped to 0x30..0x40 and fully masked; only their
/// spurious IRQ 7 / 15 can still arrive.
pub(crate) const PIC_BASE: u8 = 0x30;

/// Pseudo-vector used for system calls (they enter through `syscall`, not the IDT).
pub(crate) const SYSCALL_VECTOR: u64 = 0x100;

const PAGE_FAULT: u64 = 14;
const PF_PRESENT: u64 = 1 << 0;
const PF_WRITE: u64 = 1 << 1;
const PF_USER: u64 = 1 << 2;
const PF_FETCH: u64 = 1 << 4;
const DOUBLE_FAULT: u64 = 8;
const BREAKPOINT: u64 = 3;

/// Register state saved on trap entry, in stack order (lowest address first).
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct TrapFrame {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub vector: u64,
    /// CPU-pushed error code, or 0 for vectors without one.
    pub error_code: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

// Stubs. Vectors where the CPU pushes an error code skip the dummy push.
global_asm!(
    r#"
    .altmacro
    .macro TRAP_NOERR n
    .p2align 4
    jako_trap_\n:
        push 0
        push \n
        jmp jako_trap_common
    .endm

    .macro TRAP_ERR n
    .p2align 4
    jako_trap_\n:
        push \n
        jmp jako_trap_common
    .endm

    .section .text.jako_traps, "ax"
    .irp n, 8, 10, 11, 12, 13, 14, 17, 21, 29, 30
        TRAP_ERR \n
    .endr
    .irp n, 0, 1, 2, 3, 4, 5, 6, 7, 9, 15, 16, 18, 19, 20, 22, 23, 24, 25, 26, 27, 28, 31
        TRAP_NOERR \n
    .endr
    .set jako_trap_i, 32
    .rept 224
        TRAP_NOERR %jako_trap_i
        .set jako_trap_i, jako_trap_i + 1
    .endr

    .global jako_trap_common
    .global jako_trap_common_kernel_gs
    .global jako_trap_return
    // Entered from user mode (CS RPL 3, at [rsp + 24] above vector, error
    // code and RIP): switch to the kernel GS base.
    jako_trap_common:
        test qword ptr [rsp + 24], 3
        jz jako_trap_common_kernel_gs
        swapgs
    jako_trap_common_kernel_gs:
        push r15
        push r14
        push r13
        push r12
        push r11
        push r10
        push r9
        push r8
        push rbp
        push rdi
        push rsi
        push rdx
        push rcx
        push rbx
        push rax
        mov rdi, rsp
        cld
        call {dispatch}
    jako_trap_return:
        pop rax
        pop rbx
        pop rcx
        pop rdx
        pop rsi
        pop rdi
        pop rbp
        pop r8
        pop r9
        pop r10
        pop r11
        pop r12
        pop r13
        pop r14
        pop r15
        add rsp, 16
        // Returning to user mode (CS at [rsp + 8]): restore the user GS base.
        test qword ptr [rsp + 8], 3
        jz 2f
        swapgs
    2:
        iretq

    .section .rodata.jako_traps, "a"
    .p2align 3
    .global jako_trap_table
    jako_trap_table:
    .macro TRAP_ENTRY n
        .quad jako_trap_\n
    .endm
    .set jako_trap_i, 0
    .rept 256
        TRAP_ENTRY %jako_trap_i
        .set jako_trap_i, jako_trap_i + 1
    .endr
    .purgem TRAP_NOERR
    .purgem TRAP_ERR
    .purgem TRAP_ENTRY
    .noaltmacro
    .text
    "#,
    dispatch = sym trap_dispatch,
);

unsafe extern "C" {
    /// Addresses of the 256 stubs, in vector order (defined above).
    static jako_trap_table: [u64; 256];
}

#[derive(Clone, Copy)]
#[repr(C)]
struct IdtEntry {
    offset_low: u16,
    selector: u16,
    ist: u8,
    type_attr: u8,
    offset_mid: u16,
    offset_high: u32,
    _reserved: u32,
}

const EMPTY: IdtEntry = IdtEntry {
    offset_low: 0,
    selector: 0,
    ist: 0,
    type_attr: 0,
    offset_mid: 0,
    offset_high: 0,
    _reserved: 0,
};

static IDT: BootCell<[IdtEntry; 256]> = BootCell::new([EMPTY; 256]);

/// Fill and load the IDT. Called once from `boot::init`, after the GDT.
pub(crate) fn init() {
    let idt = IDT.as_ptr();
    // SAFETY: `jako_trap_table` is an immutable, fully initialized table
    // emitted by the assembly above, so a shared reference to it is valid.
    let table: &[u64; 256] = unsafe { &jako_trap_table };
    for (vector, &handler) in table.iter().enumerate() {
        let entry = IdtEntry {
            offset_low: handler as u16,
            selector: KERNEL_CS,
            ist: if vector as u64 == DOUBLE_FAULT {
                DOUBLE_FAULT_IST
            } else {
                0
            },
            type_attr: 0x8E, // present, ring 0, 64-bit interrupt gate
            offset_mid: (handler >> 16) as u16,
            offset_high: (handler >> 32) as u32,
            _reserved: 0,
        };
        // SAFETY: single-threaded early boot (`BootCell` contract); the IDT
        // is not loaded yet.
        unsafe { (*idt)[vector] = entry };
    }
    load_idt();
}

/// Load the (shared, already filled) IDT on the calling CPU.
pub(crate) fn load_idt() {
    let idt = IDT.as_ptr();
    let pointer = DescriptorTablePointer {
        limit: (core::mem::size_of::<[IdtEntry; 256]>() - 1) as u16,
        base: idt as u64,
    };
    // SAFETY: the IDT is a static filled with valid gates for every vector.
    unsafe { asm!("lidt [{}]", in(reg) &pointer, options(readonly, nostack, preserves_flags)) }
}

static BREAKPOINTS: AtomicU64 = AtomicU64::new(0);

/// Number of `int3` breakpoints handled so far.
pub fn breakpoint_count() -> u64 {
    BREAKPOINTS.load(Ordering::Relaxed)
}

/// Details of a fatal exception, handed to a registered hook.
#[derive(Debug, Clone, Copy)]
pub struct ExceptionInfo {
    /// Exception vector.
    pub vector: u64,
    /// CPU error code (0 if none).
    pub error_code: u64,
    /// Instruction pointer at the time of the exception.
    pub rip: u64,
    /// Stack pointer of the handler frame. For a double fault this lies
    /// inside the IST stack when the IST mechanism worked.
    pub handler_rsp: u64,
}

/// A system call, as seen by the kernel's handler.
#[derive(Debug)]
pub struct SyscallFrame<'a> {
    frame: &'a mut TrapFrame,
}

impl SyscallFrame<'_> {
    /// System call number (`rax`).
    pub fn number(&self) -> u64 {
        self.frame.rax
    }

    /// Arguments in ABI order: `rdi`, `rsi`, `rdx`, `r10`, `r8`, `r9`.
    pub fn args(&self) -> [u64; 6] {
        let f = &self.frame;
        [f.rdi, f.rsi, f.rdx, f.r10, f.r8, f.r9]
    }

    /// Set the value returned to user space (`rax`).
    pub fn set_return(&mut self, value: u64) {
        self.frame.rax = value;
    }

    /// The calling thread's user registers as they are at this system
    /// call: `rip` after the `syscall` instruction, with its FPU/SSE state
    /// and FS base (the Linux `fork`, M9b).
    pub fn user_regs(&self) -> crate::task::UserRegs {
        crate::task::current_user_regs(self.frame)
    }

    /// Replace the calling thread's user registers (signal delivery and
    /// `rt_sigreturn`, M9c): the general registers, `rip`, `rsp`, the user
    /// flags, and the FPU/SSE state, which is loaded at once. The FS base
    /// is kept.
    pub fn set_user_regs(&mut self, regs: &crate::task::UserRegs) {
        crate::task::set_current_user_regs(self.frame, regs);
    }

    /// Make the system call run again when the thread returns to user
    /// mode: `rax` gets the call number back and `rip` points at the
    /// `syscall` instruction (`SA_RESTART`, M9c).
    pub fn restart(&mut self, number: u64) {
        self.frame.rax = number;
        self.frame.rip = self.frame.rip.wrapping_sub(2);
    }

    /// The system call number this frame entered with, if it is one (the
    /// kernel restarts calls a signal interrupted, `SA_RESTART`).
    pub fn is_syscall(&self) -> bool {
        self.frame.vector == SYSCALL_VECTOR
    }
}

/// An exception raised by user-mode code that the frame layer could not resolve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserFault {
    /// Exception vector.
    pub vector: u64,
    /// CPU error code (0 if none).
    pub error_code: u64,
    /// Faulting user instruction pointer.
    pub rip: u64,
    /// Faulting address for page faults (CR2), else 0.
    pub addr: u64,
}

/// Kernel callbacks invoked from interrupt context, with interrupts disabled.
#[derive(Debug, Clone, Copy)]
pub struct Hooks {
    /// After every timer tick (and its EOI). May switch threads.
    pub timer_tick: fn(),
    /// For every system call. May switch threads, or exit the current one.
    pub syscall: fn(&mut SyscallFrame<'_>),
    /// For user page faults on a not-present page, before they count as
    /// unresolvable: `(address, write, instruction fetch)`. Returns `true`
    /// if it mapped the page (demand paging), and the access is retried.
    pub demand_fault: fn(u64, bool, bool) -> bool,
    /// For unresolvable user faults. Must not return to the faulting code.
    pub user_fault: fn(&UserFault) -> !,
    /// After a reschedule IPI (and its EOI). May switch threads.
    pub resched: fn(),
    /// Last thing before any return to user mode (after a system call, an
    /// interrupt or a resolved fault): the kernel delivers signals here
    /// (M9c) by rewriting the user registers.
    pub user_return: fn(&mut SyscallFrame<'_>),
}

static HOOKS: Once<Hooks> = Once::new();

/// Install the kernel's hooks, once. Call before enabling interrupts,
/// starting user threads or other CPUs. Later calls are ignored.
pub fn set_hooks(hooks: Hooks) {
    HOOKS.set(hooks);
}

fn hooks() -> Option<Hooks> {
    HOOKS.get().copied()
}

/// Hook called on a double fault instead of panicking (used by boot tests).
static DOUBLE_FAULT_HOOK: IrqSpinLock<Option<fn(&ExceptionInfo) -> !>> = IrqSpinLock::new(None);

/// Register a function to run on a double fault. It runs on the IST stack
/// and must not return.
pub fn set_double_fault_hook(hook: fn(&ExceptionInfo) -> !) {
    *DOUBLE_FAULT_HOOK.lock() = Some(hook);
}

/// Whether `addr` lies inside the calling CPU's double-fault IST stack.
pub fn on_double_fault_stack(addr: u64) -> bool {
    let (bottom, top) = crate::percpu::this().df_stack();
    (bottom..top).contains(&addr)
}

const EXCEPTION_NAMES: [&str; 32] = [
    "divide error",
    "debug",
    "NMI",
    "breakpoint",
    "overflow",
    "bound range",
    "invalid opcode",
    "device not available",
    "double fault",
    "coprocessor segment overrun",
    "invalid TSS",
    "segment not present",
    "stack-segment fault",
    "general protection fault",
    "page fault",
    "reserved",
    "x87 floating point",
    "alignment check",
    "machine check",
    "SIMD floating point",
    "virtualization",
    "control protection",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "hypervisor injection",
    "VMM communication",
    "security",
    "reserved",
];

extern "C" fn trap_dispatch(frame: &mut TrapFrame) {
    trap_dispatch_inner(frame);
    if frame.cs & 3 == 3
        && let Some(h) = hooks()
    {
        (h.user_return)(&mut SyscallFrame { frame });
    }
}

fn trap_dispatch_inner(frame: &mut TrapFrame) {
    if frame.vector == SYSCALL_VECTOR {
        match hooks() {
            Some(h) => (h.syscall)(&mut SyscallFrame { frame }),
            None => frame.rax = (-1i64) as u64,
        }
        return;
    }
    if frame.vector < 32 && frame.cs & 3 == 3 {
        user_exception(frame);
        return;
    }
    match frame.vector {
        BREAKPOINT => {
            // `int3` is a trap: RIP already points past it, so just resume.
            BREAKPOINTS.fetch_add(1, Ordering::Relaxed);
        }
        PAGE_FAULT => {
            let cr2 = crate::cpu::read_cr2();
            if !crate::mm::probe::fixup(frame, cr2) {
                panic!(
                    "page fault at {cr2:#x} (error {:#x}: {}) rip={:#x}",
                    frame.error_code,
                    describe_page_fault(frame.error_code),
                    frame.rip
                );
            }
        }
        DOUBLE_FAULT => {
            let info = ExceptionInfo {
                vector: frame.vector,
                error_code: frame.error_code,
                rip: frame.rip,
                handler_rsp: frame as *const TrapFrame as u64,
            };
            // Never block in a double fault: skip the hook if its lock is busy.
            let hook = DOUBLE_FAULT_HOOK.try_lock_for(1000).and_then(|g| *g);
            if let Some(hook) = hook {
                hook(&info);
            }
            panic!("double fault: rip={:#x} rsp={:#x}", frame.rip, frame.rsp);
        }
        v if v < 32 => {
            let name = EXCEPTION_NAMES
                .get(v as usize)
                .copied()
                .unwrap_or("unknown");
            panic!(
                "exception {v} ({name}): error={:#x} rip={:#x}",
                frame.error_code, frame.rip
            );
        }
        v if v == u64::from(TIMER_VECTOR) => {
            crate::timer::on_tick();
            crate::apic::end_of_interrupt();
            if let Some(h) = hooks() {
                (h.timer_tick)();
            }
        }
        v if v == u64::from(crate::smp::XCALL_VECTOR) => {
            crate::smp::service();
            crate::apic::end_of_interrupt();
        }
        v if v == u64::from(crate::smp::RESCHED_VECTOR) => {
            crate::apic::end_of_interrupt();
            if let Some(h) = hooks() {
                (h.resched)();
            }
        }
        v if crate::irq::is_device(v) => {
            crate::irq::dispatch(v);
            crate::apic::end_of_interrupt();
        }
        v if v == u64::from(SPURIOUS_VECTOR) => {} // no EOI for spurious
        v if v == u64::from(PIC_BASE + 7) || v == u64::from(PIC_BASE + 15) => {} // masked PIC spurious
        _ => {
            // Unexpected device interrupt: acknowledge so the APIC stays usable.
            crate::apic::end_of_interrupt();
        }
    }
}

/// An exception in user mode: resolve COW faults, hand everything else to the kernel.
fn user_exception(frame: &mut TrapFrame) {
    let mut addr = 0;
    if frame.vector == PAGE_FAULT {
        addr = crate::cpu::read_cr2();
        let cow_candidate =
            frame.error_code & (PF_PRESENT | PF_WRITE | PF_USER) == PF_PRESENT | PF_WRITE | PF_USER;
        if cow_candidate && crate::mm::space::handle_cow_fault(addr) {
            return;
        }
        if frame.error_code & (PF_PRESENT | PF_USER) == PF_USER
            && let Some(h) = hooks()
            && (h.demand_fault)(
                addr,
                frame.error_code & PF_WRITE != 0,
                frame.error_code & PF_FETCH != 0,
            )
        {
            return;
        }
    }
    let fault = UserFault {
        vector: frame.vector,
        error_code: frame.error_code,
        rip: frame.rip,
        addr,
    };
    match hooks() {
        Some(h) => (h.user_fault)(&fault),
        None => panic!("unhandled user fault: {fault:?}"),
    }
}

fn describe_page_fault(error: u64) -> &'static str {
    match (error & 1 != 0, error & 2 != 0, error & 0x10 != 0) {
        (false, _, true) => "not present, instruction fetch",
        (false, true, _) => "not present, write",
        (false, false, _) => "not present, read",
        (true, _, true) => "protection, instruction fetch",
        (true, true, _) => "protection, write",
        (true, false, _) => "protection, read",
    }
}
