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
    (
        "m7_jdocs_sessions_match_spec_off",
        jdocs_sessions_match_spec_off,
    ),
    (
        "m8a_checkpoints_restore_every_process_byte_identical",
        checkpoints_restore_every_process,
    ),
    ("m8b_files_match_their_step", files_match_their_step),
    (
        "m8c_hotkey_restores_the_screen_pixel_for_pixel",
        hotkey_restores_the_screen,
    ),
    (
        "u1_two_themes_render_with_no_code_change",
        two_themes_render_with_no_code_change,
    ),
    (
        "u1_a_theme_without_assets_renders_from_fallbacks",
        theme_without_assets_renders_from_fallbacks,
    ),
    (
        "u1_hotkey_restores_the_light_theme_pixel_for_pixel",
        hotkey_restores_the_light_theme,
    ),
    (
        "u2_keys_and_the_mouse_arrive_by_interrupt",
        keys_and_mouse_arrive_by_interrupt,
    ),
    (
        "u2_input_reaches_the_screen_within_a_frame",
        input_reaches_the_screen_within_a_frame,
    ),
    (
        "u2_undo_restores_the_focus_and_the_pointer",
        undo_restores_focus_and_pointer,
    ),
    (
        "u3_windows_move_resize_raise_and_close",
        windows_move_resize_raise_and_close,
    ),
    (
        "u3_a_toolkit_button_reaches_its_app",
        toolkit_button_reaches_its_app,
    ),
    (
        "u3_undo_restores_the_window_layout",
        undo_restores_the_window_layout,
    ),
    (
        "m9a_busybox_applets_match_the_linux_reference",
        busybox_cases_match_linux,
    ),
    (
        "m9b_bash_runs_scripts_like_linux",
        bash_runs_scripts_like_linux,
    ),
    (
        "m9b_make_runs_recipes_through_sh",
        make_runs_recipes_through_sh,
    ),
    (
        "m9b_git_works_on_a_local_repository",
        git_works_on_a_local_repository,
    ),
    (
        "m9b_gcc_make_builds_a_c_project",
        gcc_make_builds_a_c_project,
    ),
    ("m9c_threads_behave_like_linux", threads_behave_like_linux),
    ("m9c_signals_behave_like_linux", signals_behave_like_linux),
    (
        "m9d_terminals_behave_like_linux",
        terminals_behave_like_linux,
    ),
    ("m9d_nvim_edits_a_file_on_a_pty", nvim_edits_a_file_on_a_pty),
    ("m9d_less_pages_a_file_on_a_pty", less_pages_a_file_on_a_pty),
    ("m9d_htop_runs_on_a_pty", htop_runs_on_a_pty),
    (
        "u4_settings_change_roll_back_and_reset",
        settings_change_roll_back_and_reset,
    ),
    (
        "u4_files_workspace_snapshot_and_restore",
        files_workspace_snapshot_and_restore,
    ),
    (
        "u5_terminal_edits_builds_and_runs_htop",
        terminal_edits_builds_and_runs_htop,
    ),
    (
        "u5_proc_shows_processes_cpu_and_memory",
        proc_shows_processes,
    ),
    (
        "m13a_hardware_matches_the_machine",
        hardware_matches_the_machine,
    ),
    (
        "m13b_install_writes_a_disk_that_boots",
        install_writes_a_disk_that_boots,
    ),
    ("m12_upgrade_boot", upgrade_boot),
    ("m11_data_survives_a_reboot", data_survives_a_reboot),
    (
        "m11_sync_commits_what_changed_and_the_disk_matches",
        sync_commits_what_changed,
    ),
    (
        "m11_an_undo_restore_is_what_gets_committed",
        undo_restore_is_committed,
    ),
    (
        "m10_etc_writes_copy_up_into_cfg_and_cfg_diff_lists_them",
        etc_writes_copy_up_into_cfg,
    ),
    (
        "m10_symlinks_resolve_and_never_widen_a_capability",
        symlinks_resolve_and_never_widen_a_capability,
    ),
    (
        "m10_sessions_have_their_own_tmp_and_children_share_it",
        sessions_have_their_own_tmp,
    ),
    (
        "m10_caches_drop_and_devices_work",
        caches_drop_and_devices_work,
    ),
    ("m9a_fpu_state_is_per_thread", fpu_state_is_per_thread),
    (
        "m9a_linux_process_survives_undo_mid_computation",
        linux_process_survives_undo,
    ),
];

/// Run all tests, then the stack-overflow test, which ends the boot.
/// Tests run this boot (the filter may skip some), plus the last one.
static RAN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(1);

