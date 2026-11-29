<!-- SPDX-License-Identifier: GPL-2.0-only -->
# Architecture Decision Log

Format: each entry has a status (**Decided** or **Open**), a context, the decision or recommendation, and the alternatives. Decided entries change only through a new ADR that supersedes them.

### ADR-0030 — M6 (b): how the kernel runs level B (implements ADR-0024, ADR-0027, ADR-0028)
- **Status:** Decided (2026-11-30, during M6).
- **`/tmp`:**
  - The tmpfs is mounted at `/tmp` and reached in two ways:
    - through `ROOT`, read-only: a walk that reaches the name `tmp` in the initramfs root continues in the tmpfs;
    - through a new initial handle, `handles::TMP` (`READ | WRITE`). WASI pre-opens it as fd 4, `/tmp`.
  - `ROOT` stays read-only. Writing, creating or truncating needs `WRITE` on the directory handle (otherwise `Perm`), and on the initramfs it gives `ReadOnly`.
  - `..` never leads out of the tmpfs: `/tmp/..` gives `NotCapable`. That is stricter than POSIX, and it never widens a capability.
  - New calls: `UNLINK` (15) and `SLEEP` (16). The `EXCLUSIVE` open flag. WASI gains `path_unlink_file`, `path_remove_directory`, `path_create_directory` and a clock-only `poll_oneoff`.
- **What level B covers in M6:** `stat` by path, success and error results alike.
  - Only calls through the pre-opened root handles (`ROOT`, `TMP`) are traced and speculated. Their paths have a canonical absolute form for the learner.
  - Each domain remembers the exact `(handle, path)` its app used for a template, so the predicted args match the real call byte for byte.
  - Reads by handle (`READ`, `READDIR`) need predicted handle numbers and offsets. They wait for M7's `jdocs` workload, together with level A.
- **The worker:**
  - One kernel thread runs every branch, in the `Speculative` class and the branch's trust domain, so M5b core scheduling applies to it.
  - It serves one domain at a time: admission passes the domain it is serving as `allowed_domain`.
  - It blocks when idle (`proc::block_current` / `proc::wake`, with an early-wake token, so no wake-up is lost).
  - It holds no handles and calls nothing that writes.
- **Atomicity:**
  - The tmpfs lock is the object lock for every tmpfs object (ARCHITECTURE §6). A branch's reads, a commit's validation and every write are each atomic under it.
  - Lock order: tmpfs, then the speculation state. The process lock is never taken while the speculation state is held.
  - The initramfs is immutable and records nothing in read-sets.
- **Capability generation:** every `close` bumps the handle table's generation, so a branch parked before a `close` aborts as `CapRevoked`. That is conservative: it costs hits, never correctness.
- **Eviction:** a domain's branches are aborted and freed when its process exits or is killed. When the engine is full, the oldest parked branch is dropped.
- **Shadow check:** a test switch recomputes every committed result under the same lock and counts mismatches. The M6 (b) test requires zero.
- **Memory (M6 c):**
  - Each branch holds one frame from the speculative pool, next to its engine arena, and frees it when reaped.
  - `spec::memory_pressure()` aborts and frees every branch synchronously. It is callable from interrupts.
  - CPU 0's tick polls a free-frame watermark (default 1024 frames) and calls it. Below the watermark, nothing is admitted.
  - A signal, not only a poll, so the bound is the drop's own work (microseconds), not the tick period.
- **Budget and power (M6 d):** `spec_budget=N` sets the governor's base allowance per 10 ms period. Power and thermal inputs are simulated (`spec::set_power`) until there are ACPI drivers.
- **Domain barriers:**
  - The scheduler remembers each CPU's last class and domain. A switch to or from a `Speculative` task of a different domain issues IBPB, an L1D flush and `VERW`, each only if CPUID reports it.
  - IBPB is detected on both Intel (leaf 7) and AMD (`0x80000008`).
  - Coarse timers inside branches are not needed yet, because no branch runs app code (THREAT_MODEL.md).
- **Alternatives:**
  - a worker per domain: more threads, and no simpler, because the scheduler already handles domains;
  - speculating inside the app's own syscall, before it returns: no latency is hidden, and it lengthens the real call.

---

## Decided

### ADR-0001 — Kernel license: GPL-2.0-only with the Jako syscall note
- **Status:** Decided (2026-11-29).
- **Decision:** The kernel and all kernel-side crates are `GPL-2.0-only`, like Linux. A syscall note (`LICENSES/exceptions/Jako-syscall-note`) states that user-space programs using Jako system calls and the intent/hint API through the normal interfaces are not derivative works of the kernel. Every source file carries an SPDX header.
- **Consequence:** Dependencies must be GPL-2.0-compatible. Apache-2.0-*only* crates are not compatible. This is enforced with `cargo-deny` from M0.

