<!-- SPDX-License-Identifier: GPL-2.0-only -->
# Threat model review: speculation (M6)

- **Status:** reviewed 2026-11-30, at the end of M6. Review it again when level A, level C or the persistent graph store lands.
- **Scope:** the speculation path that exists in the kernel after M6:
  - the in-kernel learner and engine (`kernel/jako-kernel/src/spec.rs`);
  - level-B memoization of `stat`;
  - the `/tmp` tmpfs;
  - the speculative worker and its scheduling;
  - `SPEC_COUNTERS`.

  The design-level model is ARCHITECTURE §6–§8. This document checks it against what was built and lists what is still open.

## What speculation must never do

1. **Change a result.** A call served from speculation returns exactly the bytes the call would return if run now (ARCHITECTURE §6).
2. **Cause an effect.** A branch never writes, sends or consumes anything, and nothing it does is visible before commit.
3. **Cross a trust domain.** One domain's branches never use another domain's capabilities, and never run beside another domain on a core.
4. **Leak through feedback.** What an app can observe about speculation (abort counters, latency) tells it nothing about other domains beyond what is listed under residual risks.
5. **Exhaust the machine.** Speculation is capped in memory and CPU. It yields to real work, and it gives memory back on pressure.

## Assets
- The integrity of syscall results (1).
- File contents and metadata in `/tmp`, and the read-only initramfs (2).
- Each domain's capabilities and data (3).
- Activity patterns: which files another app touches, and when (4). The learner's traces and graphs are private user data (ARCHITECTURE §8).
- Memory and CPU time (5).

## Adversaries
- **A1, a malicious app in its own domain.** It controls its own syscalls, timing and files. Its goal is to make speculation return a wrong result to someone, or cause an effect, or learn about other domains.
- **A2, a co-resident app in another domain.** It shares CPUs, caches and `/tmp` with the victim, and observes timing.
- **A3, hostile input to the learner.** Path names and call patterns chosen to bloat or poison the model.

Out of scope for M6: physical attacks; a malicious kernel; DMA devices (no device drivers yet); the network (none yet).

## Threats and mitigations

| # | Threat | Mitigation in M6 | Evidence |
|---|---|---|---|
| T1 | A stale branch is committed after a write (A1/A2 races a write against a parked branch) | Every tmpfs object read goes into the read-set with its version. Commit validates all of them under the tmpfs lock, which every write also holds. Versions come from one monotonic clock per tmpfs, so a reused inode slot never matches an old entry. `reset_tmp` discards all branches, because the new clock restarts. | `m6_committed_results_match_spec_off`: byte-identical output, a shadow check over every committed result, 6 stale aborts. A planted bug (no read-set) makes it fail. Host: the `jako-speculation` model tests and `tmpfs` soundness tests. |
| T2 | A branch is served to the wrong caller or for the wrong arguments | Commit checks the domain, the exact argument bytes (handle number and path), the trigger, and the parked state. | Engine model tests (8 seeds × 30k steps), including planted bugs. |
| T3 | A capability revoked after speculation is still honoured | The branch records the handle table's generation. Any `close` or restriction bumps it, and commit then aborts as `CapRevoked`. | Engine model tests; ADR-0030. |
| T4 | A branch writes or causes an effect | Level-B branches run kernel code only: path resolution and `stat`, through read-only tmpfs and initramfs accessors. They hold **no handles at all**, which is stricter than the attenuated table of ARCHITECTURE §8. Only `ReadOnly` and `Pure` classes are admitted. | `spec::run_job` calls only `vfs::stat_path_in`. `Engine::admit` refuses effectful classes (host tests). |
| T5 | A branch runs on an SMT sibling of another domain | The worker runs in the `Speculative` class, in the branch's domain. M5b core scheduling evicts it when a sibling runs another domain. It serves one domain at a time (`allowed_domain`). | `m5b_core_scheduling_keeps_domains_apart` (0 violations); the scheduler's `core_violations` counter. |
| T6 | Branch-predictor, L1D or buffer state carries across a domain switch | Every switch to or from a speculative task of another domain issues IBPB (Intel leaf 7, or AMD `0x80000008`), an L1D flush (Intel) and `VERW` (with `MD_CLEAR`), where CPUID reports them. | The M6 test counts barriers (over 100 per run). Under KVM on an AMD host, IBPB is reported and issued. TCG reports none, so there the barriers are counted but are no-ops. |
| T7 | Speculation exhausts memory | Each branch holds one frame from the 32 MiB speculative pool (half per domain), plus a capped arena (64 KiB) and read-set (64 entries). A memory-pressure signal aborts every branch at once. Free memory below the watermark drops them on the next 1 ms tick and stops admission. | `m6_memory_pressure_aborts_every_branch_within_1ms`: median 0.2–0.5 ms under TCG, 13–21 µs under KVM. Pool, quota and arena return to 0. |
| T8 | Speculation steals CPU from real work, or runs on battery against policy | The worker is `Speculative`, so it never runs while a higher class is runnable on its CPU. The governor's budget (`spec_budget`) and simulated power and thermal inputs gate admission. An allowance of 0 admits nothing. | `m2_speculative_never_runs_while_normal_runnable`; `m6_battery_budget_zero_never_dispatches_speculation`: 0 speculative dispatches. |
| T9 | Abort feedback works as an oracle on other domains (A1) | Apps read only their own domain's four coarse counters (`SPEC_COUNTERS`, ADR-0026): no per-branch reasons, object ids or times. | `spec::counters` is keyed by the caller's domain. The M6 test checks that the stale counter matches. |
| T10 | Prefetched data is visible across domains | Level A (M7) keeps prefetched pages in a per-domain tier of pool frames. A page enters the shared page cache only when a real read **of the same domain** asks for it (`Engine::take_prefetched` checks the domain). That is exactly what the non-speculative read would have cached. Level-B results are stored per branch and handed only to their own domain. | Engine level-A model test (domain isolation); `m7_jdocs_sessions_match_spec_off`. |
| T11 | The learner is poisoned or bloated (A3) | The learner is integer-only with fallible allocation, and capped at 1 MiB per app and 8 MiB in total. Prediction only proposes; correctness never depends on it (T1–T3). An app can poison only its own model. | `jako-learner` cap and eviction tests. |
| T12 | One app's traces reveal another's activity | Models are keyed by app. Exact path forms are remembered per domain and dropped when the domain ends. Nothing is persisted or exported in M6. | `spec::forget_domain`. |
| T13 | A kernel deadlock or panic on the speculation path (denial of service) | Lock order: tmpfs, then speculation state. The process lock is never taken under the speculation lock. Every allocation on the path is fallible. The engine, tmpfs and learner forbid `unwrap`, `panic` and indexing. | All 27 boot tests on 1 and 4 CPUs; clippy denies. |

