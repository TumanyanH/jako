// SPDX-License-Identifier: GPL-2.0-only
//! Linux signals (M9c): default actions, `sigaction`, and the x86_64
//! `rt_sigframe` a handler runs on.
//!
//! Delivery pushes a frame on the user stack (or the alternate stack):
//!
//! ```text
//! frame + 0     pretcode   (the handler's return address: sa_restorer)
//! frame + 8     ucontext   (flags, link, stack_t, sigcontext, sigmask)
//! frame + 312   siginfo    (128 bytes)
//! above         fpstate    (the 512-byte FXSAVE area, 64-byte aligned)
//! ```
//!
//! and starts the handler with `rdi = signo`, `rsi = &siginfo`, `rdx =
//! &ucontext`, `rsp = frame`. The handler returns into `sa_restorer`
//! (glibc's `__restore_rt`), which calls `rt_sigreturn` with `rsp = frame +
//! 8`; [`restore`] reads the registers and mask back from there. This is
//! the kernel's own layout, so handlers that inspect their `ucontext` see
//! what they would on Linux.

use alloc::vec;
use alloc::vec::Vec;

/// Signals 1..=64.
pub const NSIG: u32 = 64;
/// `SIGKILL`.
pub const SIGKILL: u32 = 9;
/// `SIGSTOP`.
pub const SIGSTOP: u32 = 19;
/// `SIGCHLD`.
pub const SIGCHLD: u32 = 17;
/// `SIGALRM`.
pub const SIGALRM: u32 = 14;
/// `SIGPIPE`.
pub const SIGPIPE: u32 = 13;

/// `SA_SIGINFO`.
pub const SA_SIGINFO: u64 = 0x4;
/// `SA_ONSTACK`.
pub const SA_ONSTACK: u64 = 0x0800_0000;
/// `SA_RESTART`.
pub const SA_RESTART: u64 = 0x1000_0000;
/// `SA_NODEFER`.
pub const SA_NODEFER: u64 = 0x4000_0000;
/// `SA_RESETHAND`.
pub const SA_RESETHAND: u64 = 0x8000_0000;
/// `SA_RESTORER`.
pub const SA_RESTORER: u64 = 0x0400_0000;
/// `SIG_DFL`.
pub const SIG_DFL: u64 = 0;
/// `SIG_IGN`.
pub const SIG_IGN: u64 = 1;

/// What a signal does when nobody handles it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Default {
    /// End the process.
    Term,
    /// End the process (with a core dump on Linux).
    Core,
    /// Nothing.
    Ignore,
    /// Stop the process (job control).
    Stop,
    /// Continue a stopped process.
    Cont,
}

/// The default action of `sig`.
pub fn default_action(sig: u32) -> Default {
    match sig {
        3 | 4 | 5 | 6 | 7 | 8 | 11 | 24 | 25 | 31 => Default::Core,
        17 | 23 | 28 => Default::Ignore,
        18 => Default::Cont,
        19..=22 => Default::Stop,
        _ => Default::Term,
    }
}

/// The bit of `sig` in a signal set.
pub fn bit(sig: u32) -> u64 {
    if (1..=NSIG).contains(&sig) {
        1u64 << (sig - 1)
    } else {
        0
    }
}

/// A decoded `struct kernel_sigaction` (32 bytes: handler, flags,
/// restorer, mask).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Action {
    /// The handler, `SIG_DFL` or `SIG_IGN`.
    pub handler: u64,
    /// `SA_*` flags.
    pub flags: u64,
    /// Where the handler returns to.
    pub restorer: u64,
    /// Signals blocked while it runs.
    pub mask: u64,
}

impl Action {
    /// Decode from the 32-byte form.
    pub fn decode(b: &[u8; 32]) -> Action {
        let w = |i: usize| {
            let mut a = [0u8; 8];
            a.copy_from_slice(b.get(i * 8..i * 8 + 8).unwrap_or(&[0; 8]));
            u64::from_le_bytes(a)
        };
        Action {
            handler: w(0),
            flags: w(1),
            restorer: w(2),
            mask: w(3),
        }
    }
}

/// The user registers a frame saves (the frame layer's `UserRegs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Regs {
    /// `rax, rbx, rcx, rdx, rsi, rdi, rbp, r8..r15`.
    pub gprs: [u64; 15],
    /// Instruction pointer.
    pub rip: u64,
    /// Stack pointer.
    pub rsp: u64,
    /// Flags.
    pub rflags: u64,
    /// The FXSAVE area.
    pub fx: [u8; 512],
}