### ADR-0002 — Kernel style: framekernel
- **Status:** Decided (2026-11-29).
- **Decision:** All OS services live in one kernel address space as safe Rust. `unsafe` is confined to `jako-arch-*` crates behind the safe `jako-hal` traits. Apps run in ring 3. See ARCHITECTURE §2.
- **Alternatives:**
  - Monolithic: no structural limit on `unsafe`.
  - Microkernel (seL4/Redox): snapshot and validation would cross servers, and IPC sits on the hot path.
  - Theseus-style single privilege level: too radical for a base kernel.

### ADR-0003 — SDK and ABI license: `MIT OR Apache-2.0`
- **Status:** Decided (2026-11-29).
- **Decision:** `jako-intent-api` and `jako-abi` are dual-licensed `MIT OR Apache-2.0`, so apps under any license can link them. Apache-2.0 provides a patent grant, and the MIT option keeps them usable from GPL-2.0-only code, including the kernel itself.
- **Alternatives considered:**
  - GPL-2.0-only: every app would have to be GPL.
  - GPL-2.0 with a linking exception: workable, but more complex, and the syscall note alone does not cover SDK code compiled into the app.
  - LGPL-2.1: WASM apps link statically, so they would have to ship relinkable objects, which is a poor fit for Rust.

### ADR-0004 — Toolchain: pinned stable Rust (1.100.0)
- **Status:** Decided (2026-11-29).
- **Decision:** `rust-toolchain.toml` pins `1.100.0` with `rust-src`, `llvm-tools` and the `x86_64-unknown-none` target. The rules that follow from this:
  - interrupt stubs use stable naked functions, not `abi_x86_interrupt`;
  - fallible allocation uses `try_reserve` plus our own arenas, not `allocator_api`;
  - no `build-std` (`x86_64-unknown-none` ships a prebuilt `core`/`alloc`).
- **Revisit if:** a needed feature is nightly-only. Switching would take a new ADR pinning a dated nightly.

### ADR-0005 — Host prototype harness: `tools/jako-trace-harness` (aya eBPF)
- **Status:** Decided (2026-11-29).
- **Decision:** A Linux-only tool that records real-app syscall traces with eBPF (`aya`) and feeds `jako-learner`. It is excluded from `default-members`, the portable crates do not depend on it, and it is targeted at M4. Recorded fixtures must have personal paths scrubbed before they are committed.

### ADR-0006 — Limine: system Limine 12.x, `limine` crate `=0.5.0`, base revision 3
- **Status:** Decided (2026-11-29, during M0). This replaces the earlier plan to download a release in xtask (formerly OPEN-06).
- **Decision:**
  - xtask uses the Limine binaries installed on the host (`/usr/share/limine`, overridable with `JAKO_LIMINE_DIR` / `JAKO_LIMINE`) and refuses any major version other than 12.
  - The kernel uses the `limine` crate pinned to `=0.5.0`, because `0.6.x` needs a nightly feature (`ptr_metadata`), which conflicts with ADR-0004.
  - 0.5.0 speaks base revision 3, which Limine 12.9.4 accepts.
- **Revisit:**
  - when 0.6+ builds on stable;
  - when reproducible CI needs a pinned download (xtask would then fetch a release and check its hash).

### ADR-0007 — Nightly Rust allowed only for the eBPF part of `jako-trace-harness`
- **Status:** Decided (2026-11-29).
- **Decision:** aya's eBPF programs only build with nightly (`build-std` for the bpf target). That nightly use is confined to the harness's eBPF sub-crate, when it lands in M4. The kernel, portable crates, xtask and the harness's user-space part stay on the pinned stable toolchain (ADR-0004).

### ADR-0008 — Kernel entry through an `entry_point!` macro in the frame layer
- **Status:** Decided (2026-11-29, during M0).
- **Decision:** In edition 2024, exporting `_start` needs `#[unsafe(no_mangle)]`, which `jako-kernel`'s `#![forbid(unsafe_code)]` rejects. `jako-arch-x86_64` therefore provides `entry_point!(kernel_main)`. The macro defines `_start`, runs the early boot (console, protocol checks) and calls the safe `fn(BootInfo) -> !`. This mirrors Asterinas's `#[ostd::main]`.

### ADR-0009 — Portable `jako-mm` crate for memory-management algorithms
- **Status:** Decided (2026-11-29, during M1).
- **Decision:** Allocation algorithms are written in safe, `no_std` Rust over plain slices in `crates/jako-mm`. That covers the frame allocator now, and later COW refcounts and speculative quota pools. They are unit-tested on the host. `jako-arch-x86_64` supplies the backing memory (HHDM pointers) and the `GlobalAlloc` implementation, because those need `unsafe`.
- **Why:** this keeps the unsafe frame layer small and makes the parts most likely to have logic bugs testable with `cargo test`.

### ADR-0010 — Portable `jako-core` crate for scheduler policy and capability tables
- **Status:** Decided (2026-11-29, during M2).
- **Decision:** `crates/jako-core` holds the scheduler (classes, run queues, quantum, a priority-violation counter) and capability handle tables. Both are safe `no_std` code with host tests, including randomized invariant tests. The kernel crate only wires them to threads, timers and syscalls.