## Added in M7
- **Device contention is observable.** A prefetch occupies the (modelled) device, so another domain's cold read can be delayed by speculation it did not cause. The amount is bounded by the governor's budget and the 64-page cap per branch, and it is the same channel any background reader opens. Accepted.
- **Driver input.** virtio-blk completions come from the device (QEMU, the host). The driver trusts descriptor indices only as far as its own slots: an unknown head is ignored, and data is read only after the request completes. Hardening against a malicious device is out of scope (as is DMA, above).
- **The input device** is a test fixture. Its scripts come from the read-only disk, and any process may read keys while a session runs; a real input stack needs focus and capability checks.

## Added in M8 (whole-system undo, ADR-0032)
- **Checkpoints keep old memory alive.** A slot holds the pages that were overwritten after its step, secrets included, for up to 5 steps, within a memory budget.
  - Slots are dropped oldest first. A dropped slot's unshared frames and tmpfs pages are zeroed before they go back to the allocator (`wipe_unshared`).
  - Slots are not encrypted, and they live as long as the ring holds them. A kernel compromise reads them like live memory.
- **Who can roll the machine back.** Only the kernel's input path, on the physical F12 key, and in-kernel tests. No syscall restores, so a process can't roll back another one or replay its own past to retry a guess.
  - `UNDO_STATUS` needs the display handle, which only the compositor has.
  - Undo is per machine, not per user. There is one user until multi-user trust domains exist (ARCHITECTURE §12, item 13).
- **Replay.** A restore never rolls back effects that left the machine: console output, the clock and the RNG. The RNG is re-seeded, so nonces and tokens drawn after a step are never handed out again. Effects that did leave are reported, never faked.
- **Trust domains across a restore.** A restored process keeps its domain. Domains and pids now come from counters that never reuse a value, so a process created after a restore can't share a domain with a restored one by accident.
- **Speculation across a restore.** Every branch is discarded on restore. The tmpfs version clock only moves forward, so a read-set recorded before the restore can never validate against a different state.
- **The display** is presented only through the display handle. The kernel copies from the compositor's memory with the compositor's own page permissions, and every rectangle is clipped to the screen.
- **The keyboard** is polled, and any key reaches the compositor, which forwards it to the focused window. There is no secure attention key yet, and the hotkey can't be remapped by apps.

