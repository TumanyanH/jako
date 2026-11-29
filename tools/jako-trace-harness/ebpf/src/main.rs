// SPDX-License-Identifier: GPL-2.0-only
//! Kernel-side tracer for `jako-trace-harness` (ADR-0005, ADR-0007).
//!
//! - `sys_enter`/`sys_exit` (`raw_syscalls`): for processes in `TRACKED`
//!   and syscalls in `PATHARG`, emit one record per entry (with the path
//!   argument read from user memory) and one per exit (with the result).
//! - `sched_fork` (`sched:sched_process_fork`): a tracked process's child
//!   is added to `TRACKED` before it runs, and a fork record is emitted.
//!   `CONFIG[0]` holds the offset of `child_pid` in the tracepoint record,
//!   which user space reads from tracefs.
//!
//! The record layout must match `src/ebpf.rs` in the harness. This crate
//! is the only `unsafe` code of the harness; everything it does is
//! checked by the in-kernel BPF verifier before it runs.
#![no_std]
#![no_main]

use aya_ebpf::helpers::{bpf_get_current_pid_tgid, bpf_ktime_get_ns, bpf_probe_read_user_str_bytes};
use aya_ebpf::macros::{map, tracepoint};
use aya_ebpf::maps::{Array, HashMap, RingBuf};
use aya_ebpf::programs::TracePointContext;

const PATH_LEN: usize = 256;
const KIND_ENTER: u32 = 1;
const KIND_EXIT: u32 = 2;
const KIND_FORK: u32 = 3;
const NO_PATH: u32 = 255;

#[repr(C)]
struct Rec {
    kind: u32,
    tgid: u32,
    tid: u32,
    path_len: u32,
    nr: u64,
    ts: u64,
    args: [u64; 6],
    ret: i64,
    path: [u8; PATH_LEN],
}

/// Thread-group ids being traced.
#[map]
static TRACKED: HashMap<u32, u8> = HashMap::with_max_entries(8192, 0);

/// Traced syscall number → index of its path argument, or `NO_PATH`.
#[map]
static PATHARG: HashMap<u32, u32> = HashMap::with_max_entries(512, 0);

/// `[0]`: offset of `child_pid` in `sched_process_fork`.
#[map]
static CONFIG: Array<u32> = Array::with_max_entries(1, 0);

#[map]
static EVENTS: RingBuf = RingBuf::with_byte_size(16 << 20, 0);

fn current() -> (u32, u32) {
    let pt = bpf_get_current_pid_tgid();
    ((pt >> 32) as u32, pt as u32)
}

fn tracked(tgid: u32) -> bool {
    // SAFETY: the value is only tested for presence, never held.
    unsafe { TRACKED.get(&tgid) }.is_some()
}

/// `sys_enter` record: `common (8) | long id | unsigned long args[6]`.
#[tracepoint]
pub fn sys_enter(ctx: TracePointContext) -> u32 {
    let _ = try_enter(&ctx);
    0
}

fn try_enter(ctx: &TracePointContext) -> Result<(), i32> {
    let (tgid, tid) = current();
    if !tracked(tgid) {
        return Ok(());
    }
    // SAFETY: offset 8 is `id` in the stable raw_syscalls ABI.
    let nr: i64 = unsafe { ctx.read_at(8)? };
    // SAFETY: the value is copied out immediately.
    let Some(arg) = (unsafe { PATHARG.get(&(nr as u32)) }).copied() else {
        return Ok(());
    };
    let mut args = [0u64; 6];
    for (i, a) in args.iter_mut().enumerate() {
        // SAFETY: offsets 16..64 are `args[0..6]`.
        *a = unsafe { ctx.read_at(16 + 8 * i)? };
    }
    let path_ptr = match arg {
        0 => args[0],
        1 => args[1],
        2 => args[2],
        _ => 0,
    };
    let Some(mut entry) = EVENTS.reserve::<Rec>(0) else {
        return Err(-1);
    };
    let r = entry.as_mut_ptr();
    // SAFETY: `r` points to a reserved, exclusively owned ring-buffer
    // slot of `size_of::<Rec>()` bytes; every field is written before submit.
    unsafe {
        (*r).kind = KIND_ENTER;
        (*r).tgid = tgid;
        (*r).tid = tid;
        (*r).nr = nr as u64;
        (*r).ts = bpf_ktime_get_ns();
        (*r).args = args;
        (*r).ret = 0;
        (*r).path_len = 0;
        if arg != NO_PATH && path_ptr != 0 {
            if let Ok(s) = bpf_probe_read_user_str_bytes(path_ptr as *const u8, &mut (*r).path) {
                // The helper counts the NUL; user space strips it.
                (*r).path_len = s.len() as u32 + 1;
            }
        }
    }
    entry.submit(0);
    Ok(())
}