### ADR-0011 — The frame layer owns thread mechanics; the kernel owns policy
- **Status:** Decided (2026-11-29, during M2).
- **Decision:** `jako-arch-x86_64::task` owns kernel stacks, saved contexts and the switch itself (`spawn_user`, `spawn_kernel`, `switch_to`, `exit_current`, `kill`, `reap`). The kernel decides *which* thread runs and calls `switch_to`. Threads keep their `AddressSpace` alive through a reference-counted handle, so safe kernel code can't free page tables a thread might still run on. This mirrors Asterinas OSTD's task/scheduler split.

### ADR-0012 — Return from `syscall` via `iretq`
- **Status:** Decided (2026-11-29, during M2).
- **Decision:** The `syscall` entry stub builds an interrupt-shaped frame and joins the common trap path, so syscalls, interrupts and exceptions share one frame layout and one return path.
- **Trade-off:** slower than `sysret`, but it avoids the non-canonical-RCX `sysret` pitfall on Intel CPUs. Revisit when syscall latency is measured.

### ADR-0013 — WASM engine: wasmi 2.x, portable dispatch (closes OPEN-01)
- **Status:** Decided (2026-11-29, during M3).
- **Decision:** `wasmi` 2.0 with `default-features = false` and the features `validate`, `libm` and `portable-dispatch`.
  - Licensing: wasmi is `MIT OR Apache-2.0`, and its `wasmparser` dependency is used under its MIT option (`cargo-deny` checks this).
  - **`portable-dispatch` is required.** wasmi's default tail-call dispatch depends on LLVM sibling-call optimization. In debug builds a long-running loop overflowed the host stack (found by the fuel test).
  - The wasmi crates are built with `opt-level = 2` even in dev, for speed.
- **Revisit:** for a JIT (Wasmtime with Pulley or Cranelift) once correctness work is done. That needs the license check noted in the original OPEN-01.

### ADR-0014 — Initramfs format: POSIX ustar
- **Status:** Decided (2026-11-29, during M3).
- **Decision:** the initramfs is a plain ustar archive, which standard tools can inspect (`tar tvf build/initramfs.tar`).
  - `jako-fs::tar` has both the reader the kernel uses and the deterministic writer xtask uses, so there is one tested implementation.
  - Every header checksum is verified, and only regular files and directories are accepted.

### ADR-0015 — Native user-space runtime: `user/jako-rt` and `user/jako-wasmrt`
- **Status:** Decided (2026-11-29, during M3).
- **Decision:** the WASM engine runs in **ring 3** as a native ELF (`/sbin/wasmrt`), so wasmi is not part of the kernel's TCB.
  - All user-space `unsafe` (the `syscall` instruction, the heap, the entry symbol) lives in `user/jako-rt`. Programs built on it use `#![forbid(unsafe_code)]`, mirroring the kernel's frame-layer rule.
  - `jako-rt` and the example apps are `MIT OR Apache-2.0`, because native and WASM applications may embed or copy them. `jako-wasmrt` is `GPL-2.0-only`.
  - User programs use the `x86_64-unknown-none` target without the kernel's linker script. Its default kernel code model also works for code linked below 2 GiB, and it has to match the prebuilt `core`/`alloc` for LTO.

### ADR-0016 — Intent-graph persistence format (closes OPEN-05)
- **Status:** Decided (2026-11-29, during M4).
- **Decision:** a custom little-endian binary format in `jako-intent-graph::codec`:
  - a 16-byte header: magic `JKIG`, version, reserved flags, payload length, CRC-32;
  - then counted tables of nodes, roots, first-order edges and second-order edges.
- **Decoding rules:**
  - Every count is checked against `Limits`, and against the bytes actually present, **before** anything is reserved. A hostile file therefore cannot make the decoder allocate more than its own size.
  - The decoded graph must be canonical: sorted, no duplicates, no zero weights, no dangling ids.
  - A node's class may not be cheaper than its kind's default class. A persisted graph can never make an effectful operation look speculable (ARCHITECTURE §7).
- **Tests:** round trips, every truncation and every single-bit flip rejected, and 20k random mutations with the CRC re-stamped, without a panic.
- **Alternatives:**
  - `postcard`/serde: an extra dependency, and its allocations are bounded only by the input length;
  - CBOR: self-describing, but larger, and still needs the same validation.

### ADR-0017 — Learner data structures: integer weights, inline successor rows, caps at event boundaries
- **Status:** Decided (2026-11-29, during M4).
- **Decision:**
  - **Weights:** integer fixed point (`INC = 16` per observation). Decay multiplies by `7/8` every 32 episodes, and entries that reach 0 are dropped. There are no floats, so results are bit-exact and reproducible. That lets the accuracy baseline be an exact gate.
  - **Rows:** every context row holds at most 8 successors inline (Space-Saving replacement, Metwally et al. 2005), so a row never allocates.
  - **Tables:** sorted `Vec`s. They grow by at most a quarter of their capacity at a time, through `try_reserve_exact`.
  - **Memory caps:** a model's size is the sum of its vectors' capacities, an O(1) computation. After every event the per-app cap (1 MiB) and then the global cap (8 MiB) are enforced. A model is pruned to 7/8 of its cap by halving decay, dropping directory statistics, and garbage-collecting unreferenced templates. If that fails, the model is cleared. Under the global cap, the least recently used app is evicted first.
  - **Extension class:** applies to a `(directory, extension)` with more than 64 distinct names. The threshold was 8 at first. On the corpus, 8 folded a 60-note collection into `notes/<*>.md` and cut concrete top-3 hits on user data to 12% (shell) and 55–59% (make, nvim). At 64 they are 73–87% (`docs/results/M4.md`).
