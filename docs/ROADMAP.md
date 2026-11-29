<!-- SPDX-License-Identifier: GPL-2.0-only -->
# Jako Roadmap

Every milestone has a **"done when"** test. A milestone counts as complete only when its test is automated and passes in CI (`cargo xtask test-boot` for in-kernel tests, `cargo xtask test-host` for portable crates). Host tools needed from M0 on: `qemu-system-x86_64` and `xorriso`.

## M0 — Workspace and first boot ✅ (2026-11-29)
- Commands:
  - `cargo xtask build` builds `jako-kernel` for `x86_64-unknown-none`. The linker script `kernel/jako-kernel/linker-x86_64.ld` is passed by `build.rs`;
  - `cargo xtask iso` builds a hybrid BIOS+UEFI ISO with `xorriso` from the **system Limine 12.x**, after checking its version (ADR-0006);
  - `cargo xtask run [--uefi]` boots it in QEMU with serial on stdio (Ctrl-A X quits).
- `jako-arch-x86_64` owns `_start`, through the `entry_point!` macro. It brings up the COM1 serial port, checks the Limine base revision, and calls the safe `kernel_main(BootInfo)`.
- Added in this milestone: `cargo xtask spdx-check` (also enforces which license each path uses), a `cargo-deny` license policy (`deny.toml`), and the `cargo xtask ci` gate. Hosted CI: `.github/workflows/ci.yml` (ADR-0022).
- **Done when:** `cargo xtask test-boot` boots headless under **both BIOS and UEFI (OVMF)**, and in each case:
  - the serial log contains the line `Jako`;
  - the kernel writes the success code to isa-debug-exit, so QEMU exits with status 33;
  - xtask exits 0 within 10 s per boot.

  A kernel panic makes QEMU exit with status 35, and the test fails.