/// `sys_exit` record: `common (8) | long id | long ret`.
#[tracepoint]
pub fn sys_exit(ctx: TracePointContext) -> u32 {
    let _ = try_exit(&ctx);
    0
}

fn try_exit(ctx: &TracePointContext) -> Result<(), i32> {
    let (tgid, tid) = current();
    if !tracked(tgid) {
        return Ok(());
    }
    // SAFETY: offsets 8 and 16 are `id` and `ret`.
    let nr: i64 = unsafe { ctx.read_at(8)? };
    // SAFETY: presence test only.
    if unsafe { PATHARG.get(&(nr as u32)) }.is_none() {
        return Ok(());
    }
    // SAFETY: as above.
    let ret: i64 = unsafe { ctx.read_at(16)? };
    let Some(mut entry) = EVENTS.reserve::<Rec>(0) else {
        return Err(-1);
    };
    let r = entry.as_mut_ptr();
    // SAFETY: as in `try_enter`; the path is not read on exit.
    unsafe {
        (*r).kind = KIND_EXIT;
        (*r).tgid = tgid;
        (*r).tid = tid;
        (*r).nr = nr as u64;
        (*r).ts = bpf_ktime_get_ns();
        (*r).args = [0; 6];
        (*r).ret = ret;
        (*r).path_len = 0;
    }
    entry.submit(0);
    Ok(())
}

#[tracepoint]
pub fn sched_fork(ctx: TracePointContext) -> u32 {
    let _ = try_fork(&ctx);
    0
}

fn try_fork(ctx: &TracePointContext) -> Result<(), i32> {
    // Runs in the parent's context.
    let (tgid, tid) = current();
    if !tracked(tgid) {
        return Ok(());
    }
    let off = CONFIG.get(0).copied().unwrap_or(0) as usize;
    if off == 0 || off > 256 {
        return Err(-1);
    }
    // SAFETY: `off` is the `child_pid` offset from this kernel's tracefs format.
    let child: i32 = unsafe { ctx.read_at(off)? };
    TRACKED.insert(&(child as u32), &1, 0)?;
    let Some(mut entry) = EVENTS.reserve::<Rec>(0) else {
        return Err(-1);
    };
    let r = entry.as_mut_ptr();
    // SAFETY: as in `try_enter`.
    unsafe {
        (*r).kind = KIND_FORK;
        (*r).tgid = tgid;
        (*r).tid = tid;
        (*r).nr = 0;
        (*r).ts = bpf_ktime_get_ns();
        (*r).args = [child as u64, 0, 0, 0, 0, 0];
        (*r).ret = 0;
        (*r).path_len = 0;
    }
    entry.submit(0);
    Ok(())
}

#[cfg(not(test))]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

/// The tracer reads user memory and kernel tracepoints, so the kernel
/// requires a GPL-compatible license for the helpers it uses.
#[unsafe(link_section = "license")]
#[unsafe(no_mangle)]
static LICENSE: [u8; 13] = *b"Dual MIT/GPL\0";