- **Alternatives:**
  - `BTreeMap`s: infallible allocation, and per-node overhead that can't be accounted for;
  - `f32` weights: non-reproducible across targets, and they need soft-float in the kernel.

### ADR-0018 — Unprivileged ptrace backend, trigger markers, and a scripted corpus
- **Status:** Decided (2026-11-29, during M4).
- **Context:** the eBPF backend (ADR-0005) needs root or `CAP_BPF` + `CAP_PERFMON`. Fixtures must be reproducible by any contributor and must not contain personal data.
- **Decision:**
  - **Second backend:** `jako-trace-harness` gets an unprivileged `ptrace` backend. It traces its own child, which the default Yama `ptrace_scope = 1` allows. It works without `unsafe`: the child stops itself (`kill -STOP $$; exec "$@"`) and is then `PTRACE_SEIZE`d. Both backends feed the same `linux::Tracker` (fd tables, cwd, path resolution), so the fixture output is identical.
  - **Input triggers:** a traced program marks an input event with `stat("/jako-trigger/input/<code>")`. Linux has no notion of Jako triggers, and this needs no harness-specific API in the app.
  - **The committed corpus** consists of **scripted sessions of real programs** on a synthetic, seeded workspace with its own `$HOME`, recorded by `corpus/record.py`. It is not organic user activity, so the absolute accuracy numbers are optimistic for real use. That limit is stated in `docs/results/M4.md`.
  - **Unsafe code:** the eBPF kernel-side crate (`tools/jako-trace-harness/ebpf`) is the harness's only `unsafe` code. It runs under the kernel's BPF verifier and is nightly-only (ADR-0007). It is excluded from the workspace and built by `cargo xtask trace-ebpf`.

### ADR-0019 — Analyzer design and intent-manifest format (closes OPEN-03)
- **Status:** Decided (2026-11-29, during M5).
- **Where it runs (closes OPEN-03):** `jako-analyzer` is a safe `no_std` library that builds for the host and for wasm32. On Jako it runs in **ring 3** as the WASI service `services/analyze` (`/bin/analyze.wasm`; `services/` holds GPL-2.0-only system services, unlike the permissive `apps/`), so untrusted modules are never parsed in ring 0. The kernel only decodes and validates the manifest it emits.
- **Pipeline** (`wasmparser` 0.228 with `validate`):
  1. SHA-256 of the module (`sha2`, `MIT OR Apache-2.0`), which keys the manifest;
  2. parse and validate the module and collect module facts;
  3. prescan every function: what each loop writes, and which tracked globals (the shadow-stack pointer) each function may change, transitively;
  4. interpret each function abstractly: find the syscall sites and backward-slice their arguments;
  5. resolve each site across direct call edges, to at most `max_depth` (8) levels and `max_contexts` (16) contexts.
- **Site discovery is syntactic.** Every `call` to an import, and every indirect call that could reach one, is a site, including in dead code. The interpretation can only add argument information. When it can't follow the code (exceptions, stack switching, an unknown arity, a stack-height mismatch), it stops tracking values but keeps validating and discovering sites. This is what makes criterion (a), zero missed sites, hold by construction.
- **Classification is conservative.**
  - Each WASI preview 1 import has a base class, an optional `(ptr, len)` path argument, and an optional refinement (`path_open` becomes `ReadOnly` when its flags and rights prove a read-only open).
  - An unknown import, or one from another module, is `EffectfulSkip`.
  - A site's class is the most conservative over its contexts. It is refined only from arguments that are constant on every context, so a limit can make a class more expensive, never cheaper.
- **Slices** are postfix expressions of at most 64 tokens. Their inputs are constants, the entry values of the root function's parameters and globals, and linear-memory loads. They evaluate against an `Env`: the module's initial state, or a snapshot taken at root entry. A slice is marked exact only when it is proven.
- **Time budget:** the work is split into units, and the clock is checked every `check_every` (256) units. `Analyzer::run` returns `Paused` when the budget runs out, and the next call resumes. The final manifest does not depend on where the pauses fell. A manifest taken before completion is partial and conservative, and its `complete` flag is clear. The service's default budget is 2000 ms per run.
- **Manifest format `JKMF` v1** (`jako-analyzer::manifest`):
  - a 16-byte header: magic, version, flags (bit 0: complete), payload length, CRC-32 (`jako-intent-graph::crc32_parts`) over the first 12 header bytes and the payload;
  - the payload: the module's SHA-256 and length, function counts, imports, then sites with their contexts and path slices.