## M1 — Memory, heap, interrupts, timer ✅ (2026-11-29)
- **Memory:**
  - a physical frame allocator from the Limine memory map. The bitmap algorithm lives in the portable `jako-mm` crate and is host-tested against a model;
  - 4 KiB mapping in the kernel page tables (extending Limine's tables; own address spaces come in M2), with NX enabled;
  - a size-class slab heap backing `alloc`;
  - fault-safe memory probes (an exception-fixup mechanism);
  - kernel stacks with guard pages.
- **CPU and interrupts:**
  - GDT/TSS with an IST stack for double faults;
  - an IDT with 256 assembly stubs;
  - exception handlers (unhandled ones panic with details);
  - the legacy PIC remapped and masked;
  - the LAPIC (xAPIC MMIO).
- **Time:** TSC calibration against PIT channel 2, and a periodic LAPIC timer calibrated against the TSC.
- An in-kernel test runner reports over serial (feature `test-boot`).
- **Deferred:**
  - the IOAPIC and the ACPI tables (MADT) it needs, to M3, where the first device interrupt needs them;
  - TSC-deadline timer mode, to M2 (the scheduler).
- **Done when:** in-kernel tests pass. They cover:
  - (a) `Vec` and `Box` allocation and freeing, with heap stats back at baseline;
  - (b) a deliberate `int3` is caught and execution resumes;
  - (c) a deliberate page fault on an unmapped address is reported with the right CR2;
  - (d) a stack overflow lands on the double-fault IST, not a triple fault;
  - (e) 1 kHz timer ticks counted over 1 s of TSC time, within ±5%.

## M2 — Processes, scheduler, copy-on-write ✅ (2026-11-29)
- **Address spaces and user mode:**
  - per-process address spaces sharing a pre-populated kernel half;
  - ring-3 entry through `iretq`;
  - `syscall` entry that joins the common trap path and returns with `iretq` (ADR-0012);
  - context switching between per-thread kernel stacks;
  - TSS.RSP0 updated on every switch.
- **Scheduler and capabilities:**
  - the `Interactive`, `Normal`, `Background` and `Speculative` classes, in strict priority, round-robin within a class with a 10 ms quantum;
  - sleeping, exit, kill, and reaping of dead threads;
  - user faults terminate only the faulting process;
  - capability handle tables with rights, attenuation and generation counters.
  - The policy and the tables live in the portable `jako-core` (ADR-0010).
- **COW and memory:**
  - COW snapshots using a software PTE bit and per-frame refcounts (`jako-mm`). Both user-mode write faults and kernel-side writes break sharing;
  - a speculative frame pool with a hard global cap (32 MiB) and per-domain quotas (`jako-mm::QuotaPool`).
- **Not done yet:**
  - syscalls don't check handles yet (M3);
  - TSC-deadline timer mode, moved to M6, where preemption latency is measured;
  - single CPU only (SMP came in M5b, ADR-0023).
- **Done when:** in-kernel tests pass. They cover:
  - (a) two ring-3 processes are preempted round-robin, and both make progress;
  - (b) COW: the parent writes after `snapshot()`, the snapshot still reads the old bytes, and once both are dropped every frame refcount is back at baseline;
  - (c) a scheduler trace assertion: a `Speculative` task is never dispatched while a `Normal` task is runnable on that core. The Normal task runs for about 100 ms (many quanta), so FIFO order alone could not pass. The test was checked to fail when the "speculative" task is given class `Normal`;
  - (d) speculative pool exhaustion returns `Err(OutOfQuota)`, without a panic.

## M3 — WASM runtime and syscall interface ✅ (2026-11-29)
- **WASM:**
  - `jako-wasm` runs WASI preview-1 modules on wasmi with fuel metering and a memory cap (ADR-0013), written against a `Platform` trait. Host tests run WAT and the real Rust `std` apps.
  - `/sbin/wasmrt` (`user/jako-wasmrt`) is a native ring-3 ELF that implements `Platform` with syscalls, through `user/jako-rt` (ADR-0015).
  - Supported WASI functions:
    - args and environ;
    - `fd_write`, `fd_read`, `fd_close`, `fd_seek`, `fd_tell`, `fd_fdstat_get`, `fd_filestat_get`, `fd_prestat_*`, `fd_readdir`;
    - `path_open`, `path_filestat_get`;
    - `clock_*`, `random_get`, `proc_exit`, `sched_yield`.

    Anything else is linked as an ENOSYS stub.
- **Syscalls and loading:**
  - `jako-abi` defines 15 syscalls and 14 errno values (documented in `docs/SYSCALLS.md`).
  - Syscalls now check handle rights, and user pointers go through permission-checked copies.
  - An ELF loader (`jako-core::elf`) enforces W^X.
- **Filesystem:** a read-only ustar initramfs (`jako-fs`, ADR-0014), loaded as a Limine module. Every inode carries a version counter, and lookups can't escape the directory a handle grants.
- **Build:** apps (`apps/hello`, `cat`, `spin`) are ordinary Rust `std` programs for `wasm32-wasip1`. xtask builds the runtime, the apps and the initramfs.
- A normal boot runs `/sbin/wasmrt /bin/hello.wasm`.
- **Still deferred:** the IOAPIC and ACPI tables. M3 needed no device interrupts (console output is polled, the initramfs is in memory). They move to M7, where the throttled virtio-blk demo needs them.
- **Done when:**
  - (a) `hello.wasm` prints over serial;
  - (b) `cat.wasm` reads a file from the initramfs and its output matches byte for byte;
  - (c) an invalid path returns the documented `jako-abi` errno (`NoEnt`, seen by the module as WASI `ENOENT` = 44);
  - (d) a fuel-exhausted instance is terminated cleanly (exit 137, no leaked frames).

  Additional tests:
  - syscalls refuse handles without the right, and kernel or unmapped pointers (checked to fail when the rights check is removed);
  - the ELF loader rejects garbage.

## M4 — Learner and intent graph (host-testable) ✅ (2026-11-29)
- **`jako-intent-graph`:**
  - operation-template nodes with a class and a frequency weight;
  - per-trigger roots, and first- and second-order edges with integer weights;
  - a versioned, length-prefixed, CRC-32-checked binary encoding with decode limits checked before any allocation (ADR-0016, closes OPEN-05).
  - A decoded graph can never make an operation cheaper than its kind allows.
- **`jako-learner`** (ADR-0017):
  - path templating (user, UUID, hash, number, date, and an extension class for directories with more than 64 names per extension);
  - episodes split at triggers and at 500 ms idle gaps, with runs of the same template collapsed;
  - per-trigger counters, first- and second-order Markov chains with backoff, and a frequency fallback;
  - integer decay;
  - fallible allocation only, per-app and global memory caps with LRU app eviction, and graph export and import.
- **`tools/jako-trace-harness`** (ADR-0005, ADR-0018):
  - records real programs into the text fixture format (`jako-learner::fixture`), with `$HOME`, the login name and the host name scrubbed, and `check` re-verifies a fixture;
  - two backends:
    - **eBPF** (aya; the kernel side is `ebpf/`, built with nightly by `cargo xtask trace-ebpf`);
    - unprivileged **ptrace**, which recorded the committed corpus;
  - `eval` prints the accuracy tables.
- **Corpus** (`crates/jako-learner/fixtures`, recorded by `tools/jako-trace-harness/corpus/record.py`):
  - 4 real programs (nvim, sh with coreutils, make with gcc, git), 24 scripted sessions each, about 99k operations;
  - the sessions run on a synthetic, seeded workspace with its own `$HOME`.
- **Done when:**
  - ✅ `cargo test -p jako-intent-graph -p jako-learner` passes on Linux.
  - ✅ On the corpus, top-3 next-operation accuracy is reported in `docs/results/M4.md` and checked against `docs/results/M4-baseline.toml`.
    - The baseline values are 90.6–96.9% overall, and 74.4–88.3% on user-data paths.
    - The gate was checked to fail on a 1-basis-point regression.
  - ✅ Learner memory stays at or below its caps at every event while the corpus is replayed 10× (about 990k events) with perturbed paths, with caps of 48 KiB per app and 128 KiB global.
  - ✅ The harness builds, including the eBPF object, and records on a stock kernel (Linux 7.2) with both backends. The eBPF recording was the manual step, run as root on 2026-11-29: the verifier accepted the programs and `ls -la /etc` recorded 278 operations, against 280 with ptrace. The two missing operations are paths whose page was not yet resident at `sys_enter`; see `docs/results/M4.md`.
- **Not done (later milestones):**
  - the DAG merge of frequent episodes (ARCHITECTURE §11) and commit/abort feedback (M6);
  - in-kernel trace rings (the learner is still a host library);
  - persisting the extension-class counters (import starts them empty).

## M5 — Install-time analyzer with slice extraction ✅ (2026-11-29)
- `jako-analyzer` (ADR-0019):
  - `wasmparser`-based CFG and call graph;
  - syscall-site discovery;
  - effect classification (`Pure`/`ReadOnly`/`Volatile`/`Effectful`, conservative default);
  - backward slicing of arguments, including path strings in linear memory where they can be proven;
  - manifest emission keyed by module hash;
  - a time budget with resumable refinement.
- It runs as a user-space WASM service on Jako (`services/analyze`, `/bin/analyze.wasm`) and as a library on the host.
- **Corpus** (`crates/jako-analyzer/fixtures`):
  - 6 hand-labelled WAT modules (direct, indirect, control flow, opaque, shadow stack, wrappers);
  - the 3 compiled Rust apps (hello, cat, spin), whose site counts were checked independently with `wasm-tools print`.
- **Done when** (all checked by `crates/jako-analyzer/tests/corpus.rs`):
  - ✅ (a) on a corpus of test modules, every syscall site is found, with zero misses against hand-labelled ground truth;
  - ✅ (b) no site is classified *less* conservatively than its ground-truth label;
  - ✅ (c) slices extracted for the fixtures' path arguments produce the same bytes as the real execution.
    - Every exact slice matches.
    - Recall is 17 of 22 labelled paths (77.27%). That is the baseline in `docs/results/M5-baseline.toml`, and it may only go up.
  - ✅ (d) analysis stops within budget +10% and resumes to the same final manifest.
    - Pause quanta from 1 to 9973 units all give the same manifest.
    - With the real clock, the worst run was 1.044× its budget.
  - ✅ (e) changing one byte of the module invalidates its manifest. Every single-byte mutation of every fixture and app is rejected.
  - ✅ In-kernel: `m5_analyzer_service_verifies_a_manifest` analyzes `/bin/hello.wasm` in ring 3 and verifies the manifest, on BIOS and UEFI. That gives 4 sites (2 read-only, 2 effectful) in about 0.8 s on wasmi.
- **Not done (later milestones):**
  - Paths not yet recovered: `control.wat:37`, `opaque.wat:31`, `stack.wat:48`, `stack.wat:55` and `wrappers.wat:47`.
  - The kernel does not yet consume manifests to admit speculation (M6).
  - Manifests are not persisted per installed module.

## M5b — SMP and buddy frame allocator (ADR-0023, ADR-0029) ✅ (2026-11-29)
- **SMP:**
  - AP bring-up through Limine's MP request;
  - per-CPU data: GS with `swapgs`, and per-CPU GDT, TSS, IST stack and syscall scratch slots;
  - TLB shootdowns by IPI (cross-CPU calls);
  - per-CPU run queues in `jako-core` with work stealing, cross-CPU rotation and pinning;
  - a domain-aware core-scheduling hook for M6.
- **`jako-mm`:** a buddy allocator with per-frame metadata (refcount, owner) replaces `BitmapFrameAllocator` and folds in `FrameRefcounts`.
- **Deferred** (ADR-0029; not needed for the criteria):
  - per-address-space page-table locks: one global lock is still used;
  - per-CPU frame caches.
- **Done when:**
  - ✅ (a) host tests: the buddy allocator agrees with a model over randomized allocate/free/split/merge sequences, including refcounts, and it never leaks or double-frees.
    - `jako-mm::buddy`: 16-byte `FrameMeta` per frame (state, refcount, owner, free-list links), orders 0–18.
    - `check()` verifies every invariant after each of the 20k random steps. Two planted bugs (no merging, no double-free check) make the tests fail.
    - It is in the kernel: the bitmap allocator and the separate refcount table are gone, and the speculative pool tags and checks its frames' owner. About 2 MiB of metadata on a 512 MB VM.
  - ✅ (b) `jako-core` randomized tests: no thread is lost or run on two CPUs at once, and the scheduler-class priority invariants still hold across CPUs.
    - `jako-core::smp::SmpScheduler`: 100k random steps on 4 CPUs (2 SMT pairs, 3 domains, random pinning) check placement, pinning, priority and core scheduling after every step.
    - A fairness test checks that 3 tasks on 2 CPUs each get 25–42% of the CPU time.
    - Planted bugs make the tests fail: no core scheduling, no stealing, and no cross-CPU rotation (which gives 150/300/150 ticks).
    - In the kernel, a per-thread `ON_CPU` flag keeps a thread from being resumed on one CPU before another CPU has saved it.
  - ✅ (c) in-kernel, with `-smp 4`: all APs come up, and a stress test of COW faults, `munmap` and thread migration across CPUs finds no stale TLB entry (a write through an unmapped page always faults).
    - **Kernel unmap** (there is no `munmap` syscall yet): three other CPUs read a kernel page, it is unmapped, and every CPU then faults on it.
    - **COW of a running space:** a program counts on another CPU while CPU 0 snapshots its space. The snapshot stays frozen while the program goes on to about 15M.
    - **Migration:** 8 concurrent `hello.wasm` runs (about 21 steals) produce exact output and return every frame.
    - With the cross-CPU flushes disabled, both shootdown tests fail.
  - ✅ (d) all M2–M5 boot tests pass with `-smp 1` and `-smp 4`, and frame accounting returns to baseline.
    - `cargo xtask test-boot` boots four configurations: BIOS and UEFI, each with `-smp 1` and with `-smp 4,cores=2,threads=2`.
    - Three tests were made CPU-count aware: the timer counts per CPU, round-robin uses `cpus + 1` spinners, and the speculation test uses one Normal task per CPU.
  - ✅ (e) the core-scheduling hook never runs two trust domains on sibling CPUs at once in a randomized test.
    - Host: the randomized test above.
    - In the kernel: speculation pinned to CPU 1 is evicted on every one of 100 wake-ups of a domain-0 thread on CPU 0, with 0 violations at dispatch.

## M6 — Speculation engine with validation and rollback ✅ (2026-11-30)
- `jako-speculation`: admission (confidence, budgets, domain), branch lifecycle, read-sets, validation, commit, abort. Levels A (prefetch into a per-domain tier) and B (result memoization).
- `jako-recovery`: the branch state machine, fallible arenas.
- Scheduler integration, the budget governor (simulated power and thermal inputs), and the memory-pressure dropper.
- Side-channel measures: one domain at a time, IBPB/L1D flush hooks, coarse timers in branches.
- **Fixed by the pre-M6 decisions:**
  - the in-kernel learner, fed by per-CPU trace rings, with a user-space graph store (ADR-0024);
  - admission at confidence ≥ 39322/65536 (0.6) and a 32 MB speculative cap with 50% per domain (ADR-0025);
  - coarse abort counters for apps (ADR-0026);
  - in-kernel bounded slice evaluation for level B (ADR-0027);
  - a writable versioned RAM filesystem, `jako-fs::tmpfs` (ADR-0028).
- **Done when:**
  - ✅ (a) host property tests: random interleavings of branch reads and concurrent writes; every branch whose read-set went stale aborts, and no valid branch is rejected without cause.
    - `jako-speculation::engine`: 8 seeds × 30k random steps check every level-B branch against a model of the five commit checks, with:
      - concurrent writers, capability revocations and inconsistent reads;
      - read-set overflow, volatile values, memory-pressure drops, governor refills and reaping.
    - Each step checks the decision and its abort reason.
    - Every committed result equals what non-speculative execution produces at commit time, byte for byte.
    - Memory accounting returns to zero.
    - Level A (per-object promotion, domain isolation) has its own randomized model test.
    - Planted bugs (no read-set validation, no capability check, level A ignoring versions) make the tests fail.
    - `jako-recovery`: the branch state machine (full transition table) and a capped, fallible arena.
    - `jako-fs::tmpfs` (ADR-0028): a writable RAM filesystem versioned per metadata, directory entries, size and 4 KiB page. Its soundness property test re-runs every earlier read whose recorded versions are unchanged, after each of 20k random mutations, and gets identical results.
  - ✅ (b) in-kernel, results committed for a scripted workload are byte-identical to the same workload with `spec=off` (ADR-0030).
    - The workload is `/bin/notes.wasm`: 12 rounds of `stat` over a notes directory in `/tmp`, in a learnable order.
      - Every 3rd round, `beta.md` grows right before its second `stat`, through a handle held open since setup.
      - Every 4th round, `delta.md` is removed, and it is recreated the next round.
      - Neither change opens or closes a handle, so only read-set validation can catch the stale branches.
    - `m6_committed_results_match_spec_off` runs it with `spec=off` and then on, and compares the output byte for byte, on BIOS and UEFI with 1 and 4 CPUs.
    - With speculation on:
      - 79 of the 108 `stat`s are served from committed branches;
      - 8 calls fall back, 6 of them because their branch's read-set went stale;
      - a shadow check recomputes all 79 committed results and finds no difference;
      - when the process is gone, no branch, quota frame or arena byte is left.
    - A planted bug (the worker records no read-set) makes the test fail: the output shows `beta.md`'s old size.
    - Covered so far: level B for `stat` by path. Reads by handle and level A come with the M7 workload.
  - ✅ (c) memory-pressure injection aborts every branch within 1 ms, and frame and arena accounting returns to baseline.
    - Each branch holds a frame from the speculative pool.
    - A pressure signal aborts every branch and frees its frames at once. Below the free-frame watermark, CPU 0's tick does the same, and admission stops.
    - `m6_memory_pressure_aborts_every_branch_within_1ms` injects pressure 5 times while the workload has branches parked:
      - the drop takes 13–21 µs under KVM;
      - under TCG the median is 0.2–0.5 ms, with single stalls of several ms on single-threaded TCG (emulator time, every step slows alike), so the test checks the median;
      - the pool frames return to the frame allocator at once;
      - the watermark path drops branches and refuses new ones;
      - pool, quota and arena are back to zero afterwards.
  - ✅ (d) on simulated battery, `spec_budget=0` produces zero speculative dispatches.
    - `m6_battery_budget_zero_never_dispatches_speculation` covers two cases: `spec_budget=0` on battery, and the default budget at 5% battery.
    - In both, the workload's predictions reach admission (46 refused for tokens), but nothing is admitted, and the scheduler counts 0 `Speculative` dispatches.
    - The budget is `spec_budget=N` on the command line (`cargo xtask run --spec-budget=N`).
  - ✅ (e) a written threat-model review is merged: [THREAT_MODEL.md](THREAT_MODEL.md).
- **Side channels:** every switch to or from speculative work of another domain issues IBPB, an L1D flush and `VERW` where CPUID reports them (IBPB is issued under KVM on AMD).
- **Abort counters (ADR-0026):** `SPEC_COUNTERS` (17) returns an app's own four coarse counters.
- **Left for M7** (THREAT_MODEL "Not built yet"):
  - level A and reads by handle;
  - learner feedback and the adaptive threshold;
  - the graph store with the opt-out and wipe;
  - timers coarsened inside branches (with level C).

## M7 — First measurable demo
- **Workload: `jdocs`**, a WASI notes and project browser.
  - On **app start** it reads its config, lists the notes directory, opens the most recently used note, parses the markdown, and renders it to a text buffer.
  - On each **"open next" key event** it opens a linked note and renders it.
  - The corpus is 500 notes, 1–200 KB each.
- **Setup:**
  - QEMU, 4 vCPUs, 4 GB RAM;
  - virtio-blk throttled to emulate slow media (for example 20 MB/s and 2 ms latency), with a cold cache per session;
  - a second configuration with unthrottled, warm storage, to show honestly what happens on fast hardware.
- **Runs:**
  - speculation off vs. on;
  - 100 scripted sessions that follow realistic link-following patterns;
  - one randomized-input control, where predictions should mostly fail.
- **Metrics** (reported in `docs/results/M7.md`):
  - **Prediction hit rate:** precision = committed / speculated, and recall = requests served from speculation / all requests.
  - **Latency saved:** trigger-to-first-render latency at p50 and p95, off vs. on, with the absolute difference and confidence intervals.
  - **CPU wasted:** CPU-ms spent on aborted branches, and the waste ratio = wasted / (wasted + useful speculative CPU).
  - **Power wasted:** estimated energy from speculative CPU time (QEMU has no meaningful power counters), cross-checked by running the same learner and predictor through `jako-trace-harness` on a Linux host with RAPL.
  - **Memory:** the speculative pool high-water mark, which must stay under its cap.
- **Done when:** `cargo xtask demo` reproduces all metrics from a clean checkout, and the report includes the randomized control and the fast-storage configuration. *The demo is "done" even if the gains are small. The point is honest measurement.*

## M8 — Whole-system snapshots & time-travel undo
**Goal:** a "magic hotkey" returns the *entire machine* to how it was 1–5 steps ago, like stepping back through screenshots. Every app, every window and the screen look exactly as they did then.

**How:** a step boundary is a committed user action (an input event, through the future compositor). At each boundary the kernel takes one **atomic, system-wide** checkpoint:
- every address space is COW-snapshotted (M2), so no data is copied;
- every thread's registers;
- every handle table;
- every kernel object version (ARCHITECTURE §14);
- file versions (from M8b).

Checkpoints live in a 5-slot ring. Restoring rolls back **everything inside the machine at once**, so apps that talked to each other stay consistent. The UI is just a user-space process, so its windows and layout come back with it, and it redraws the screen from that state.

Prior art: EROS (Shapiro et al., SOSP'99) and Aurora (Tsalapatis et al., SOSP'21) checkpoint whole systems with COW; Linux CRIU checkpoints process trees.

**What never rolls back (reported to the user on restore, never faked):**
- **network effects:** sent data is gone and open connections break; apps get a "connection reset";
- **device effects:** printing, audio already played, USB;
- **wall-clock time:** it always moves forward, because rolling it back breaks TLS and logins;
- **randomness and crypto state:** the RNG is re-seeded after every restore so nonces are never reused;
- **the undo ring itself.**

**Costs and limits:**
- A step costs about the memory written during it. Five steps are guaranteed only within a configurable budget, in RAM or spilled to disk as Aurora does. When the budget runs out, the oldest steps are dropped and the user is told how far back undo can go.
- The display is restored by redrawing from the restored state. GPU memory itself isn't saved.
- Checkpoints keep old secrets in memory longer. They are per-user, wiped when dropped, and restoring needs a capability.

**Stages:**
- **M8a: system-wide in-memory checkpoints.** Atomic checkpoint and restore of all processes and kernel objects.
  - **Done when:**
    - several interacting processes each change state over 6 steps; restoring step *k* gives byte-identical memory, registers and handles for **all** of them;
    - the oldest step was dropped;
    - a closed process comes back;
    - an effect that left the machine is listed as non-reversible;
    - the clock did not go back and the RNG was re-seeded;
    - frame refcounts return to baseline when slots drop;
    - the memory per step is reported.
- **M8b: files.** Needs a writable versioned COW filesystem (DECISIONS OPEN-15).
  - **Done when:** file contents match their state at step *k* byte for byte.
- **M8c: the hotkey and the screen.** Needs the future compositor and shell.
  - **Done when:** after pressing the hotkey, a pixel comparison of the restored screen against the screen captured at step *k* is identical (excluding clock widgets).

## M9 — Linux binary compatibility (ADR-0020)
**Goal:** unmodified native Linux x86_64 applications run on Jako, under the same capability, trust-domain and speculation rules as WASM apps. The scope is whatever native apps need. It starts after M7 and may run alongside M8.

**Prerequisites:**
- SMP and the buddy allocator from M5b (ADR-0023);
- a writable filesystem (OPEN-15, shared with M8b);

**Always required:**
- Every Linux syscall has an effect class (unknown syscalls are `EffectfulSkip`).
- Unsupported calls return `-ENOSYS` and are logged.
- Linux apps feed the learner and use levels A and B.

**Stages** (each is done when its named apps run unmodified and their output matches a Linux reference run byte for byte):
- **M9a: static binaries.**
  - Work: the ELF loader, the initial stack (argv, envp, auxv), `brk`/`mmap`, the basic file and process syscalls, `arch_prctl` for TLS.
  - Done when: a static musl busybox runs its core applets.
- **M9b: process model and dynamic linking.**
  - Work: `fork`/`clone`/`execve`/`wait4` on top of the M2 COW, file-backed `mmap`, `ld.so` with glibc, pipes, `/proc`, `/dev`, `/tmp`.
  - Done when: bash runs scripts, and make builds a C project with gcc. git works on a local repository.
- **M9c: threads and signals.**
  - Work: `futex`, signal delivery and masks, `clone` threads across SMP, timers.
  - Done when: a multithreaded test suite (for example parts of the Linux Test Project) passes.
- **M9d: terminals.**
  - Work: ttys, ptys, job control, `ioctl`, `poll`/`epoll`.
  - Done when: nvim and htop are usable interactively.
- **M9e: networking.**
  - Work: sockets, a TCP/IP stack, virtio-net.
  - Done when: curl fetches over HTTPS and a simple server accepts connections.
- **Measured:** the M4 corpus apps (nvim, sh, make, git) run on Jako, and their speculation hit rate is reported next to the host-trace numbers in `docs/results/M4.md`.

## Beyond M8 (unscheduled)
- Level C branch adoption.
- A persistent filesystem.
- aarch64 and RISC-V arch crates.
- A JIT engine.
- ACPI power and thermal support.
- A batched submission ring (an idea borrowed from io_uring).
- UI foundations: an input stack and a compositor protocol.