/// Where to deliver: the stack to use and what to put on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// The frame's address (the handler's `rsp`).
    pub at: u64,
    /// Its bytes, from `at` upwards (fpstate included).
    pub bytes: Vec<u8>,
    /// The registers the handler starts with.
    pub regs: Regs,
}

const UC: usize = 8;
const MCONTEXT: usize = UC + 40;
const SIGMASK: usize = UC + 296;
const INFO: usize = 312;
const FRAME: usize = INFO + 128;

/// Build the frame delivering `sig` (from `pid`, `code`) with `act`, to a
/// thread whose registers are `regs` and whose mask before delivery was
/// `old_mask`. `alt` is the alternate stack `(base, size)` if one is set
/// and the handler asked for it and the thread is not on it already.
pub fn build(
    sig: u32,
    pid: u32,
    code: i32,
    act: &Action,
    regs: &Regs,
    old_mask: u64,
    alt: Option<(u64, u64)>,
) -> Frame {
    let top = match alt {
        Some((base, size)) => base + size,
        // Skip the red zone below the interrupted stack pointer.
        None => regs.rsp.wrapping_sub(128),
    };
    let fp = (top - 512) & !63;
    // `frame + 8` must be 16-aligned at the handler's entry.
    let at = ((fp - FRAME as u64) & !15) - 8;
    let mut b = vec![0u8; (fp + 512 - at) as usize];
    let put = |b: &mut Vec<u8>, off: usize, v: u64| {
        if let Some(d) = b.get_mut(off..off + 8) {
            d.copy_from_slice(&v.to_le_bytes());
        }
    };
    put(&mut b, 0, act.restorer);
    // ucontext: uc_flags, uc_link, uc_stack (zero), then the sigcontext.
    let g = &regs.gprs;
    let (rax, rbx, rcx, rdx, rsi, rdi, rbp) = (g[0], g[1], g[2], g[3], g[4], g[5], g[6]);
    let r8_15 = &g[7..15];
    let mut mc = Vec::new();
    mc.extend_from_slice(r8_15); // r8..r15
    mc.extend_from_slice(&[
        rdi,
        rsi,
        rbp,
        rbx,
        rdx,
        rax,
        rcx,
        regs.rsp,
        regs.rip,
        regs.rflags,
    ]);
    for (i, v) in mc.iter().enumerate() {
        put(&mut b, MCONTEXT + i * 8, *v);
    }
    // cs/gs/fs/ss as one word: user code segment 0x33.
    put(&mut b, MCONTEXT + 18 * 8, 0x2b_0000_0000_0033);
    // err, trapno, oldmask, cr2: zero; then the fpstate pointer.
    put(&mut b, MCONTEXT + 23 * 8, fp);
    put(&mut b, SIGMASK, old_mask);
    // siginfo: signo, errno, code, then pid, uid.
    if let Some(d) = b.get_mut(INFO..INFO + 4) {
        d.copy_from_slice(&sig.to_le_bytes());
    }
    if let Some(d) = b.get_mut(INFO + 8..INFO + 12) {
        d.copy_from_slice(&code.to_le_bytes());
    }
    if let Some(d) = b.get_mut(INFO + 16..INFO + 20) {
        d.copy_from_slice(&pid.to_le_bytes());
    }
    let fo = (fp - at) as usize;
    if let Some(d) = b.get_mut(fo..fo + 512) {
        d.copy_from_slice(&regs.fx);
    }
    let mut start = regs.clone();
    start.gprs[0] = 0;
    start.gprs[5] = u64::from(sig); // rdi
    start.gprs[4] = at + INFO as u64; // rsi
    start.gprs[3] = at + UC as u64; // rdx
    start.rsp = at;
    start.rip = act.handler;
    // DF clear, as the ABI requires at function entry.
    start.rflags &= !(1 << 10);
    Frame {
        at,
        bytes: b,
        regs: start,
    }
}