- **Decoding rules** (the kernel trusts a manifest only this far):
  - Every count is checked against the bytes left before anything is allocated.
  - Slices must be well-formed, sites sorted, targets valid, and nothing may trail the payload.
  - Each import's class must equal the analyzer's own WASI table, so the table is the authority, not the manifest.
  - Each site's class must be at least its targets' floor, so a tampered manifest cannot mark `fd_write` pure.
  - `decode_for` rejects a manifest whose hash or length doesn't match the module. Changing any byte of the module invalidates its manifest (criterion (e)).
- **Accepted precision:** 77.27% of the labelled true paths in the WAT fixtures are recovered as exact slices (`docs/results/M5-baseline.toml`, `path_recall_bp = 7727`). The gate is a ratchet: the value may rise but never fall. Criterion (c) requires every exact slice to be correct, not every path to be recovered. Paths the analyzer misses fall back to runtime learning and level A (ARCHITECTURE §12, risk 2).
- **Alternatives:**
  - in-kernel analysis: simpler, but it puts a WASM parser in the TCB;
  - a full SSA/CFG IR with a dataflow framework: more precise across joins and loops, but larger, and harder to make resumable within a fixed budget;
  - `postcard`/serde for the manifest: rejected for the same reasons as in ADR-0016.

### ADR-0020 — Linux binary compatibility is a goal, after M7
- **Status:** Decided (2026-11-29). This supersedes the "POSIX compatibility" non-goal in ARCHITECTURE §1 and resolves ARCHITECTURE §12 item 11.
- **Decision:** Jako will run unmodified native Linux x86_64 applications. The scope is open-ended: whatever native apps need in order to run (ELF loading, the process model, threads, signals, filesystems, ttys, networking, and so on), the way Asterinas (Peng et al., ATC'25) does it. The work starts **after M7** as milestone M9 (ROADMAP), in tiers, each closed by named apps running unmodified.
- **App model:** WASM/WASI stays the **primary** model. Linux is a compatibility personality next to it.
  - WASM apps get install-time analysis (ADR-0019) and every speculation level.
  - Linux apps get runtime learning and levels A and B. They get no static analysis, so there are no proven slices.
  - Linux apps use the same capability, trust-domain and speculation rules. The commit protocol works on syscalls, so it doesn't care which ABI an app uses.
- **Implementation rules:**
  - The Linux syscall layer is safe Rust inside the framekernel (ADR-0002), in its own crate, with no `unsafe` outside `jako-arch-*`.
  - Every Linux syscall gets an effect class in a table, playing the role `jako-analyzer::wasi` plays for WASI imports. A syscall missing from the table is `EffectfulSkip`.
  - It is a clean-room implementation of the documented ABI: no Linux kernel source is copied. GPL-2.0-only (ADR-0001) would allow it, but it isn't needed.
  - Unsupported syscalls return `-ENOSYS` and are logged, never silently faked.
- **Prerequisites this decision pulls forward:**
  - SMP (OPEN-14), for threads;
  - a writable filesystem (OPEN-15), because almost every real app writes files;
  - file-backed `mmap`;
  - the buddy allocator with per-frame metadata (OPEN-11).
- **Alternatives:**
  - keep it a non-goal and stay WASM-only: native apps would never run;
  - do it before M6: the core speculation work would slip by a large amount before the idea is proven;
  - run a Linux VM or a user-space emulator: native apps would sit outside Jako's scheduler, versioning and speculation, which defeats the point.

### ADR-0021 — Own frame layer, not Asterinas OSTD (closes OPEN-02)
- **Status:** Decided (2026-11-29, after M5). This confirms what M0–M5 were built on.
- **Decision:** `jako-arch-x86_64` is our own small frame layer. Its API design borrows from OSTD (ADR-0008, ADR-0011), but no OSTD code is reused. We keep:
  - stable Rust (ADR-0004);
  - a plain `cargo` + `xtask` build, with no OSDK;
  - control over the lowest layers, which COW snapshots, speculative frame pools, version counters and the M8 whole-system checkpoints all need.
- **Effect on ADR-0020:** Linux compatibility will be written against our own frame layer. Asterinas is a reference for behavior and test coverage, not a code base we depend on.
- **Alternative:** build on OSTD (MPL-2.0). It would save boot, paging and SMP work, and its Linux syscall layer would come close to free. The cost is a nightly toolchain, the OSDK, and an API we don't control.

### ADR-0022 — Hosted CI: GitHub Actions running `cargo xtask ci` (closes OPEN-13)
- **Status:** Decided (2026-11-29).
- **Decision:** `.github/workflows/ci.yml` runs on `ubuntu-24.04` for pushes to `master` and for pull requests, and runs the exact local gate, `cargo xtask ci`.
  - **Limine:** the 12.9.4 `limine-binary.tar.xz` release asset, checked against a pinned SHA-256. Its host tool is built with `make`, and `JAKO_LIMINE_DIR`/`JAKO_LIMINE` are set. This is the "pinned download" case foreseen in ADR-0006, but it lives in the workflow, not in xtask, so local builds keep using the system Limine.
  - **OVMF:** Ubuntu's `ovmf` package, symlinked to the file names xtask expects (`JAKO_OVMF_DIR`).
  - **Rust:** the toolchain comes from `rust-toolchain.toml`, which now also lists `wasm32-wasip1`, so a clean machine can build the WASM apps.
  - **cargo-deny:** pinned to 0.22.2.
- **Not in CI:** `cargo xtask trace-ebpf` (nightly, `bpf-linker`, ADR-0007) and the manual root eBPF recording.

### ADR-0023 — SMP and a buddy frame allocator before M6 (closes OPEN-14 and OPEN-11)
- **Status:** Decided (2026-11-29, after M5).
- **Context:** M6 speculation needs core scheduling for trust domains (ARCHITECTURE §8), and M7 runs on 4 vCPUs. Linux threads (ADR-0020) need parallel CPUs. Retrofitting SMP after M6 would mean reworking the speculation engine's locking. The trigger for OPEN-11 (M2's COW refcounts) has already been met.
- **Decision:** a milestone **M5b** goes between M5 and M6 (ROADMAP). It brings:
  - **SMP:**
    - AP bring-up through Limine's MP request;
    - per-CPU data through GS and `swapgs`, including the per-CPU syscall scratch slots;
    - per-address-space page-table locks;
    - TLB shootdowns by IPI;
    - per-CPU run queues in `jako-core`, with work stealing;
    - a domain-aware core-scheduling hook that M6 will use.
  - **A buddy allocator** in `jako-mm`, replacing `BitmapFrameAllocator`:
    - safe, portable code, tested on the host against a model, like ADR-0009;
    - per-frame metadata (refcount, owner pool), folding in `FrameRefcounts`;
    - small per-CPU frame caches on top.
