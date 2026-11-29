// SPDX-License-Identifier: GPL-2.0-only
//! In-kernel boot tests, run by `cargo xtask test-boot` (feature `test-boot`).
//!
//! Output format: `test <name> ... ok` / `... FAILED: <reason>`. The run ends
//! by exiting QEMU through isa-debug-exit: success only if every test passed.

use crate::arch;
use crate::arch::mm::space::{AddressSpace, UserPerms};
use crate::arch::qemu::ExitCode;
use crate::arch::task::ThreadId;
use crate::proc::{self, ExitReason};
use crate::user;
use crate::vfs;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;
use jako_core::sched::Class;
use jako_mm::DomainId;

type TestResult = Result<(), String>;

macro_rules! ensure {
    ($cond:expr, $($fmt:tt)*) => {
        if !$cond {
            return Err(alloc::format!($($fmt)*));
        }
    };
}

type Test = (&'static str, fn() -> TestResult);

const TESTS: &[Test] = &[
    (
        "heap_alloc_free_returns_to_baseline",
        heap_alloc_free_returns_to_baseline,
    ),
    (
        "frame_alloc_aligned_roundtrip",
        frame_alloc_aligned_roundtrip,
    ),
    (
        "breakpoint_is_caught_and_resumes",
        breakpoint_is_caught_and_resumes,
    ),
    ("page_fault_reports_cr2", page_fault_reports_cr2),
    ("timer_ticks_at_1khz", timer_ticks_at_1khz),
    (
        "m2_two_processes_preempted_round_robin",
        two_processes_preempted_round_robin,
    ),
    (
        "m2_cow_snapshot_isolation_and_refcounts",
        cow_snapshot_isolation_and_refcounts,
    ),
    ("m2_user_write_breaks_cow", user_write_breaks_cow),
    (
        "m2_speculative_never_runs_while_normal_runnable",
        speculative_never_runs_while_normal_runnable,
    ),
    (
        "m2_speculative_pool_exhaustion_is_an_error",
        speculative_pool_exhaustion_is_an_error,
    ),
    (
        "m3_syscalls_enforce_handle_rights_and_user_pointers",
        syscalls_enforce_rights,
    ),
    (
        "m3_elf_loader_rejects_bad_images",
        elf_loader_rejects_bad_images,
    ),
    ("m3_hello_wasm_prints", hello_wasm_prints),
    (
        "m3_cat_wasm_output_matches_file",
        cat_wasm_output_matches_file,
    ),
    ("m3_invalid_path_returns_noent", invalid_path_returns_noent),
    (
        "m3_fuel_exhaustion_terminates_cleanly",
        fuel_exhaustion_terminates_cleanly,
    ),
    (
        "m5_analyzer_service_verifies_a_manifest",
        analyzer_service_verifies_a_manifest,
    ),
    (
        "m5b_every_cpu_answers_cross_calls",
        every_cpu_answers_cross_calls,
    ),
    (
        "m5b_kernel_unmap_is_shot_down_on_every_cpu",
        kernel_unmap_is_shot_down_on_every_cpu,
    ),
    (
        "m5b_snapshot_of_a_running_space_is_shot_down",
        snapshot_of_a_running_space_is_shot_down,
    ),
    (
        "m5b_concurrent_wasm_runs_migrate_and_release_frames",
        concurrent_wasm_runs_migrate_and_release_frames,
    ),
    (
        "m5b_core_scheduling_keeps_domains_apart",
        core_scheduling_keeps_domains_apart,
    ),
    (
        "m6_tmp_mount_resolves_and_writes",
        tmp_mount_resolves_and_writes,
    ),
    (
        "m6_committed_results_match_spec_off",
        committed_results_match_spec_off,
    ),
    (
        "m6_memory_pressure_aborts_every_branch_within_1ms",
        memory_pressure_aborts_every_branch_within_1ms,
    ),
    (
        "m6_battery_budget_zero_never_dispatches_speculation",
        battery_budget_zero_never_dispatches_speculation,
    ),
];

/// Run all tests, then the stack-overflow test, which ends the boot.
pub fn run() -> ! {
    let mut failed = 0;
    for (name, test) in TESTS {
        print!("test {name} ... ");
        match test() {
            Ok(()) => println!("ok"),
            Err(reason) => {
                println!("FAILED: {reason}");
                failed += 1;
            }
        }
    }
    if failed > 0 {
        println!("jako: {failed} of {} tests FAILED", TESTS.len() + 1);
        arch::qemu::exit(ExitCode::Failure);
    }

    // Must run last: a double fault cannot be resumed.
    print!("test stack_overflow_hits_double_fault_ist ... ");
    arch::trap::set_double_fault_hook(on_double_fault);
    match arch::mm::stack::KernelStack::new(4) {
        Ok(stack) => stack.run_on(overflow),
        Err(e) => {
            println!("FAILED: could not create a guarded stack: {e:?}");
            arch::qemu::exit(ExitCode::Failure);
        }
    }
}

fn heap_alloc_free_returns_to_baseline() -> TestResult {
    let before = arch::mm::heap::stats();
    {
        let small: Vec<u64> = (0..1000).collect();
        let boxed = Box::new([7u8; 100]);
        let mut text = String::new();
        let _ = write!(text, "jako {}", 42);
        let large: Vec<u8> = alloc::vec![0xAB; 64 * 1024]; // page path
        let during = arch::mm::heap::stats();
        ensure!(
            during.live_allocations >= before.live_allocations + 4,
            "allocations not counted: {during:?}"
        );
        ensure!(
            small.iter().sum::<u64>() == 499_500,
            "Vec contents corrupted"
        );
        ensure!(boxed.iter().all(|&b| b == 7), "Box contents corrupted");
        ensure!(text == "jako 42", "String contents corrupted: {text:?}");
        ensure!(
            large.iter().all(|&b| b == 0xAB),
            "large Vec contents corrupted"
        );
    }
    let after = arch::mm::heap::stats();
    ensure!(
        after.bytes_in_use == before.bytes_in_use
            && after.live_allocations == before.live_allocations,
        "heap not back at baseline: before {before:?}, after {after:?}"
    );
    Ok(())
}

fn frame_alloc_aligned_roundtrip() -> TestResult {
    let free_before = arch::mm::free_frame_count();
    let phys = arch::mm::alloc_frames(8, 8).ok_or("out of frames")?;
    ensure!(
        phys % (8 * 4096) == 0,
        "frames at {phys:#x} not 32 KiB aligned"
    );
    ensure!(
        arch::mm::free_frame_count() == free_before - 8,
        "free count not reduced by 8"
    );
    arch::mm::free_frames(phys, 8).map_err(|e| alloc::format!("free failed: {e:?}"))?;
    ensure!(
        arch::mm::free_frames(phys, 8).is_err(),
        "double free was not detected"
    );
    ensure!(
        arch::mm::free_frame_count() == free_before,
        "free count not restored"
    );
    // A non-power-of-two run returns its unused tail, and a partial free works.
    let phys = arch::mm::alloc_frames(3, 1).ok_or("out of frames")?;
    ensure!(
        arch::mm::free_frame_count() == free_before - 3,
        "3-frame allocation took more than 3 frames"
    );
    arch::mm::free_frames(phys + 4096, 2).map_err(|e| alloc::format!("free tail: {e:?}"))?;
    arch::mm::free_frames(phys, 1).map_err(|e| alloc::format!("free head: {e:?}"))?;
    ensure!(
        arch::mm::free_frame_count() == free_before,
        "free count not restored after partial frees"
    );
    arch::mm::check_frames().map_err(|e| alloc::format!("allocator invariant: {e}"))?;
    Ok(())
}

fn breakpoint_is_caught_and_resumes() -> TestResult {
    let before = arch::trap::breakpoint_count();
    arch::cpu::breakpoint();
    arch::cpu::breakpoint();
    let after = arch::trap::breakpoint_count();
    ensure!(
        after == before + 2,
        "expected 2 breakpoints, handler saw {}",
        after - before
    );
    Ok(())
}

fn page_fault_reports_cr2() -> TestResult {
    // A canonical lower-half address that nothing maps in the kernel's tables.
    let addr: u64 = 0x0000_4000_0000_1234;
    ensure!(
        arch::mm::paging::translate(addr).is_none(),
        "test address {addr:#x} is unexpectedly mapped"
    );
    match arch::mm::probe_read_u8(addr) {
        Ok(v) => Err(alloc::format!("read of unmapped {addr:#x} returned {v:#x}")),
        Err(fault) => {
            ensure!(
                fault.addr == addr,
                "CR2 was {:#x}, expected {addr:#x}",
                fault.addr
            );
            // And a mapped address still reads fine through the same path.
            static MARKER: u8 = 0x5A;
            let ok = arch::mm::probe_read_u8(&raw const MARKER as u64);
            ensure!(ok == Ok(0x5A), "probe of a mapped byte returned {ok:?}");
            Ok(())
        }
    }
}

fn timer_ticks_at_1khz() -> TestResult {
    arch::timer::start_periodic(1000);
    arch::cpu::enable_interrupts();
    let start = arch::timer::ticks();
    arch::timer::busy_wait_ns(1_000_000_000);
    let ticks = arch::timer::ticks() - start;
    arch::cpu::disable_interrupts();
    arch::timer::stop();
    print!("({ticks} ticks in 1 s) ");
    ensure!(
        (950..=1050).contains(&ticks),
        "expected 1000 ± 5%, got {ticks}"
    );
    Ok(())
}

fn overflow() -> ! {
    let depth = recurse(0);
    println!("FAILED: recursion returned ({depth})");
    arch::qemu::exit(ExitCode::Failure)
}

#[allow(unconditional_recursion)]
fn recurse(depth: u64) -> u64 {
    let frame = [depth; 32];
    core::hint::black_box(&frame);
    recurse(depth + 1) + frame[0]
}

fn on_double_fault(info: &arch::trap::ExceptionInfo) -> ! {
    if arch::trap::on_double_fault_stack(info.handler_rsp) {
        println!("ok");
        println!("jako: all {} tests passed", TESTS.len() + 1);
        arch::qemu::exit(ExitCode::Success)
    } else {
        println!(
            "FAILED: double fault handler ran on {:#x}, not the IST stack",
            info.handler_rsp
        );
        arch::qemu::exit(ExitCode::Failure)
    }
}

// ---- M2 ------------------------------------------------------------------

/// Run `f` with the 1 kHz scheduler tick active.
fn with_scheduler<R>(f: impl FnOnce() -> R) -> R {
    arch::timer::start_periodic(1000);
    arch::cpu::enable_interrupts();
    let r = f();
    arch::cpu::disable_interrupts();
    arch::timer::stop();
    r
}

fn spawn(program: &[u8], arg: u64, class: Class) -> Result<ThreadId, String> {
    proc::spawn(program, arg, class).map_err(|e| alloc::format!("spawn failed: {e:?}"))
}

/// Sleep until `id` has exited, for at most `max_ticks`.
fn wait_exit(id: ThreadId, max_ticks: u64) -> Option<ExitReason> {
    let deadline = proc::ticks() + max_ticks;
    while proc::ticks() < deadline {
        if let Some(Some((reason, _))) = proc::with_process(id, |p| p.exit) {
            return Some(reason);
        }
        proc::sleep_ticks(5);
    }
    None
}

fn stop_and_collect(id: ThreadId) -> Option<proc::Process> {
    let _ = proc::kill(id); // no-op error if it already exited
    proc::collect(id)
}

/// More spinners than CPUs, so every CPU has to time-slice.
fn two_processes_preempted_round_robin() -> TestResult {
    let n = arch::smp::cpu_count() + 1;
    let procs = with_scheduler(|| {
        let mut ids = Vec::new();
        for _ in 0..n {
            ids.push(spawn(user::SPIN, 0, Class::Normal)?);
        }
        proc::sleep_ticks(300);
        Ok::<_, String>(ids.into_iter().map(stop_and_collect).collect::<Vec<_>>())
    })?;
    print!("(");
    for (i, p) in procs.iter().enumerate() {
        let p = p.as_ref().ok_or("a process vanished")?;
        print!(
            "{}{}: {} reports/{} slices",
            if i == 0 { "" } else { ", " },
            (b'a' + i as u8) as char,
            p.progress,
            p.dispatches
        );
    }
    print!(") ");
    for p in procs.iter().flatten() {
        ensure!(
            matches!(p.exit, Some((ExitReason::Killed, _))),
            "a spinner ended unexpectedly: {:?}",
            p.exit
        );
        ensure!(p.progress >= 3, "every spinner must make progress");
        // No program ever yields, so several slices each means preemption works.
        ensure!(
            p.dispatches >= 5,
            "every spinner must be time-sliced repeatedly"
        );
    }
    Ok(())
}

const DATA: u64 = 0x60_0000;

fn read_data(space: &AddressSpace, len: usize) -> Result<Vec<u8>, String> {
    let mut buf = alloc::vec![0; len];
    space
        .read_bytes(DATA, &mut buf)
        .map_err(|e| alloc::format!("read: {e:?}"))?;
    Ok(buf)
}

fn cow_snapshot_isolation_and_refcounts() -> TestResult {
    let free_before = arch::mm::free_frame_count();
    let refs_before = arch::mm::referenced_frames();
    {
        let parent = AddressSpace::new().map_err(|e| alloc::format!("{e:?}"))?;
        parent
            .map_zeroed(DATA, UserPerms::READ_WRITE)
            .map_err(|e| alloc::format!("{e:?}"))?;
        parent
            .write_bytes(DATA, b"parent-v1")
            .map_err(|e| alloc::format!("{e:?}"))?;
        let shared = parent.translate(DATA).ok_or("DATA not mapped")?;

        let snap = parent
            .snapshot()
            .map_err(|e| alloc::format!("snapshot: {e:?}"))?;
        ensure!(
            snap.translate(DATA) == Some(shared),
            "snapshot does not share the frame"
        );
        ensure!(
            arch::mm::refcount(shared) == Ok(2),
            "refcount after snapshot: {:?}",
            arch::mm::refcount(shared)
        );

        parent
            .write_bytes(DATA, b"parent-v2")
            .map_err(|e| alloc::format!("{e:?}"))?;
        ensure!(
            read_data(&snap, 9)? == b"parent-v1",
            "snapshot saw the parent's write"
        );
        ensure!(
            read_data(&parent, 9)? == b"parent-v2",
            "parent lost its write"
        );
        ensure!(
            parent.translate(DATA) != Some(shared),
            "parent did not get a private copy"
        );
        ensure!(
            arch::mm::refcount(shared) == Ok(1),
            "old frame refcount: {:?}",
            arch::mm::refcount(shared)
        );
    }
    let refs_after = arch::mm::referenced_frames();
    let free_after = arch::mm::free_frame_count();
    ensure!(
        refs_after == refs_before,
        "referenced frames {refs_before} -> {refs_after}"
    );
    ensure!(
        free_after == free_before,
        "free frames {free_before} -> {free_after} (leak)"
    );
    Ok(())
}

fn user_write_breaks_cow() -> TestResult {
    let refs_before = arch::mm::referenced_frames();
    let result = (|| {
        let parent = AddressSpace::new().map_err(|e| alloc::format!("{e:?}"))?;
        parent
            .map_zeroed(DATA, UserPerms::READ_WRITE)
            .map_err(|e| alloc::format!("{e:?}"))?;
        parent
            .write_bytes(DATA, b"parent")
            .map_err(|e| alloc::format!("{e:?}"))?;
        let child = parent.snapshot().map_err(|e| alloc::format!("{e:?}"))?;
        proc::load(&child, user::POKE).map_err(|e| alloc::format!("{e:?}"))?;
        let id = with_scheduler(|| -> Result<_, String> {
            let id = proc::spawn_in(child.clone(), DATA, Class::Normal)
                .map_err(|e| alloc::format!("{e:?}"))?;
            let reason = wait_exit(id, 1000);
            ensure!(
                matches!(reason, Some(ExitReason::Exited(0))),
                "poke ended with {reason:?}"
            );
            Ok(id)
        })?;
        let _ = proc::collect(id);
        ensure!(
            read_data(&child, 6)? == b"Barent",
            "child did not see its own write"
        );
        ensure!(
            read_data(&parent, 6)? == b"parent",
            "user write leaked into the parent"
        );
        Ok(())
    })();
    let refs_after = arch::mm::referenced_frames();
    result?;
    ensure!(
        refs_after == refs_before,
        "referenced frames {refs_before} -> {refs_after}"
    );
    Ok(())
}

/// One Normal task per CPU keeps every CPU busy, so the speculative task
/// may not run until a Normal one has exited (on SMP it may run on any CPU
/// that is otherwise idle; that is the point of the class).
fn speculative_never_runs_while_normal_runnable() -> TestResult {
    let violations_before = proc::sched_stats().priority_violations;
    let n = arch::smp::cpu_count();
    let (normals, spec) = with_scheduler(|| -> Result<_, String> {
        // Long enough (~100 ms) to span many quanta and wake-ups of this
        // thread, so FIFO order alone could not make the test pass.
        let mut normals = Vec::new();
        for _ in 0..n {
            normals.push(spawn(user::SPIN, 300, Class::Normal)?);
        }
        let spec = spawn(user::SPIN, 0, Class::Speculative)?;
        for &normal in &normals {
            let reason = wait_exit(normal, 3000);
            ensure!(
                matches!(reason, Some(ExitReason::Exited(0))),
                "normal task ended with {reason:?}"
            );
        }
        proc::sleep_ticks(100); // now the speculative task should get a CPU
        let normals: Vec<_> = normals.into_iter().map(stop_and_collect).collect();
        Ok((normals, stop_and_collect(spec)))
    })?;
    let spec = spec.ok_or("spec task vanished")?;
    let mut normal_exit = u64::MAX;
    for normal in normals {
        let normal = normal.ok_or("normal task vanished")?;
        let t = normal
            .exit
            .map(|(_, t)| t)
            .ok_or("normal exit tick missing")?;
        normal_exit = normal_exit.min(t);
    }
    let spec_first = spec
        .first_dispatch_tick
        .ok_or("speculative task never ran")?;
    print!(
        "({n} normal, first exited at tick {normal_exit}; speculative first ran at {spec_first}) "
    );
    ensure!(
        spec_first >= normal_exit,
        "speculative ran at tick {spec_first} while normal was runnable"
    );
    ensure!(
        spec.progress > 0,
        "speculative task made no progress once idle"
    );
    let violations = proc::sched_stats().priority_violations - violations_before;
    ensure!(violations == 0, "{violations} priority violations recorded");
    Ok(())
}

fn speculative_pool_exhaustion_is_an_error() -> TestResult {
    use arch::mm::speculative::{self, DEFAULT_CAP_FRAMES, DEFAULT_DOMAIN_FRAMES, SpecAllocError};
    use jako_mm::{QuotaError, QuotaScope};
    let (a, b, c) = (DomainId(1), DomainId(2), DomainId(3));
    let mut held: Vec<(DomainId, u64)> = Vec::new();
    held.try_reserve(DEFAULT_CAP_FRAMES as usize)
        .map_err(|_| "no memory for the test")?;
    // Baseline after the bookkeeping Vec took its own (heap) frames.
    let free_before = arch::mm::free_frame_count();

    let mut fill = |d: DomainId| loop {
        match speculative::alloc(d) {
            Ok(phys) => held.push((d, phys)),
            Err(e) => break e,
        }
    };
    let err_a = fill(a);
    let err_b = fill(b);
    let err_c = speculative::alloc(c);
    let used = speculative::stats().used;
    // The pool refuses a frame it did not hand out.
    let foreign = arch::mm::alloc_frames(1, 1).ok_or("out of frames")?;
    let err_foreign = speculative::free(a, foreign);
    arch::mm::free_frames(foreign, 1).map_err(|e| alloc::format!("free foreign: {e:?}"))?;
    for (d, phys) in held.drain(..) {
        speculative::free(d, phys).map_err(|e| alloc::format!("free: {e:?}"))?;
    }

    let domain_full = SpecAllocError::Quota(QuotaError::OutOfQuota(QuotaScope::Domain));
    let pool_full = SpecAllocError::Quota(QuotaError::OutOfQuota(QuotaScope::Pool));
    ensure!(err_a == domain_full, "domain a: {err_a:?}");
    ensure!(err_b == domain_full, "domain b: {err_b:?}");
    ensure!(err_c == Err(pool_full), "domain c: {err_c:?}");
    ensure!(
        err_foreign == Err(SpecAllocError::NotPoolFrame),
        "foreign frame: {err_foreign:?}"
    );
    ensure!(
        used == DEFAULT_CAP_FRAMES,
        "pool held {used} frames, cap {DEFAULT_CAP_FRAMES}"
    );
    ensure!(
        speculative::used_by(a) == 0 && speculative::stats().used == 0,
        "pool not drained"
    );
    ensure!(arch::mm::free_frame_count() == free_before, "frames leaked");
    ensure!(
        DEFAULT_DOMAIN_FRAMES * 2 == DEFAULT_CAP_FRAMES,
        "test assumes two domains fill the pool"
    );
    Ok(())
}

// ---- M3 ------------------------------------------------------------------

/// Run a raw program to completion and return its exit code.
fn run_raw(program: &[u8], regs: [u64; 3]) -> Result<u64, String> {
    with_scheduler(|| {
        let id = proc::spawn_regs(program, regs, Class::Normal)
            .map_err(|e| alloc::format!("spawn: {e:?}"))?;
        let reason = wait_exit(id, 1000);
        let _ = stop_and_collect(id);
        match reason {
            Some(ExitReason::Exited(code)) => Ok(code),
            other => Err(alloc::format!("program ended with {other:?}")),
        }
    })
}

fn syscalls_enforce_rights() -> TestResult {
    use jako_abi::{Errno, handles};
    let probe = |h: jako_abi::Handle, ptr: u64| run_raw(user::SYSPROBE, [u64::from(h.0), ptr, 0]);
    // The console handle carries WRITE: writing one byte of the program's own
    // code succeeds (returns 1, so the exit code is -1). Offset 12 is 0x48 'H'.
    ensure!(
        probe(handles::CONSOLE, proc::CODE_BASE + 12)? == (-1i64) as u64,
        "write to console failed"
    );
    // The root directory handle is READ-only: write must be refused.
    let e = probe(handles::ROOT, proc::CODE_BASE)?;
    ensure!(
        e == Errno::Perm as u64,
        "write via ROOT returned {e}, expected Perm"
    );
    // A handle that doesn't exist.
    let e = probe(jako_abi::Handle(42), proc::CODE_BASE)?;
    ensure!(e == Errno::BadHandle as u64, "bad handle returned {e}");
    // A kernel address as the buffer: user-permission check must say Fault.
    let e = probe(handles::CONSOLE, 0xFFFF_8000_0000_0000)?;
    ensure!(
        e == Errno::Fault as u64,
        "kernel pointer returned {e}, expected Fault"
    );
    let e = probe(handles::CONSOLE, 0x7000_0000)?; // unmapped user page
    ensure!(
        e == Errno::Fault as u64,
        "unmapped pointer returned {e}, expected Fault"
    );
    Ok(())
}

fn elf_loader_rejects_bad_images() -> TestResult {
    let r = proc::spawn_elf(b"\x7fELF but not really", "", Class::Normal);
    ensure!(
        matches!(r, Err(proc::SpawnError::Elf(_))),
        "garbage ELF: {r:?}"
    );
    let wasm = vfs::read_file("/bin/hello.wasm").ok_or("no /bin/hello.wasm")?;
    let r = proc::spawn_elf(wasm, "", Class::Normal);
    ensure!(
        matches!(r, Err(proc::SpawnError::Elf(_))),
        "wasm as ELF: {r:?}"
    );
    Ok(())
}

struct WasmRun {
    exit: ExitReason,
    /// The process's trust domain.
    domain: u32,
    output: Vec<u8>,
    last_error: Option<jako_abi::Errno>,
    ticks: u64,
}

/// Run `/sbin/wasmrt` with `args` and collect the result.
fn run_wasm(args: &str) -> Result<WasmRun, String> {
    let runtime = vfs::read_file("/sbin/wasmrt").ok_or("no /sbin/wasmrt in the initramfs")?;
    with_scheduler(|| {
        let start = proc::ticks();
        let id = proc::spawn_elf(runtime, args, Class::Normal)
            .map_err(|e| alloc::format!("spawn_elf: {e:?}"))?;
        let exit = wait_exit(id, 60_000).ok_or("wasmrt did not finish within 60 s")?;
        let ticks = proc::ticks() - start;
        let p = proc::collect(id).ok_or("process record vanished")?;
        Ok(WasmRun {
            exit,
            domain: p.domain,
            output: p.output,
            last_error: p.last_error,
            ticks,
        })
    })
}

fn hello_wasm_prints() -> TestResult {
    let r = run_wasm("/bin/hello.wasm")?;
    print!("({} ms) ", r.ticks);
    ensure!(
        r.exit == ExitReason::Exited(0),
        "hello ended with {:?}, output {:?}",
        r.exit,
        String::from_utf8_lossy(&r.output)
    );
    ensure!(
        r.output == b"Hello from WASM on Jako!\n",
        "output was {:?}",
        String::from_utf8_lossy(&r.output)
    );
    Ok(())
}

fn cat_wasm_output_matches_file() -> TestResult {
    let expected = vfs::read_file("/etc/motd").ok_or("no /etc/motd")?;
    let r = run_wasm("/bin/cat.wasm /etc/motd")?;
    print!("({} bytes, {} ms) ", r.output.len(), r.ticks);
    ensure!(
        r.exit == ExitReason::Exited(0),
        "cat ended with {:?}: {:?}",
        r.exit,
        String::from_utf8_lossy(&r.output)
    );
    ensure!(
        r.output == expected,
        "cat output differs from /etc/motd: {:?}",
        String::from_utf8_lossy(&r.output)
    );
    Ok(())
}

fn invalid_path_returns_noent() -> TestResult {
    // Kernel view: the lookup itself fails with the documented errno.
    let fs = vfs::get().ok_or("no initramfs")?;
    let e = fs.lookup(jako_fs::Ino::ROOT, "/no/such/file");
    ensure!(e == Err(jako_abi::Errno::NoEnt), "lookup returned {e:?}");
    ensure!(
        jako_abi::Errno::NoEnt.to_return() == (-8i64) as u64,
        "NoEnt is not -8 on the wire"
    );
    // End to end: sys::OPEN returned NoEnt, and the app saw WASI ENOENT (44).
    let r = run_wasm("/bin/cat.wasm /no/such/file")?;
    let out = String::from_utf8_lossy(&r.output);
    ensure!(
        r.exit == ExitReason::Exited(1),
        "cat ended with {:?}: {out:?}",
        r.exit
    );
    ensure!(
        r.last_error == Some(jako_abi::Errno::NoEnt),
        "kernel recorded {:?}",
        r.last_error
    );
    ensure!(
        out == "cat: /no/such/file: errno 44\n",
        "output was {out:?}"
    );
    Ok(())
}

/// M5: the analyzer runs as a ring-3 WASI service (OPEN-03), analyzes a
/// module from the initramfs, and checks its own manifest against the
/// module bytes.
fn analyzer_service_verifies_a_manifest() -> TestResult {
    let r = run_wasm("/bin/analyze.wasm /bin/hello.wasm")?;
    let out = String::from_utf8_lossy(&r.output);
    print!("({} ms) ", r.ticks);
    ensure!(
        r.exit == ExitReason::Exited(0),
        "analyze ended with {:?}: {out:?}",
        r.exit
    );
    ensure!(
        out.starts_with("analyze: /bin/hello.wasm: ")
            && out.contains(" sites (")
            && out.contains("manifest verified"),
        "output was {out:?}"
    );
    Ok(())
}

fn fuel_exhaustion_terminates_cleanly() -> TestResult {
    let refs_before = arch::mm::referenced_frames();
    let r = run_wasm("--fuel=1000000 /bin/spin.wasm")?;
    let out = String::from_utf8_lossy(&r.output);
    print!("({} ms) ", r.ticks);
    ensure!(
        r.exit == ExitReason::Exited(jako_abi::exit::OUT_OF_FUEL),
        "spin ended with {:?}: {out:?}",
        r.exit
    );
    ensure!(
        out == "wasmrt: /bin/spin.wasm: out of fuel\n",
        "output was {out:?}"
    );
    let refs_after = arch::mm::referenced_frames();
    ensure!(
        refs_after == refs_before,
        "user frames leaked: {refs_before} -> {refs_after}"
    );
    Ok(())
}

// ---- M5b: SMP ------------------------------------------------------------

fn every_cpu_answers_cross_calls() -> TestResult {
    let n = arch::smp::cpu_count();
    print!("({n} CPUs) ");
    ensure!(
        n == arch::smp::detected_cpus(),
        "{n} of {} CPUs came online",
        arch::smp::detected_cpus()
    );
    ensure!(arch::smp::ping_all(), "a CPU did not answer a cross-call");
    Ok(())
}

/// Every other CPU reads a kernel page (caching its translation), the page
/// is unmapped, and then every CPU must fault on it: a stale TLB entry
/// would still read the old byte.
fn kernel_unmap_is_shot_down_on_every_cpu() -> TestResult {
    if arch::smp::cpu_count() == 1 {
        print!("(1 CPU, skipped) ");
        return Ok(());
    }
    let stack = arch::mm::stack::KernelStack::new(1).map_err(|e| alloc::format!("{e:?}"))?;
    let addr = stack.bottom();
    let before = arch::smp::probe_on_others(addr);
    ensure!(
        before.iter().flatten().all(|r| *r == Ok(0)),
        "mapped page did not read on every CPU: {before:?}"
    );
    let readers = before.iter().flatten().count();
    drop(stack); // unmaps the page: a shootdown to every CPU
    let after = arch::smp::probe_on_others(addr);
    print!("({readers} CPUs read it) ");
    ensure!(
        after.iter().flatten().all(|r| r.is_err()),
        "a CPU still reads the unmapped page: {after:?}"
    );
    ensure!(
        arch::mm::probe_read_u8(addr).is_err(),
        "the unmapping CPU still reads it"
    );
    Ok(())
}

/// A program increments a counter on another CPU while this CPU snapshots
/// its address space. The snapshot makes the page copy-on-write, so from
/// then on the program's writes must go to a private copy and the
/// snapshot's value must stay frozen. A stale writable TLB entry on the
/// program's CPU would keep writing into the shared frame.
fn snapshot_of_a_running_space_is_shot_down() -> TestResult {
    if arch::smp::cpu_count() == 1 {
        print!("(1 CPU, skipped) ");
        return Ok(());
    }
    let read_u64 = |space: &AddressSpace| -> Result<u64, String> {
        let bytes = read_data(space, 8)?;
        let mut b = [0u8; 8];
        b.copy_from_slice(&bytes);
        Ok(u64::from_le_bytes(b))
    };
    let space = AddressSpace::new().map_err(|e| alloc::format!("{e:?}"))?;
    space
        .map_zeroed(DATA, UserPerms::READ_WRITE)
        .map_err(|e| alloc::format!("{e:?}"))?;
    proc::load(&space, user::COUNT).map_err(|e| alloc::format!("{e:?}"))?;
    let result = with_scheduler(|| -> Result<_, String> {
        let id = proc::spawn_in(space.clone(), DATA, Class::Normal)
            .map_err(|e| alloc::format!("{e:?}"))?;
        // Busy-wait (this thread keeps CPU 0) until it counts elsewhere.
        let deadline = arch::timer::now_ns() + 1_000_000_000;
        while read_u64(&space)? < 1_000_000 && arch::timer::now_ns() < deadline {
            core::hint::spin_loop();
        }
        let running = read_u64(&space)?;
        let child = space.snapshot().map_err(|e| alloc::format!("{e:?}"))?;
        let frozen = read_u64(&child)?;
        arch::timer::busy_wait_ns(50_000_000);
        let frozen_later = read_u64(&child)?;
        let parent_later = read_u64(&space)?;
        let _ = stop_and_collect(id);
        Ok((running, frozen, frozen_later, parent_later))
    });
    let (running, frozen, frozen_later, parent_later) = result?;
    print!("(counter {running} -> snapshot {frozen}, parent went on to {parent_later}) ");
    ensure!(running >= 1_000_000, "the counter never ran on another CPU");
    ensure!(
        frozen_later == frozen,
        "snapshot changed from {frozen} to {frozen_later}: a CPU kept a stale TLB entry"
    );
    ensure!(
        parent_later > frozen,
        "the program stopped counting after the snapshot"
    );
    Ok(())
}

/// Eight WASM runs at once on all CPUs: each produces its exact output, and
/// every frame comes back. Frames the kernel heap turns into slabs stay
/// with the heap, and kernel-half page tables (new kernel-stack slots) are
/// kept for good, so both count as returned.
fn concurrent_wasm_runs_migrate_and_release_frames() -> TestResult {
    const RUNS: usize = 8;
    let runtime = vfs::read_file("/sbin/wasmrt").ok_or("no /sbin/wasmrt in the initramfs")?;
    let free_before = arch::mm::free_frame_count();
    let slabs_before = arch::mm::heap::stats().slab_frames as u64;
    let tables_before = arch::mm::paging::kernel_table_frames();
    let refs_before = arch::mm::referenced_frames();
    let steals_before = proc::smp_stats().steals;
    let outputs = with_scheduler(|| -> Result<Vec<Vec<u8>>, String> {
        let mut ids = Vec::new();
        for _ in 0..RUNS {
            ids.push(
                proc::spawn_elf(runtime, "/bin/hello.wasm", Class::Normal)
                    .map_err(|e| alloc::format!("spawn_elf: {e:?}"))?,
            );
        }
        let mut outputs = Vec::new();
        for id in ids {
            let exit = wait_exit(id, 60_000).ok_or("a run did not finish within 60 s")?;
            let p = proc::collect(id).ok_or("process record vanished")?;
            ensure!(exit == ExitReason::Exited(0), "a run ended with {exit:?}");
            outputs.push(p.output);
        }
        Ok(outputs)
    })?;
    let steals = proc::smp_stats().steals - steals_before;
    print!("({RUNS} runs, {steals} steals) ");
    for out in &outputs {
        ensure!(
            out == b"Hello from WASM on Jako!\n",
            "output was {:?}",
            String::from_utf8_lossy(out)
        );
    }
    ensure!(
        arch::mm::referenced_frames() == refs_before,
        "referenced frames {refs_before} -> {}",
        arch::mm::referenced_frames()
    );
    let kept = arch::mm::heap::stats().slab_frames as u64 - slabs_before
        + arch::mm::paging::kernel_table_frames()
        - tables_before;
    let free_after = arch::mm::free_frame_count();
    ensure!(
        free_after + kept == free_before,
        "free frames {free_before} -> {free_after}, {kept} kept by the heap and kernel page tables (leak)"
    );
    arch::mm::check_frames().map_err(|e| alloc::format!("allocator invariant: {e}"))?;
    Ok(())
}

/// A speculative spinner pinned to CPU 0's SMT sibling runs while CPU 0 is
/// idle. Every time this thread (domain 0, pinned to CPU 0) wakes, the
/// speculation must be evicted, and no dispatch may leave speculative work
/// next to another domain.
fn core_scheduling_keeps_domains_apart() -> TestResult {
    let Some(sibling) = arch::smp::sibling(0) else {
        print!("(no SMT siblings, skipped) ");
        return Ok(());
    };
    let violations_before = proc::core_violations();
    let evictions_before = proc::smp_stats().evictions;
    let spec = with_scheduler(|| -> Result<_, String> {
        let spec = proc::spawn_pinned(user::SPIN, 0, Class::Speculative, sibling)
            .map_err(|e| alloc::format!("spawn failed: {e:?}"))?;
        for _ in 0..100 {
            proc::sleep_ticks(3);
        }
        Ok(stop_and_collect(spec))
    })?;
    let spec = spec.ok_or("speculative task vanished")?;
    let violations = proc::core_violations() - violations_before;
    let evictions = proc::smp_stats().evictions - evictions_before;
    print!(
        "(speculative on CPU {sibling}: {} reports, {} slices, {evictions} evictions) ",
        spec.progress, spec.dispatches
    );
    ensure!(violations == 0, "{violations} core-scheduling violations");
    ensure!(spec.progress > 0, "speculation never ran");
    ensure!(
        evictions >= 50,
        "speculation was evicted only {evictions} times in 100 wake-ups"
    );
    Ok(())
}

// ---- M6 ------------------------------------------------------------------

fn tmp_mount_resolves_and_writes() -> TestResult {
    use crate::vfs::Node;
    use jako_abi::{Errno, FileKind, open_flags};
    vfs::reset_tmp();
    let create = open_flags::CREATE | open_flags::WRITE;
    let f = vfs::open(Node::ROOT, "/tmp/x.txt", create).map_err(|e| alloc::format!("{e:?}"))?;
    ensure!(matches!(f, Node::Tmp(_)), "created {f:?} outside the tmpfs");
    ensure!(
        vfs::write(f, 0, b"hello") == Ok(5),
        "write to a tmpfs file failed"
    );
    let st =
        vfs::stat_path(Node::ROOT, "tmp/./x.txt", &mut ()).map_err(|e| alloc::format!("{e:?}"))?;
    ensure!(
        st.size == 5 && st.kind == FileKind::Regular && st.ino & vfs::TMP_INO_BIT != 0,
        "stat through the mount: {st:?}"
    );
    // The same file from the tmpfs root, and the mount point itself.
    let root = Node::Tmp(jako_fs::Ino::ROOT);
    ensure!(
        vfs::resolve(root, "x.txt", &mut ()) == Ok(f),
        "lookup from the tmpfs root differs"
    );
    ensure!(
        vfs::resolve(Node::ROOT, "tmp", &mut ()) == Ok(root),
        "/tmp is not the tmpfs root"
    );
    // The initramfs stays read-only; `..` never leaves the tmpfs.
    let checks: [(&str, Result<(), Errno>); 4] = [
        (
            "create in /etc",
            vfs::open(Node::ROOT, "etc/new", create).map(|_| ()),
        ),
        (
            "truncate /etc/motd",
            vfs::open(Node::ROOT, "etc/motd", open_flags::TRUNCATE).map(|_| ()),
        ),
        ("unlink /tmp", vfs::unlink(Node::ROOT, "tmp")),
        (
            "/tmp/..",
            vfs::resolve(Node::ROOT, "tmp/../etc", &mut ()).map(|_| ()),
        ),
    ];
    for ((what, got), want) in checks.into_iter().zip([
        Errno::ReadOnly,
        Errno::ReadOnly,
        Errno::ReadOnly,
        Errno::NotCapable,
    ]) {
        ensure!(got == Err(want), "{what}: {got:?}, expected {want:?}");
    }
    ensure!(
        vfs::open(Node::ROOT, "tmp/x.txt", create | open_flags::EXCLUSIVE) == Err(Errno::Exist),
        "exclusive create of an existing file"
    );
    ensure!(
        vfs::unlink(Node::ROOT, "tmp/x.txt").is_ok()
            && vfs::stat_path(Node::ROOT, "tmp/x.txt", &mut ()) == Err(Errno::NoEnt),
        "unlink"
    );
    vfs::reset_tmp();
    Ok(())
}

/// M6 (b): a scripted workload (`/bin/notes.wasm`: stats in a learnable
/// order, with writes and removals in between) prints byte-identical output
/// with speculation off and on. With it on:
/// - results are actually served from committed branches;
/// - writes make some parked branches stale, read-set validation catches
///   them, and those calls fall back;
/// - the shadow check finds every committed result equal to a fresh one;
/// - once the process is gone, no branch, quota or arena byte is left.
fn committed_results_match_spec_off() -> TestResult {
    use crate::spec;
    const ARGS: &str = "/bin/notes.wasm 12 2";
    let barriers_before = proc::domain_barriers();
    let mut domain = 0;
    let mut run = |on: bool| -> Result<Vec<u8>, String> {
        vfs::reset_tmp();
        spec::set_enabled(on);
        spec::reset();
        spec::set_shadow(on);
        let r = run_wasm(ARGS)?;
        domain = r.domain;
        ensure!(
            r.exit == ExitReason::Exited(0),
            "notes (spec {on}) ended with {:?}: {:?}",
            r.exit,
            String::from_utf8_lossy(&r.output)
        );
        Ok(r.output)
    };
    let off = run(false)?;
    let on = run(true);
    let s = spec::stats();
    let counters = spec::counters(domain);
    let barriers = proc::domain_barriers() - barriers_before;
    spec::set_shadow(false);
    spec::set_enabled(true);
    vfs::reset_tmp();
    let on = on?;
    print!(
        "({} bytes; {} traced, {} speculated, {} served, {} fell back ({} stale), {} shadow-checked) ",
        on.len(),
        s.traced,
        s.speculated,
        s.served,
        s.fell_back,
        s.fell_back_stale,
        s.shadow_checked
    );
    ensure!(
        on == off,
        "output differs:\n--- spec=off\n{}\n--- spec=on\n{}",
        String::from_utf8_lossy(&off),
        String::from_utf8_lossy(&on)
    );
    ensure!(
        s.served >= 20,
        "only {} results served from speculation",
        s.served
    );
    ensure!(
        s.fell_back_stale > 0,
        "no parked branch went stale ({} fell back for other reasons)",
        s.fell_back
    );
    ensure!(
        s.shadow_mismatches == 0 && s.shadow_checked == s.served,
        "{} of {} committed results differ from a fresh computation",
        s.shadow_mismatches,
        s.shadow_checked
    );
    ensure!(
        s.live_branches == 0 && s.quota_frames == 0 && s.arena_bytes == 0 && s.pool_frames == 0,
        "left behind: {} branches, {} quota frames, {} arena bytes, {} pool frames",
        s.live_branches,
        s.quota_frames,
        s.arena_bytes,
        s.pool_frames
    );
    ensure!(
        arch::mm::speculative::stats().used == 0,
        "speculative pool still holds {} frames",
        arch::mm::speculative::stats().used
    );
    // ADR-0026: the app's coarse counters saw the stale aborts.
    ensure!(
        counters[0] == s.fell_back_stale,
        "stale counter {} != {} stale fallbacks",
        counters[0],
        s.fell_back_stale
    );
    // Side channels: the worker runs in the app's domain, so switching to it
    // from another domain needs a barrier.
    let b = arch::cpu::barrier_support();
    print!(
        "({barriers} domain barriers; ibpb {}, l1d flush {}, md_clear {}) ",
        b.ibpb, b.l1d_flush, b.md_clear
    );
    ensure!(barriers > 0, "no domain barrier around speculative work");
    Ok(())
}

/// M6 (c): with parked branches in place, injected memory pressure aborts
/// every branch within 1 ms (median of 5 injections), and their speculative pool frames go straight
/// back to the frame allocator. Then a real low-memory condition (the
/// watermark above the free frames) drops branches on the next tick, and
/// stops admission. Once the app is gone, the pool, quota and
/// arena are back to zero.
fn memory_pressure_aborts_every_branch_within_1ms() -> TestResult {
    use crate::spec;
    vfs::reset_tmp();
    spec::set_enabled(true);
    spec::reset();
    let pool_before = arch::mm::speculative::stats().used;
    ensure!(pool_before == 0, "pool not empty at start: {pool_before}");
    let runtime = vfs::read_file("/sbin/wasmrt").ok_or("no /sbin/wasmrt")?;
    let result = with_scheduler(|| -> TestResult {
        // Long think times keep branches parked between calls.
        let id = proc::spawn_elf(runtime, "/bin/notes.wasm 40 15", Class::Normal)
            .map_err(|e| alloc::format!("spawn_elf: {e:?}"))?;
        let mut times: Vec<u64> = Vec::new();
        let mut dropped = 0u64;
        let mut rounds = 0;
        let outcome = (|| -> TestResult {
            for _ in 0..5 {
                let deadline = proc::ticks() + 10_000;
                while spec::stats().live_branches == 0 {
                    ensure!(proc::ticks() < deadline, "no branch was ever parked");
                    proc::sleep_ticks(1);
                }
                let (free0, live) = arch::cpu::without_interrupts(|| {
                    (arch::mm::free_frame_count(), spec::stats().pool_frames)
                });
                // The window from the signal to every branch aborted and
                // freed, with interrupts off so only the dropper is timed.
                let (dt, n) = arch::cpu::without_interrupts(|| {
                    let t0 = arch::timer::now_ns();
                    let n = spec::memory_pressure();
                    (arch::timer::now_ns() - t0, n)
                });
                let st = spec::stats();
                ensure!(
                    st.live_branches == 0 && st.pool_frames == 0,
                    "after the drop: {} live, {} pool frames",
                    st.live_branches,
                    st.pool_frames
                );
                ensure!(n > 0, "the drop aborted nothing");
                let free1 = arch::mm::free_frame_count();
                times.push(dt);
                dropped += live;
                rounds += 1;
                ensure!(
                    free1 >= free0 + live,
                    "free frames {free0} -> {free1} after dropping {live} pool frames"
                );
                ensure!(
                    arch::mm::speculative::stats().used == 0,
                    "pool holds {} frames after the drop",
                    arch::mm::speculative::stats().used
                );
            }
            // Real low memory: a watermark above the free frames.
            let refused0 = spec::stats().pressure_refused;
            let deadline = proc::ticks() + 10_000;
            while spec::stats().live_branches == 0 {
                ensure!(
                    proc::ticks() < deadline,
                    "no branch parked before the watermark test"
                );
                proc::sleep_ticks(1);
            }
            spec::set_watermark(u64::MAX);
            proc::sleep_ticks(100);
            let st = spec::stats();
            spec::set_watermark(1024);
            ensure!(
                st.live_branches == 0 && st.pressure_refused > refused0,
                "under the watermark: {} live, {} refused",
                st.live_branches,
                st.pressure_refused - refused0
            );
            Ok(())
        })();
        spec::set_watermark(1024);
        let _ = proc::kill(id);
        let _ = stop_and_collect(id);
        outcome?;
        times.sort_unstable();
        let median = times.get(times.len() / 2).copied().unwrap_or(u64::MAX);
        let worst = times.last().copied().unwrap_or(u64::MAX);
        let ms = |ns: u64| alloc::format!("{}.{:03} ms", ns / 1_000_000, ns / 1_000 % 1_000);
        print!(
            "({rounds} injections, median {}, worst {}, {dropped} pool frames freed) ",
            ms(median),
            ms(worst)
        );
        // The drop is O(branches). Single-threaded TCG sometimes stalls
        // the vCPU for milliseconds of host time (every step slows down
        // alike), so the bound is checked on the median and the worst case
        // only gets a sanity cap.
        ensure!(
            median <= 1_000_000,
            "median drop took {}, over 1 ms",
            ms(median)
        );
        ensure!(worst <= 50_000_000, "slowest drop took {}", ms(worst));
        Ok(())
    });
    let s = spec::stats();
    vfs::reset_tmp();
    result?;
    ensure!(
        s.pressure_drops >= 6 && s.pressure_aborted > 0,
        "dropper: {} drops, {} aborted",
        s.pressure_drops,
        s.pressure_aborted
    );
    ensure!(
        s.live_branches == 0
            && s.quota_frames == 0
            && s.arena_bytes == 0
            && s.pool_frames == 0
            && arch::mm::speculative::stats().used == 0,
        "left behind: {s:?}"
    );
    Ok(())
}

/// M6 (d): on a simulated battery with `spec_budget=0`, the workload runs
/// with zero speculative dispatches: nothing is admitted, so the worker
/// never runs. A low battery alone (5%) with the default budget does the
/// same. Predictions still reach admission and are refused for lack of
/// tokens.
fn battery_budget_zero_never_dispatches_speculation() -> TestResult {
    use crate::spec;
    use jako_speculation::{GovernorInputs, Refusal};
    let cases = [
        (
            0,
            GovernorInputs {
                on_battery: true,
                battery_pct: 80,
                ..GovernorInputs::default()
            },
        ),
        (
            1_000,
            GovernorInputs {
                on_battery: true,
                battery_pct: 5,
                ..GovernorInputs::default()
            },
        ),
    ];
    let mut report = String::new();
    let mut outcome = Ok(());
    for (budget, power) in cases {
        vfs::reset_tmp();
        spec::set_enabled(true);
        spec::set_budget(budget);
        spec::reset();
        spec::set_power(power);
        let before = proc::sched_stats().dispatches[Class::Speculative as usize];
        let r = run_wasm("/bin/notes.wasm 6 2");
        let dispatches = proc::sched_stats().dispatches[Class::Speculative as usize] - before;
        let s = spec::stats();
        outcome = (|| -> TestResult {
            let r = r?;
            ensure!(
                r.exit == ExitReason::Exited(0),
                "notes ended with {:?}",
                r.exit
            );
            let _ = write!(
                report,
                "budget {budget}, battery {}%: {} traced, {} refused for tokens; ",
                power.battery_pct,
                s.traced,
                s.engine.refused_for(Refusal::NoTokens)
            );
            ensure!(
                dispatches == 0 && s.engine.admitted == 0 && s.speculated == 0,
                "budget {budget}: {dispatches} speculative dispatches, {} admitted",
                s.engine.admitted
            );
            ensure!(
                s.engine.refused_for(Refusal::NoTokens) > 0,
                "budget {budget}: no prediction reached admission"
            );
            Ok(())
        })();
        if outcome.is_err() {
            break;
        }
    }
    spec::set_budget(1_000);
    spec::set_power(GovernorInputs::default());
    spec::reset();
    vfs::reset_tmp();
    print!("({report}) ");
    outcome
}
