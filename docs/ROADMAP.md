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
    - With speculation on (counts as measured at the end of M6; M7's lookahead and adaptive threshold change admission, and the test checks thresholds rather than exact counts):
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

## M7 — First measurable demo ✅ (2026-12-02)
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
- **Result** (`docs/results/M7.md`, ADR-0031; KVM on a Ryzen 7 PRO 7730U, 100 realistic and 30 randomized sessions per side):
  - Rendered checksums are equal between off and on in every session of every configuration.
  - **Throttled storage** (20 MB/s, 2 ms per request):
    - app start p50 19.8 → 13.5 ms (−6.3 ms, 95% CI [−6.6, −6.1]);
    - open-next p50 9.85 → 8.82 ms (−1.0 ms, [−2.1, −0.5]); p95 is unchanged within its CI, because it is dominated by rendering large notes in the interpreter;
    - precision 81% of branches (79% of pages); recall 56.5% of page requests; 93% of cold misses avoided; waste ratio 18%; pool high-water mark 0.23 MiB of 32.
  - **Fast storage:** app start −0.3 ms; open-next p50 +0.14 ms (CI [−0.14, +0.72]). There is nothing left to hide, as expected.
  - **Randomized control:** precision falls to 60% (50% of pages), recall to 10.8%, and the waste ratio rises to 44%; the adaptive threshold ends higher (0.35 vs 0.25). The app start still gains, because it always opens the same note.
  - **Energy:** RAPL was not readable on the host, so the estimate uses an assumed 2 W per busy core: 0.009 J of speculative CPU over 100 sessions, 0.002 J of it wasted. With a readable `energy_uj`, `jako-trace-harness power` replaces the assumption with a measurement.
  - The first full run found that the learner's extension-class rule made every open-next prediction unprefetchable (ADR-0031). The kernel learner now keeps paths concrete.

## M8 — Whole-system snapshots & time-travel undo ✅ (2026-12-04)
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

**Built (ADR-0032, ADR-0033):**
- **Step boundaries.** Every key is a step. The kernel's undo worker freezes the machine, checkpoints it, thaws it, and only then delivers the key. F12 is the hotkey: it goes back one step.
- **Freeze** (`proc::freeze`): the scheduler parks every user thread it would dispatch, and CPUs running one are kicked with an IPI. Kernel threads and TLB shootdowns keep working.
- **A checkpoint holds:**
  - every process's address space as a COW snapshot (M2);
  - its registers, saved just *before* the syscall if it was blocked in one, so it executes the call again after a restore;
  - its handle table, pid, domain, args and heap cursor;
  - the tmpfs as a COW snapshot (ADR-0033);
  - the named pipes (new in M8).
- **Restore:** every user process is ended and the slot's processes start again from their registers, with their pids. Processes created since are gone, and processes that ended since come back. The tmpfs and the pipes go back with them.
- **Never rolled back:**
  - console output is reported as not undone;
  - the clock;
  - the RNG, re-seeded with `rdrand` and the TSC;
  - speculation, discarded;
  - the screen, which is redrawn by the compositor on `REDRAW`.
- **Memory:** a ring of 5 steps within a budget (`undo_budget=MiB`, default 64). A step costs the pages only it holds. Over budget or under memory pressure, the oldest steps are dropped, and the status bar says how far back undo goes. A dropped step's unshared pages are zeroed before they are freed.
- **The desktop** (`user/jako-desk`, `cargo xtask run --desktop`) is three ring-3 processes that talk over pipes:
  - `jwm`, the compositor, which owns the display handle and keeps every window's state in its own memory;
  - `jsh`, a shell (`echo` writes to the console, `note` appends to `/tmp/note.txt`, Escape or `exit` closes it);
  - `jnote`, which saves `/tmp/note.txt` on every key.
  - The kernel adds the Limine framebuffer, a polled PS/2 keyboard and a display syscall.

**Result** (in-kernel tests, all four boot configurations; the figures are from KVM on a Ryzen 7 PRO 7730U, with a debug kernel):
- ✅ **M8a** (`m8a_checkpoints_restore_every_process_byte_identical`):
  - The desktop's 3 processes change state over 9 steps: type `echo`, run it, focus the notepad, type, focus back, and close the shell. The ring keeps 5 steps and drops the 4 oldest.
  - **Two steps back:** all 3 processes are restored with byte-identical memory, registers and handles, compared by digests taken at the step. The closed shell comes back with its pid. The tmpfs matches, the clock has moved forward, and the RNG was re-seeded.
  - **Three more steps back:** the 6 bytes `echo` wrote to the console are listed as not undone, `note.txt` no longer exists, and the screen equals the step's.
  - **The restored processes carry on:** pressing Enter again gives exactly the screen the first Enter gave.
  - **Memory per step:** 196–276 KiB for a key, and about 5 MiB for the step where the shell exited (that slot alone keeps the whole shell).
  - **Freeze times:** at most 0.52 ms to checkpoint and 1.0–1.8 ms to restore.
  - **Budget:** a budget too small for any step keeps only the newest step.
  - **Frames:** referenced frames return to their baseline once the processes end and the slots drop.
- ✅ **M8b** (`m8b_files_match_their_step`): `jnote` saves `note.txt` on every key. Going back with the hotkey one step at a time through all 5 steps, the file equals its state at that step byte for byte, and the whole tmpfs digest matches. The notepad then carries on from the restored file.
- ✅ **M8c** (`m8c_hotkey_restores_the_screen_pixel_for_pixel`):
  - After each of 5 hotkey presses, the screen is read back from the framebuffer and compared with the screen captured at that step. Each comparison covers 993,280 pixels (1280×800 minus the status bar with the clock and the undo status), and every one is identical.
  - Before each press, the screen is checked to differ from the target.
- **Planted bugs make the tests fail:**
  - checkpointing a shared address space instead of a COW snapshot fails all three tests;
  - skipping the tmpfs restore fails M8a and M8b.
- **Under TCG** (as in CI), the three tests take about 4 s each.
- **Not yet:**
  - **Persistence:** the filesystem is in memory (ADR-0033; M9 needs it on disk).
  - **Network effects:** there is no network yet. The console is the effect that leaves the machine today.
  - **FPU/SSE state:** user code is soft-float.
  - **Restore granularity:** whole-machine only.
  - **Keyboard interrupts:** the keyboard is polled, because there is no IOAPIC driver.

## M9 — Linux binary compatibility (ADR-0020) — M9a ✅ (2026-12-04), M9b ✅ (2026-12-05)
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
- **M9c: threads and signals.** ✅ (2026-12-05)
  - Work: `futex`, signal delivery and masks, `clone` threads across SMP, timers.
  - Done when: a multithreaded test suite (for example parts of the Linux Test Project) passes.
  - **Changed:** instead of LTP (which needs much of M9d and `/proc`), two C test programs in `initramfs/defaults/etc/m9c/` are built with the host's gcc (`-O2 -pthread`, glibc) and run on the host for the reference; on Jako their output and status must be identical (ADR-0045).
  - **Result** (all four boot configurations; five extra 4-CPU runs under KVM):
    - ✅ `m9c_threads_behave_like_linux`: four threads add 400,000 times under a mutex; thread-local storage stays per-thread; 1,000 condition-variable round trips between two threads; joining returns values; a detached thread runs.
    - ✅ `m9c_signals_behave_like_linux`: `raise` runs a handler; a blocked signal stays pending and runs when unblocked; `SIGCHLD` on a child's exit; `SIGTERM` kills a child in `pause` (`WTERMSIG` 15); `alarm`; `nanosleep` returns `EINTR`; a pipe `read` with `SA_RESTART` resumes and gets its data; a handler runs on the alternate stack.
    - ✅ Host: `jako_linux::signal` (frame layout, `rt_sigreturn` restore, masks, bad frames).
    - All earlier tests still pass, including undo with the new shared group state.
  - **Not yet:** stop/continue and job control (M9d), `timer_create`, `signalfd`, queued real-time signals.
- **M9d: terminals.** ✅ (2026-12-05; htop 2026-12-09)
  - Work: ttys, ptys, job control, `ioctl`, `poll`/`epoll`.
  - Done when: nvim and htop are usable interactively.
  - **How it is tested (ADR-0046):** a host-built driver, `ptyrun`, runs a program on a pty and types scripted keys at it; the result (exit status and the file it leaves) must equal the same run on Linux. A real person's terminal is U5.
  - **Result** (KVM, 1 and 4 CPUs):
    - ✅ `m9d_terminals_behave_like_linux` (31 lines identical to Linux): canonical lines with echo, raw mode, erase/kill editing, `^D` end of file, `TIOCSWINSZ` → `SIGWINCH`, `^C` kills the foreground job; a shell-like session leader's job stops on `^Z`, continues on `SIGCONT`, stops on `SIGSTOP` and is reported by `wait4`; `poll`, `select`, `ppoll`, `epoll` and `eventfd`, including a pipe's `POLLHUP`.
    - ✅ `m9d_nvim_edits_a_file_on_a_pty`: nvim 0.12 inserts text, opens a line with a tab, deletes a line, writes and quits; the file is identical to Linux's.
    - ✅ `m9d_less_pages_a_file_on_a_pty`: less goes to the end, the start, searches, and quits.
    - ✅ `m9d_htop_runs_on_a_pty` (2026-12-09, with U5's `/proc`, `capget` and `prctl`): htop starts, draws, quits on `q`, and exits like it does on Linux.
    - ✅ Host: `jako_linux::tty` (13 tests).
  - **Not yet:** background-group `SIGTTIN`/`SIGTTOU`, `SIGHUP` on hang-up, undo of terminal state. (`/proc` came with U5.)
- **M9e: networking.**
  - Work: sockets, a TCP/IP stack, virtio-net.
  - Done when: curl fetches over HTTPS and a simple server accepts connections.
- **Measured:** the M4 corpus apps (nvim, sh, make, git) run on Jako, and their speculation hit rate is reported next to the host-trace numbers in `docs/results/M4.md`.

### M9a — static binaries ✅ (2026-12-04)
**Built (ADR-0034):**
- **Two personalities, one kernel.** A native Jako program carries a `Jako` ELF note (the user-space linker script emits it). Any other static ELF runs as a Linux process (`proc::spawn_program`). A Linux process has the same address space, scheduler class, trust domain, capability handles and undo as a native one; only its system calls differ.
- **`crates/jako-linux`** (portable, host-tested): the effect table of 124 system calls (unknown numbers are `EffectfulSkip`), Linux errno and the mapping from Jako errors, the psABI initial stack (`argv`, `envp`, auxv with `AT_PHDR`, `AT_RANDOM`, `AT_EXECFN`, ...), the descriptor table with shared open file descriptions, lexical path normalization, the memory map (`brk`, `mmap`, `munmap`, `mprotect`), and the `stat`/`dirent64`/`utsname` layouts.
- **`kernel/jako-kernel/src/linux.rs`:** 76 system calls: files (`openat`, `read`, `write`, `readv`/`writev`, `pread64`, `lseek`, `getdents64`, the `stat` family, `access`, `sendfile`, `ftruncate`, `fcntl`, `dup`/`dup2`/`dup3`), directories (`getcwd`, `chdir`, `mkdir`, `unlink`, `rmdir`), memory (`brk`, anonymous `mmap`, `munmap`, `mprotect`, `madvise`), `arch_prctl`, time, `getrandom`, identity and limits, and `exit_group`.
  - Memory is lazy: a region reserves addresses and a page is mapped zeroed on its first touch (a new demand-fault hook in the frame layer). The kernel's own user copies fault pages in the same way.
  - Paths resolve through the process's capabilities: the root handle (read-only) and the tmp handle (read-write) for `/tmp`. A write anywhere else is `EROFS`.
  - `openat` and the `stat` family feed the learner, and a path `stat` is served from a committed level-B branch, like the native calls.
  - Signals are recorded but never delivered (M9c): a signal a process sends itself takes its default action. File-backed `mmap`, `fork`/`execve` and pipes are M9b. Unsupported calls return `-ENOSYS` and are logged once per process.
- **FPU/SSE state and the FS base** are per thread: SSE is enabled on every CPU, each user thread has an `FXSAVE` area and an FS base, both switched in `switch_to`, and both are part of `UserRegs`, so undo checkpoints and restores them too (ADR-0032 had user code soft-float). `XSAVE` stays off, so no AVX state exists to leak.
- **The acceptance binary** is the unmodified busybox 1.35.0 static musl build, pinned by SHA-256. `cargo xtask` downloads it once into `build/cache/` and puts it at `/bin/busybox`.

**Result** (in-kernel tests, all four boot configurations; TCG, debug kernel):
- ✅ `m9a_busybox_applets_match_the_linux_reference`: 38 cases from `initramfs/etc/m9a/cases.txt` (`echo`, `cat`, `head`, `tail`, `sed`, `grep`, `sort` and `sort -n` of 3000 numbers, `uniq`, `cut`, `md5sum`, `sha256sum`, `ls`, `test`, `expr`, `printf`, `factor`, `seq` up to 1500 lines, `awk` with floating point, `mkdir`/`cp`/`cmp`/`rm`/`rmdir` in `/tmp`, `sleep`, and an error case) give the expected output and exit status byte for byte. No case hits an unsupported call.
- ✅ `m9a_fpu_state_is_per_thread`: three `awk` processes sum 30 000 terms of the harmonic series at once, preempted against each other, and each prints the exact sum. With the FPU switch removed (a planted bug), the sums come out wrong and the test fails. On 1 CPU the three are dispatched about 145 times between them; with 4 CPUs each mostly has a CPU to itself, so the 1-CPU runs are the ones that prove the switch.
- ✅ `m9a_linux_process_survives_undo_mid_computation`: a Linux process is checkpointed in the middle of its floating-point loop, finishes, and is restored. It comes back byte-identical (memory, registers including FPU/SSE state and FS base, handles) and prints the same sum again.
- **The Linux reference.** The expected outputs were written from the documented behaviour of each applet and from the host's own tools for file-dependent results (`sort`, `md5sum`, ...). `cargo xtask m9a-reference` runs every case with the same busybox binary on a Linux host and compares byte for byte; `--write` takes the host's output. **That host run is still to be done** (it executes the downloaded binary on the host, which the build does not do by itself).

### M9b — process model and dynamic linking ✅ (2026-12-05)
**Built (ADR-0041):**
- **Loading:**
  - static and dynamic, fixed-address and position-independent executables;
  - glibc's `ld.so` loaded from the process's own namespace;
  - `#!` scripts;
  - private (and shared read-only) file mappings.
- **Processes:**
  - `fork`, `vfork` and `clone` (processes) with copy-on-write address spaces;
  - `execve`, which keeps the pid and moves the record to a new thread atomically;
  - `wait4`, orphan reaping, and descendants' output captured for the process the kernel started.
- **Pipes:** anonymous pipes with end-of-file, `EPIPE`/`SIGPIPE` and partial, blocking writes. Whether an end is held is found by scanning live descriptor tables.
- **Files:** `rename`, symbolic links in the image, and `getresuid`, `statfs`, `times`, `sysinfo`, process-group stubs. Mode, owner and time changes succeed without effect until M11.
- **The image's Linux userland** (`linux/usr`, usr-merged):
  - busybox and its applets;
  - **bash, make and git imported from the host** with their libraries and `ld.so`;
  - expected outputs made by running the same binaries on the host;
  - `cargo xtask m9b-gcc` adds the gcc toolchain (about 70 MB).
- **Tooling:** `test=PREFIX` on the kernel command line runs a subset of the boot tests (`cargo xtask run --tests --kernel-arg=test=m9`).

**Result** (in-kernel tests, all four boot configurations; the gcc case under KVM):
- ✅ `m9b_bash_runs_scripts_like_linux`: two scripts give output identical to Linux, byte for byte.
  - The first covers variables, arithmetic, functions, arrays, associative arrays, string operations, here-documents and `printf`.
  - The second covers pipelines through busybox programs, command substitution, `while read` from a file and from a pipe, subshell and pipe statuses, `yes | head` (the writer ends by `SIGPIPE`), background jobs and `wait`.
- ✅ `m9b_make_runs_recipes_through_sh`: GNU make builds, finds everything up to date, cleans, and builds one target, through `/bin/sh` (bash).
- ✅ `m9b_git_works_on_a_local_repository`: `init`, `add`, `status`, `commit`, `log`, `diff --stat`, `checkout -b`, `merge`, `rev-parse`, `cat-file` and `show`. Every commit and tree hash equals the one git computes on Linux.
- ✅ `m9b_gcc_make_builds_a_c_project` (`cargo xtask m9b-gcc`):
  - make runs gcc, which runs cc1, as, collect2 and ld, on a two-file C project;
  - the program runs and prints the expected output with exit status 7;
  - `main.o`, `util.o` and the linked program are **bit-identical** to the same build on the host (equal SHA-256).
  - The default `test-boot` image has no toolchain, so there the test says it is skipped.
- Two SMP races were found by the 4-CPU runs and fixed:
  - `exec` now moves the process record in one step, so a parent's `wait` never sees its child missing;
  - pipes closed by `exec` are woken only after the new descriptor table is in place (git's child-notifier pipe hung otherwise).
- **Not yet** (M9d): shared file offsets across `fork`, `/proc`, `poll`/`select`, terminals. (Threads and signal delivery: M9c.)

## Platform phase: a modern OS on Jako (planned 2026-12-05)
The work below turns Jako from a research kernel into an installable OS with a desktop. It is decided in ADR-0035 to ADR-0038 and still has two open questions, OPEN-20 and OPEN-21. It shares one storage model (ARCHITECTURE §15) and one design-asset contract (ARCHITECTURE §16).

It runs as **two tracks:**
- the **platform track** (M10–M13): storage, upgrades, hardware, installer;
- the **UI track** (U1–U6), which grows the existing M8c desktop step by step. **Every platform milestone ends with something visible in the UI.**

```mermaid
flowchart LR
  subgraph P["Platform track"]
    M10["M10 namespaces,<br/>four domains"] --> M11["M11 JakoFS"] --> M12["M12 OS generations,<br/>upgrades"] --> M13b["M13b installer"]
    M13a["M13a hardware<br/>baseline"] --> M13b
  end
  subgraph L["Linux track"]
    M9b["M9b fork/exec,<br/>ld.so, /proc"] --> M9c["M9c threads,<br/>signals"] --> M9d["M9d ttys"]
  end
  subgraph U["UI track"]
    U1["U1 theme, text,<br/>asset intake"] --> U2["U2 IRQ input,<br/>pointer"] --> U3["U3 windows,<br/>widgets"] --> U4["U4 files,<br/>settings"] --> U5["U5 terminal"] --> U6["U6 system apps"]
  end
  M10 --> M9b
  M10 --> U4
  M11 --> U4
  M9d --> U5
  M12 --> U6
  M13b --> U6
  M13a --> U2
```

The suggested order: **U1 and M10 first** (they are independent), then M9b, M11, U2, U3, M9c/d, U4, M12, M13a, U5, M13b, U6. M9e (networking) can come in anywhere after M9c.

**Design assets** can arrive at any point. They go through the intake (ARCHITECTURE §16), which blocks no milestone and never changes code outside the theme layer. Each U milestone ends with a **design checkpoint**: the current theme is reviewed against its slots, and the missing ones are listed.

### Hardware target (ADR-0038)
x86_64 PCs and laptops from about **2011 to 2026**: Sandy Bridge and later on Intel, Bulldozer and later on AMD.
- **Firmware:** legacy BIOS (or UEFI with CSM), UEFI x86_64 and 32-bit UEFI.
- **Storage:** AHCI (SATA) and NVMe.
- **Input:** i8042 (built-in laptop keyboards, and PS/2 or legacy-emulated USB) and xHCI with USB HID.
- **Display:** the firmware framebuffer (GOP or VBE).

Secure Boot has to be off for now (ADR-0038).

**Test machines (ADR-0049):** an HP EliteBook 645 G10 (AMD Zen 4, UEFI), booted from USB only. No BIOS-era machine yet.

## M10 — Namespaces and the four domains (ADR-0035) ✅ (2026-12-05)
**Goal:** every process sees a *namespace*: a table of names, each mapped to a directory capability. Native programs see the four domains. Linux programs see a classic Linux tree, projected from the same objects.
- **Native view:** `/os` (the read-only OS image), `/cfg` (configuration overrides), `/data` (durable user data), `/scratch` (ephemeral data with lifespans). Today's initramfs moves under `/os`, and `/tmp` moves under `/scratch`.
- **Linux view:** the mapping table in ARCHITECTURE §15.3.
  - `/etc` is an overlay of `/os/defaults/etc` and `/cfg/system/etc`. A write copies the file up into `/cfg`.
  - `/proc`, `/dev` and `/sys` are synthetic and kernel-generated (the minimum M9b needs).
- **Symbolic links** in the tmpfs and in path resolution. A link can never point outside the namespace's capabilities. ld.so and every Linux userland need them (M9b).
- **Inheritance:** a child gets its parent's namespace (or a narrower one), the way it gets handles. A terminal's process tree therefore shares one `/tmp`.
- **Lifespans:** `/scratch/boot` is cleared on boot, `/scratch/session/<id>` on logout, and `/scratch/cache/<app>` can be dropped under memory pressure. Everything is still in RAM until M11.
- Undo (M8) checkpoints the namespace tables with the processes.
- **Visible in the UI:** the status bar shows the session, and `jsh` gets `ls` and `cd` across the four domains.
- **Done when:**
  - the 38 busybox M9a cases pass unchanged under the Linux view;
  - a Linux process writing `/etc/motd` leaves `/os` untouched and creates `/cfg/system/etc/motd`, and a native `cfg diff` lists exactly that file;
  - a host-tested property: resolving any path in either view never reaches an object outside the namespace's capabilities, including through `..`, symbolic links and overlay copy-up;
  - two shells started in different sessions see different `/tmp`s, and a child sees its parent's.

**Built (ADR-0040):**
- **Namespaces** (`kernel/jako-kernel/src/namespace.rs`) are immutable tables of synthetic directories, one per `(session, view)`, which a process's root handle names. The tmp handle names the session's `/tmp`.
- **Every writable domain is a top-level directory of one tmpfs** (`cfg/`, `data/`, `scratch/`), so undo's single snapshot still covers them all.
- **The OS image** is mounted at `/os`, and its `etc/` moved to `defaults/etc/`.
- **Paths** are walked by the portable `jako_fs::ns` walker (`..` by the walk's own stack, symbolic links, `Loop`).
- **`/etc`** is a `jako_fs::overlay` directory (copy-up, `.wh.` whiteouts, image directories mirrored at boot).
- **Symbolic links** are in the tmpfs. The Linux personality gained `symlink(at)`, `readlink(at)` and `lstat`, and resolves everything through its root handle.
- **`/dev/null`, `zero`, `random`, `urandom`;** `/proc` and `/sys` are empty until M9b.
- **`scratch/cache`** is dropped first when memory runs low, and a session's scratch scope is removed when the session ends.
- **`CFG_DIFF`** (23) and `jsh`'s new commands: `ls PATH`, `cd`, `pwd`, `cat PATH`, `cfg diff`.
- **`wasmrt`** looks a program path up in the namespace, then in `/os`.

**Result** (in-kernel tests, all four boot configurations; host tests):
- ✅ The 38 busybox cases of M9a pass unchanged under the Linux view (`m9a_busybox_applets_match_the_linux_reference`).
- ✅ `m10_etc_writes_copy_up_into_cfg_and_cfg_diff_lists_them`:
  - busybox `cp` onto `/etc/motd` leaves the image byte-identical and creates `/cfg/system/etc/motd`;
  - `cfg diff` is exactly `M motd`;
  - `rm /etc/m9a/dups.txt` leaves a whiteout that `ls` hides (`D m9a/dups.txt`), and `mkdir /etc/app` with a file in it gives `A app/` and `A app/app.conf`.
- ✅ `m10_symlinks_resolve_and_never_widen_a_capability`:
  - absolute and relative links work for busybox `ln -s`, `cat` and `readlink`, and a loop gives `ELOOP`;
  - from the session's tmp handle, `..`, `/` and climbing links are all `NotCapable`.
- ✅ `m10_sessions_have_their_own_tmp_and_children_share_it`: two sessions see different `/tmp`s, a child started in its parent's session sees the parent's files, and ending a session removes its scratch scope.
- ✅ `m10_caches_drop_and_devices_work`:
  - `/var/cache` (`scratch/cache`) is emptied under pressure while `/var/lib` (`data/system/var/lib`) is kept;
  - `ls /dev`, `/dev/null`, `/dev/zero` and `/dev/urandom` behave as on Linux.
- ✅ Host:
  - `jako_fs::ns` checks 12 000 random walks over 300 random trees with random links: no handle walk reaches a node outside its start, and no root walk is `NotCapable`;
  - `jako_fs::overlay` has five tests (copy-up, whiteouts, merged listing, directory removal, diff).
- Every earlier boot test passes with the new layout. The analyzer and `cat.wasm` tests now name `/os/...` paths.

## M11 — JakoFS: the persistent filesystem, with Linux semantics (ADR-0036)
**Goal:** ADR-0033's tmpfs structure, on disk:
- writes are crash-consistent;
- every block is checksummed;
- snapshots are cheap;
- Linux programs see the semantics they expect from ext4 or btrfs.

Inode version counters stay the same numbers that speculation validates and undo restores.
- **Format work:**
  - a writable virtio-blk driver, with flush/FUA;
  - `jako-fs::jakofs` (portable, host-tested): a CoW B-tree, extents, dynamic inodes, a superblock ring with transaction generations, and checksums on every block;
  - subvolumes for `/os/<gen>`, `/cfg` and `/data`, with O(1) snapshots;
  - reflinks (`FICLONE`, `copy_file_range`).
- **Linux semantics** (the checklist in ADR-0036):
  - owners and modes, and timestamps in nanoseconds (this needs the CMOS RTC for wall-clock time);
  - hard links and symbolic links;
  - atomic `rename`, including `RENAME_NOREPLACE` and `RENAME_EXCHANGE`;
  - sparse files, `fallocate` and hole punching;
  - xattrs;
  - `flock` and POSIX locks;
  - `fsync` and `fdatasync`;
  - shared writable `mmap`;
  - 255-byte names and files larger than 4 GiB;
  - `statx` and `d_type`.
- **Other volumes:** a FAT32 reader and writer (also needed for the ESP in M13b) and read-only ext4, so Jako can use USB sticks and read Linux partitions.
- Host tools in xtask: `mkfs`, `fsck`, and building the `/os` image on the host.
- Undo steps over `/data` become in-memory snapshots of the open transaction.
- **Visible in the UI:** files survive a reboot, and the status bar shows the disk.
- **Done when:**
  - **crash consistency** (host): on a simulated device that drops unflushed writes at every possible crash point of a randomized workload, every mount succeeds, shows exactly some committed generation, and keeps all `fsync`ed data;
  - **corruption:** a flipped bit in any block is detected and reported, never returned as data;
  - **POSIX conformance:** the pjdfstest suite passes on JakoFS, run by the Linux personality (after M9b), apart from a listed set of documented exceptions;
  - **real programs:** `tar` and `git` round-trip a source tree byte for byte, including modes, links and timestamps, and `git clone` of a local repository uses reflinks;
  - a file written in `/data` survives a reboot, and M8b's file-undo test passes on JakoFS.

**Split (ADR-0042):** M11a (persistence, crash safety, integrity) ✅ 2026-12-05; M11b (Linux file semantics, paging on demand, pjdfstest, FAT32/ext4) next.

**M11a built:**
- `jako_fs::jakofs`: format, mount and copy-on-write commits of the tmpfs's `cfg/` and `data/`, with CRC32C on every pointer and a ring of four superblocks.
- Multi-disk virtio-blk with writes and flush.
- `kernel/jako-kernel/src/data.rs`: the data disk, commits on `sync`/`fsync` and every 2 s.
- `cargo xtask run --data-disk=FILE`.
- `test-boot` gives every boot a fresh data disk and adds a two-boot persistence check.

**M11a result:**
- ✅ Host (`jako_fs::jakofs`, 7 tests):
  - **crash consistency:** 12 rounds of random creates, writes, removals and renames. Each commit is cut after every possible write, with the unflushed writes all lost, all kept, or kept at random. Every crashed device mounts and shows exactly the last committed state or the new one;
  - **corruption:** a flipped bit in any used block of any generation is either harmless (an unused copy) or detected. A torn newest superblock falls back to the previous generation; anything else is `Corrupt`, never wrong data;
  - a one-page change commits with at most 4 block writes;
  - the superblock ring wraps and freed blocks are reused (40 rewrites on a 28-block disk);
  - a sparse file, a symbolic link and nested directories round-trip.
- ✅ In-kernel:
  - `m11_data_survives_a_reboot`: two boots on one disk; payload, link and `/cfg` change are all found, and `cfg diff` is still `M motd`;
  - `m11_sync_commits_what_changed_and_the_disk_matches`: busybox `sync` commits once, a second `sync` writes nothing, and a fresh mount equals the live tree;
  - `m11_an_undo_restore_is_what_gets_committed`.

## M12 — OS generations and atomic upgrades (ADR-0037, ADR-0048) — M12a ✅, M12b ✅ (2026-12-05) except UEFI `BootNext`
**Goal:** the OS is replaced as a whole, never patched in place, and a failed upgrade rolls back by itself.
- **Generations:** each OS version is a read-only subvolume `/os/<gen>`, verified by a signed Merkle root. The ESP holds the kernel and boot module of the last 3 generations.
- **Upgrade:**
  - stage the new generation in the background;
  - verify it;
  - snapshot `/cfg` and `/data/system`;
  - run the migrations against the snapshot;
  - boot it **on trial**.
- **Trial boots and rollback** (ADR-0037):
  - **UEFI:** the trial uses the firmware's one-shot `BootNext`, so if the new version fails at any point, even in its first instruction, the next boot is the old one;
  - **BIOS:** "revert first, confirm later";
  - the new version becomes the default only after a health check passes: the desktop is up, `/data` is mounted, and the services are running;
  - a failed trial brings back the previous generation with its `/cfg` snapshot, and the user is told.
- User data in `/data` is never rolled back by an OS rollback. Only `/data/system` is.
- **Visible in the UI:** the status bar shows the OS version and a "rolled back" notice.
- **Done when:**
  - an upgrade cut off at every step (power loss injected by the test) boots either the old or the new generation, never a mix;
  - under OVMF, a generation whose kernel panics on its first instruction rolls back on the next boot without anyone touching the machine;
  - under SeaBIOS, a generation that fails its health check rolls back automatically;
  - `/cfg` is restored and `/data` is untouched;
  - a user's `/cfg` change made before the upgrade survives the migration.
- **Built (ADR-0048):**
  - **M12a (the boot disk):** `jako-disk` (portable; GPT, FAT32, the slot layout of `limine.conf`, manifests with SHA-256), checked against `mkfs.fat`, `fsck.fat` and 7-Zip; `cargo xtask disk` and `run --boot-disk=FILE` build and boot a GPT disk under SeaBIOS and OVMF; the kernel knows its generation (`gen=N`) and mounts `/cfg` and `/data` from the disk's JakoFS partition.
  - **M12b (upgrades):** update bundles (`jako_disk::bundle`, `cargo xtask bundle N`, `run --bundle=FILE`); the kernel upgrader (`upgrade.rs`): stage into a free slot, read back against the manifest, snapshot `/cfg`, arm the trial; on the trial, `trying` then revert first, a health check, and confirm or fail; the old generation rolls back `/cfg` and records the rollback. Every durable step is a single-sector write, in an order where each prefix means one thing.
  - The status bar shows the running generation, and "rolled back from N" after a rollback.
  - `cargo xtask test-upgrade`: SeaBIOS and OVMF, a healthy upgrade and a trial that fails its health check, then a power cut after each durable step.
- **Result** (KVM, 2026-12-05):
  - ✅ `cargo xtask test-upgrade`, 19 scenarios: an upgrade and a trial that fails its health check, each under SeaBIOS and OVMF; a power cut after each durable step 2–15 (SeaBIOS); and 1 → 2 → 3 → 4 with a cut after step 1, where the last upgrade replaces the oldest generation. Each ends on exactly the expected generation, with the running generation's files matching its manifest, the user's `/cfg` change kept, the trial's `/cfg` change gone after a rollback, and the trial's `/data` file kept.
  - A cut after step 6 first left generation 2 listed but never armed, and it was never retried; it is now staged again into its own slot.
  - ✅ `test-boot` unchanged (all four configurations and both persistence boots); `jako-disk` 12 host tests, including the bundle format (GNU tar lists and extracts bundles).
- **Not done yet:** UEFI `BootNext` (so under OVMF a generation that panics before its first write is still booted again: the "first instruction" criterion is open); `/data/system` beyond `/cfg`; migrations; a signed root for `/os`.

## M13a — Hardware baseline: 2011–2026 PCs (ADR-0038) ✅ in QEMU (2026-12-09); real machines pending
**Goal:** Jako boots and is usable on real machines in the target range, not only in QEMU.
- **ACPI tables:**
  - the MADT (LAPIC, x2APIC, IOAPIC, interrupt overrides);
  - the FADT (reset and the power-off registers, with the minimal AML for `\_S5`);
  - the MCFG (PCIe ECAM);
  - the HPET when it is present. Otherwise the TSC is calibrated through CPUID leaf 0x15 or the PIT.
- **x2APIC mode**, which many machines from 2016 on start in.
- **Storage:** AHCI and NVMe drivers, read and write, with MSI or MSI-X.
- **Input:** the xHCI controller with USB HID keyboards and mice in boot protocol, plus hubs. UEFI-only machines have no PS/2 emulation, so this is required.
- **Clock:** the CMOS RTC (if M11 has not already added it).
- **Boot:** 32-bit UEFI (`BOOTIA32.EFI`, booting the 64-bit kernel) for the 2013–2016 tablets and netbooks that need it.
- **Visible in the UI:** a "This computer" panel (CPU, memory, disks, firmware), which is also the hardware report.
- **Done when:**
  - the QEMU matrix boots to the desktop with no PS/2 device:
    - `pc` with SeaBIOS and `q35` with OVMF;
    - AHCI, NVMe and virtio disks;
    - `qemu-xhci` with `usb-kbd` and `usb-mouse`, and `q35,i8042=off`;
    - `-smp 1` and `-smp 8` with x2APIC;
  - power-off and reboot work through ACPI in every configuration;
  - `docs/results/HARDWARE.md` records real machines, at least one BIOS-era and one UEFI-only, with what works and what doesn't.
- **Built (ADR-0051):** `jako-acpi` FADT, `\_S5`, MCFG and HPET; ACPI power-off and reset; x2APIC; all-bus PCI scan and memory BARs; AHCI and NVMe (`kernel/.../storage/`); xHCI with HID boot keyboards and mice (`usb.rs`); the CMOS RTC; TSC from CPUID 0x15, the PIT or the HPET; the hardware report (`HW_REPORT`, "This computer" in Settings); `cargo xtask test-hw`; `JAKO_MACHINE` and `JAKO_USB` for `run` and `screenshot`.
- **Result** (2026-12-09):
  - ✅ `cargo xtask test-hw`, six machines, each running the M11 data-disk tests on its disk and `m13a_hardware_matches_the_machine`, and each ending through ACPI with no debug-exit device: `pc` + SeaBIOS + virtio + PS/2 (S5); `q35,i8042=off` + OVMF + AHCI + USB keyboard and mouse, 8 CPUs (reset register); `q35` + OVMF + NVMe, 4 CPUs, TSC from the HPET (S5); `q35,i8042=off` + SeaBIOS + NVMe + USB, 8 CPUs (reset); `pc` + OVMF + AHCI + USB (S5); `q35` + SeaBIOS + AHCI under TCG, 2 CPUs, xAPIC (S5).
  - ✅ The desktop on `q35,i8042=off` with only USB input: F7 opens a terminal and typed commands run (`JAKO_MACHINE=q35,i8042=off JAKO_USB=1 cargo xtask screenshot --keys=...`).
  - ✅ 8 CPUs in x2APIC mode: the M2, M5b, M9c and U5 tests pass.
  - ✅ Host: `jako-acpi` 6 tests, `jako_core::time` 2 tests.
  - ⏸ Real machines: none recorded yet (`docs/results/HARDWARE.md` says how). The EliteBook 645 G10 is the UEFI-only one; there is still no BIOS-era machine (ADR-0049).
- **Not yet:** MSI/MSI-X completion for AHCI/NVMe/xHCI (all polled), USB hubs and hot-plug, 32-bit UEFI (untested: no IA32 OVMF on the host), ECAM (the MCFG is parsed, not used).

## M13b — Bootable installer (ADR-0038) ✅ in QEMU (2026-12-10); real machines pending
**Goal:** one image, written to a USB stick or a DVD, boots on BIOS and UEFI machines in the target range. It partitions a disk, installs Jako, and the installed disk boots on its own.
- **The installer image:**
  - a hybrid ISO, bootable as a USB stick and as a DVD;
  - the whole live system is a boot module, which the firmware loads into memory, so the installer needs no USB-storage driver;
  - at least 2 GiB of RAM (*to measure*).
- **Disk layout (GPT with a protective MBR):**
  - a BIOS boot partition (1 MiB);
  - a FAT32 ESP (512 MiB), which holds Limine and the kernels of the listed generations and serves BIOS and UEFI alike;
  - JakoFS for the rest.

  Disks over 2 TiB and 4K-sector disks are supported.
- **Targets:** a whole disk, or an existing empty partition. Partitions of other systems are never resized.
- **Work:**
  - a portable GPT and FAT32 writer, host-tested against `sgdisk`, `fsck.fat` and `mtools`;
  - a Rust port of `limine bios-install` (Limine is BSD-2-Clause);
  - a UEFI boot entry written through the runtime services, with the fallback path `\EFI\BOOT\BOOTX64.EFI` as well;
  - a text-mode installer (the graphical one is U6).
- **Done when** (`cargo xtask test-install`):
  - on each of SeaBIOS and OVMF, and with virtio-blk, AHCI and NVMe targets, the ISO with an empty 8 GiB disk installs by script;
  - QEMU then reboots with **only the disk** and reaches the desktop;
  - a file written in `/data` survives a second reboot, and `fsck` is clean;
  - a disk installed under BIOS also boots under OVMF, and the reverse;
  - one real BIOS machine and one real UEFI-only machine are recorded in `docs/results/HARDWARE.md`.
- **Built (ADR-0052):** `jako_disk::install` (the layout and the whole-disk writer, also used by `cargo xtask disk`); the kernel installer (`install.rs`), which takes the kernel file and the initramfs already in memory and the boot loader files under `/install`; the `INSTALL` system call; `install` in `jsh`; `cargo xtask test-install`.
- **Changed:** `limine bios-install` is not ported. Its output for the fixed layout (boot code and stage 2) is made at build time and copied. No UEFI boot entry is written; the fallback path boots the disk. Whole disks only.
- **Result** (2026-12-10, KVM, 2 CPUs, 2 GiB):
  - ✅ `cargo xtask test-install`: for SeaBIOS and OVMF × virtio-blk, AHCI and NVMe, the ISO installs on an empty 8 GiB disk (`m13b_install_writes_a_disk_that_boots`). The disk alone then boots as generation 1 with `/data` on its own partition and writes `/data` (`m11_data_survives_a_reboot`). It boots again under **the other firmware** and the files are there. 6 cases, 18 boots, 15–45 s a case.
  - ✅ Host: `jako-disk` `install_writes_a_bootable_layout`.
  - ✅ `install` in `jsh` lists the disks on the desktop.
  - ⏸ Real machines (as M13a).
- **Not yet:** installing into an existing empty partition; 4K-sector disks; >2 TiB disks are untested; `fsck` is the mount check only; the UEFI boot entry (with M12's `BootNext`).

## UI track
Each step builds on the M8c desktop (`jwm`, `jsh`, `jnote`) and keeps the M8 undo and pixel tests passing. The open decisions are OPEN-20 (the rendering stack) and OPEN-21 (the token schema).

### U1 — Theme, text and asset intake ✅ (2026-12-05)
- A theme layer: `theme.toml` with tokens and slots, and generated fallbacks for every slot (ARCHITECTURE §16).
- `cargo xtask assets intake`, with license checks extended to `assets/`.
- TrueType text in `jwm` (one UI font and one monospace font, with a bundled open-licensed default).
- The existing desktop is restyled through the tokens: window frames, the status bar and a wallpaper slot.
- **Done when:**
  - two themes render the desktop and switching between them changes no code;
  - a theme with no assets still renders, from the fallbacks;
  - the M8c pixel test passes under both themes;
  - an intake of a sample batch produces a slot report.
- **Built (ADR-0039):**
  - `crates/jako-theme`: the theme file, tokens, slots and fallbacks, the `.jfa` font atlas and `.jim` image formats, our own glyph rasterizer and a canvas;
  - `cargo xtask` bakes the shipped themes (`jako-dark`, the default; `jako-light`; the empty `fallback`) into `/os/share/themes`, with Noto Sans and Noto Sans Mono (OFL-1.1);
  - `jwm` draws only through tokens and slots: anti-aliased text, a gradient or wallpaper desktop, accent title bars;
  - `cargo xtask assets intake DIR` writes `INTAKE.md`;
  - `cargo xtask screenshot [--theme=NAME] [--keys=...]` saves the desktop as a PNG;
  - `cargo xtask run --desktop --theme=NAME` boots into a theme.
- **Result:**
  - ✅ `u1_two_themes_render_with_no_code_change`: the same `jwm` binary renders `jako-dark` and `jako-light`. Six probe pixels per screen (bar, desktop, focused and unfocused title, border, body) equal the theme files' tokens, the two screens differ, and no theme argument gives `jako-dark`.
  - ✅ `u1_a_theme_without_assets_renders_from_fallbacks`: the empty `fallback` theme, and a theme that isn't installed, both render the defaults with the bitmap font. A theme name with a path in it is refused.
  - ✅ `u1_hotkey_restores_the_light_theme_pixel_for_pixel`: the M8c test under `jako-light` (and `m8c_...` itself under the default `jako-dark`).
  - ✅ Host:
    - `jako-theme`: 16 tests (parsing and warnings, round trips, coverage area of a square, a circle and a hole, atlas bounds, fallbacks, clipping);
    - xtask: 4 tests (the shipped fonts bake, every shipped theme installs, PNG decoding, an intake of a sample batch proposes slots and reports the gaps and a missing license).
  - **Design checkpoint (U1):** every fixed slot has a fallback. The shipped themes fill `font/ui` and `font/mono`. `wallpaper/default`, `cursor/default` and every `icon/*` slot are waiting for the first batch of design assets.

### U2 — Interrupt-driven input and a pointer ✅ (2026-12-05)
- IOAPIC routing from the ACPI MADT (pulled forward from M13a).
- i8042 keyboard and mouse on interrupts instead of the M8 polling.
- A cursor (the `cursor/*` slots), focus by click, and key repeat.
- The xHCI HID devices join when M13a lands.
- **Done when:** a key or mouse event reaches the focused client with p95 under one frame (16.7 ms) under KVM (*to measure*), and undo restores the focus and the pointer state.

- **Built (ADR-0043):**
  - `crates/jako-acpi`;
  - I/O APIC routing from the MADT;
  - interrupt-driven i8042 keyboard and mouse;
  - pointer records with click-as-step;
  - cursor and click-to-focus in `jwm`;
  - `screenshot` mouse commands.
- **Result:**
  - ✅ `u2_keys_and_the_mouse_arrive_by_interrupt`: a scancode typed through the i8042 is delivered; a mouse packet moves the cursor (checked at its pixels); a click focuses the other window.
  - ✅ `u2_input_reaches_the_screen_within_a_frame`: 30 keys from the i8042 to the next presented frame take p50 11.0 ms and p95 12–13 ms under KVM (debug kernel, including the undo checkpoint of every key). Under emulation it is reported, not checked.
  - ✅ `u2_undo_restores_the_focus_and_the_pointer`: F12 after a click gives back the focus and the screen, pixel for pixel.
  - ✅ Host: `jako-acpi` (RSDP v1/v2, root tables, a QEMU-like MADT with overrides, and bad checksums and lengths).
  - **Design checkpoint (U2):** `cursor/default` is used when a theme has it; the generated arrow stands in until then.

### U3 — Windows and widgets ✅ (2026-12-05)
- Shared-memory surfaces as kernel objects, with damage rectangles and frame callbacks; undo checkpoints them.
- Window management: moving, resizing, stacking and virtual workspaces.
- A portable toolkit crate, `jako-ui`, with layout, text input, buttons, lists, scrolling and menus, all styled only through tokens.
- `jsh` and `jnote` are ported to it.
- **Done when:** scripted mouse sessions (the M7 runner extended to the pointer) open, move, resize and close windows, the screens match their references, and undo restores the window layout.

- **Changed (ADR-0044):** windows are retained widget trees drawn by the compositor, not shared-memory surfaces (those would not survive an undo restore).
- **Built:**
  - `crates/jako-ui`: widget trees, wire form, layout, rendering, hit-testing;
  - floating windows with z-order, move, resize, raise, close box and four workspaces (F1–F4);
  - `jnote` ported to the toolkit.
- **Result:**
  - ✅ `u3_windows_move_resize_raise_and_close`: exact mouse packets through the i8042 drag a title bar (the window moves and is on top), drag the grip (the right border follows), click another window (it is raised and focused), and click the close box (the notepad exits).
  - ✅ `u3_a_toolkit_button_reaches_its_app`: the kernel finds Clear with the same layout code the compositor uses; a click there empties the note file.
  - ✅ `u3_undo_restores_the_window_layout`: F12 after a drag gives back the earlier screen, pixel for pixel.
  - ✅ Host: `jako-ui` (round trips and malformed trees, layout and hits, rendering with tokens).
  - **Design checkpoint (U3):** buttons and fields use four new tokens, set in both shipped themes. No icon slots are used yet.

### U4 — Files and Settings (needs M10 and M11) ✅ (2026-12-05)
- **A file manager** over the four domains: workspaces in `/data`, the user's own folders, and per-workspace snapshots.
- **Settings**, a UI over `/cfg`:
  - every setting shows its default;
  - a "changes" view is `cfg diff`;
  - any earlier version can be restored;
  - the theme is chosen here.
- **Done when:** a scripted session creates a workspace, changes a setting, rolls it back, and switches the theme, and each step matches its reference.

- **Built (ADR-0047):**
  - `jsettings` (F6): desktop settings with values, defaults, `cfg diff`, kept versions, restore and reset; the theme and clock apply at once;
  - `jfiles` (F5): `/data` browser, workspaces, snapshots and restore;
  - `jako-settings` (portable): the file format, the schema, version names;
  - the `LAUNCH` system call; the compositor rereads the settings on a `Settings` message.
- **Result** (KVM; all four boot configurations in test-boot):
  - ✅ `u4_settings_change_roll_back_and_reset`: F6, pick jako-light → the bar is in jako-light's color, `desktop.conf` says so, and `cfg diff` lists `M jako/desktop.conf`; restore → dark again, and the light version is kept as version 2; defaults → the file is gone from `/cfg` and from `cfg diff`.
  - ✅ `u4_files_workspace_snapshot_and_restore`: F5, new workspace → `/data/workspaces/workspace-1`; open it, snapshot → `/data/snapshots/workspace-1/0001` holds the file; change and add files, restore → the snapshot's contents exactly.
  - ✅ Host: `jako-settings` (6 tests).
  - The steps are checked by state and pixels, not stored screen images, so a theme's assets can change without new references.

### U5 — Terminal (needs M9d) ✅ (2026-12-09)
- A terminal emulator over ptys, which runs Linux programs in the Linux view and native ones in the native view.
- **Done when:** a scripted session edits a file in nvim, builds it with make, and runs htop, inside the terminal.
- **Also in U5 (ADR-0049):** the minimal synthetic `/proc` htop needs, and htop on the build host, which also enables M9d's skipped htop test.
- **Built (ADR-0050):** `crates/jako-vt` (the emulator and the row-update wire format); `jterm` (F7); `jwm` draws terminal grids; `PTY_SPAWN`/`PTY_SIZE`; extended keys and modifiers; `PTY_READY` events; the synthetic `/proc`.
- **Result** (KVM, 4 CPUs):
  - ✅ `u5_terminal_edits_builds_and_runs_htop`: F7 opens a terminal running bash; nvim writes `hello.txt`; `make` builds `shout.txt` from it with `tr` (gcc is only in the `m9b-gcc` image); htop starts and quits with status 0; the screen equals a full redraw.
  - ✅ `u5_proc_shows_processes_cpu_and_memory`: `ps` and `top -b -n 1` (busybox) list a sleeping process with its command line; `/proc/self/stat` has 52 fields; `meminfo`, `uptime` and `loadavg` parse.
  - ✅ Host: `jako-vt` 21 tests.
  - ✅ `m9d_htop_runs_on_a_pty` now runs too (it was skipped): htop's exit status equals Linux's.
- **Not yet:** scrollback, undo of terminal state, copy and paste.

### U6 — System apps (needs M12 and M13b)
- An update center (stage, trial, roll back).
- The graphical installer.
- **An undo timeline** for the three time scales: steps (M8), snapshots (M11) and OS generations (M12).
- A launcher.
- **Done when:**
  - the graphical installer passes `test-install`;
  - an update and its rollback are driven entirely from the UI;
  - the timeline restores a step, a snapshot and a generation.

## Unscheduled
- Level C branch adoption.
- aarch64 and RISC-V arch crates.
- A JIT engine.
- ACPI power and thermal support.
- A batched submission ring (an idea borrowed from io_uring; OPEN-09). JakoFS and NVMe would be its first users.
- Encryption of `/data` with a key per user, unlocked at login. JakoFS reserves a key id per extent from M11 on, so adding it doesn't change the format.
- Linux GUI apps (a Wayland protocol bridge to the compositor).
- Hardware GPU drivers.