- **Alternatives:**
  - SMP after M7: M6 is single-CPU and would be retrofitted later, and M7's 4-vCPU numbers would really be 1-CPU numbers;
  - keep the bitmap allocator until it is profiled: contiguous allocations and per-frame metadata are needed anyway (for huge pages, DMA, and the speculative pools).

### ADR-0024 — The learner runs in the kernel; graphs persist through a user-space store (closes OPEN-04)
- **Status:** Decided (2026-11-29, before M6).
- **Decision:**
  - **Trace rings:** traced syscalls go into per-CPU trace rings (ARCHITECTURE §4 step 2).
  - **Learner:** an in-kernel `jako-learner` instance drains the rings off the hot path and answers predictions on the trigger path without any IPC. ADR-0017 already made it `no_std`, integer-only, fallible-allocation-only and memory-capped, which is what running in the kernel requires.
  - **Persistence** goes through a per-user **store service** in ring 3:
    - the kernel exports graphs in the ADR-0016 format and imports them with its decode limits;
    - the service only stores bytes, so a corrupt or hostile file is rejected by the kernel decoder and never trusted;
    - the 8 MB per-user cap, the wipe command and the per-app opt-out (ARCHITECTURE §8) are enforced in the kernel.
  - **Feedback:** commit and abort outcomes are fed back into the learner, so confidence is calibrated on observed hit rate.
- **Alternative:** the learner as a user-space service. That gives a smaller TCB, but every prediction becomes an IPC round trip on exactly the path Jako is trying to shorten.

### ADR-0025 — Admission defaults: 0.6 fixed-point confidence, 32 MB speculative cap (closes OPEN-07 and OPEN-12)
- **Status:** Decided (2026-11-29, before M6).
- **Confidence:**
  - Confidence is a `u16` in units of 1/65536, the same unit as `Hint::LikelyNext::p` and `Prediction::confidence` (INTENT_API).
  - The M6 admission threshold is **39322 (0.6)**. It is static and the same for every app, so M6 tests are deterministic.
  - The learner's integer weights and the commit/abort feedback are mapped to this scale.
  - App hints may raise or lower an app's own predictions, but they never change an operation's class (ARCHITECTURE §7).
  - An adaptive per-app threshold, driven by measured precision and the waste ratio, comes in M7.
- **Memory:**
  - The speculative memory cap is **32 MB** by default. A boot parameter sets it between 16 and 64 MB.
  - Each trust domain may use at most **50%** of the cap.
  - Quota frames come from the M5b buddy allocator's speculative pool.
  - Tests may lower the cap to force memory pressure.
  - Both numbers get tuned in M7.
- **Alternatives:**
  - an adaptive threshold from the start: harder to test deterministically, and it can't be tuned before M7 has measurements anyway;
  - a cap that scales with RAM: less predictable, and on the 512 MB test machines it would just be the floor.

### ADR-0026 — Apps see only coarse abort counters (closes an INTENT_API open question)
- **Status:** Decided (2026-11-29, before M6).
- **Decision:**
  - An app can read per-app **counters** of its own aborted branches, by coarse class: `Stale` (a read-set object changed), `Mismatch` (the real request differed), `Budget` (CPU, memory or power), `Policy` (domain, revocation, opt-out).
  - It gets no per-branch reasons, no timestamps and no object ids, so aborts cannot be used as a fine-grained timing or scheduling oracle.
  - Full per-branch detail is available only through a debug capability, which a normal app doesn't hold.