pub fn run() -> ! {
    let mut failed = 0;
    // `test=PREFIX` on the command line runs only the matching tests
    // (`cargo xtask run --tests --kernel-arg=test=m9b`).
    let only = arch::boot::cmdline()
        .split_whitespace()
        .find_map(|w| w.strip_prefix("test="));
    for (name, test) in TESTS {
        // `test=a,b`: any of the prefixes.
        if only.is_some_and(|p| !p.split(',').any(|q| name.starts_with(q))) {
            continue;
        }
        print!("test {name} ... ");
        RAN.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let t0 = arch::timer::now_ns();
        match test() {
            Ok(()) => println!("ok ({} ms)", (arch::timer::now_ns() - t0) / 1_000_000),
            Err(reason) => {
                println!("FAILED: {reason}");
                failed += 1;
            }
        }
    }
    if failed > 0 {
        println!(
            "jako: {failed} of {} tests FAILED",
            RAN.load(core::sync::atomic::Ordering::Relaxed)
        );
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
        println!(
            "jako: all {} tests passed",
            RAN.load(core::sync::atomic::Ordering::Relaxed)
        );
        crate::end_ok()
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
    // The root handle carries WRITE since M10 (what a path reaches decides
    // what can be written), but a directory itself can't be written.
    let e = probe(handles::ROOT, proc::CODE_BASE)?;
    ensure!(
        e == Errno::IsDir as u64,
        "write via ROOT returned {e}, expected IsDir"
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
    let expected = vfs::read_file("/defaults/etc/motd").ok_or("no /defaults/etc/motd")?;
    let r = run_wasm("/bin/cat.wasm /os/defaults/etc/motd")?;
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
    let r = run_wasm("/bin/analyze.wasm /os/bin/hello.wasm")?;
    let out = String::from_utf8_lossy(&r.output);
    print!("({} ms) ", r.ticks);
    ensure!(
        r.exit == ExitReason::Exited(0),
        "analyze ended with {:?}: {out:?}",
        r.exit
    );
    ensure!(
        out.starts_with("analyze: /os/bin/hello.wasm: ")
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
    use crate::namespace::{self, View};
    use crate::vfs::Node;
    use jako_abi::{Errno, FileKind, open_flags};
    vfs::reset_tmp();
    let root = namespace::root(namespace::BOOT_SESSION, View::Linux)
        .map_err(|e| alloc::format!("{e:?}"))?;
    let create = open_flags::CREATE | open_flags::WRITE;
    let f = vfs::open(root, "/tmp/x.txt", create).map_err(|e| alloc::format!("{e:?}"))?;
    ensure!(matches!(f, Node::Tmp(_)), "created {f:?} outside the tmpfs");
    ensure!(
        vfs::write(f, 0, b"hello") == Ok(5),
        "write to a tmpfs file failed"
    );
    let st = vfs::stat_path(root, "tmp/./x.txt", &mut ()).map_err(|e| alloc::format!("{e:?}"))?;
    ensure!(
        st.size == 5 && st.kind == FileKind::Regular && st.ino & vfs::TMP_INO_BIT != 0,
        "stat through the mount: {st:?}"
    );
    // The same file from the session's tmp directory, and the mount point.
    let tmp =
        Node::Tmp(vfs::session_tmp(namespace::BOOT_SESSION).map_err(|e| alloc::format!("{e:?}"))?);
    ensure!(
        vfs::resolve(tmp, "x.txt", &mut ()) == Ok(f),
        "lookup from the session tmp differs"
    );
    ensure!(
        vfs::resolve(root, "tmp", &mut ()) == Ok(tmp),
        "/tmp is not the session tmp"
    );
    // The image stays read-only; mount points can't be removed; `..` never
    // leaves a handle's directory, but `/..` is `/`.
    let checks: [(&str, Result<(), Errno>); 4] = [
        (
            "create in /bin",
            vfs::open(root, "bin/new", create).map(|_| ()),
        ),
        (
            "truncate /bin/busybox",
            vfs::open(root, "bin/busybox", open_flags::TRUNCATE).map(|_| ()),
        ),
        ("unlink /tmp", vfs::unlink(root, "tmp")),
        ("tmp/..", vfs::resolve(tmp, "..", &mut ()).map(|_| ())),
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
        vfs::resolve(root, "/../tmp/../tmp/x.txt", &mut ()) == Ok(f),
        "/.. is not / in a root walk"
    );
    ensure!(
        vfs::open(root, "tmp/x.txt", create | open_flags::EXCLUSIVE) == Err(Errno::Exist),
        "exclusive create of an existing file"
    );
    ensure!(
        vfs::unlink(root, "tmp/x.txt").is_ok()
            && vfs::stat_path(root, "tmp/x.txt", &mut ()) == Err(Errno::NoEnt),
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

// ---- M7 ------------------------------------------------------------------

/// M7 smoke test (the full measurement is `cargo xtask demo`): jdocs
/// sessions on the small corpus (`/docs` over virtio-blk) render the same
/// notes, with the same checksums and the same output, with speculation off
/// and on. With it on, level A prefetches pages that real reads then take,
/// and nothing is left behind.
fn jdocs_sessions_match_spec_off() -> TestResult {
    use crate::demo;
    use crate::spec;
    const SESSIONS: usize = 3;
    ensure!(crate::docs::get().is_some(), "no /docs disk attached");
    let result = with_scheduler(|| -> Result<_, String> {
        let text = demo::read_disk_file("/docs/sessions/real.txt").ok_or("no session script")?;
        let sessions = demo::parse_sessions(&String::from_utf8_lossy(&text));
        ensure!(
            sessions.len() >= SESSIONS,
            "only {} sessions",
            sessions.len()
        );
        let mut runs: [Vec<(Vec<u64>, Vec<u8>)>; 2] = [Vec::new(), Vec::new()];
        let mut served = 0;
        let mut prefetched = 0;
        for (i, on) in [false, true].into_iter().enumerate() {
            spec::set_enabled(on);
            spec::reset();
            for steps in sessions.iter().take(SESSIONS) {
                let r = demo::run_session(steps)?;
                ensure!(
                    r.exit == Some(ExitReason::Exited(0)) && r.marks.len() == steps.len() + 1,
                    "spec {on}: jdocs ended with {:?} after {} marks: {}",
                    r.exit,
                    r.marks.len(),
                    String::from_utf8_lossy(&r.output)
                );
                served += if on { r.spec.pages_served } else { 0 };
                prefetched += if on { r.spec.pages_prefetched } else { 0 };
                if let Some(run) = runs.get_mut(i) {
                    run.push((r.marks.iter().map(|m| m.value).collect(), r.output));
                }
            }
        }
        spec::wait_idle();
        spec::discard_all();
        let s = spec::stats();
        spec::set_enabled(true);
        Ok((runs, served, prefetched, s))
    });
    let (runs, served, prefetched, s) = result?;
    print!("({SESSIONS} sessions each; {prefetched} pages prefetched, {served} served) ");
    ensure!(
        runs[0] == runs[1],
        "spec=on rendered something else than spec=off"
    );
    ensure!(served > 0, "no page was served from speculation");
    ensure!(
        s.live_branches == 0 && s.pool_frames == 0 && arch::mm::speculative::stats().used == 0,
        "left behind: {} branches, {} pool frames",
        s.live_branches,
        s.pool_frames
    );
    Ok(())
}

// ---- M8 ------------------------------------------------------------------

use crate::desktop;
use crate::display::Screenshot;
use crate::undo;
use jako_abi::keys;

/// End the desktop: every user process, the undo ring, the pipes.
fn stop_desktop() {
    crate::input::set_desktop(false);
    undo::set_enabled(false);
    let deadline = proc::ticks() + 2000;
    while undo::pending() > 0 && proc::ticks() < deadline {
        proc::sleep_ticks(2);
    }
    for t in proc::user_threads() {
        let _ = proc::kill(t);
        let _ = proc::collect(t);
    }
    undo::reset();
    undo::set_verify(false);
    undo::set_screenshots(false);
    undo::set_budget(undo::DEFAULT_BUDGET);
    crate::pipe::reset();
    vfs::reset_tmp();
}

/// Wait until the desktop is quiet: no undo work, nothing in any pipe, no
/// user thread runnable, and no new frame for 40 ms.
fn settle() -> TestResult {
    let start = proc::ticks();
    let mut last = desktop::marks().0;
    let mut since = start;
    loop {
        proc::sleep_ticks(5);
        let now = proc::ticks();
        let m = desktop::marks().0;
        let quiet =
            undo::pending() == 0 && crate::pipe::buffered_named() == 0 && !proc::user_busy();
        if m != last || !quiet {
            last = m;
            since = now;
        } else if now - since >= 40 {
            return Ok(());
        }
        ensure!(
            now - start < 30_000,
            "the desktop did not settle within 30 s (undo pending {}, pipes {}, busy: {})",
            undo::pending(),
            crate::pipe::debug_buffered(),
            proc::busy_list()
        );
    }
}

/// A fresh desktop with verification on. Returns the pids of jwm, jsh and
/// jnote.
fn start_desktop() -> Result<[u64; 3], String> {
    start_desktop_with(None)
}

/// [`start_desktop`] with a theme.
fn start_desktop_with(theme: Option<&str>) -> Result<[u64; 3], String> {
    stop_desktop();
    undo::set_verify(true);
    let threads = desktop::start_with(theme).map_err(|e| alloc::format!("desktop: {e:?}"))?;
    let mut pids = [0u64; 3];
    for (p, t) in pids.iter_mut().zip(&threads) {
        *p = proc::pid_of(*t).ok_or("a desktop process vanished")?;
    }
    settle()?;
    Ok(pids)
}

/// Type one key (a step boundary) and wait for its effects.
fn press(code: u16) -> TestResult {
    crate::input::inject(code);
    settle()
}

fn screen() -> Result<Screenshot, String> {
    crate::display::capture().ok_or_else(|| String::from("no display"))
}

fn same_screen(got: &Screenshot, want: &Screenshot, what: &str) -> TestResult {
    ensure!(
        got.hash == want.hash,
        "{what}: {} of {} rows differ",
        got.differing_rows(want),
        want.rows.len()
    );
    Ok(())
}

fn note_file() -> Option<Vec<u8>> {
    let tmp = vfs::session_tmp(desktop::session()).ok()?;
    let node = vfs::resolve(vfs::Node::Tmp(tmp), "note.txt", &mut ()).ok()?;
    let size = vfs::stat(node, &mut ()).ok()?.size as usize;
    let mut buf = alloc::vec![0u8; size];
    let n = vfs::read(node, 0, &mut buf).ok()?;
    buf.truncate(n);
    Some(buf)
}

fn check_verified(r: &undo::Report, procs: usize) -> TestResult {
    let v = r.verify.as_ref().ok_or("no verification")?;
    ensure!(
        v.procs == procs && v.equal == procs && v.problems.is_empty(),
        "restored {} of {} byte-identical: {:?}",
        v.equal,
        v.procs,
        v.problems
    );
    ensure!(v.fs_equal, "the tmpfs differs from its step");
    Ok(())
}

/// M8a: three interacting processes (the compositor and two clients that
/// talk to it through pipes) change state over 9 steps.
fn checkpoints_restore_every_process() -> TestResult {
    with_scheduler(|| {
        let refs_before = arch::mm::referenced_frames();
        let r = m8a_session();
        stop_desktop();
        let refs_after = arch::mm::referenced_frames();
        r?;
        ensure!(
            refs_after == refs_before,
            "referenced frames {refs_before} -> {refs_after} after the slots dropped"
        );
        Ok(())
    })
}

fn m8a_session() -> TestResult {
    let [wm, sh, note] = start_desktop()?;
    // 1-4 type `echo`; 5 runs it (console output: leaves the machine);
    // 6 focuses the notepad; 7 types `q` (it saves the file); 8 focuses
    // the shell; 9 closes it (Escape).
    let steps = [
        u16::from(b'e'),
        u16::from(b'c'),
        u16::from(b'h'),
        u16::from(b'o'),
        keys::ENTER,
        keys::TAB,
        u16::from(b'q'),
        keys::TAB,
        keys::ESCAPE,
    ];
    // The screens after steps 4, 5 and 7, to compare after restores.
    let mut after = Vec::new();
    for (i, &k) in steps.iter().enumerate() {
        press(k)?;
        after.push(if [3, 4, 6].contains(&i) {
            Some(screen()?)
        } else {
            None
        });
    }
    let worst = undo::freeze_max_ns();
    let after = |i: usize| after.get(i).cloned().flatten().ok_or("no screen");
    ensure!(undo::steps() == 9, "steps: {}", undo::steps());
    ensure!(
        undo::depth() == undo::RING && undo::dropped() == 4,
        "ring {} deep, {} dropped",
        undo::depth(),
        undo::dropped()
    );
    ensure!(proc::thread_of(sh).is_none(), "the shell did not exit");
    let stats = undo::stats();
    print!("(per step KiB:");
    for s in &stats {
        print!(" {}", s.bytes() >> 10);
    }
    print!("; freeze max {} us) ", worst / 1000);
    ensure!(stats.len() == undo::RING, "stats for {} steps", stats.len());

    // Two steps back: before the second Tab. The shell had not exited yet.
    let want = undo::digests_of(2);
    ensure!(want.len() == 3, "step 8 holds {} processes", want.len());
    let (clock0, rng0, reseeds0) = (
        arch::timer::now_ns(),
        crate::rng::state(),
        crate::rng::reseeds(),
    );
    let r = undo::restore(2).map_err(|e| alloc::format!("restore 2: {e:?}"))?;
    undo::print_report(&r);
    check_verified(&r, 3)?;
    ensure!(r.to_step == 8 && r.depth_left == 3, "{r:?}");
    ensure!(
        r.came_back == alloc::vec![sh],
        "came back: {:?}",
        r.came_back
    );
    for pid in [wm, sh, note] {
        ensure!(proc::thread_of(pid).is_some(), "pid {pid} is not running");
    }
    ensure!(
        r.now_ns >= clock0 && arch::timer::now_ns() >= r.now_ns && r.now_ns > r.step_ns,
        "the clock went back"
    );
    ensure!(
        crate::rng::reseeds() == reseeds0 + 1 && crate::rng::state() != rng0,
        "the RNG was not reseeded"
    );
    ensure!(
        note_file().as_deref() == Some(b"q"),
        "note.txt at step 8: {:?}",
        note_file()
    );
    undo::post_event(keys::REDRAW);
    settle()?;
    same_screen(&screen()?, &after(6)?, "screen at step 8")?;

    // Three more: before the Enter that ran `echo`.
    let r = undo::restore(3).map_err(|e| alloc::format!("restore 3: {e:?}"))?;
    check_verified(&r, 3)?;
    ensure!(r.to_step == 5 && r.depth_left == 0, "{r:?}");
    let console: Vec<_> = r
        .not_undone
        .iter()
        .filter(|e| e.kind == undo::EffectKind::Console)
        .collect();
    ensure!(
        console.len() == 1 && console[0].pid == sh && console[0].bytes == 6,
        "not undone: {:?}",
        r.not_undone
    );
    ensure!(note_file().is_none(), "note.txt exists at step 5");
    undo::post_event(keys::REDRAW);
    settle()?;
    same_screen(&screen()?, &after(3)?, "screen at step 5")?;

    // The restored processes carry on: Enter runs `echo` again, and the
    // screen is the one the first run produced.
    press(keys::ENTER)?;
    same_screen(&screen()?, &after(4)?, "after Enter again")?;

    // A budget too small for any step keeps only the newest.
    undo::set_budget(1);
    press(u16::from(b'z'))?;
    ensure!(
        undo::depth() == 1 && undo::budget_dropped() > 0,
        "budget: {} deep, {} dropped",
        undo::depth(),
        undo::budget_dropped()
    );
    Ok(())
}

/// M8b: the notepad saves `/tmp/note.txt` on every key; going back k steps
/// gives the file of step k byte for byte.
fn files_match_their_step() -> TestResult {
    with_scheduler(|| {
        let r = m8b_session();
        stop_desktop();
        r
    })
}

fn m8b_session() -> TestResult {
    start_desktop()?;
    press(keys::TAB)?; // focus the notepad
    let typed = [
        u16::from(b'a'),
        u16::from(b'b'),
        keys::ENTER,
        u16::from(b'c'),
        keys::BACKSPACE,
    ];
    // The file before each key (the state its step restores).
    let mut before = Vec::new();
    for &k in &typed {
        before.push(note_file());
        press(k)?;
    }
    ensure!(
        note_file().as_deref() == Some(b"ab\n"),
        "note.txt: {:?}",
        note_file()
    );
    // Walk back through all five steps with the hotkey.
    for i in (0..typed.len()).rev() {
        let digest = undo::fs_digest_of(1).ok_or("no tmpfs digest")?;
        press(keys::UNDO)?;
        ensure!(
            note_file() == before[i],
            "after undo to step {}: {:?}, want {:?}",
            i + 2,
            note_file(),
            before[i]
        );
        ensure!(
            vfs::tmp_digest() == digest,
            "tmpfs digest differs at step {}",
            i + 2
        );
        let r = undo::last_report().ok_or("no report")?;
        check_verified(&r, 3)?;
    }
    ensure!(undo::depth() == 0, "steps left: {}", undo::depth());
    // The notepad carries on from the restored file.
    press(u16::from(b'z'))?;
    ensure!(
        note_file().as_deref() == Some(b"z"),
        "note.txt: {:?}",
        note_file()
    );
    Ok(())
}

/// M8c: after the hotkey, the screen (read back from the framebuffer)
/// equals the screen captured at that step, pixel for pixel, outside the
/// status bar with the clock.
fn hotkey_restores_the_screen() -> TestResult {
    with_scheduler(|| {
        let r = m8c_session();
        stop_desktop();
        r
    })
}

fn m8c_session() -> TestResult {
    m8c_session_with(None)
}

fn m8c_session_with(theme: Option<&str>) -> TestResult {
    start_desktop_with(theme)?;
    undo::set_screenshots(true);
    for k in [
        u16::from(b'l'),
        u16::from(b's'),
        keys::ENTER,
        keys::TAB,
        u16::from(b'x'),
    ] {
        press(k)?;
    }
    // The screens kept with each step, newest first.
    let kept: Vec<Screenshot> = (1..=undo::RING)
        .map(|k| undo::screen_of(k).ok_or("no screen kept"))
        .collect::<Result<_, _>>()?;
    let pixels = kept[0].pixels;
    for (i, want) in kept.iter().enumerate() {
        let now = screen()?;
        ensure!(
            now.hash != want.hash,
            "step {i}: nothing to restore on screen"
        );
        let frames = desktop::marks().0;
        press(keys::UNDO)?;
        ensure!(desktop::marks().0 > frames, "no frame after the hotkey");
        same_screen(&screen()?, want, &alloc::format!("{} step(s) back", i + 1))?;
    }
    print!("({pixels} pixels compared per screen) ");
    Ok(())
}

// ---- U1 ------------------------------------------------------------------

use jako_theme::{Color, Size, Theme};

/// The installed theme `name`, parsed the way the compositor parses it.
fn installed_theme(name: &str) -> Result<Theme, String> {
    let path = alloc::format!(
        "/{}/{name}/{}",
        jako_theme::THEMES_DIR,
        jako_theme::THEME_FILE
    );
    let bytes = vfs::read_file(&path).ok_or_else(|| alloc::format!("no {path}"))?;
    let (t, w) = Theme::parse(core::str::from_utf8(bytes).map_err(|_| "theme.toml is not UTF-8")?);
    ensure!(w.is_empty(), "{path}: {w:?}");
    Ok(t)
}

fn pixel(x: u32, y: u32) -> Result<u32, String> {
    crate::display::pixel(x, y).ok_or_else(|| String::from("no display"))
}

/// Check the screen against a theme's tokens at points no text touches:
/// the bar's top row, the desktop's first row between the windows, the
/// focused (first) window's title bar end, its border, and its body's
/// bottom right.
fn screen_matches(t: &Theme, what: &str) -> TestResult {
    let (w, h) = crate::display::size().ok_or("no display")?;
    let bar = t.px(Size::Bar);
    let pad = t.px(Size::Pad);
    let border = t.px(Size::Border);
    let win_w = (w - 3 * pad) / 2;
    let win_right = pad + win_w - 1;
    let checks = [
        ("bar", w / 2, 0, t.color(Color::Bar)),
        ("desktop", w / 2, bar, t.color(Color::Desktop)),
        (
            "focused title",
            win_right - border - 2,
            bar + pad + border + 1,
            t.color(Color::Accent),
        ),
        (
            "unfocused title",
            w - pad - border - 3,
            bar + pad + border + 1,
            t.color(Color::Title),
        ),
        ("border", pad, h - pad - 2, t.color(Color::Border)),
        (
            "body",
            win_right - border - 2,
            h - pad - border - 2,
            t.color(Color::Surface),
        ),
    ];
    for (name, x, y, want) in checks {
        let got = pixel(x, y)?;
        ensure!(
            got == want,
            "{what}: {name} at ({x}, {y}) is #{got:06x}, the theme says #{want:06x}"
        );
    }
    Ok(())
}

/// U1: the same compositor binary renders two themes; every checked
/// pixel comes from the theme file, and the screens differ.
fn two_themes_render_with_no_code_change() -> TestResult {
    with_scheduler(|| {
        let r = (|| {
            let mut hashes = Vec::new();
            for name in ["jako-dark", "jako-light"] {
                let t = installed_theme(name)?;
                ensure!(
                    t.slot("font/ui").is_some() && t.slot("font/mono").is_some(),
                    "{name} has no fonts"
                );
                start_desktop_with(Some(name))?;
                screen_matches(&t, name)?;
                hashes.push(screen()?.hash);
            }
            ensure!(hashes[0] != hashes[1], "both themes drew the same screen");
            // No theme argument: the default theme.
            start_desktop_with(None)?;
            screen_matches(&installed_theme(jako_theme::DEFAULT_THEME)?, "default")?;
            ensure!(screen()?.hash == hashes[0], "the default is not jako-dark");
            Ok(())
        })();
        stop_desktop();
        r
    })
}

/// U1: a theme with no tokens and no assets, and a theme that is not
/// installed at all, both render from the defaults and fallbacks.
fn theme_without_assets_renders_from_fallbacks() -> TestResult {
    with_scheduler(|| {
        let r = (|| {
            let t = installed_theme("fallback")?;
            ensure!(t.slots.is_empty(), "the fallback theme has assets");
            ensure!(
                Color::ALL.iter().all(|c| t.color(*c) == c.default_value())
                    && Size::ALL.iter().all(|z| t.size(*z) == z.default_value()),
                "the fallback theme sets tokens"
            );
            start_desktop_with(Some("fallback"))?;
            screen_matches(&Theme::default(), "fallback")?;
            // The fallback font draws: the shell's banner is on screen.
            let fallback = screen()?.hash;
            start_desktop_with(Some("not-installed"))?;
            screen_matches(&Theme::default(), "not installed")?;
            ensure!(
                screen()?.hash == fallback,
                "a missing theme differs from the empty one"
            );
            ensure!(
                matches!(
                    desktop::start_with(Some("../etc")),
                    Err(desktop::DesktopError::Theme)
                ),
                "a theme name with a path was accepted"
            );
            Ok(())
        })();
        stop_desktop();
        r
    })
}

/// U1: the M8c pixel test, under the light theme.
fn hotkey_restores_the_light_theme() -> TestResult {
    with_scheduler(|| {
        let r = m8c_session_with(Some("jako-light"));
        stop_desktop();
        r
    })
}

// ---- M9a -----------------------------------------------------------------

/// The static Linux busybox `cargo xtask` puts in the initramfs.
const BUSYBOX: &str = "/bin/busybox";

/// A floating-point loop in busybox awk: 30 000 terms of the harmonic
/// series, summed in order (the same sum Python computes in doubles).
const HARMONIC: (&str, &str) = (
    "awk BEGIN{s=0;for(i=1;i<=30000;i++)s+=1/i;printf(\"%.12f\\n\",s)}",
    "10.886184992120\n",
);
/// The same, 300 000 terms: long enough to checkpoint it mid-loop.
const HARMONIC_LONG: (&str, &str) = (
    "awk BEGIN{s=0;for(i=1;i<=300000;i++)s+=1/i;printf(\"%.12f\\n\",s)}",
    "13.188755085206\n",
);

fn spawn_busybox(args: &str) -> Result<ThreadId, String> {
    proc::spawn_program(BUSYBOX, args, Class::Normal)
        .map_err(|e| alloc::format!("spawn busybox {args}: {e:?}"))
}

/// The exit status a Linux parent would see (128 + N for signal N).
fn exit_status(r: ExitReason) -> Option<u64> {
    match r {
        ExitReason::Exited(c) => Some(c),
        ExitReason::Signaled(s) => Some(128 + s),
        _ => None,
    }
}

/// Wait for a Linux process; return how it ended and its console output.
fn finish_linux(id: ThreadId, args: &str) -> Result<(ExitReason, Vec<u8>), String> {
    finish_linux_counted(id, args).map(|(r, out, _)| (r, out))
}

/// [`finish_linux`], also returning how often it was dispatched.
/// [`finish_linux`], also returning how often it was dispatched. Follows
/// the process by pid: `execve` moves it to a new thread (M9b).
fn finish_linux_counted(id: ThreadId, args: &str) -> Result<(ExitReason, Vec<u8>, u64), String> {
    let pid = proc::pid_of(id).ok_or_else(|| alloc::format!("`{args}` vanished"))?;
    let deadline = proc::ticks() + 120_000;
    let mut reason = None;
    let mut thread = id;
    while proc::ticks() < deadline {
        let Some(t) = proc::thread_of_any(pid) else {
            break;
        };
        thread = t;
        if let Some(Some((r, _))) = proc::with_process(t, |p| p.exit) {
            reason = Some(r);
            break;
        }
        proc::sleep_ticks(5);
    }
    let (output, dispatches) = stop_and_collect(thread)
        .map(|p| (p.output, p.dispatches))
        .unwrap_or_default();
    let reason = reason.ok_or_else(|| alloc::format!("`{args}` did not exit within 120 s"))?;
    Ok((reason, output, dispatches))
}

fn shorten(s: &str) -> String {
    let mut out: String = s.chars().take(160).collect();
    if out.len() < s.len() {
        out.push_str("...");
    }
    out
}

/// M9a: every case of `/etc/m9a/cases.txt` runs the unmodified static musl
/// busybox, and its output and exit status equal the Linux reference
/// byte for byte (`cargo xtask m9a-reference` checks the expectations on
/// a Linux host).
fn busybox_cases_match_linux() -> TestResult {
    let text =
        vfs::read_file("/defaults/etc/m9a/cases.txt").ok_or("no /defaults/etc/m9a/cases.txt")?;
    let text = core::str::from_utf8(text).map_err(|_| "cases.txt is not UTF-8")?;
    let cases = jako_linux::cases::parse(text)
        .map_err(|e| alloc::format!("cases.txt:{}: {}", e.line, e.what))?;
    ensure!(
        vfs::read_file("/linux/usr/bin/busybox").is_some(),
        "no busybox in the image's Linux userland"
    );
    with_scheduler(|| {
        vfs::reset_tmp();
        let mut failed = Vec::new();
        for c in &cases {
            let (reason, out) = finish_linux(spawn_busybox(c.args)?, c.args)?;
            if exit_status(reason) != Some(c.status) || out != c.output.as_bytes() {
                failed.push(alloc::format!(
                    "line {} `{}`: {reason:?} (want status {}), output {:?} (want {:?})",
                    c.line,
                    c.args,
                    c.status,
                    shorten(&String::from_utf8_lossy(&out)),
                    shorten(&c.output),
                ));
            }
        }
        vfs::reset_tmp();
        print!("({} cases) ", cases.len());
        ensure!(
            failed.is_empty(),
            "{} of {} cases differ:\n  {}",
            failed.len(),
            cases.len(),
            failed.join("\n  ")
        );
        Ok(())
    })
}

/// M9a: three Linux processes run SSE floating point at once (preempted
/// against each other on one CPU), and each gets exactly the sum it would
/// get alone: FPU/SSE state is saved and restored per thread.
fn fpu_state_is_per_thread() -> TestResult {
    with_scheduler(|| {
        let ids = (0..3)
            .map(|_| spawn_busybox(HARMONIC.0))
            .collect::<Result<Vec<_>, _>>()?;
        let mut dispatches = 0;
        let mut wrong = Vec::new();
        // Collect every process before judging, so none outlives the test.
        for id in ids {
            let (reason, out, d) = finish_linux_counted(id, HARMONIC.0)?;
            dispatches += d;
            if reason != ExitReason::Exited(0) || out != HARMONIC.1.as_bytes() {
                wrong.push(alloc::format!(
                    "{reason:?} {:?}",
                    String::from_utf8_lossy(&out)
                ));
            }
        }
        print!("(3 processes, {dispatches} dispatches) ");
        ensure!(wrong.is_empty(), "awk runs went wrong: {wrong:?}");
        Ok(())
    })
}

/// M9a with M8: a Linux process is checkpointed in the middle of its
/// floating-point loop, runs to the end, and is then restored to the step.
/// Restored byte-identical (memory, registers including the FPU/SSE state
/// and FS base, handles), it runs to the end again and prints the same sum.
fn linux_process_survives_undo() -> TestResult {
    with_scheduler(|| {
        let r = linux_undo_session();
        for t in proc::user_threads() {
            let _ = proc::kill(t);
            let _ = proc::collect(t);
        }
        undo::reset();
        undo::set_verify(false);
        r
    })
}

fn linux_undo_session() -> TestResult {
    undo::reset();
    undo::set_verify(true);
    let id = spawn_busybox(HARMONIC_LONG.0)?;
    let pid = proc::pid_of(id).ok_or("no pid")?;
    // Let it get into the loop: 10 ms after it first ran. (With a CPU to
    // itself it is never preempted, so count time, not dispatches.)
    let deadline = proc::ticks() + 10_000;
    while proc::with_process(id, |p| p.first_dispatch_tick.is_none()) == Some(true)
        && proc::ticks() < deadline
    {
        proc::sleep_ticks(1);
    }
    proc::sleep_ticks(10);
    ensure!(
        proc::with_process(id, |p| p.exit.is_none()) == Some(true),
        "awk finished before the checkpoint"
    );
    undo::checkpoint().map_err(|e| alloc::format!("checkpoint: {e:?}"))?;
    let (reason, out) = finish_linux(id, HARMONIC_LONG.0)?;
    ensure!(
        reason == ExitReason::Exited(0) && out == HARMONIC_LONG.1.as_bytes(),
        "first run: {reason:?}, {:?}",
        String::from_utf8_lossy(&out)
    );
    let r = undo::restore(1).map_err(|e| alloc::format!("restore: {e:?}"))?;
    check_verified(&r, 1)?;
    ensure!(r.came_back == [pid], "came back: {:?}", r.came_back);
    let again = proc::thread_of(pid).ok_or("the restored process has no thread")?;
    let (reason, out) = finish_linux(again, HARMONIC_LONG.0)?;
    ensure!(
        reason == ExitReason::Exited(0) && out == HARMONIC_LONG.1.as_bytes(),
        "after the restore: {reason:?}, {:?}",
        String::from_utf8_lossy(&out)
    );
    Ok(())
}

// ---- M10 -----------------------------------------------------------------

/// Run busybox with `args` in `session`; its exit status and output.
fn busybox_in(session: u32, args: &str) -> Result<(u64, String), String> {
    let t = proc::spawn_program_in(BUSYBOX, args, Class::Normal, session)
        .map_err(|e| alloc::format!("spawn busybox {args}: {e:?}"))?;
    let (reason, out) = finish_linux(t, args)?;
    let status =
        exit_status(reason).ok_or_else(|| alloc::format!("`{args}` ended with {reason:?}"))?;
    Ok((status, String::from_utf8_lossy(&out).into_owned()))
}

/// Busybox must succeed with exactly `want` on its output.
fn expect_bb(session: u32, args: &str, want: &str) -> TestResult {
    let (status, out) = busybox_in(session, args)?;
    ensure!(
        status == 0 && out == want,
        "`{args}`: status {status}, output {out:?}, want {want:?}"
    );
    Ok(())
}

/// U5 (ADR-0049): the synthetic `/proc` is enough for `ps` and `top`.
/// A sleeping process shows up with its command line; `/proc/self`
/// is the reader; the system-wide files parse.
fn proc_shows_processes() -> TestResult {
    let s = crate::namespace::BOOT_SESSION;
    with_scheduler(|| {
        let sleeper = proc::spawn_program_in(BUSYBOX, "sleep 30", Class::Normal, s)
            .map_err(|e| alloc::format!("spawn sleep: {e:?}"))?;
        let pid = proc::pid_of(sleeper).ok_or("the sleeper has no pid")?;
        let r = (|| {
            let (st, out) = busybox_in(s, "cat /proc/self/stat")?;
            let fields: Vec<&str> = out.split(' ').collect();
            ensure!(
                st == 0 && fields.len() == 52 && fields.get(1) == Some(&"(busybox)"),
                "/proc/self/stat: {out:?}"
            );
            let (_, out) = busybox_in(s, &alloc::format!("cat /proc/{pid}/cmdline"))?;
            ensure!(
                out == "/bin/busybox\0sleep\x0030\0",
                "/proc/{pid}/cmdline: {out:?}"
            );
            let (_, out) = busybox_in(s, &alloc::format!("cat /proc/{pid}/status"))?;
            ensure!(
                out.contains("State:\tS (sleeping)")
                    && out.contains(&alloc::format!("Pid:\t{pid}\n")),
                "/proc/{pid}/status: {out:?}"
            );
            let (_, out) = busybox_in(s, "ls /proc")?;
            ensure!(
                out.lines().any(|l| l == "self")
                    && out.lines().any(|l| l == alloc::format!("{pid}")),
                "ls /proc: {out:?}"
            );
            let (st, out) = busybox_in(s, "ps")?;
            ensure!(
                st == 0 && out.lines().any(|l| l.contains("sleep 30")),
                "ps: status {st}, {out:?}"
            );
            let (_, out) = busybox_in(s, "cat /proc/meminfo")?;
            let total = out
                .lines()
                .find_map(|l| l.strip_prefix("MemTotal:"))
                .and_then(|v| v.trim().strip_suffix(" kB"))
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            ensure!(total > 64 * 1024, "/proc/meminfo: {out:?}");
            let (st, out) = busybox_in(s, "top -b -n 1")?;
            ensure!(
                st == 0 && out.contains("Mem:") && out.contains("sleep 30"),
                "top: status {st}, {out:?}"
            );
            let (_, out) = busybox_in(s, "cat /proc/uptime /proc/loadavg")?;
            ensure!(out.lines().count() == 2, "uptime and loadavg: {out:?}");
            Ok(())
        })();
        let _ = proc::kill(sleeper);
        r
    })
}

/// M13a (`cargo xtask test-hw`): the machine is what QEMU was told to
/// build. `hw.expect=a+b+...` lists what must hold: `x2apic` or `xapic`,
/// `cpus=N`, `disk=KIND` (a disk on that bus, whose first sector reads),
/// `ps2=0|1` (the FADT's 8042 flag), `usb-kbd` and `usb-mouse` (HID
/// devices enumerated), `s5` (power-off values found), `reset` (the FADT
/// has a reset register). Without `hw.expect` it only prints the report.
/// M13b: on the live installer's boot (`jako.install`), install to the
/// one empty disk and check its layout; on a boot of the installed disk,
/// check that it is the boot disk running generation 1 with `/data` on
/// its own JakoFS partition. `cargo xtask test-install` runs both.
fn install_writes_a_disk_that_boots() -> TestResult {
    if crate::install::live() {
        let list = crate::install::list();
        println!("m13b: disks:\n{}", list.trim_end());
        let empty: Vec<_> = crate::install::targets()
            .into_iter()
            .filter(|t| t.holds == "empty" && !t.in_use)
            .collect();
        ensure!(empty.len() == 1, "{} empty disks, not 1", empty.len());
        let disk = empty[0].disk;
        ensure!(
            !crate::data::attached(),
            "the live system took a disk for /data"
        );
        let cmd = crate::install::installed_cmdline(arch::boot::cmdline());
        ensure!(
            !cmd.contains("jako.install") && !cmd.contains("install."),
            "installed command line: {cmd}"
        );
        let mut steps = 0;
        with_scheduler(|| {
            crate::install::run(disk, &mut |s| {
                steps += 1;
                println!("m13b: {s}");
            })
        })?;
        ensure!(steps >= 6, "{steps} steps");
        let layout = crate::bootdisk::probe(disk).ok_or("no boot disk layout after install")?;
        let data = layout.data.ok_or("no JakoFS partition")?;
        ensure!(
            (data.last + 1) * 512 + (1 << 20) + 34 * 512 >= crate::blk::capacity(disk).unwrap_or(0),
            "the data partition does not take the rest of the disk"
        );
        ensure!(
            crate::install::targets()[disk].holds == "Jako",
            "the disk does not read as Jako"
        );
        println!("m13b: installed on disk {disk}: {cmd}");
        Ok(())
    } else {
        ensure!(crate::bootdisk::attached(), "not booted from a boot disk");
        ensure!(
            crate::bootdisk::current() == Some(1),
            "generation {:?}",
            crate::bootdisk::current()
        );
        ensure!(crate::data::attached(), "no /data");
        ensure!(
            crate::data::disk() == crate::bootdisk::disk(),
            "/data is not on the boot disk"
        );
        let (default, slots) =
            crate::bootdisk::generations().map_err(|e| alloc::format!("{e:?}"))?;
        ensure!(
            default == 1 && slots[0].is_some(),
            "limine.conf: default {default}"
        );
        println!("m13b: installed system running generation 1");
        Ok(())
    }
}

fn hardware_matches_the_machine() -> TestResult {
    let report = crate::hw::report();
    for l in report.lines() {
        print!("\n  {l}");
    }
    print!("\n  ");
    let Some(expect) = arch::boot::cmdline()
        .split_whitespace()
        .take_while(|w| *w != "--")
        .find_map(|w| w.strip_prefix("hw.expect="))
    else {
        return Ok(());
    };
    let usb = crate::usb::devices();
    for want in expect.split('+') {
        let ok = match want.split_once('=') {
            None => match want {
                "x2apic" => arch::smp::x2apic(),
                "xapic" => !arch::smp::x2apic(),
                "usb-kbd" => usb.iter().any(|d| d.1 == "keyboard"),
                "usb-mouse" => usb.iter().any(|d| d.1 == "mouse"),
                "s5" => arch::power::s5().is_some(),
                "reset" => arch::acpi::fadt().and_then(|f| f.reset).is_some(),
                _ => return Err(alloc::format!("unknown expectation `{want}`")),
            },
            Some(("cpus", n)) => n.parse() == Ok(arch::smp::cpu_count()),
            Some(("ps2", v)) => (v == "1") == crate::hw::i8042(),
            Some(("disk", kind)) => {
                let disks = crate::hw::disks();
                let Some(i) = disks.iter().position(|d| d.0 == kind) else {
                    return Err(alloc::format!("no {kind} disk: {disks:?}"));
                };
                let page = arch::mm::dma::DmaBuf::new(1).ok_or("no memory")?;
                crate::blk::sectors(i, false, 0, &page, 512)
                    .map_err(|e| alloc::format!("reading {kind} disk {i}: {e:?}"))?;
                true
            }
            _ => return Err(alloc::format!("unknown expectation `{want}`")),
        };
        ensure!(ok, "expected `{want}`; the machine has:\n{report}");
    }
    Ok(())
}

/// Write `data` to `path` in the tmpfs (from its root).
fn put_tmp(path: &str, data: &[u8]) -> TestResult {
    use jako_abi::open_flags as f;
    let n = vfs::open(
        vfs::Node::Tmp(jako_fs::Ino::ROOT),
        path,
        f::CREATE | f::WRITE | f::TRUNCATE,
    )
    .map_err(|e| alloc::format!("{path}: {e:?}"))?;
    vfs::write(n, 0, data).map_err(|e| alloc::format!("{path}: {e:?}"))?;
    Ok(())
}

/// M10: a Linux program writing `/etc/motd` leaves the OS image untouched
/// and creates `/cfg/system/etc/motd`; `cfg diff` (the same text the
/// native `cfg diff` gets through `CFG_DIFF`) lists exactly that file.
/// Removing an image file leaves a whiteout, and adding one is an addition.
fn etc_writes_copy_up_into_cfg() -> TestResult {
    let s = crate::namespace::BOOT_SESSION;
    with_scheduler(|| {
        vfs::reset_tmp();
        let r = (|| {
            let image = vfs::read_file("/defaults/etc/motd").ok_or("no motd in the image")?;
            let original = String::from_utf8_lossy(image).into_owned();
            ensure!(
                vfs::cfg_diff_text().as_deref() == Ok(""),
                "a fresh boot has changes: {:?}",
                vfs::cfg_diff_text()
            );
            expect_bb(s, "cat /etc/motd", &original)?;
            let sid = vfs::session_tmp(s).map_err(|e| alloc::format!("{e:?}"))?;
            let _ = sid;
            put_tmp(
                &alloc::format!("scratch/session/{s}/tmp/motd.new"),
                b"welcome to jako\n",
            )?;
            expect_bb(s, "cp /tmp/motd.new /etc/motd", "")?;
            expect_bb(s, "cat /etc/motd", "welcome to jako\n")?;
            ensure!(
                vfs::read_file("/defaults/etc/motd") == Some(image),
                "the image changed"
            );
            let copied = vfs::stat_path(
                vfs::Node::Tmp(jako_fs::Ino::ROOT),
                "cfg/system/etc/motd",
                &mut (),
            )
            .map_err(|e| alloc::format!("no /cfg/system/etc/motd: {e:?}"))?;
            ensure!(copied.size == 16, "the copy has {} bytes", copied.size);
            let diff = vfs::cfg_diff_text().map_err(|e| alloc::format!("{e:?}"))?;
            ensure!(diff == "M motd\n", "cfg diff: {diff:?}");
            // Remove an image file, add a directory and a file.
            expect_bb(s, "rm /etc/m9a/dups.txt", "")?;
            let (status, _) = busybox_in(s, "cat /etc/m9a/dups.txt")?;
            ensure!(status != 0, "a removed file is still readable");
            ensure!(
                vfs::read_file("/defaults/etc/m9a/dups.txt").is_some(),
                "rm reached the image"
            );
            expect_bb(s, "mkdir /etc/app", "")?;
            expect_bb(s, "cp /tmp/motd.new /etc/app/app.conf", "")?;
            let diff = vfs::cfg_diff_text().map_err(|e| alloc::format!("{e:?}"))?;
            ensure!(
                diff == "A app/\nA app/app.conf\nD m9a/dups.txt\nM motd\n",
                "cfg diff: {diff:?}"
            );
            // The merged listing hides the whiteout.
            let (_, ls) = busybox_in(s, "ls /etc/m9a")?;
            ensure!(
                !ls.contains("dups") && !ls.contains(".wh."),
                "ls /etc/m9a: {ls:?}"
            );
            Ok(())
        })();
        vfs::reset_tmp();
        r
    })
}

/// M10: links in the writable domains resolve for Linux programs; an
/// absolute link restarts at the namespace root; but no link widens a
/// handle: walks from a directory handle can't climb out of it.
fn symlinks_resolve_and_never_widen_a_capability() -> TestResult {
    use crate::vfs::Node;
    use jako_abi::Errno;
    let s = crate::namespace::BOOT_SESSION;
    with_scheduler(|| {
        vfs::reset_tmp();
        let r = (|| {
            let motd =
                String::from_utf8_lossy(vfs::read_file("/defaults/etc/motd").ok_or("no motd")?)
                    .into_owned();
            expect_bb(s, "ln -s /etc/motd /tmp/abs", "")?;
            expect_bb(s, "ln -s ../../../../etc/motd /tmp/rel", "")?;
            expect_bb(s, "cat /tmp/abs", &motd)?;
            expect_bb(s, "cat /tmp/rel", &motd)?;
            expect_bb(s, "readlink /tmp/abs", "/etc/motd\n")?;
            expect_bb(s, "ln -s loop /tmp/loop", "")?;
            let (status, out) = busybox_in(s, "cat /tmp/loop")?;
            ensure!(
                status != 0 && out.contains("link loop"),
                "a link loop: {status} {out:?}"
            );
            expect_bb(s, "rm /tmp/abs", "")?;
            expect_bb(s, "cat /etc/motd", &motd)?;
            // The session's tmp as a directory handle (what a native
            // program's tmp handle is): no link leaves it.
            let tmp = Node::Tmp(vfs::session_tmp(s).map_err(|e| alloc::format!("{e:?}"))?);
            vfs::symlink(tmp, "up", "..").map_err(|e| alloc::format!("{e:?}"))?;
            vfs::symlink(tmp, "root", "/").map_err(|e| alloc::format!("{e:?}"))?;
            for path in ["up", "up/x", "root", "root/etc", "rel", "loop/x"] {
                let got = vfs::resolve(tmp, path, &mut ());
                ensure!(
                    matches!(got, Err(Errno::NotCapable | Errno::Loop)),
                    "{path} from a tmp handle: {got:?}"
                );
            }
            ensure!(
                vfs::resolve_nofollow(tmp, "up").is_ok(),
                "a link itself is not followed without asking"
            );
            Ok(())
        })();
        vfs::reset_tmp();
        r
    })
}

/// M10: two sessions see different `/tmp`s; a child started in its
/// parent's session sees the parent's; ending a session removes its
/// scratch scope.
fn sessions_have_their_own_tmp() -> TestResult {
    with_scheduler(|| {
        vfs::reset_tmp();
        let r = (|| {
            let a = crate::namespace::new_session();
            let b = crate::namespace::new_session();
            expect_bb(a, "cp /etc/motd /tmp/from-a", "")?;
            expect_bb(a, "ls /tmp", "from-a\n")?;
            expect_bb(b, "ls /tmp", "")?;
            expect_bb(b, "cp /etc/motd /tmp/from-b", "")?;
            expect_bb(a, "ls /tmp", "from-a\n")?;
            // A "parent" in session a; its child joins the parent's session.
            let parent = proc::spawn_program_in(BUSYBOX, "sleep 1", Class::Normal, a)
                .map_err(|e| alloc::format!("{e:?}"))?;
            let inherited = proc::session_of(parent).ok_or("the parent vanished")?;
            let _ = finish_linux(parent, "sleep 1")?;
            ensure!(inherited == a, "the parent is in session {inherited}");
            expect_bb(inherited, "ls /tmp", "from-a\n")?;
            vfs::end_session(a).map_err(|e| alloc::format!("{e:?}"))?;
            ensure!(
                vfs::stat_path(
                    vfs::Node::Tmp(jako_fs::Ino::ROOT),
                    &alloc::format!("scratch/session/{a}"),
                    &mut ()
                )
                .is_err(),
                "session {a}'s scratch survived its end"
            );
            expect_bb(b, "ls /tmp", "from-b\n")?;
            Ok(())
        })();
        vfs::reset_tmp();
        r
    })
}

/// M10: `/scratch/cache` (Linux `/var/cache`) is dropped under memory
/// pressure while `/data` (`/var/lib`) is kept; `/dev` works.
fn caches_drop_and_devices_work() -> TestResult {
    let s = crate::namespace::BOOT_SESSION;
    with_scheduler(|| {
        vfs::reset_tmp();
        let r = (|| {
            expect_bb(s, "cp /etc/motd /var/cache/c", "")?;
            expect_bb(s, "cp /etc/motd /var/lib/l", "")?;
            ensure!(vfs::drop_caches() > 0, "nothing was dropped");
            expect_bb(s, "ls /var/cache", "")?;
            expect_bb(s, "ls /var/lib", "l\n")?;
            expect_bb(s, "ls /dev", "null\nrandom\nurandom\nzero\n")?;
            expect_bb(s, "cat /dev/null", "")?;
            ensure!(
                vfs::write(vfs::Node::Dev(vfs::Dev::Null), 0, b"gone") == Ok(4),
                "/dev/null refused a write"
            );
            expect_bb(s, "head -c 4 /dev/zero", "\0\0\0\0")?;
            let (status, out) = busybox_in(s, "head -c 16 /dev/urandom")?;
            ensure!(
                status == 0 && out.len() >= 8,
                "urandom: {status} {} bytes",
                out.len()
            );
            Ok(())
        })();
        vfs::reset_tmp();
        r
    })
}

// ---- M9b -----------------------------------------------------------------

/// Run M9b case `case` (`/etc/m9b/<case>.sh` through `run.sh`) with the
/// host's bash in a new session, and compare its output (its own and its
/// children's) and exit status with the host reference built into the
/// image. Afterwards no process of the session may be left.
fn m9b_case(case: &str) -> TestResult {
    linux_case(
        "/bin/bash",
        &alloc::format!("/etc/m9b/run.sh {case}"),
        &alloc::format!("/defaults/etc/m9b/expected/{case}"),
    )
}

/// Run `program` with `args` in a new session and compare its output and
/// exit status with `<expected>.out` and `<expected>.status`, which the
/// host made. Afterwards no process of the session may be left.
fn linux_case(program: &str, args: &str, expected: &str) -> TestResult {
    let want_out = vfs::read_file(&alloc::format!("{expected}.out"))
        .ok_or("no reference output in the image (the host lacks a tool?)")?;
    let want_status: u64 = vfs::read_file(&alloc::format!("{expected}.status"))
        .and_then(|b| core::str::from_utf8(b).ok()?.trim().parse().ok())
        .ok_or("no reference status")?;
    with_scheduler(|| {
        vfs::reset_tmp();
        let session = crate::namespace::new_session();
        let t = proc::spawn_program_in(program, args, Class::Normal, session)
            .map_err(|e| alloc::format!("spawn {program}: {e:?}"))?;
        let r = finish_linux_counted(t, args);
        if r.is_err() {
            proc::debug_dump();
            crate::pipe::debug_dump();
        }
        proc::reap_orphans();
        let mut left = 0;
        proc::for_each_process(|p| {
            if p.session == session {
                left += 1;
            }
        });
        let (reason, out, _) = r?;
        let status =
            exit_status(reason).ok_or_else(|| alloc::format!("{program} ended with {reason:?}"))?;
        let out = String::from_utf8_lossy(&out).into_owned();
        let want = String::from_utf8_lossy(want_out);
        if out != want || status != want_status {
            let (got_lines, want_lines): (Vec<&str>, Vec<&str>) =
                (out.lines().collect(), want.lines().collect());
            let first = got_lines
                .iter()
                .zip(&want_lines)
                .position(|(a, b)| a != b)
                .unwrap_or(got_lines.len().min(want_lines.len()));
            return Err(alloc::format!(
                "status {status} (want {want_status}); first difference at line {}: got {:?}, want {:?}\n--- got:\n{out}",
                first + 1,
                got_lines.get(first),
                want_lines.get(first)
            ));
        }
        ensure!(
            left == 0,
            "{left} process(es) of the session were left behind"
        );
        print!("({} lines) ", want_lines_of(&want));
        vfs::reset_tmp();
        Ok(())
    })
}

/// M9c: POSIX threads (mutexes, condition variables, thread-local
/// storage, joining and detaching) behave as on Linux.
fn threads_behave_like_linux() -> TestResult {
    linux_case(
        "/usr/bin/m9c-threads",
        "",
        "/defaults/etc/m9c/expected/threads",
    )
}

/// M9c: signal handlers, masks, `SIGCHLD`, default actions, `alarm`,
/// `EINTR`, `SA_RESTART` and the alternate stack behave as on Linux.
fn signals_behave_like_linux() -> TestResult {
    linux_case(
        "/usr/bin/m9c-signals",
        "",
        "/defaults/etc/m9c/expected/signals",
    )
}

/// M9d: a pty's line discipline (lines, echo, editing, raw mode, end of
/// file, window size, ^C), job control (^Z, `SIGCONT`, `SIGSTOP`, `wait4`
/// with `WUNTRACED`/`WCONTINUED`), and `poll`, `select`, `epoll` and
/// `eventfd` behave as on Linux.
fn terminals_behave_like_linux() -> TestResult {
    linux_case("/usr/bin/m9d-tty", "", "/defaults/etc/m9d/expected/tty")
}

/// M9d: run screen case `case` (an interactive program typed at through
/// `ptyrun`, see `xtask::userland::M9D_SCREENS`) when the image has its
/// program; the arguments must be those xtask used for the reference.
fn screen_case(case: &str, args: &str) -> TestResult {
    let expected = alloc::format!("/defaults/etc/m9d/expected/screen-{case}");
    if vfs::read_file(&alloc::format!("{expected}.out")).is_none() {
        print!("(skipped: the host has no {case}, so the image doesn't) ");
        return Ok(());
    }
    linux_case("/usr/bin/m9d-ptyrun", args, &expected)
}

/// M9d: nvim edits a file on a pty: insert, a new line with a tab, delete
/// a line, write and quit.
fn nvim_edits_a_file_on_a_pty() -> TestResult {
    screen_case(
        "nvim",
        r"-o /tmp/m9d-nvim.txt ihello\x20from\x20nvim\e~ofirst\x09tab\e~ggdd~:wq\x20/tmp/m9d-nvim.txt\r /usr/bin/nvim --clean -n -i NONE",
    )
}

/// M9d: less pages through a file: end, start, a search, quit.
fn less_pages_a_file_on_a_pty() -> TestResult {
    screen_case("less", r"~G~g~/epoll\r~q /usr/bin/less /etc/m9d/tty.c")
}

/// M9d: htop starts, draws, and quits on `q`.
fn htop_runs_on_a_pty() -> TestResult {
    screen_case("htop", "~~~q /usr/bin/htop")
}

fn want_lines_of(s: &str) -> usize {
    s.lines().count()
}

/// M9b: the host's dynamically linked bash runs scripts on Jako exactly as
/// on Linux, with busybox for the other programs: fork, execve, pipes,
/// redirections, here-documents, subshells, `wait`.
fn bash_runs_scripts_like_linux() -> TestResult {
    m9b_case("bash-basics")?;
    m9b_case("bash-pipes")
}

/// M9b: GNU make runs its rules through `/bin/sh` (bash).
fn make_runs_recipes_through_sh() -> TestResult {
    m9b_case("make-basic")
}

/// M9b: GNU make builds a two-file C project with the host's gcc (cc1, as,
/// collect2, ld), the program runs, and the object files and the program
/// are bit-identical to the host's build. The toolchain is about 70 MB, so
/// only `cargo xtask m9b-gcc` builds an image with it; other images skip.
fn gcc_make_builds_a_c_project() -> TestResult {
    if vfs::read_file("/defaults/etc/m9b/expected/gcc-make.out").is_none() {
        print!("(skipped: no toolchain in this image; `cargo xtask m9b-gcc` runs it) ");
        return Ok(());
    }
    m9b_case("gcc-make")
}

/// M9b: git creates a repository, commits, branches and merges; every hash
/// equals the one git computes on Linux.
fn git_works_on_a_local_repository() -> TestResult {
    m9b_case("git-basic")
}

// ---- M11 -----------------------------------------------------------------

fn tmp_root() -> vfs::Node {
    vfs::Node::Tmp(jako_fs::Ino::ROOT)
}

fn read_tmp(path: &str) -> Option<Vec<u8>> {
    let n = vfs::resolve(tmp_root(), path, &mut ()).ok()?;
    let size = vfs::stat(n, &mut ()).ok()?.size as usize;
    let mut buf = alloc::vec![0u8; size];
    let got = vfs::read(n, 0, &mut buf).ok()?;
    buf.truncate(got);
    Some(buf)
}

// ---- U4 ------------------------------------------------------------------

fn write_tmp(path: &str, data: &[u8]) -> TestResult {
    use jako_abi::open_flags as f;
    let n = vfs::open(tmp_root(), path, f::WRITE | f::CREATE | f::TRUNCATE)
        .map_err(|e| alloc::format!("create {path}: {e:?}"))?;
    vfs::write(n, 0, data).map_err(|e| alloc::format!("write {path}: {e:?}"))?;
    Ok(())
}

/// Remove `path` and everything under it from the tmpfs, if it is there.
fn remove_tmp(path: &str) {
    if let Ok(n) = vfs::resolve(tmp_root(), path, &mut ()) {
        if vfs::kind(n) == Ok(jako_abi::FileKind::Directory) {
            let mut i = 0;
            let mut names = Vec::new();
            while let Ok(Some((_, name, _))) = vfs::readdir(n, i) {
                names.push(name);
                i += 1;
            }
            for name in names {
                remove_tmp(&alloc::format!("{path}/{name}"));
            }
        }
        let _ = vfs::unlink(tmp_root(), path);
    }
}

/// Wait until `cond` holds (5 s at most), settling the desktop between
/// checks.
fn wait_for(what: &str, cond: impl Fn() -> bool) -> TestResult {
    let deadline = proc::ticks() + 5000;
    while !cond() {
        ensure!(proc::ticks() < deadline, "timed out waiting: {what}");
        proc::sleep_ticks(10);
    }
    settle()
}

/// The bar's top row is drawn in `theme`'s bar color.
fn bar_is(theme: &str) -> Result<bool, String> {
    let t = installed_theme(theme)?;
    let (w, _) = crate::display::size().ok_or("no display")?;
    Ok(pixel(w / 2, 0)? == t.color(Color::Bar))
}

const DESKTOP_CONF: &str = "cfg/system/etc/jako/desktop.conf";

/// U4: Settings (F6) changes the theme (the compositor restyles at once
/// and `cfg diff` lists the file), restores the previous version, and
/// resets to the defaults.
fn settings_change_roll_back_and_reset() -> TestResult {
    let history = alloc::format!(
        "cfg/system/{}",
        jako_settings::history_of(jako_settings::DESKTOP_FILE)
    );
    remove_tmp(DESKTOP_CONF);
    remove_tmp(&history);
    with_scheduler(|| {
        let r = (|| {
            start_desktop()?;
            ensure!(bar_is("jako-dark")?, "the desktop didn't start dark");
            press(keys::LAUNCH + 1)?;
            // The key for jako-light: themes are listed by name.
            let mut themes: Vec<String> = vfs::image_children(jako_theme::THEMES_DIR)
                .into_iter()
                .map(|(n, _)| n)
                .filter(|n| jako_theme::theme_name_ok(n))
                .collect();
            themes.sort();
            let i = themes
                .iter()
                .position(|t| t == "jako-light")
                .ok_or("jako-light is not installed")?;
            press(u16::from(b'1') + i as u16)?;
            wait_for("the light theme on screen", || {
                bar_is("jako-light").unwrap_or(false)
            })?;
            let conf = read_tmp(DESKTOP_CONF).ok_or("Settings wrote no desktop.conf")?;
            let conf = String::from_utf8_lossy(&conf).into_owned();
            ensure!(
                jako_settings::get(&conf, "theme") == Some("jako-light"),
                "desktop.conf: {conf:?}"
            );
            let diff = vfs::cfg_diff_text().map_err(|e| alloc::format!("cfg diff: {e:?}"))?;
            ensure!(
                diff.contains("M jako/desktop.conf"),
                "cfg diff doesn't list the change: {diff:?}"
            );
            // Restore the latest version: the defaults' text, kept before
            // the first change.
            press(u16::from(b'r'))?;
            wait_for("the dark theme back", || {
                bar_is("jako-dark").unwrap_or(false)
            })?;
            let conf = read_tmp(DESKTOP_CONF).ok_or("no desktop.conf after restoring")?;
            ensure!(
                jako_settings::get(core::str::from_utf8(&conf).unwrap_or(""), "theme")
                    == Some("jako-dark"),
                "restored: {:?}",
                String::from_utf8_lossy(&conf)
            );
            let kept = read_tmp(&alloc::format!("{history}/0002"))
                .ok_or("the light version was not kept")?;
            ensure!(
                String::from_utf8_lossy(&kept).contains("jako-light"),
                "version 2: {:?}",
                String::from_utf8_lossy(&kept)
            );
            // Back to the defaults: no file, nothing in cfg diff.
            press(u16::from(b'd'))?;
            wait_for("desktop.conf removed", || read_tmp(DESKTOP_CONF).is_none())?;
            let diff = vfs::cfg_diff_text().map_err(|e| alloc::format!("cfg diff: {e:?}"))?;
            ensure!(
                !diff.contains("desktop.conf"),
                "cfg diff after reset: {diff:?}"
            );
            ensure!(bar_is("jako-dark")?, "not dark after the reset");
            Ok(())
        })();
        stop_desktop();
        remove_tmp(DESKTOP_CONF);
        remove_tmp(&history);
        r
    })
}

/// U4: Files (F5) makes a workspace, opens it, takes a snapshot, and
/// restores it over later changes.
fn files_workspace_snapshot_and_restore() -> TestResult {
    remove_tmp("data/workspaces");
    remove_tmp("data/snapshots");
    with_scheduler(|| {
        let r = (|| {
            start_desktop()?;
            press(keys::LAUNCH)?;
            wait_for("Files made /data/workspaces", || {
                vfs::resolve(tmp_root(), "data/workspaces", &mut ()).is_ok()
            })?;
            press(u16::from(b'w'))?;
            wait_for("workspace-1", || {
                vfs::resolve(tmp_root(), "data/workspaces/workspace-1", &mut ()).is_ok()
            })?;
            press(u16::from(b'1'))?;
            write_tmp("data/workspaces/workspace-1/notes.txt", b"one")?;
            press(u16::from(b's'))?;
            wait_for("snapshot 1", || {
                read_tmp("data/snapshots/workspace-1/0001/notes.txt").as_deref()
                    == Some(b"one".as_slice())
            })?;
            write_tmp("data/workspaces/workspace-1/notes.txt", b"two")?;
            write_tmp("data/workspaces/workspace-1/extra.txt", b"later")?;
            press(u16::from(b'r'))?;
            wait_for("the snapshot restored", || {
                read_tmp("data/workspaces/workspace-1/notes.txt").as_deref()
                    == Some(b"one".as_slice())
                    && read_tmp("data/workspaces/workspace-1/extra.txt").is_none()
            })?;
            Ok(())
        })();
        stop_desktop();
        remove_tmp("data/workspaces");
        remove_tmp("data/snapshots");
        r
    })
}

/// M12: one boot of the upgrade scenarios `cargo xtask test-upgrade`
/// drives over several boots of one disk, with a bundle attached. A trial
/// boot writes to `/cfg` and `/data` and runs its health check (which
/// confirms it or reboots); every boot then stages the bundle if it can
/// (and reboots into the trial). A boot with nothing left to do checks
/// the result and prints `m12: settled`.
fn upgrade_boot() -> TestResult {
    use crate::upgrade;
    if !crate::bootdisk::attached() {
        // The ISO boots of test-boot: nothing to upgrade. `test-upgrade`
        // requires the `m12: settled` line, so this can't hide a failure.
        print!("(skipped: no boot disk) ");
        return Ok(());
    }
    ensure!(crate::data::attached(), "no data partition");
    let generation = crate::bootdisk::current().unwrap_or(0);
    let commit = || {
        crate::data::commit()
            .map(|_| ())
            .map_err(|e| alloc::format!("commit: {e:?}"))
    };
    if upgrade::on_trial() {
        put_tmp("cfg/m12-trial", b"written on trial\n")?;
        put_tmp("data/m12-trial", b"user data from the trial\n")?;
        commit()?;
        upgrade::check_trial();
        println!("m12: the trial of generation {generation} passed");
    }
    // A user's /cfg change, made before any upgrade.
    if read_tmp("cfg/m12-user").is_none() {
        put_tmp("cfg/m12-user", b"mine\n")?;
        commit()?;
    }
    if upgrade::stage()? {
        upgrade::reboot();
    }
    upgrade::verify_running()?;
    ensure!(
        read_tmp("cfg/m12-user").as_deref() == Some(b"mine\n".as_slice()),
        "the user's /cfg change is gone"
    );
    let back = upgrade::rolled_back_from();
    let mut settled = alloc::format!("generation {generation}, rolled back from {back}");
    if back != 0 {
        ensure!(
            read_tmp("cfg/m12-trial").is_none(),
            "the trial's /cfg change survived the rollback"
        );
        // The trial wrote to /data only if it got as far as its health
        // check; xtask knows which scenarios did.
        let kept = read_tmp("data/m12-trial").is_some();
        settled.push_str(if kept {
            ", trial data kept"
        } else {
            ", trial data none"
        });
    } else if generation > 1 {
        ensure!(
            read_tmp("cfg/m12-trial").is_some(),
            "the trial's /cfg change is gone"
        );
    }
    println!("m12: settled: {settled}");
    Ok(())
}

/// The payload of the reboot test: three pages and a tail, distinct bytes.
fn payload() -> Vec<u8> {
    (0..3 * 4096 + 123u32).map(|i| (i % 251) as u8).collect()
}

/// M11: files in `/data` and `/cfg` survive a reboot. `cargo xtask
/// test-boot` boots twice on one data disk: the first boot (a fresh disk)
/// writes, the second finds everything.
fn data_survives_a_reboot() -> TestResult {
    use jako_abi::open_flags as f;
    ensure!(crate::data::attached(), "no data disk attached");
    if read_tmp("data/m11/marker").is_none() {
        with_scheduler(|| {
            let make = f::CREATE | f::DIRECTORY;
            vfs::open(tmp_root(), "data/m11", make).map_err(|e| alloc::format!("{e:?}"))?;
            vfs::open(tmp_root(), "data/m11/deep", make).map_err(|e| alloc::format!("{e:?}"))?;
            put_tmp("data/m11/deep/payload.bin", &payload())?;
            put_tmp("cfg/system/etc/motd", b"persisted motd\n")?;
            vfs::symlink(tmp_root(), "data/m11/link", "deep/payload.bin")
                .map_err(|e| alloc::format!("{e:?}"))?;
            put_tmp("data/m11/marker", b"phase 1")?;
            crate::data::commit().map_err(|e| alloc::format!("commit: {e:?}"))?;
            println!("m11: phase 1 written");
            Ok(())
        })
    } else {
        ensure!(
            read_tmp("data/m11/deep/payload.bin") == Some(payload()),
            "the payload differs"
        );
        ensure!(
            read_tmp("data/m11/link") == Some(payload()),
            "the link does not lead to the payload"
        );
        ensure!(
            read_tmp("cfg/system/etc/motd").as_deref() == Some(b"persisted motd\n".as_slice()),
            "the /cfg change is gone"
        );
        ensure!(
            vfs::cfg_diff_text().as_deref() == Ok("M motd\n"),
            "cfg diff after the reboot: {:?}",
            vfs::cfg_diff_text()
        );
        println!("m11: phase 2 verified");
        Ok(())
    }
}

/// M11: `sync` (and `fsync`) commit, a second `sync` with nothing changed
/// writes nothing, and a fresh mount of the disk equals the live tree.
fn sync_commits_what_changed() -> TestResult {
    ensure!(crate::data::attached(), "no data disk attached");
    let s = crate::namespace::BOOT_SESSION;
    with_scheduler(|| {
        crate::data::commit().map_err(|e| alloc::format!("{e:?}"))?;
        let before = crate::data::commits();
        expect_bb(s, "cp /etc/m9a/words.txt /root/words.txt", "")?;
        expect_bb(s, "sync", "")?;
        let after = crate::data::commits();
        ensure!(after == before + 1, "sync made {} commits", after - before);
        expect_bb(s, "sync", "")?;
        ensure!(
            crate::data::commits() == after,
            "a sync with nothing new committed"
        );
        ensure!(
            crate::data::disk_matches_live().map_err(|e| alloc::format!("{e:?}"))?,
            "the disk differs from the live /cfg and /data"
        );
        Ok(())
    })
}

/// M11: going back with an undo-style restore and committing puts the
/// restored contents on disk (undo works over the open transaction).
fn undo_restore_is_committed() -> TestResult {
    ensure!(crate::data::attached(), "no data disk attached");
    with_scheduler(|| {
        put_tmp("data/undo.txt", b"step one")?;
        crate::data::commit().map_err(|e| alloc::format!("{e:?}"))?;
        let snap = vfs::snapshot_tmp().ok_or("no tmpfs")?;
        put_tmp("data/undo.txt", b"step two, not kept")?;
        vfs::restore_tmp(&snap);
        ensure!(
            read_tmp("data/undo.txt").as_deref() == Some(b"step one".as_slice()),
            "the restore did not restore"
        );
        ensure!(
            crate::data::disk_matches_live().map_err(|e| alloc::format!("{e:?}"))?,
            "the disk differs from the restored tree"
        );
        Ok(())
    })
}

// ---- U2 ------------------------------------------------------------------

/// A mouse packet through the i8042, as the mouse would send it: a move
/// by (`dx`, `dy`) on screen (down positive) with `buttons` held.
fn mouse(buttons: u8, dx: i32, dy: i32) -> TestResult {
    let up = -dy;
    let b0 = 0x08 | buttons | if dx < 0 { 0x10 } else { 0 } | if up < 0 { 0x20 } else { 0 };
    for b in [b0, dx as u8, up as u8] {
        ensure!(arch::ps2::inject(b, true), "the i8042 refused a byte");
    }
    Ok(())
}

/// Type a key through the i8042 (make and break scancodes).
fn type_scancode(make: u8) -> TestResult {
    ensure!(
        arch::ps2::inject(make, false) && arch::ps2::inject(make | 0x80, false),
        "the i8042 refused a scancode"
    );
    Ok(())
}

/// Where things are on the default theme's screen.
struct Layout {
    w: u32,
    h: u32,
    bar: u32,
    pad: u32,
    border: u32,
}

impl Layout {
    fn now() -> Result<Layout, String> {
        let t = installed_theme(jako_theme::DEFAULT_THEME)?;
        let (w, h) = crate::display::size().ok_or("no display")?;
        Ok(Layout {
            w,
            h,
            bar: t.px(Size::Bar),
            pad: t.px(Size::Pad),
            border: t.px(Size::Border),
        })
    }
    /// A pixel of window `i`'s (0 or 1) title bar, away from its text.
    fn title(&self, i: u32) -> (u32, u32) {
        let win_w = (self.w - 3 * self.pad) / 2;
        let right = self.pad + win_w * (i + 1) + self.pad * i - 1;
        (
            right - self.border - 2,
            self.bar + self.pad + self.border + 1,
        )
    }
}

/// Wait until a desktop process has done something since `marks`.
fn frames_after(marks: u64, max_ticks: u64) -> bool {
    let deadline = proc::ticks() + max_ticks;
    while proc::ticks() < deadline {
        if desktop::marks().0 > marks {
            return true;
        }
        proc::sleep_ticks(1);
    }
    false
}

/// U2: the keyboard and the mouse reach the desktop through the I/O APIC:
/// a key typed through the i8042 is delivered; a mouse packet moves the
/// cursor; a click on the other window focuses it.
fn keys_and_mouse_arrive_by_interrupt() -> TestResult {
    ensure!(
        arch::ps2::irq_mode(),
        "PS/2 is not on interrupts (no I/O APIC?)"
    );
    with_scheduler(|| {
        let r = (|| {
            start_desktop()?;
            let l = Layout::now()?;
            let accent = installed_theme(jako_theme::DEFAULT_THEME)?.color(Color::Accent);
            let before = undo::delivered();
            type_scancode(0x1E)?; // 'a'
            settle()?;
            ensure!(undo::delivered() == before + 1, "the key did not arrive");
            // The pointer starts at the centre; move it into window 1.
            let (cx, cy) = (l.w / 2, l.h / 2);
            mouse(0, 100, 50)?;
            settle()?;
            // The arrow's white body: one in, two down from the hotspot.
            ensure!(
                pixel(cx + 100 + 1, cy + 50 + 2)? == 0xFF_FFFF,
                "no cursor where the pointer went"
            );
            ensure!(
                pixel(cx + 1, cy + 2)? != 0xFF_FFFF,
                "the old cursor is still there"
            );
            let (tx, ty) = l.title(1);
            ensure!(pixel(tx, ty)? != accent, "window 1 is focused already");
            mouse(1, 0, 0)?;
            mouse(0, 0, 0)?;
            settle()?;
            ensure!(pixel(tx, ty)? == accent, "the click did not focus window 1");
            Ok(())
        })();
        stop_desktop();
        r
    })
}

/// U2: from a key typed at the i8042 to the frame that shows it. Reported
/// always; required to be under one frame (16.7 ms) at the 95th
/// percentile under KVM, where time is real.
fn input_reaches_the_screen_within_a_frame() -> TestResult {
    ensure!(arch::ps2::irq_mode(), "PS/2 is not on interrupts");
    with_scheduler(|| {
        let r = (|| {
            start_desktop()?;
            let mut lat = Vec::new();
            for i in 0..30u8 {
                let marks = desktop::marks().0;
                let t0 = arch::timer::now_ns();
                type_scancode(if i % 2 == 0 { 0x1E } else { 0x30 })?;
                ensure!(frames_after(marks, 2000), "no frame after a key");
                lat.push(arch::timer::now_ns() - t0);
                settle()?;
            }
            lat.sort_unstable();
            let p50 = lat[lat.len() / 2];
            let p95 = lat[lat.len() * 95 / 100];
            let kvm = arch::cpu::hypervisor().is_some_and(|s| &s[..9] == b"KVMKVMKVM");
            print!(
                "(p50 {}.{:02} ms, p95 {}.{:02} ms{}) ",
                p50 / 1_000_000,
                p50 / 10_000 % 100,
                p95 / 1_000_000,
                p95 / 10_000 % 100,
                if kvm {
                    ", KVM"
                } else {
                    ", emulated: not checked"
                }
            );
            if kvm {
                ensure!(p95 < 16_700_000, "p95 {} ns is over one frame", p95);
            }
            Ok(())
        })();
        stop_desktop();
        r
    })
}

/// U2: a click is an undo step: F12 after it brings back the focus and the
/// pointer, pixel for pixel.
fn undo_restores_focus_and_pointer() -> TestResult {
    with_scheduler(|| {
        let r = (|| {
            start_desktop()?;
            let l = Layout::now()?;
            let accent = installed_theme(jako_theme::DEFAULT_THEME)?.color(Color::Accent);
            // Moving is not a step; the click is. So the screen to come
            // back to is the one after the move.
            mouse(0, 120, 0)?;
            settle()?;
            let before = screen()?;
            mouse(1, 0, 0)?;
            mouse(0, 0, 0)?;
            settle()?;
            let (tx, ty) = l.title(1);
            ensure!(pixel(tx, ty)? == accent, "the click did not focus window 1");
            press(keys::UNDO)?;
            let (ox, oy) = l.title(0);
            ensure!(
                pixel(ox, oy)? == accent,
                "window 0 did not get the focus back"
            );
            ensure!(pixel(tx, ty)? != accent, "window 1 kept the focus");
            same_screen(&screen()?, &before, "after undoing the click")?;
            Ok(())
        })();
        stop_desktop();
        r
    })
}

// ---- U3 ------------------------------------------------------------------

/// Where the compositor's pointer is (it starts at the centre); the U3
/// tests move it with exact packets.
struct Pointer {
    x: i32,
    y: i32,
    buttons: u8,
}

impl Pointer {
    fn new() -> Result<Pointer, String> {
        let (w, h) = crate::display::size().ok_or("no display")?;
        Ok(Pointer {
            x: w as i32 / 2,
            y: h as i32 / 2,
            buttons: 0,
        })
    }

    /// Move to (`x`, `y`) in steps a PS/2 packet can carry.
    fn to(&mut self, x: u32, y: u32) -> TestResult {
        let (tx, ty) = (x as i32, y as i32);
        while (self.x, self.y) != (tx, ty) {
            let dx = (tx - self.x).clamp(-100, 100);
            let dy = (ty - self.y).clamp(-100, 100);
            mouse(self.buttons, dx, dy)?;
            self.x += dx;
            self.y += dy;
        }
        settle()
    }

    fn down(&mut self) -> TestResult {
        self.buttons = 1;
        mouse(1, 0, 0)?;
        settle()
    }

    fn up(&mut self) -> TestResult {
        self.buttons = 0;
        mouse(0, 0, 0)?;
        settle()
    }

    fn drag(&mut self, from: (u32, u32), to: (u32, u32)) -> TestResult {
        self.to(from.0, from.1)?;
        self.down()?;
        self.to(to.0, to.1)?;
        self.up()
    }

    fn click(&mut self, x: u32, y: u32) -> TestResult {
        self.to(x, y)?;
        self.down()?;
        self.up()
    }
}

/// Window `i`'s rectangle in the starting (tiled) layout.
fn tiled(l: &Layout, i: u32) -> (u32, u32, u32, u32) {
    let win_w = (l.w - 3 * l.pad) / 2;
    let x = l.pad + i * (win_w + l.pad);
    (x, l.bar + l.pad, win_w, l.h - l.bar - 2 * l.pad)
}

/// U3: drag a title bar and the window moves; drag the grip and it
/// resizes; a click raises the window under it; the close box closes it.
/// A drag repaints only the box the window left and entered: the screen it
/// leaves must be the one a full redraw of the same state gives.
fn redraw_changes_nothing(what: &str) -> TestResult {
    let drawn = screen()?;
    undo::post_event(keys::REDRAW);
    settle()?;
    same_screen(&screen()?, &drawn, what)
}

fn windows_move_resize_raise_and_close() -> TestResult {
    with_scheduler(|| {
        let r = (|| {
            let [_, _, note_pid] = start_desktop()?;
            let l = Layout::now()?;
            let t = installed_theme(jako_theme::DEFAULT_THEME)?;
            let (accent, title_c) = (t.color(Color::Accent), t.color(Color::Title));
            let mut p = Pointer::new()?;
            let (x1, y1, w1, h1) = tiled(&l, 1);
            let ty = y1 + l.border + 4;
            // Move window 1 left by 300 (it fills the height, so moving it
            // down would push its grip off the screen).
            p.drag((x1 + 30, ty), (x1 + 30 - 300, ty))?;
            let (nx, ny) = (x1 - 300, y1);
            ensure!(
                pixel(nx + 20, ny + l.border + 4)? == accent,
                "window 1's title is not where it was dragged"
            );
            ensure!(
                pixel(x1 + w1 - 30, ty)? != accent,
                "window 1's title is still where it was"
            );
            redraw_changes_nothing("after the move")?;
            // It is on top of window 0 where they overlap.
            ensure!(
                pixel(nx + 5, ny + l.border + 4)? == accent,
                "window 1 is not on top"
            );
            // Resize by the grip: 200 narrower, 150 shorter.
            let (gx, gy) = (nx + w1 - 4, ny + h1 - 4);
            p.drag((gx, gy), (gx - 200, gy - 150))?;
            let (rw, rh) = (w1 - 200, h1 - 150);
            ensure!(
                pixel(nx + rw - 1, ny + rh / 2)? == t.color(Color::Border),
                "no right border where the window was resized to"
            );
            ensure!(
                pixel(nx + rw + 20, ny + rh / 2)? != t.color(Color::Surface) || nx + rw + 20 >= x1,
                "the old body is still drawn right of the new edge"
            );
            redraw_changes_nothing("after the resize")?;
            // Raise window 0 by clicking its title, left of window 1.
            let (x0, y0, _, _) = tiled(&l, 0);
            p.click(x0 + 10, y0 + l.border + 4)?;
            // Sample past the title text, left of window 1.
            ensure!(
                pixel(x0 + 200, y0 + l.border + 4)? == accent,
                "window 0 did not take the focus"
            );
            ensure!(
                pixel(nx + 20, ny + l.border + 4)? == title_c || nx + 20 < x0 + w1,
                "window 1 kept the focus"
            );
            // Close window 1 with its close box.
            let side = t.px(Size::Title).saturating_sub(6);
            let cb = (
                nx + rw - l.border - side / 2 - 4,
                ny + l.border + 3 + side / 2,
            );
            p.click(cb.0, cb.1)?;
            let gone = (0..200).any(|_| {
                proc::sleep_ticks(5);
                proc::thread_of(note_pid).is_none()
            });
            ensure!(
                gone,
                "the notepad did not close (clicked {cb:?}; pixels there {:06x} {:06x} {:06x})",
                pixel(cb.0, cb.1)?,
                pixel(cb.0 - 15, cb.1)?,
                pixel(nx + rw - 1, cb.1)?
            );
            Ok(())
        })();
        stop_desktop();
        r
    })
}

/// U3: a click on a toolkit button is reported to its app: the notepad's
/// Clear empties the note.
fn toolkit_button_reaches_its_app() -> TestResult {
    with_scheduler(|| {
        let r = (|| {
            start_desktop()?;
            press(keys::TAB)?;
            for k in *b"hi" {
                press(u16::from(k))?;
            }
            ensure!(
                note_file().as_deref() == Some(b"hi".as_slice()),
                "typing did not reach the note"
            );
            // Where the compositor puts Clear: the same layout code.
            let l = Layout::now()?;
            let t = installed_theme(jako_theme::DEFAULT_THEME)?;
            let dir = alloc::format!("/{}/{}", jako_theme::THEMES_DIR, jako_theme::DEFAULT_THEME);
            let font = |slot: &str, px| {
                let f = t
                    .slot(slot)
                    .and_then(|p| vfs::read_file(&alloc::format!("{dir}/{p}")));
                jako_theme::draw::Font::load(f, px)
            };
            let ui = font("font/ui", t.px(Size::FontUi));
            let mono = font("font/mono", t.px(Size::FontMono));
            let style = jako_ui::Style {
                theme: &t,
                ui: &ui,
                mono: &mono,
            };
            let (x, y, w, h) = tiled(&l, 1);
            let inset = t.px(Size::Inset);
            let body = jako_theme::draw::Rect::new(
                x + l.border + inset,
                y + l.border + t.px(Size::Title) + inset,
                w - 2 * l.border - 2 * inset,
                h - 2 * l.border - t.px(Size::Title) - 2 * inset,
            );
            let tree = jako_ui::Node::Column(alloc::vec![
                jako_ui::Node::Row(alloc::vec![
                    jako_ui::Node::Text(String::from("2 characters")),
                    jako_ui::Node::Spacer,
                    jako_ui::Node::Button {
                        id: 1,
                        label: String::from("Clear")
                    },
                ]),
                jako_ui::Node::Mono(String::from("hi_")),
            ]);
            let clear = jako_ui::layout(&tree, body, &style)
                .into_iter()
                .find(|p| p.id == Some(1))
                .ok_or("no Clear in the layout")?
                .rect;
            ensure!(
                pixel(clear.x + 2, clear.y + 2)? == t.color(Color::Button),
                "no button face where Clear should be"
            );
            let mut p = Pointer::new()?;
            p.click(clear.x + clear.w / 2, clear.y + clear.h / 2)?;
            ensure!(
                note_file().as_deref() == Some(b"".as_slice()),
                "Clear did not empty the note: {:?}",
                note_file()
            );
            Ok(())
        })();
        stop_desktop();
        r
    })
}

/// U3: pressing on a title bar is an undo step: F12 after a move puts the
/// window back, pixel for pixel.
fn undo_restores_the_window_layout() -> TestResult {
    with_scheduler(|| {
        let r = (|| {
            start_desktop()?;
            let l = Layout::now()?;
            let mut p = Pointer::new()?;
            let (x1, y1, _, _) = tiled(&l, 1);
            let ty = y1 + l.border + 4;
            p.to(x1 + 30, ty)?;
            let before = screen()?;
            p.down()?;
            p.to(x1 + 30 - 250, ty + 80)?;
            p.up()?;
            ensure!(screen()?.hash != before.hash, "the drag changed nothing");
            press(keys::UNDO)?;
            same_screen(&screen()?, &before, "after undoing the move")?;
            Ok(())
        })();
        stop_desktop();
        r
    })
}

// ---- U5 ------------------------------------------------------------------

/// A file in the desktop session's `/tmp` (the Linux view's `/tmp`).
fn session_file(path: &str) -> Option<Vec<u8>> {
    let tmp = vfs::session_tmp(desktop::session()).ok()?;
    let node = vfs::resolve(vfs::Node::Tmp(tmp), path, &mut ()).ok()?;
    let size = vfs::stat(node, &mut ()).ok()?.size as usize;
    let mut buf = alloc::vec![0u8; size];
    let n = vfs::read(node, 0, &mut buf).ok()?;
    buf.truncate(n);
    Some(buf)
}

fn write_session_file(path: &str, data: &[u8]) -> TestResult {
    use jako_abi::open_flags as f;
    let tmp = vfs::session_tmp(desktop::session()).map_err(|e| alloc::format!("{e:?}"))?;
    let n = vfs::open(
        vfs::Node::Tmp(tmp),
        path,
        f::WRITE | f::CREATE | f::TRUNCATE,
    )
    .map_err(|e| alloc::format!("create {path}: {e:?}"))?;
    vfs::write(n, 0, data).map_err(|e| alloc::format!("write {path}: {e:?}"))?;
    Ok(())
}

/// Type `text` into the focused window, a key at a time: `\n` is Enter
/// and `\x1b` Escape.
fn type_text(text: &str) -> TestResult {
    for c in text.chars() {
        let code = match c {
            '\n' => keys::ENTER,
            '\x1b' => keys::ESCAPE,
            c if (' '..='~').contains(&c) => c as u16,
            c => return Err(alloc::format!("can't type {c:?}")),
        };
        crate::input::inject(code);
        proc::sleep_ticks(2);
    }
    settle()
}

/// Wait up to 60 s for `cond` (programs start slowly without KVM).
fn wait_long(what: &str, cond: impl Fn() -> bool) -> TestResult {
    let deadline = proc::ticks() + 60_000;
    while !cond() {
        ensure!(proc::ticks() < deadline, "timed out waiting: {what}");
        proc::sleep_ticks(20);
    }
    settle()
}

/// U5: the terminal (F7) runs bash in the Linux view. In it, nvim writes a
/// file, make builds from it, and htop starts and quits on `q`; every
/// result is checked in the files the programs leave. The screen drawn a
/// row at a time is the one a full redraw gives.
fn terminal_edits_builds_and_runs_htop() -> TestResult {
    let htop = vfs::read_file("/linux/usr/bin/htop").is_some();
    with_scheduler(|| {
        let r = (|| {
            start_desktop()?;
            write_session_file(
                "Makefile",
                b"shout.txt: hello.txt\n\ttr a-z A-Z < hello.txt > shout.txt\n",
            )?;
            press(keys::LAUNCH + 2)?;
            type_text("cd /tmp && echo ready > ready.txt\n")?;
            wait_long("bash ran a command", || session_file("ready.txt").is_some())?;
            type_text("nvim --clean -n -i NONE hello.txt\n")?;
            // nvim draws, then waits for keys; give it time to start.
            proc::sleep_ticks(500);
            settle()?;
            type_text("ihello from jako\x1b:wq\n")?;
            wait_long("nvim wrote hello.txt", || {
                session_file("hello.txt").is_some()
            })?;
            ensure!(
                session_file("hello.txt").as_deref() == Some(b"hello from jako\n".as_slice()),
                "hello.txt: {:?}",
                session_file("hello.txt").map(|b| String::from_utf8_lossy(&b).into_owned())
            );
            type_text("make\n")?;
            wait_long("make built shout.txt", || {
                session_file("shout.txt").is_some()
            })?;
            ensure!(
                session_file("shout.txt").as_deref() == Some(b"HELLO FROM JAKO\n".as_slice()),
                "shout.txt: {:?}",
                session_file("shout.txt").map(|b| String::from_utf8_lossy(&b).into_owned())
            );
            if htop {
                type_text("htop; echo $? > htop.status\n")?;
                proc::sleep_ticks(1000);
                settle()?;
                type_text("q")?;
                wait_long("htop quit", || session_file("htop.status").is_some())?;
                ensure!(
                    session_file("htop.status").as_deref() == Some(b"0\n".as_slice()),
                    "htop exited with {:?}",
                    session_file("htop.status").map(|b| String::from_utf8_lossy(&b).into_owned())
                );
            } else {
                print!("(htop skipped: the host has no htop, so the image doesn't) ");
            }
            redraw_changes_nothing("the terminal")
        })();
        stop_desktop();
        r
    })
}