/// What `rt_sigreturn` restores: from the `ucontext` at `uc` (the bytes
/// starting there; at least 304), the registers and the mask, with the
/// fpstate read through `fx` (given its address).
pub fn restore(
    uc: &[u8],
    current: &Regs,
    fx: &dyn Fn(u64) -> Option<[u8; 512]>,
) -> Option<(Regs, u64)> {
    let w = |off: usize| -> Option<u64> {
        Some(u64::from_le_bytes(uc.get(off..off + 8)?.try_into().ok()?))
    };
    let mc = 40;
    let mut r = current.clone();
    for (i, g) in r.gprs.iter_mut().skip(7).enumerate() {
        *g = w(mc + i * 8)?;
    }
    let [rdi, rsi, rbp, rbx, rdx, rax, rcx, rsp, rip, flags] =
        core::array::from_fn(|i| w(mc + (8 + i) * 8).unwrap_or(0));
    r.gprs[0] = rax;
    r.gprs[1] = rbx;
    r.gprs[2] = rcx;
    r.gprs[3] = rdx;
    r.gprs[4] = rsi;
    r.gprs[5] = rdi;
    r.gprs[6] = rbp;
    r.rsp = rsp;
    r.rip = rip;
    // Only the flags user code may change (CF PF AF ZF SF TF DF OF, AC).
    const USER_FLAGS: u64 = 0x0004_0DD5;
    r.rflags = (current.rflags & !USER_FLAGS) | (flags & USER_FLAGS);
    let fp = w(mc + 23 * 8)?;
    if fp != 0 {
        r.fx = fx(fp)?;
    }
    let mask = w(296)?;
    Some((r, mask))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn regs() -> Regs {
        let mut fx = [0u8; 512];
        fx[0] = 0x7F;
        fx[24] = 0x80;
        Regs {
            gprs: core::array::from_fn(|i| 100 + i as u64),
            rip: 0x40_1000,
            rsp: 0x7FFF_F000,
            rflags: 0x246,
            fx,
        }
    }

    #[test]
    fn a_frame_round_trips_through_sigreturn() {
        let act = Action {
            handler: 0x40_2000,
            flags: SA_RESTORER | SA_SIGINFO,
            restorer: 0x40_3000,
            mask: 0,
        };
        let r = regs();
        let f = build(10, 77, 0, &act, &r, 0b1010, None);
        // ABI: entry rsp + 8 is 16-aligned, below the red zone.
        assert_eq!((f.at + 8) % 16, 0);
        assert!(f.at + f.bytes.len() as u64 <= r.rsp - 128);
        assert_eq!(f.regs.rip, 0x40_2000);
        assert_eq!(f.regs.gprs[5], 10, "rdi = signo");
        assert_eq!(
            u64::from_le_bytes(f.bytes[0..8].try_into().unwrap()),
            0x40_3000
        );
        let info = (f.regs.gprs[4] - f.at) as usize;
        assert_eq!(
            u32::from_le_bytes(f.bytes[info..info + 4].try_into().unwrap()),
            10
        );
        // The handler returns: rsp = frame + 8 points at the ucontext.
        let uc = &f.bytes[8..];
        let fx = |p: u64| {
            let o = (p - f.at) as usize;
            Some(f.bytes[o..o + 512].try_into().unwrap())
        };
        let (back, mask) = restore(uc, &f.regs, &fx).unwrap();
        assert_eq!(mask, 0b1010);
        assert_eq!(back, r, "every register comes back");
    }

    #[test]
    fn the_alternate_stack_is_used_when_given() {
        let act = Action::default();
        let r = regs();
        let f = build(12, 1, 0, &act, &r, 0, Some((0x1000_0000, 0x1_0000)));
        assert!(f.at >= 0x1000_0000 && f.at + f.bytes.len() as u64 <= 0x1001_0000);
    }

    #[test]
    fn defaults_and_sets() {
        assert_eq!(default_action(SIGCHLD), Default::Ignore);
        assert_eq!(default_action(SIGKILL), Default::Term);
        assert_eq!(default_action(11), Default::Core);
        assert_eq!(default_action(SIGSTOP), Default::Stop);
        assert_eq!(bit(1), 1);
        assert_eq!(bit(64), 1 << 63);
        assert_eq!(bit(0), 0);
        let mut raw = [0u8; 32];
        raw[0] = 1;
        raw[8] = 4;
        assert_eq!(
            Action::decode(&raw),
            Action {
                handler: 1,
                flags: 4,
                restorer: 0,
                mask: 0
            }
        );
    }
}