- **Alternatives:**
  - nothing visible to apps: makes tuning hints guesswork;
  - full reasons: leaks which objects other activity touched, and when.

### ADR-0027 — Level-B slices are evaluated in the kernel by a bounded evaluator
- **Status:** Decided (2026-11-29, before M6).
- **Decision:**
  - Level-B slices are the validated postfix expressions from ADR-0019: at most 64 tokens, no loops, integer operators with WebAssembly wrapping, constants, entry parameters and globals, and linear-memory loads.
  - `Slice::eval` evaluates them in safe Rust inside the kernel. It reads memory from the branch's COW snapshot of the instance, through the kernel's checked user-memory accessors.
  - Evaluation is O(tokens) and needs no fuel.
  - Each memory load the evaluator performs is added to the branch's read-set.
  - ARCHITECTURE §11 is corrected: a slice is a postfix expression, not a WASM function.
- **Alternative:** evaluating slices in the app's runtime (ring 3). That keeps the evaluator out of the kernel, but costs a ring crossing per prediction. The evaluator is small enough to audit.

### ADR-0028 — A versioned RAM filesystem for M6 (a first step toward OPEN-15)
- **Status:** Decided (2026-11-29, before M6).
- **Decision:** M6 adds a writable, in-memory filesystem (`jako-fs::tmpfs`), mounted next to the read-only initramfs (for example at `/tmp` and `/data`).
  - Every inode, directory entry and file page range carries the monotonic `version: u64` from ARCHITECTURE §6.
  - Writes bump those versions, which is what makes speculation results go stale in the kernel tests (M6 (b)) and the M7 workload.
  - Writes need the `WRITE` right. Speculative branches never hold it (ARCHITECTURE §8).
  - The data structures are portable and host-tested.
  - It is not persistent. The persistent versioned COW filesystem with snapshot generations is still OPEN-15, for M8b and M9.
- **Alternatives:**
  - decide and build OPEN-15 first: that would delay M6 considerably;
  - a scripted test object that bumps versions without real writes: apps could never write, and the M7 workload needs writes.

### ADR-0029 — M5b implementation choices (amends ADR-0023)
- **Status:** Decided (2026-11-29, during M5b).
- **Per-CPU data:**
  - Each CPU's `PerCpu` (in `jako-arch-x86_64::percpu`) holds:
    - its own address (`gs:0`);
    - the `syscall` kernel-stack and user-stack scratch slots;
    - its current thread;
    - its published page-table root;
    - its GDT, TSS and double-fault IST stack.
  - The trap stub `swapgs`es when CS says user mode. The `syscall` stub `swapgs`es first and joins the trap path after that check.
  - **Known limit:** an NMI or #MC arriving between `syscall` and `swapgs` would run with the user GS. The kernel uses no NMIs yet.
- **Cross-CPU calls:** one mailbox with a fixed set of ops (no function pointers):
  - ping, flush a page, flush a space, and probe (used by the tests);
  - every kernel spin loop, `IrqSpinLock` included, calls `smp::relax`, which services the mailbox. So a CPU that spins with interrupts disabled still answers, and two CPUs waiting on each other cannot deadlock;
  - a call gives up after 1 s (a halted CPU).
- **TLB shootdown:**
  - Each CPU publishes its root with SeqCst *before* writing CR3. A changer fences, then flushes the CPUs whose published root matches, or every CPU for kernel addresses.
  - The flushed paths: COW break, snapshot (the parent loses write access), and kernel unmap.
- **Thread handoff:** a per-thread `ON_CPU` flag is claimed by the CPU that switches in, and cleared by the switch assembly after the outgoing thread's registers are saved. Reaping waits for the flag.
- **Scheduler additions beyond ADR-0023:**
  - per-CPU idle threads: an AP's boot context becomes its idle thread;
  - **pinning:** the boot thread, which programs CPU 0's timer, is pinned to CPU 0, and `proc::spawn_pinned` pins processes;
  - **cross-CPU rotation:** when a quantum ends, any waiting same-class task on any CPU goes first. Without it, N+1 tasks on N CPUs leave N−1 of them unpreempted.
- **Core-scheduling wait:**
  - the CPU that triggers an eviction waits at most 50 ms for the sibling to call `schedule`;
  - the sibling may still be running kernel code (its switch path) briefly after that, but never more of the speculative task's user code.
- **Ticks:** each CPU's LAPIC timer preempts its own CPU. Only CPU 0 advances the global tick count and wakes sleepers. `timer::ticks()` is per CPU.
- **Deferred:**
  - **Per-address-space page-table locks.** The single global page-table lock is correct on SMP, because every flush happens under it or right after it. It only costs scalability.
  - **Per-CPU frame caches.** The buddy allocator is under one lock.
  - Both are to be measured in M7 before they are added.
- **Topology:**
  - SMT siblings come from CPUID leaf 0xB, from the APIC id bits below the SMT shift.
  - QEMU's default AMD model prints a warning for `threads=2` but still reports the topology. The boot tests pair CPUs 0+1 and 2+3.

