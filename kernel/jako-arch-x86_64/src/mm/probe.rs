// SPDX-License-Identifier: GPL-2.0-only
//! Fault-tolerant memory probes.
//!
//! [`probe_read_u8`] reads one byte and returns `Err` instead of crashing when
//! the address is unmapped. The page-fault handler recognizes the probe
//! instruction and resumes at a fixup label, like Linux's exception tables.
//! M2's copy-from-user will use the same mechanism.

use crate::trap::TrapFrame;
use core::arch::global_asm;
use core::sync::atomic::{AtomicU64, Ordering};

global_asm!(
    r#"
    .section .text.jako_probe, "ax"
    .global jako_probe_read_u8
    .global jako_probe_insn
    .global jako_probe_fixup
    jako_probe_read_u8:
        xor edx, edx
    jako_probe_insn:
        movzx eax, byte ptr [rdi]
        ret
    jako_probe_fixup:
        xor eax, eax
        mov edx, 1
        ret
    .text
    "#
);

#[repr(C)]
struct ProbeResult {
    value: u64,
    faulted: u64,
}

unsafe extern "C" {
    fn jako_probe_read_u8(addr: u64) -> ProbeResult;
    static jako_probe_insn: u8;
    static jako_probe_fixup: u8;
}

/// Address of the last fault taken by a probe.
static LAST_FAULT: AtomicU64 = AtomicU64::new(0);

/// A probe hit a page fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fault {
    /// The faulting address (CR2).
    pub addr: u64,
}

/// Read the byte at `addr`. Returns `Err` if the access page-faults.
pub fn probe_read_u8(addr: u64) -> Result<u8, Fault> {
    // SAFETY: the probe performs a single byte load. If it faults, the
    // page-fault handler redirects execution to `jako_probe_fixup` (see
    // `fixup`), which returns normally with `faulted = 1`. A successful read
    // of a mapped address can't break memory safety: the value is copied out
    // and no reference is created.
    let result = unsafe { jako_probe_read_u8(addr) };
    if result.faulted == 0 {
        Ok(result.value as u8)
    } else {
        Err(Fault {
            addr: LAST_FAULT.load(Ordering::Relaxed),
        })
    }
}

/// Called by the page-fault handler. Returns `true` if the fault came from a
/// probe and the frame was redirected to the fixup path.
pub(crate) fn fixup(frame: &mut TrapFrame, cr2: u64) -> bool {
    if frame.rip != (&raw const jako_probe_insn) as u64 {
        return false;
    }
    LAST_FAULT.store(cr2, Ordering::Relaxed);
    frame.rip = (&raw const jako_probe_fixup) as u64;
    true
}