## Added in M9a (the Linux personality, ADR-0034)
- **More syscall surface in ring 0.** About 76 Linux system calls are parsed in the kernel. They are safe Rust (`jako-kernel::linux`, `jako-linux`), every user pointer goes through `copy_from_user`/`copy_to_user` with the user's own page permissions, every length is bounded (64 KiB per transfer, 1024 `iovec`s, `PATH_MAX`), and unknown numbers are `ENOSYS`.
- **Capabilities are unchanged.** A Linux process holds the same handles as a native one and resolves every path through them. Paths are normalized lexically before resolution, and `..` at the root stays at the root. (M10 gives it its own namespace; see below.)
- **FPU/SSE state between threads.** Every user thread's x87/MMX/SSE registers are saved and loaded on every switch (`FXSAVE`/`FXRSTOR`, eager), so no thread reads another's registers (the LazyFP class of leak can't occur). `XSAVE` is off, so AVX registers, which `FXSAVE` would not cover, can't be used at all. Restored `MXCSR` values are masked to the bits the CPU supports, so a checkpoint can't make `FXRSTOR` fault.
- **The FS base** is set only through `arch_prctl`, and only to a canonical user address; `wrmsr` can't fault and the kernel never uses FS.
- **Demand paging** maps a page only inside a region of the process's own memory map, and only for an access the region's protection allows. A `PROT_NONE` page stays present without the user bit: user mode faults on it, and the kernel's user copies refuse it.
- **Signals are not delivered** (M9c). A process can only signal itself, and only the default actions run.
- **The acceptance binary is downloaded.** xtask fetches busybox from busybox.net over HTTPS and refuses it unless its SHA-256 matches the pinned value. It runs only inside the guest. `cargo xtask m9a-reference` runs it on the host, as the user who asks for it.

## Added in M10 (namespaces, ADR-0035 and ADR-0040)
- **The namespace is the capability.** A process's root handle names its session's namespace: synthetic directories whose entries are the only filesystem objects it can reach. There is no global root and no way to name another namespace. A Linux process can now write in the writable domains its view maps (`/etc` through the overlay, `/home`, `/var/lib`, `/tmp`, ...), as Linux programs expect. The OS image stays read-only for everyone.
- **Symbolic links can't widen a handle.** The walker (`jako_fs::ns`) expands links itself and keeps its own stack for `..`. From a directory handle, `..` above it and any absolute target are `NotCapable`. Only a walk from a namespace root may restart at that root. At most 40 links are followed per walk, so a loop is an error, not a hang. A randomized host test checks that no walk from a handle reaches a node outside it.
- **The overlay never writes the image.** A write copies the file up into `/cfg`, and a removal leaves a whiteout there. Both are tested against the image's own bytes. `cfg diff` shows exactly what changed.
- **Sessions separate `/tmp`, not trust.** Two sessions see different `/tmp`s, but `/cfg` and `/data` are shared by every session of the (single) user. Sessions are not a security boundary between apps of one user; trust domains still are (ARCHITECTURE §8).
- **`/dev/random` and `/dev/urandom`** read the kernel generator that undo re-seeds after every restore (M8). No checkpoint ever replays its output.
- **`CFG_DIFF`** reveals only what the caller could read through its own root handle anyway, and it needs a namespace root.

## Residual risks (accepted for M6)
- **Latency is the signal.** A served `stat` is faster than a computed one. An app learns that its own prediction hit, which is acceptable (ARCHITECTURE §8). A2 can time its own calls on a shared `/tmp` file. That is a property of shared files with any cache, not of speculation.
- **Shared `/tmp` metadata.** A2 cannot use A1's branches (T2). But A2 writing a file that A1's branch read makes A1's branch abort. A1 sees that as a coarse `Stale` count (T9), which is the same information A1 gets by re-stating the file.
- **No hardware barriers under TCG.** The CI runs on TCG, where IBPB, L1D flush and MD_CLEAR are not reported. The mitigations are exercised only under KVM or on hardware.
- **Timer jitter.** The 1 ms bound holds for the work the dropper does, as the KVM figures show. Under single-threaded TCG, emulator stalls of several ms show up in single measurements.

## Not built yet (tracked)
- **Timers coarsened inside branches** (ARCHITECTURE §8). No branch executes app code or reads a clock in M6. This becomes required with level C, which runs app code.
- **The per-domain opt-out** from user space, and the trace **wipe** command. The engine and learner support both (`Engine::set_opt_out`, `Learner::forget`), but no syscall or UI exposes them yet. They come with the graph store service (ADR-0024).
- **Commit/abort feedback** (ADR-0024): in M7 the outcomes calibrate each app's admission threshold (ADR-0031). The learner's own weights do not take outcomes yet.
- ~~Level A and its per-domain cache tier (T10)~~: built in M7 (ADR-0031).

## Review checklist (M8 additions)
- [x] Restore needs the physical hotkey; no syscall restores.
- [x] Dropped checkpoints are wiped before their memory is freed.
- [x] Clock and RNG never roll back; external effects are reported.
- [x] Pids and trust domains are never reused across restores.

## Review checklist
- [x] Every commit check of ARCHITECTURE §6 is enforced, and tested with planted bugs (host and kernel).
- [x] Branches cannot write: no handles, and only read-only accessors.
- [x] Domain isolation: core scheduling, one domain at a time, domain barriers.
- [x] Resource caps: memory pool, arena, read-set, branches, governor; memory pressure and battery tested.
- [x] App-visible feedback limited to coarse own-domain counters.
- [x] Known gaps written down, each with the milestone that closes it.