---

## Open (each has a recommendation)

### OPEN-01 — WASM engine → decided in ADR-0013
- **Original recommendation:** start with **`wasmi`**, an interpreter. It is `no_std`, has built-in fuel metering, and is simple, which makes slice execution and instance snapshotting easy. It is dual `MIT OR Apache-2.0`, so it is GPL-compatible. Move to a faster engine once correctness is established.
- **Alternatives:**
  - Wasmtime with Pulley or Cranelift. `no_std` support exists but depends on a custom platform layer, and it is large and Apache-2.0 WITH LLVM-exception. *License check required: the LLVM exception may not cure the incompatibility between Apache-2.0 and GPL-2.0-only.*
  - Writing our own interpreter: too much work.
  - `wasm3`: C, so unsafe FFI.

### OPEN-02 — Own frame layer vs. reusing Asterinas OSTD → decided in ADR-0021
- **Original recommendation:** write our **own small frame layer**, inspired by OSTD's API design. COW snapshots, speculative frame pools and version counters need control at the lowest level, and the build should stay plain `cargo` with stable Rust.
- **Alternative:** build on OSTD (MPL-2.0, which is GPL-compatible). That saves months of boot, paging and interrupt work, but brings in a nightly toolchain, the OSDK build tool, and an API we don't control.

### OPEN-03 — Where the analyzer runs → decided in ADR-0019
- **Original recommendation:** a privileged **user-space WASM service**. `jako-analyzer` compiled to wasm32, and the kernel only consumes a structurally validated manifest. The reason is that parsing untrusted modules should not happen in ring 0.
- **Alternative:** in the kernel, which is simpler early on but puts the parser in the TCB.

### OPEN-04 — Where the learner runs → decided in ADR-0024
- **Original recommendation:** **online, in the kernel**, which keeps hot-path updates and predictions cheap and bounded. Persistence goes through a per-user store service.
- **Alternative:** fully user-space, which means an IPC round trip on every prediction.

### OPEN-05 — Trace and graph persistence format → decided in ADR-0016
- **Original recommendation:** a versioned, length-prefixed binary format with a checksum, defined in `jako-intent-graph`, which can be decoded with bounded allocations.

### OPEN-07 — Default speculative memory cap → decided in ADR-0025
- **Original recommendation:** **32 MB** default, configurable between 16 and 64 MB, with per-domain quotas of 50% of the cap. These numbers are to be tuned in M7.

### OPEN-08 — Ring-0 WASM (software isolation)
- **Recommendation:** **not for now.** Ring 3 with hardware isolation (ADR-0002). Revisit after M7 if the cost of crossing between user and kernel space dominates.

### OPEN-09 — Syscall ABI shape
- **Recommendation:** plain synchronous syscalls first, with an io_uring-style batched submission ring considered after M7.
- **Alternative:** ring-first. That gives better throughput, but brings a large attack surface and makes speculation harder to reason about.

### OPEN-10 — Trust-domain granularity
- **Recommendation:** `(user, app id)` now, with a reserved `label` field for later per-window or per-document domains once there is a UI.

### OPEN-11 — Physical frame allocator → decided in ADR-0023
- **Current state (M1):** a next-fit bitmap allocator (`jako-mm::BitmapFrameAllocator`), which is simple and verified against a model.
- **Recommendation:** move to a buddy allocator with per-frame metadata (refcount, owner pool) when M2 adds COW refcounts, or once contiguous allocations show up in profiles.

### OPEN-12 — Default confidence threshold and adaptation → decided in ADR-0025
- **Original recommendation:** 0.6 static for M6, then adaptive per app based on measured precision and the waste ratio in M7.

### OPEN-14 — SMP → decided in ADR-0023, built in M5b (ADR-0029)
- **State before M5b (M2):** a single CPU was assumed. Supporting more CPUs needs:
  - per-CPU data, via GS and `swapgs`;
  - per-space page-table locks;
  - TLB shootdowns;
  - per-CPU run queues;
  - per-CPU syscall scratch slots.
- **Recommendation:** add SMP after M3 and before M6. Core scheduling for trust domains (ARCHITECTURE §8) needs it.

### OPEN-15 — Writable versioned filesystem (needed for M8b file undo)
- **Current state:** M6 adds a non-persistent versioned RAM filesystem (ADR-0028). The persistent filesystem is still open.
- **Recommendation:** a copy-on-write filesystem whose inode version counters double as snapshot generations (in the spirit of ZFS/btrfs snapshots), so undo and speculation validation share one mechanism.
- **Alternative:** a write-ahead journal with undo records. That is simpler, but undo depth is then bounded by the journal size.

### OPEN-13 — CI hosting → decided in ADR-0022
- **Repository:** https://github.com/TumanyanH/jako (since 2026-11-29).
- **Open:** hosted CI. `cargo xtask ci` needs QEMU, OVMF, Limine 12.x, xorriso and cargo-deny on the runner.
- **Recommendation:** a GitHub Actions workflow on Ubuntu that installs those packages and runs `cargo xtask ci`.
