<!-- SPDX-License-Identifier: GPL-2.0-only -->
# Architecture Decision Log

Format: each entry has a status (**Decided** or **Open**), a context, the decision or recommendation, and the alternatives. Decided entries change only through a new ADR that supersedes them.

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

### ADR-0031 — M7: the document disk, level A in the kernel, and how the demo measures
- **Status:** Decided (2026-12-02, during M7). The user chose a real virtio-blk driver, scripted input in the kernel, an optional RAPL cross-check, and KVM with a TCG fallback.
- **Device:**
  - A legacy virtio-blk driver (`kernel/jako-kernel/src/blk.rs`, QEMU `virtio-blk-pci,disable-modern=on`, read-only) with one queue. A request chains up to 64 page buffers. Completions arrive by MSI-X on CPU 0, and mount-time reads poll.
  - The unsafe parts sit in the frame layer as safe APIs:
    - `arch::pci`: config space; I/O BARs as bounded `IoRegion`s; MSI-X routing;
    - `arch::irq`: device vectors 0x40–0x4F;
    - `arch::mm::dma::DmaBuf`: owned, zeroed frames with bounds-checked accessors. Pool-backed buffers are charged to a domain and promoted out of the pool on commit.
- **Slow media is modelled in the driver, not by QEMU throttling.**
  - `blk_model=MBPS,LAT_US` completes each request no earlier than a serial device would: latency + size / rate, after the previous request.
  - QEMU's `-drive throttling.*` has no latency knob, and its bucket admits a burst of 10% of the rate after any idle period. That hides exactly the cold reads after think time that M7 measures.
  - The data path stays real: DMA, interrupts and the page cache. Completions released by the model are quantized to the 1 ms tick.
- **`/docs`:** the corpus is a ustar image, mounted read-only through a second crossing in the initramfs root (`jako_fs::tar::scan` plus an extent-backed `Fs`).
  - File pages go through a shared page cache (1 GiB cap, FIFO eviction).
  - A miss reads a cluster: the page and the following uncached pages of the file, up to 64 per request, the same with speculation off or on.
  - `docs::drop_cache` gives each session a cold start.
- **Level A:**
  - A predicted `open` of a disk file becomes a prefetch branch: the worker reads the file's uncached pages (at most 64) into pool frames charged to the domain, and parks them.
  - A real read that misses takes the page through `Engine::take_prefetched` and promotes the frame into the shared cache. Nothing is copied, and no other domain ever sees a page before its own domain's real read asks for it.
  - The disk is read-only, so page versions are constant.
- **Predicting across a trigger:**
  - The learner gains cross-trigger rows: the first operation of an episode, keyed by the last operation before the trigger and the trigger's kind (`AppModel::predict_trigger`).
  - The kernel asks for them when an app blocks for input. It also follows learned successors up to 3 steps ahead, multiplying the confidences (`successors`).
  - The rows are not yet part of the exported graph format (ADR-0016); an imported model relearns them.
- **Adaptive threshold (ADR-0025) and feedback (ADR-0024):**
  - Each app's admission threshold starts at 0.6. Every 16 finished branches it moves 0.05 down (floor 0.25) when at least 60% were useful (committed, or served a page), and 0.05 up (ceiling 0.9) when fewer than 35% were.
  - This is how commit and abort outcomes calibrate admission in M7. The learner's own weights are not changed by outcomes.
- **No extension-class collapse in the kernel learner.** The kernel runs the learner with `collapse_after = 0`.
  - M4's rule turns `notes/a.md`, `notes/b.md`, ... into `notes/<*>.md` after 64 names in a directory. That helps measure accuracy, but a collapsed template can never be resolved to a file to prefetch.
  - The first full demo run showed it: with 500 notes, every open-next prediction had collapsed, open-next recall was 0, and only the app start gained.
  - The per-app memory cap (1 MiB) still bounds the model. The host evaluation (M4) keeps the rule.
- **Exact forms per app:** the `(handle, path)` an app used for a template is remembered per app, not per domain, so a new session of the same app can speculate from its first call.
- **Input and latency:**
  - A scripted keyboard in the kernel (`input.rs`, `INPUT_READ` = 18) releases each key a think time after the app's previous render mark (`MARK` = 19).
  - WASM apps reach both through the `jako` import module.
  - Latency is from release (or spawn) to the mark.
- **Measurement (`cargo xtask demo`):**
  - six boots: throttled, fast, and a randomized control, each with speculation off and on;
  - a release kernel, KVM when available;
  - one `M7` line per session, parsed into `docs/results/M7.md` and `M7.toml`, with paired bootstrap CIs.
  - Energy is speculative CPU time × watts per busy core. The watts come from `jako-trace-harness power` (RAPL, the real learner and predictor replaying the M4 fixtures) when `energy_uj` is readable, and otherwise from an assumed 2 W, which the report states.
- **Alternatives:**
  - an emulated slow ramdisk: deterministic, but no real I/O path;
  - QEMU throttling alone: bursts after idle and no latency (above);
  - prefetching in user space: needs the predictions the kernel already has, and costs ring crossings.

### ADR-0032 — M8: whole-system checkpoints, restore by restart, and the desktop
- **Status:** Decided (2026-12-04, during M8).
- **Step boundary:** a key the user pressed. The kernel's undo worker (`undo.rs`, an `Interactive` kernel thread) takes the checkpoint *before* it delivers the key, so step *k* is the machine as it was just before key *k*. The clock tick of the status bar is delivered without a checkpoint.
- **Freezing the machine (`proc::freeze`):**
  - A flag in the scheduler state makes `dispatch` park every user thread it picks instead of running it. CPUs running a user thread get a reschedule IPI. The freeze ends when no user thread is current on any CPU or still switching away (`ON_CPU`).
  - Kernel threads keep running, and TLB shootdowns keep working, because no CPU spins with interrupts off.
  - A user thread leaves a CPU only when it is interrupted in user mode, or when it blocks inside a syscall (sleep, yield, input, pipe read, disk read). So every frozen thread's user registers are in the trap frame at the top of its kernel stack (`arch::task::user_regs`).
- **Registers by restart:**
  - A thread blocked inside a syscall is saved as it was *before* the `syscall` instruction (`rip − 2`; `rax` still holds the number, because the kernel stores results only when the call returns). After a restore it executes the call again.
  - This is sound because every blocking point blocks before it consumes or changes anything: a pipe read before it takes bytes, `INPUT_READ` before it takes a key, a disk read before it advances the offset. A restarted `SLEEP` sleeps its whole duration again.
  - User programs are built soft-float, so the general registers, `rip`, `rsp` and the user-owned `rflags` bits are the whole register file. FPU/SSE state must join the checkpoint when user code may use it.
- **What a checkpoint holds:**
  - per live process: a COW `snapshot()` of its address space, its registers, a clone of its handle table, its pid, args, heap cursor, domain, class and pin;
  - the tmpfs, as a COW snapshot (ADR-0033);
  - the named pipes' buffered bytes (`pipe.rs`). Pipes are new kernel objects in M8, opened by name (`PIPE_OPEN` = 20), and they are how the desktop's processes talk.
- **Restore (`undo::restore(k)`):** freeze, then end every user process. Then restore the tmpfs and the pipes, and start each process of the slot from its registers in a COW copy of the slot's space, with its old pid and domain. The slot and every newer one leave the ring.
  - Pids and trust domains are never reused, so a restored process can't collide with a process created later. Domains now come from a counter instead of the thread id.
  - Processes created after the step are ended. A process that exited since comes back.
- **Never rolled back, and reported:**
  - console (serial) bytes, logged per step and process and listed in the restore report;
  - the clock;
  - the RNG, which is re-seeded from `rdrand` and the TSC on every restore (`rng.rs`);
  - speculation, which is discarded as a cache;
  - the screen. The compositor gets `REDRAW` and draws it again from its restored state.
- **Memory:** the ring holds 5 steps, within a budget (`undo_budget=MiB`, default 64). A slot's cost is the pages only it holds: what was written during the step after it. When the budget runs out or fewer than 16 MiB are free, the oldest steps are dropped, and the status bar says how many are left. A dropped slot's unshared frames and tmpfs pages are zeroed before they are freed.
- **Who can restore:** only the kernel's input path (the F12 hotkey) and the kernel's own tests. No syscall restores. Reading the status (`UNDO_STATUS` = 22) needs the display handle.
- **The desktop (M8c)** is all user space (`user/jako-desk`):
  - `jwm`, the compositor, holds the display handle (`DISPLAY` = 21; present and volatile rectangles);
  - `jsh` and `jnote` are its clients, over pipes. All window state lives in the compositor's memory, so a restore needs nothing from the display but a redraw.
  - The framebuffer comes from Limine. The PS/2 keyboard is polled on CPU 0's tick, because there is no IOAPIC driver yet.
  - The compositor declares its status bar (the clock and the undo status) volatile, and screen comparisons skip it.
- **Alternatives:**
  - stopping CPUs with a cross-call and snapshotting under them: TLB shootdowns from the snapshot would deadlock against the stopped CPUs;
  - saving kernel stacks to resume threads mid-syscall: their kernel continuations reference state that a restore replaces;
  - checkpointing only at idle points where every thread sleeps: undo would depend on app behavior;
  - a restore syscall: any process could roll back every other one.

### ADR-0033 — The tmpfs becomes a copy-on-write versioned filesystem (closes OPEN-15 for M8b)
- **Status:** Decided (2026-12-04, during M8).
- **Decision:** OPEN-15's recommendation, in memory. In `jako-fs::tmpfs`, every inode is an `Arc<Node>`, and every 4 KiB file page is an `Arc<Box<[u8; 4096]>>`.
  - `clone()` is a snapshot: it copies the inode table and shares every node and page. The first change to a node after a snapshot copies that node, which is its name, child list and page list but not the pages. The first write to a page copies that page.
  - `restore(&snapshot)` goes back to it, but the version clock never moves backwards. A version issued after the snapshot is never issued again, so a read-set entry can never match a different state.
  - `for_each_allocation` reports what a snapshot shares, for undo's memory accounting. `wipe_unshared` zeroes a dropped snapshot's own pages.
- **Speculation and undo share the versions,** as OPEN-15 asked: the same per-object versions validate read-sets (ARCHITECTURE §6) and identify a snapshot's state.
- **Still open:** persistence. The filesystem lives in memory, and a reboot loses it. The same structure, written to disk with snapshot generations, is the persistent filesystem M9 needs.
- **Alternatives:**
  - a write-ahead journal with undo records: undo depth bounded by the journal;
  - copying the whole tmpfs per step: costs the filesystem's size, not what was written.

### ADR-0034 — M9a: the Linux personality for static binaries
- **Status:** Decided (2026-12-04, during M9a). Builds on ADR-0020.
- **Which ABI a program uses: ELF branding.** A native Jako program carries an ELF note named `Jako` (type 1, ABI version 1) in a `PT_NOTE` segment, which the user-space linker scripts emit. Every other static x86_64 ELF runs under the Linux personality. A `PT_INTERP` (dynamic linking) is refused until M9b. This is how FreeBSD tells its own binaries from Linux ones; Linux binaries carry no Jako-specific marker, so "unbranded means Linux" needs nothing from them.
- **Where the code lives.** ADR-0020 asked for the Linux layer in its own crate. The portable half is `crates/jako-linux` (`no_std`, `forbid(unsafe_code)`, host-tested): the syscall effect table, errno, the initial stack, the fd table, path normalization and the memory map. The other half, `jako-kernel::linux`, executes calls against kernel objects and is also safe Rust; the only new `unsafe` is in `jako-arch-x86_64` (FPU state, MSRs, page-table ranges).
- **One process model.** A Linux process is an ordinary `proc::Process` with `linux: Some(state)`. It has the same address space, scheduler class, trust domain, handle table and undo as a native process. `on_syscall` routes its calls to the personality. Its state (descriptors, memory map, signal table, working directory) is plain data, so an undo checkpoint clones it with the process.
- **Capabilities.** Paths are normalized lexically (there are no symbolic links) and resolve through the process's handles: the root (read-only) or, for `/tmp` and below, the tmp handle (read-write). A write anywhere else is `EROFS`. Descriptors hold the same `KernelObject`s as handles.
- **Memory is lazy.** `brk`, anonymous `mmap` and the 8 MiB stack reserve address ranges in the memory map; a not-present fault inside a range whose protection allows the access maps a zeroed page (the frame layer's new `demand_fault` hook). Kernel copies to and from user memory fault pages in the same way. ELF segments are mapped eagerly. `PROT_NONE` keeps a present page but clears its user bit, so its contents survive a later `mprotect`. `MADV_DONTNEED` drops anonymous pages, which come back as zeros, as on Linux.
- **FPU/SSE and the FS base.** SSE is enabled on every CPU (CR4.OSFXSR, OSXMMEXCPT). Every user thread has a 512-byte `FXSAVE` area and an FS base, switched eagerly in `switch_to`; the kernel stays soft-float, so the registers hold the last user thread's state until the next one's is loaded. Both are part of `UserRegs`, so undo checkpoints and restores them, which closes the FPU gap ADR-0032 noted. `XSAVE` is not enabled, so AVX state does not exist and can't leak.
- **What a Linux process sees.**
  - `uname`: `Linux`, release `6.1.0-jako`, machine `x86_64`.
  - uid and gid 0; `getppid` 0; the pid is the Jako pid.
  - Descriptors 0–2 on the console. Reading it returns end-of-file, and `ioctl` answers `ENOTTY` for everything: there is no terminal layer until M9d.
  - `stat`: modes 0755 for directories and initramfs files and 0644 for tmpfs files, owner 0, time 0 (no timestamps are stored); inode numbers shifted by one, because Linux reserves inode 0.
  - The realtime clock counts from boot (no RTC yet), like the native clock.
- **Honest gaps.** Unsupported calls return `-ENOSYS` and are logged once per process. Signals are recorded (`rt_sigaction`, `rt_sigprocmask`, `sigaltstack`) but never delivered: a signal a process sends itself takes its default action (end, or ignore), and one with a handler is `ENOSYS` (M9c). File-backed `mmap`, `fork`/`execve`/`wait4`, pipes and `poll` are M9b.
- **The acceptance test.** The unmodified busybox 1.35.0 static musl build from busybox.net, pinned by SHA-256 and cached by xtask in `build/cache/` (`JAKO_BUSYBOX` overrides it, `JAKO_OFFLINE` never downloads). The cases live in `initramfs/etc/m9a/cases.txt`, a format shared by the boot test and `cargo xtask m9a-reference`, which runs the same binary on a Linux host and compares output and exit status byte for byte.
- **Alternatives:**
  - choosing the personality by path (`/linux/...`) or by a flag on the command line: fragile, and a Linux program copied elsewhere would run with the wrong ABI;
  - a Linux note on Linux binaries: they don't carry one, which is the point of running them unmodified;
  - eager mapping of every `mmap` and the whole stack: costs memory for address space programs only reserve;
  - lazy FPU switching with CR0.TS: saves an `FXSAVE` per switch, but adds a trap on first use and is a known source of state leaks (LazyFP, 2018);
  - building busybox from source in xtask: needs a musl cross toolchain on every host for no gain in what is tested.

### ADR-0035 — The four domains: `/os`, `/cfg`, `/data`, `/scratch` (closes OPEN-16)
- **Status:** Decided (2026-12-05). The user accepted the recommended names.
- **Decision:** the native namespace has four domains, laid out in ARCHITECTURE §15:
  - `/os`, the read-only OS image;
  - `/cfg`, configuration overrides on top of `/os/defaults`;
  - `/data`, durable data;
  - `/scratch`, ephemeral data with lifespans.
- **The Linux view** is a projection, resolved by the namespace layer (ARCHITECTURE §15.3), never by symbolic links on disk.
- **Namespaces are kernel objects:** tables of directory capabilities, inherited like handles, and only ever narrowed.
- **`/tmp`** is scoped per session and inherited by child processes.
- **`/var/tmp`** does not survive a reboot. This is a documented difference from Linux.
- **Why these names:** `/sys`, `/var` and `/run` would collide with what Linux programs expect at those paths.
- **Alternatives:** see OPEN-16.

### ADR-0036 — JakoFS: our own filesystem, with Linux file semantics (closes OPEN-17)
- **Status:** Decided (2026-12-05). The user asked for our own filesystem, on the condition that existing Linux programs work on it unchanged.
- **Decision:** JakoFS is our own CoW filesystem (the scope is in OPEN-17's recommendation). Its inode versions are the counters speculation and undo already use.
- **"Compatible with Linux programs"** means *semantics*, not the on-disk format. Through the Linux personality, a program sees what it would see on ext4 or btrfs:
  - owners, modes, and timestamps in nanoseconds;
  - hard links and symbolic links;
  - atomic `rename` with `RENAME_NOREPLACE` and `RENAME_EXCHANGE`;
  - sparse files, `fallocate` and hole punching;
  - xattrs;
  - `flock` and POSIX locks;
  - `fsync` and `fdatasync` that guarantee durability;
  - shared writable `mmap`;
  - case-sensitive names of up to 255 bytes, and files larger than 4 GiB;
  - `statx` and `d_type`;
  - later, `inotify` (for editors and build tools).
- **Acceptance:** the pjdfstest POSIX suite, with documented exceptions, plus `tar` and `git` round trips (ROADMAP M11).
- **Not compatible:** Linux cannot mount a JakoFS partition. Data moves between the two through the formats Jako also implements:
  - FAT32, read and write;
  - ext4, read-only at first.

  A Linux FUSE driver for JakoFS is possible later, because the host-side `jakofs` code already exists for xtask.
- **Alternatives:**
  - using ext4 as the system filesystem: full on-disk compatibility, but no snapshots and no shared versions;
  - btrfs: far too large to implement.

### ADR-0037 — Trial boots and automatic rollback (closes OPEN-18)
- **Status:** Decided (2026-12-05). The user left the choice to us.
- **Problem:** Limine boots the default entry of `limine.conf`, and it has no boot counter. If a new OS version broke early in its boot, the machine could keep booting the broken version.
- **Decision:** a new version is never made the default until it has proven it works. How it is tried depends on the firmware.
  - **UEFI** (most machines in the target range):
    - Each generation has its own Limine copy and `limine.conf` under `\EFI\jako\<gen>\`, with a UEFI boot entry.
    - The upgrade sets the standard `BootNext` variable to the new generation's entry. The firmware uses `BootNext` once and clears it, so any failure, even a panic on the first instruction, means the next boot is the old generation.
    - After the health check, the new version moves `BootOrder` to itself.
    - *To verify in M12:* Limine reads the `limine.conf` next to its EFI executable. If it doesn't, each copy gets its configuration embedded.
  - **BIOS** (no one-shot boot exists):
    - **Revert first, confirm later:** the new version's first act, once the ESP is writable, is to point `limine.conf` back to the previous generation. After the health check, it points it to itself.
    - A failure *before* that first write loops into the broken version until the user picks an older one from the Limine menu, which always lists the previous generations with a timeout. This window is documented and kept short.
  - **OS userland** (most upgrades): the kernel picks the `/os` generation itself, using a try counter in the JakoFS superblock. A userland failure therefore rolls back on either firmware.
- **The health check:** the desktop is up, `/data` is mounted, and the services are running. A rollback restores the generation's `/cfg` and `/data/system` snapshots, and never touches the user's data in `/data`.
- **Alternatives:**
  - revert-first on UEFI too: needlessly leaves the window open where firmware can close it;
  - our own boot stage that counts boots: it closes the BIOS window too, but adds a boot component to maintain. Reconsider if the BIOS window causes problems in practice.

### ADR-0038 — Hardware target: x86_64 PCs from 2011 to 2026 (closes OPEN-19)
- **Status:** Decided (2026-12-05). The user asked for the most common standards, enough to run on any machine from the last 10–15 years.
- **Firmware:**
  - legacy BIOS (including UEFI with CSM), UEFI x86_64, and 32-bit UEFI (`BOOTIA32.EFI`, which Limine supports);
  - one hybrid ISO, and one installed disk layout (GPT, a BIOS boot partition, a FAT32 ESP, JakoFS) that boots under every one of them.
- **Secure Boot:**
  - Machines sold since 2012 ship with it on. Limine and the kernel are not signed by Microsoft, so for now the installer detects Secure Boot, explains it, and asks the user to turn it off.
  - **Later:** sign Limine and the kernel with a Jako key that the user enrolls (Limine supports config and kernel hashes).
  - A Microsoft-signed shim is unscheduled.
- **CPU:** x86-64 with SSE2 only (no AVX assumed; XSAVE stays off, as in ADR-0034), and x2APIC. ACPI tables are parsed for the APICs, power-off and reset, PCIe ECAM, and timers.
- **Required drivers:**
  - AHCI and NVMe (virtio for QEMU);
  - i8042 (built-in laptop keyboards, and PS/2 emulation on BIOS machines);
  - xHCI with USB HID (UEFI-only machines have no PS/2 emulation);
  - the firmware framebuffer (GOP or VBE);
  - the CMOS RTC.
- **Known gaps, stated in the hardware report:**
  - I2C-HID touchpads (many laptops from 2016 on) don't work, so those need a USB or PS/2 mouse;
  - no Wi-Fi;
  - no GPU acceleration;
  - no mode switching on real hardware (the firmware's resolution is used);
  - EHCI-only USB without BIOS emulation (some 2011 machines) doesn't work;
  - eMMC is not supported.
  - Wired networking (Intel e1000e/igc and Realtek r8169) comes with M9e.
- **How it is tested:** the QEMU matrix in ROADMAP M13a and M13b, plus a real-hardware log in `docs/results/HARDWARE.md`.
- **Alternatives:**
  - UEFI only: simpler, but loses most machines from 2011 to 2013, and any machine set to CSM;
  - BIOS only: Intel removed CSM in 2020, so most new machines couldn't boot it.

### ADR-0039 — U1: the theme layer, host-baked fonts, and our own rasterizer
- **Status:** Decided (2026-12-05, during U1). Implements ARCHITECTURE §16 and OPEN-21's contract; OPEN-20 stays open for U3.
- **The crate:** `crates/jako-theme` (`no_std`, `forbid(unsafe_code)`, `MIT OR Apache-2.0` so apps can link it, host-tested). It holds:
  - the theme file (a TOML subset that is valid TOML, parsed without a dependency);
  - the token registry (`Color`, `Size`) with a default per token;
  - the slot registry (`font/ui`, `font/mono`, `wallpaper/default`, `cursor/default`, `icon/<group>/<id>`);
  - the font-atlas (`.jfa`) and image (`.jim`) formats;
  - a glyph rasterizer and a small canvas;
  - the fallback 8x8 font, moved here from `jako-desk`.
- **A broken theme never stops the desktop.** Parsing never fails: a bad line, an unknown token or slot, or an out-of-range value is a warning, and the token keeps its default. The build (`cargo xtask`) is stricter: a shipped theme with any warning fails it.
- **Fonts are baked on the host.** `cargo xtask` rasterizes each font slot into an atlas at the theme's size (`font-ui`, `font-mono`), covering ASCII, Latin-1, general punctuation, arrows, box drawing and geometric shapes. PNG slots become raw images. The OS needs no font parser or image decoder yet. Runtime rasterization can come later with the same rasterizer.
- **Our own rasterizer.** `ab_glyph` is `Apache-2.0` only, which `deny.toml` rejects (not GPL-2.0-compatible), and `fontdue` is not available offline.
  - The rasterizer is the signed-area accumulation method of font-rs and stb_truetype v2, about 150 lines: lines, quadratic and cubic curves, the non-zero rule, and no float math library.
  - Outlines come from `ttf-parser` (`MIT OR Apache-2.0`) in xtask only.
  - Host tests check coverage area against exact areas (a square, a circle from four cubics, a hole).
- **Shipped assets:** Noto Sans and Noto Sans Mono (OFL-1.1; the license is next to the fonts in `assets/fonts/noto/OFL.txt` and in `LICENSES/fonts/OFL-1.1`).
- **Shipped themes:**
  - `jako-dark`, the default;
  - `jako-light`;
  - `fallback`, which is empty on purpose and is the test that every token and slot falls back.
- **How a theme is chosen:** the kernel's `theme=` reaches `jwm` as its second argument (`cargo xtask run --theme=NAME`). U4 moves the choice to `/cfg`.
- **Intake** (`cargo xtask assets intake DIR`) writes `DIR/INTAKE.md`, a report with:
  - each file's kind, its proposed slot and a conversion check (does the font bake, does the PNG decode);
  - candidates that compete for the same slot;
  - a proposed `[slots]` block;
  - the slots still missing.

  It changes nothing, and it fails, after writing the report, when the batch has no license file. SVG has no rasterizer yet, so an SVG is reported as needing a PNG export rather than converted silently.
- **`cargo xtask screenshot`** boots the desktop without a window, can type keys through QEMU's monitor, and saves a PNG. Design checkpoints use it.
- **Alternatives:**
  - `ab_glyph` or `fontdue` in the desktop: the license problem above, and a font parser in every client;
  - shipping only bitmap fonts: no way to honour a designer's font;
  - a theme language with inheritance: more than U1 needs, and harder to diff.

### ADR-0040 — M10: namespaces, the four domains in one tmpfs, overlays and symbolic links
- **Status:** Decided (2026-12-05, during M10). Implements ADR-0035.
- **One tmpfs holds every writable domain** until M11: `cfg/`, `data/` and `scratch/` are its top-level directories (`vfs::DOMAIN_DIRS`), laid out at boot. One copy-on-write snapshot therefore covers all of them, and undo (M8b) needs no change. M11 moves `cfg` and `data` to disk; `scratch` stays in RAM.
- **Namespaces are kernel objects of synthetic directories** (`namespace.rs`). Their entries are nodes of the image, the tmpfs, the document disk or the devices. A namespace is built once per `(session, view)`, never changes, and never reuses an id. A process's root handle names one.
  - Native processes see `/os` (the image), `/cfg`, `/data`, `/scratch`, and `/docs` while a disk is attached.
  - Linux processes see the classic tree of ARCHITECTURE §15.3.
  - The image's `etc/` moved to `defaults/etc/`.
- **The root handle is read-write.** What a path reaches decides whether it can be written: the image and the namespace tables are read-only (`ReadOnly`/`EROFS`), and the tmpfs domains are not. The tmp handle names the session's `/tmp`.
- **Sessions:** the desktop starts one; kernel-started programs join the boot session unless told otherwise (`proc::spawn_program_in`). `scratch/session/<id>` is removed when a session ends.
- **Path resolution** moved into a portable walker (`jako_fs::ns`), component by component.
  - `..` uses the walk's own stack: `NotCapable` above a handle's directory, `/` at a namespace root.
  - A symbolic link is expanded where it is found, with at most 40 per walk (`Loop`). A relative link continues from its directory. An absolute link restarts only in a root walk.
  - A host property test checks, on random trees with random links, that no walk from a handle ever reaches a node outside it.
- **`/etc` is an overlay** (`jako_fs::overlay`) of the image's `defaults/etc` under `/cfg/system/etc`:
  - the upper name wins;
  - writing an image file copies it up;
  - removing one leaves a whiteout (`.wh.<name>`), hidden from lookups and listings;
  - every image directory is mirrored into the upper layer at boot, so creating a name is always a plain tmpfs create.
  - `cfg diff` (`CFG_DIFF` = 23, and the `cfg diff` command in `jsh`) lists the upper layer against the image: `A`, `M` or `D` and the path. A copy-up whose bytes equal the image's is no change.
- **Symbolic links live in the tmpfs** (a new node kind; `FileKind::Symlink`, `Errno::Loop`). The image has none yet: the tar reader still rejects them, and M9b adds them for `ld.so`'s library links. The Linux personality adds `symlink`, `symlinkat`, `readlink`, `readlinkat` and `lstat` (`AT_SYMLINK_NOFOLLOW`).
- **Devices:** `/dev/null`, `zero`, `random`, `urandom`, with Linux's major 1 numbers. `/proc` and `/sys` are empty directories until M9b.
- **Lifespans:**
  - `scratch/cache` is emptied first when memory runs low (before undo drops steps);
  - `scratch/session/<id>` ends with its session;
  - `scratch/boot` is in RAM, so a reboot clears it.
- **Honest gaps:**
  - The Linux personality still normalizes `..` lexically before the walk (as `cd -L` does), so `a/link/..` means `a`, not the link target's parent. The kernel walk itself is physical.
  - `/var/tmp` does not survive a reboot (ADR-0035).
  - There is no `chmod`, owner or timestamp yet (M11).
- **Alternatives:**
  - symbolic links on disk for the Linux view: they clutter the native tree;
  - one tmpfs per domain: undo would need a snapshot per filesystem and a consistent cut between them;
  - an overlay with lazily created upper directories: needs parent chains in nodes, which are `Copy` handles today.

### ADR-0041 — M9b: dynamic Linux programs, the process model, and a host userland
- **Status:** Decided (2026-12-05, during M9b). Builds on ADR-0034 and ADR-0040.
- **Loading** (`jako_linux::elf`, `jako-kernel::linux::exec`):
  - Static and dynamic, fixed-address and position-independent ELF executables are accepted. A PIE loads at `0x5555_5555_4000`. The interpreter named by `PT_INTERP` (glibc's `ld.so`) is read through the process's own namespace and loaded at `0x7f00_0000_0000`. The thread starts there with `AT_BASE`, `AT_PHDR` and `AT_ENTRY` set.
  - Segments are mapped eagerly and copied. Pages two segments share get the union of their permissions.
  - A `#!` script runs its interpreter, up to four levels deep.
- **File mappings:**
  - private ones, and shared read-only ones, are a copy of the file's bytes made at `mmap` time; `ld.so` and git rely on them;
  - shared writable mappings are refused (`ENOSYS`, logged) until JakoFS can write them back (M11).
- **Processes:**
  - `fork`, `vfork` and `clone` without `CLONE_VM`/`CLONE_THREAD` give a child with a copy-on-write snapshot of the address space (M2), a copy of the descriptor table, and the parent's session.
  - `vfork` and `clone(CLONE_VM|CLONE_VFORK)` (glibc's `posix_spawn`) are plain copies too. That is harmless for a child that only calls `execve` or `_exit`. glibc's `clone3` and `rseq` get `ENOSYS` and fall back.
  - `execve` builds the new image and then starts it in a new thread with the same pid (`proc::exec_current`, the mechanism undo's restore already uses); the old thread ends without an exit status.
  - `wait4` reaps children by pid, and orphans are reaped by the kernel.
  - Console output of a process's descendants is captured into the buffer of the process the kernel started, so a test sees a script's whole output.
- **Pipes** (`pipe`, `pipe2`) are anonymous pipe objects.
  - Whether an end is still held is found by scanning the live processes' descriptor tables, never by counting opens and closes, so it stays right across `fork`, `exec`, crashes and undo restores.
  - A read is end-of-file when no writer is left. A write with no reader ends the writer with `SIGPIPE`'s default action, unless it ignores `SIGPIPE` (then `EPIPE`).
  - Writes can be partial, and block while the pipe is full. Closing an end, or a process ending, wakes the pipe's waiters.
- **Filesystem:**
  - `rename` (tmpfs and overlay, atomic, replacing the target);
  - symbolic links in the image (the tar reader accepts them);
  - `link` is `EPERM` (git falls back to `rename`);
  - `chmod`/`chown`/`utimensat` succeed and change nothing until JakoFS stores modes and times (M11).
- **The Linux userland is part of the image** (`linux/usr`, usr-merged; `/bin`, `/lib`, `/lib64` and `/usr` map onto it):
  - busybox, with a link per applet;
  - **bash, make and git imported from the host** with their shared libraries and `ld.so` (`xtask/src/userland.rs`). These are unmodified host binaries, not pinned and never published: the image is built and tested locally.
  - The expected outputs of the M9b cases come from running the same binaries on the host, with the same busybox applets on `PATH`, so the comparison is exact on any host.
- **gcc is a separate image** (`cargo xtask m9b-gcc`). The toolchain is about 70 MB (cc1 alone is 46 MB): the driver, cc1, as, collect2, ld and the LTO plugin, with start files, libraries, linker scripts and only the headers `gcc -M` lists. Booting that four times per `test-boot` would cost too much, so the default image skips the gcc case and says so.
- **Honest gaps (M9c and M9d):**
  - descriptors copied by `fork` don't share their file offset with the parent's;
  - signals are still not delivered (no `SIGCHLD`, no handlers, no `alarm`);
  - there are no threads;
  - `/proc` is empty;
  - there is no `poll` or `select`;
  - there are no terminals.
- **Alternatives:**
  - building bash, make and git from source with a musl toolchain: no such toolchain is available offline, and it would test different binaries from the ones people run;
  - a real `vfork` that shares memory: it needs `CLONE_VM` (M9c);
  - reference counts on pipe ends: they drift whenever a process is copied or restored by something other than `fork`.

### ADR-0042 — M11a: JakoFS persists the tmpfs with copy-on-write commits
- **Status:** Decided (2026-12-05, during M11). Implements the first half of ADR-0036. M11 is split, like M9:
  - **M11a:** durable, crash-safe, checksummed `/cfg` and `/data`;
  - **M11b:** paging file data on demand, a B-tree for metadata, owners/modes/timestamps, hard links, xattrs, locks, pjdfstest, FAT32 and read-only ext4.
- **The working copy stays the tmpfs** (ADR-0033). A commit takes a copy-on-write snapshot under the tmpfs lock (instant) and writes it with no lock held:
  1. the data pages not already on disk (recognized by page identity; JakoFS keeps the last committed snapshot alive, so a page's identity can't be reused while its block is on disk);
  2. the metadata as a stream, listed by a chain of index blocks;
  3. a flush;
  4. a superblock in the next of four slots;
  5. a flush.
- **Nothing a committed generation uses is overwritten.** A block is reused only when neither of the last two generations refers to it.
- **Mount** takes the newest superblock that passes its checksum. Because every commit flushes before writing its superblock, a valid superblock always points at a durable tree. So a checksum failure *under* a valid superblock is real corruption: it is reported (`Corrupt(block)`) and the disk is not mounted, rather than silently rolling back to older data.
- **Integrity:** every pointer carries the CRC32C of its block.
- **Disks:** the virtio-blk driver now drives several disks, with writes and `FLUSH` (`VIRTIO_BLK_F_FLUSH`). A disk's role comes from its contents:
  - a JakoFS superblock means the data disk;
  - a blank disk is formatted only with `data_disk=format` (the test kernel always does it on the fresh disk xtask gives it);
  - anything else is the `/docs` image.
- **When commits happen:** `sync`, `syncfs`, `fsync` and `fdatasync` commit, and a flusher thread commits every 2 s while anything changed. Undo works on the tmpfs as before; a restore followed by a commit puts the restored state on disk.
- **Honest limits:**
  - the persisted tree is loaded whole at mount;
  - metadata is rewritten whole per commit;
  - writes are one block per request;
  - no owners, modes or timestamps yet;
  - `/scratch` is never persisted (by design).
- **Alternatives:**
  - a B-tree now: more code before anything was durable;
  - a journal over the tmpfs: undo depth bound to the journal, and no free snapshots;
  - per-file sync: a commit is cheap enough (only changed pages plus metadata) to make every sync a whole-domain commit.

### ADR-0043 — U2: ACPI, the I/O APIC, interrupt-driven PS/2, and the pointer
- **Status:** Decided (2026-12-05, during U2).
- **ACPI** is parsed by a new portable crate, `crates/jako-acpi` (RSDP, XSDT/RSDT, MADT, with every checksum and length checked; host-tested). The frame layer copies tables out of physical memory through a one-page window (`arch::acpi::read_phys`); Limine gives the RSDP's physical address. M13a adds the FADT, MCFG and HPET to the same crate.
- **The I/O APIC** is programmed from the MADT: `arch::acpi::route_isa(irq, vector)` honours the ISA interrupt overrides (GSI, polarity, trigger) and sends the interrupt to CPU 0.
- **PS/2:**
  - the i8042 gets the mouse enabled (defaults, then streaming) and both interrupts on;
  - IRQ 1 and IRQ 12 share one device vector, and every byte goes to the kernel marked keyboard or mouse;
  - without an I/O APIC the keyboard stays polled, as in M8;
  - key repeat is the keyboard's own typematic repeat.
- **Pointer records** on the `wm` pipe: `[0xFE, buttons, dx, dy]` (relative, `dy` down).
  - The undo worker coalesces moves.
  - A button **press** is an undo step (a click is one step); moving and releasing are not, so moving the mouse never fills the ring.
- **The compositor owns the pointer:** position, buttons and focus are in `jwm`'s memory, so undo restores them.
  - It draws the cursor (`cursor/default`, or a generated arrow) on pixels it composes from its own state (bar, windows, desktop), so it never needs to read the screen back. The cursor is drawn last in every frame.
  - A left press focuses the window under the pointer.
- **Tests drive the real interrupt path:** the i8042 commands `0xD2` and `0xD3` make the controller deliver a byte as if from the keyboard or the mouse, which raises the same IRQ as a real one.
- **`cargo xtask screenshot`** takes `mouse_move DX DY` and `mouse_button N` among its keys.
- **Alternatives:**
  - polling the mouse too: costs a tick of latency and loses bytes under load;
  - absolute pointer coordinates from the kernel: the position would be kernel state outside undo;
  - reading the framebuffer back under the cursor: slow, and it would capture another cursor.

### ADR-0044 — U3: retained widget trees instead of shared-memory surfaces; floating windows
- **Status:** Decided (2026-12-05, during U3). Changes the plan of ROADMAP U3 and narrows OPEN-20.
- **Why not shared-memory surfaces:** undo checkpoints every address space as its own copy-on-write snapshot. A page shared between an app and the compositor would come back as two private copies after a restore, and the window would stop updating. Keeping surface pages in a kernel object instead would make every frame a kernel-checkpointed object, for no gain the desktop needs yet.
- **Decision: retained widget trees.**
  - An app describes its window as a tree (`jako-ui`: column, row, text, monospaced log, button, text field, spacer) and sends its wire form whenever it changes (`Msg::Ui`).
  - The compositor lays it out, draws it with the theme's tokens, and reports clicks to the app as key codes (`0xE000 | id`).
  - A window's whole state is in the compositor's memory, so undo restores windows with no extra work.
  - `jako-ui` is portable and host-tested (wire form, layout, hit-testing, rendering). The kernel's tests use the same layout code to find a widget on screen.
- **New theme tokens** (additive): `button`, `button-text`, `field`, `field-focus`.
- **Windows** float in a z-order:
  - they are tiled only when windows open or close (or the workspace changes), so a window the user moved never makes the others move;
  - dragging the title bar moves a window, and dragging the grip in its bottom-right corner resizes it (at least 160×100);
  - a click raises and focuses;
  - the close box sends the app `CLOSE`;
  - F1–F4 switch between four workspaces.
  - A press is an undo step (U2), so F12 puts a moved window back.
- **Apps:** `jnote` is a toolkit window (a character count, a Clear button, the note); `jsh` stays a text window.
- **Still open (OPEN-20):** pixel content (images, a canvas). It will come as an image widget whose pixels the app sends, keeping the same undo property.
- **Alternatives:**
  - shared-memory surfaces: see above;
  - the client draws and sends whole frames through the pipe: far more bytes per change, and the 8 KiB message limit.

### ADR-0045 — M9c: Linux threads, futexes and signal delivery
- **Status:** Decided (2026-12-05, during M9c).
- **Threads are process records.** A thread is a scheduler record of its own with the same `tgid`; `pid` is the thread id. Threads share:
  - the address space (one handle);
  - the *group state*, `Arc<IrqSpinLock<Linux>>`: descriptors, directory, memory map, handlers, umask, alarm.
  - Each thread has its own `ThreadSig`: mask, alternate stack, pending set, `clear_child_tid`, robust list.
  - The group lock is only ever taken after the scheduler's lock is released, never inside it, so there is no lock order to get wrong.
- **Undo** keeps sharing: a checkpoint takes one copy-on-write snapshot per distinct address space and one copy per group, and a restore makes one copy of each again for all the threads that shared it.
- **Exit:** `exit` ends a thread, clearing and futex-waking its `clear_child_tid`; the last thread, `exit_group` or a fatal signal ends the group. The leader's record carries the status, `wait4` reaps a group only when no thread of it is alive, and the parent gets `SIGCHLD`.
- **Futexes:** one kernel table of waiters keyed by (address space, address). `WAIT` checks the value and queues in one step under the table lock (the word is faulted in first), so a wake cannot be lost. `WAKE`, the bitset forms and `REQUEUE`/`CMP_REQUEUE` are supported; a wait ends on a wake, a signal (`EINTR`) or a timeout.
- **Signal delivery** happens in a new frame-layer hook that runs on every return to user mode (`Hooks::user_return`):
  - the lowest unblocked pending signal is taken;
  - ignore, the default action (ending the group; stop/continue wait for M9d), or a handler;
  - a handler gets a Linux-layout `rt_sigframe` built by the portable `jako_linux::signal` (host-tested), on the alternate stack with `SA_ONSTACK`;
  - `rt_sigreturn` restores registers, FPU state and mask from it.
- **Interrupted calls:** pipe reads and writes, `wait4`, `nanosleep`, `pause`, `rt_sigsuspend` and futex waits return `EINTR` when a signal is pending. With `SA_RESTART`, `read`, `write`, their vector and positional forms, and `wait4` run again: the frame's `rax` gets the call number back and `rip` steps back over `syscall`.
- **Timers:** `alarm` and `setitimer(ITIMER_REAL)` are a deadline per group, checked on return to user mode and in every interruptible wait (resolution: one scheduler tick).
- **Alternatives:**
  - a separate thread object inside a process record: every scheduler path that looks up "the process" by thread would need a second level;
  - delivering signals from the system call path only: a thread spinning in user mode would never see `SIGALRM` or `SIGTERM`.
- **Not yet:** stopped processes and job control (M9d), `signalfd`, POSIX per-process timers (`timer_create`), real-time signal queueing (a pending signal is a bit, as for standard signals), robust-futex cleanup at exit.

### ADR-0046 — M9d: pseudo-terminals, job control, and waiting on many descriptors
- **Status:** Decided (2026-12-05, during M9d).
- **The line discipline is portable** (`jako_linux::tty`, host-tested): termios and window size in the ioctl layouts, canonical editing (erase, word erase, kill, `^D`, literal next, UTF-8-aware erase), echo with `^X` for control characters, `ICRNL`/`ONLCR`, `VMIN`/`VTIME`, and the signal characters, which it returns for the kernel to post. The kernel module only moves bytes and posts signals.
- **Ptys:** `/dev/ptmx` opens a master; `/dev/pts/N` the slave after `TIOCSPTLCK`; `/dev/tty` the controlling terminal. The paths are served before the namespace walk, so no view needs a `/dev/pts` directory. The `TCGETS` and `TCGETS2` families (glibc 2.44), window size with `SIGWINCH`, foreground group, `TIOCSCTTY`/`TIOCNOTTY`, `FIONREAD`, flushing; unknown requests are logged.
- **Hang-up by liveness:** an end is open while a live process holds a descriptor for it, the same scan as for anonymous pipes (`any_desc`). Without a master, the slave reads end of file and writes `EIO`; with every slave closed after one opened, the master reads `EIO` and polls `POLLHUP`.
- **Sessions, groups, job control:** `pgid`, `sid` and the controlling terminal are group state (0 meaning the process's own id), inherited by `fork` and kept by `exec`. A stop signal's default action parks every thread of the group on its way back to user mode until `SIGCONT` or `SIGKILL`; the parent gets `SIGCHLD` and `wait4` reports stops (`WUNTRACED`) and continues (`WCONTINUED`) once. `kill` reaches process groups.
- **Waiting:** `poll`, `ppoll`, `select`, `pselect6`, `epoll` (level-triggered; `EPOLLONESHOT`) and `eventfd` compute readiness from object state on each check, and re-check once per scheduler tick (1 ms). That cannot lose a wake-up, and costs at most a millisecond of latency. The price is that a waiting process is woken once per tick; wait queues can replace the polling without changing any interface.
- **Ignored signals are dropped when sent** (a fix to M9c found here): a signal whose disposition ignores it (`SIG_IGN`, or the default for `SIGCHLD`, `SIGWINCH`, `SIGURG`, `SIGCONT`) and that the thread doesn't block is never made pending, and `signal_pending` counts only signals that will act. Before, a child's `SIGCHLD` interrupted the parent's `waitpid` with `EINTR`, as Linux never does.
- **Tests run real programs against Linux:** a C test of the line discipline, job control and polling, and `ptyrun`, which types scripted keys at any program on a pty. Both are built with the host's gcc and run on the host for the reference. nvim (with its runtime, less its manual and tutor), less and htop are imported from the host when it has them; their cases are skipped otherwise.
- **Alternatives:**
  - a kernel virtual console on the framebuffer first: U5's terminal emulator will be a client of the pty master, so ptys come first and serve both;
  - wait queues on every object now: more code and more places to lose a wake-up, for latency the tests can't see.
- **Not yet:** `SIGTTIN`/`SIGTTOU` for background groups, orphaned-group rules, `SIGHUP` when a session leader exits, undo of pty/eventfd/epoll state (they are kernel tables outside the checkpoint), `signalfd`/`timerfd`, sockets (M9e; nvim's server socket fails quietly).

### ADR-0047 — U4: Files and Settings, apps started by the compositor
- **Status:** Decided (2026-12-05, during U4).
- **Starting apps:** a new system call, `LAUNCH = 24`, starts one of a fixed list of desktop apps (`keys::APPS`: Files, Settings) in the desktop session, in a new window. Only the holder of the display handle (the compositor) can call it. F5 and F6 reach the compositor as `LAUNCH + n` key codes. A started app's window takes the focus. The boot layout (shell and notepad) doesn't change, so earlier screen tests stand.
- **Settings are files in `/etc`:** `/etc/jako/desktop.conf` (natively `/cfg/system/etc/...`) over the image's default in `/os/defaults/etc`. The format and schema are in a portable, host-tested crate, `jako-settings` (`key = "value"` lines; editing keeps comments).
  - Each setting shows its value and its default.
  - "Changes" is `cfg diff`, the M10 overlay diff.
  - Before every change, the file as it was is kept as version `NNNN` in `/cfg/system/history/jako_desktop.conf/`. Restoring a version is itself a change (so it is kept too), and nothing is lost. "Defaults" removes the file.
  - Because these are files in `/cfg`, JakoFS persists them (M11) and undo covers them (M8).
- **Applying:** Settings sends the compositor a `Settings` message; the compositor rereads the file and restyles everything at once: theme tokens, wallpaper, cursor and every window, plus the clock. At boot a theme on the kernel command line still wins (the U1 tests and `--theme`).
- **Files:** browses `/data`, starting in `/data/workspaces`. A workspace is a folder there. A snapshot copies a workspace to `/data/snapshots/<workspace>/NNNN`; restoring replaces the workspace's contents with the latest one. Copies are simple and visible as files; JakoFS can later make them copy-on-write (OPEN-22).
- **Keys mirror the buttons**, so every action is reachable without the pointer, and scripted sessions don't depend on layout.
- **Alternatives:**
  - one settings database instead of files in `/etc`: Linux programs and `cfg diff` already understand files;
  - JakoFS generations as settings history: it keeps only the last two commits, and a user's history shouldn't depend on when commits happened;
  - starting Files and Settings at boot: changes every existing screen test's layout.

### ADR-0048 — M12: the boot disk, generations in slots, upgrades by single-sector writes
- **Status:** Decided (2026-12-05, during M12a and M12b). Refines ADR-0037.
- **The boot disk** (`jako-disk`, a portable crate host-tested against `mkfs.fat`, `fsck.fat` and 7-Zip): a GPT with a BIOS boot partition, a FAT32 ESP and a JakoFS partition. `cargo xtask disk` writes it with the same code the kernel uses to update it, so the two cannot disagree about the format.
- **Generations in slots:** the ESP keeps up to 3 generations, each in `/jako/gen-N/` (kernel, initramfs, and a manifest with their SHA-256 and sizes). `limine.conf` has a fixed layout: a header sector (`default_entry`) and one sector per slot; a free slot holds a placeholder, so entry numbers never shift. A kernel knows which generation it is from `gen=N` on its command line.
- **Every switch is one sector:** the default and a slot's entry are each rewritten in place (`Fat::overwrite`), and so is the upgrade state, `/jako/state` (`idle`, `trial`, `trying`, `failed`; the good slot; the trial slot; the generation a rollback came from). A power cut leaves the old sector or the new one.
- **The order of the writes** makes every prefix mean exactly one thing (the table in `kernel/jako-kernel/src/upgrade.rs`):
  - the old generation frees the target slot, writes the files, reads them back against the manifest, snapshots `/cfg` into `/data/system/upgrade/cfg-before`, lists the slot, writes `trial`, then makes the new slot the default;
  - the new generation's first act is `trying`; then it points the default back to the old one (revert first);
  - after its health check it writes `idle` with itself as good, then makes itself the default; a failed check writes `failed` and reboots;
  - the old generation, finding `trying` or `failed`, restores `/cfg` from the snapshot and writes `idle` with `rolled_back_from`. A generation that was rolled back is not staged again from the same bundle.
- **`trying` before reverting:** if the trial reverted first, the old generation could not tell "the default switch was cut off" (arm again) from "the trial reverted and then died" (roll back). With `trying` first, a second boot of the trial means its first attempt died, and it fails itself.
- **Updates come as bundles:** a plain ustar archive written raw to a disk (marker, manifest, kernel, initramfs), recognised by its first sector. `cargo xtask bundle N` makes one.
- **The health check** for now: `/data` is mounted, the initramfs is, and the running generation's files match its manifest. The desktop and services join it as they gain a check.
- **Testing power loss:** a test kernel cuts the power (QEMU status 37) after the durable step the bundle's marker names; `cargo xtask test-upgrade` clears the cut and boots again until the test kernel settles.
- **Not yet:**
  - UEFI `BootNext` (ADR-0037). Until it exists, UEFI also uses revert first, so a generation that dies before its first write (`trying`) is booted again until the user picks another from the Limine menu, on either firmware;
  - `/data/system` beyond the `/cfg` snapshot, and migrations (there are none yet);
  - a signed Merkle root for `/os` (the manifest's hashes check integrity, not origin).
- **Alternatives:**
  - a journal of the upgrade on the data partition: the boot path would need JakoFS before it knows which generation to trust;
  - rewriting `limine.conf` whole: FAT gives no atomic rename, so a cut could leave no configuration at all.

### ADR-0049 — Review after U4: U5 next, three open questions closed, one test machine
- **Status:** Decided (2026-12-09, after U4).
- **Next milestone: U5 (Terminal),** ahead of M13a in the roadmap's suggested order. It is unblocked (M9d is done) and ends in something visible.
- **U5 keeps htop in its test.** htop needs `/proc`, so U5 adds the minimal synthetic `/proc` htop reads (`stat`, `meminfo`, `uptime`, `loadavg`, and `/proc/<pid>/{stat,statm,status,cmdline}`), and htop is installed on the build host so the image carries it. This also closes M9d's skipped `m9d_htop_runs_on_a_pty`.
- **OPEN-08 closed: no ring-0 WASM.** Ring 3 with hardware isolation stays (ADR-0002). Nothing measured so far shows user/kernel crossings dominating; reopen only if a measurement does.
- **OPEN-09 closed for now: syscalls stay synchronous.** A batched submission ring is reconsidered when NVMe lands in M13a, and only with measurements from it. It stays in the unscheduled list.
- **OPEN-22 closed: snapshots share blocks with M11b.** The user-visible layout (`/data/snapshots/<workspace>/NNNN`) stays. When M11b adds reflinks (`FICLONE`), taking a snapshot clones its files instead of copying them.
- **Test hardware:** one real machine for now, an HP EliteBook 645 G10 (AMD Ryzen 7040, Zen 4, 2023; expected to be UEFI-only, to be confirmed in its firmware setup). It is the UEFI-only machine M13a and M13b ask for. It is also the working machine, so it boots Jako from USB and is never an install target for its internal disk. There is no BIOS-era machine yet, so that part of M13a's and M13b's done-when stays open.
- **OPEN-21:** a first batch of design assets will be supplied; the token schema is drafted from it, as OPEN-21 recommends.

### ADR-0050 — U5: the terminal, its wire format, and `/proc`
- **Status:** Decided (2026-12-09, U5).
- **Emulation in a portable crate.** `crates/jako-vt` (GPL-2.0-only, host-tested) is an xterm-compatible screen: C0/ESC/CSI/OSC/DCS, SGR with 16, 256 and RGB colours, DEC modes 1/6/7/25/47/1047/1048/1049/1000-1003/2004, the alternate screen, scroll regions, DEC line drawing, UTF-8. It never panics on any input (a test feeds 200,000 random bytes). The terminal app (`jterm`) owns a `Term`; the compositor never parses escape sequences.
- **What crosses the `wm` pipe is cells, not pixels.** `jterm` sends only the rows that changed since its last update (`jako_vt::wire`: an 8-byte header with the size and cursor, then per row runs of cells with one style), at most 6 KiB per message. `jwm` keeps a `Screen` copy per terminal window and draws the grid with the monospace font, the Tango palette and a block cursor. A full redraw from the `Screen` is the reference the test compares the screen with.
- **Two system calls, a pty per terminal.** `PTY_SPAWN` (25) creates a pty, starts a program on its slave side in the caller's session (a Linux program gets it as its controlling terminal and `TERM=xterm-256color`; a native one as its console handle) and returns the master handle; `PTY_SIZE` (26) sets the size (`SIGWINCH`). The master handle is inserted before the program starts, so a program that writes at once never finds it gone.
- **Event-driven, one queue.** The kernel writes `PTY_READY` into the terminal's key pipe when the master goes from empty to non-empty and once when the slave side hangs up. `jterm` blocks on that pipe only: keys, resizes and output arrive in order, and an idle terminal does no work.
- **Keys.** Extended scancodes (arrows, Home/End, PgUp/PgDn, Ins/Del, keypad Enter and `/`), F8-F11 and Ctrl/Alt/Shift bits now reach clients. Tab inside a terminal goes to the program (completion); Alt+Tab moves the focus everywhere. F7 opens a terminal.
- **Quiet means quiet.** Linux waits that re-check once per tick (`poll`, `select`, `wait4`, pty reads) mark the process `polling`, and the tests' "settled" check does not count it as busy. Bytes a Linux program keeps in its own anonymous pipes (a self-pipe, make's jobserver token) do not count either; only named pipes, which the desktop uses, must be empty.
- **`/proc` (synthetic, `kernel/.../procfs.rs`).** In the Linux view only: `stat`, `meminfo`, `uptime`, `loadavg`, `cpuinfo`, `version`, `self`, `thread-self`, and `<pid>/{stat,statm,status,cmdline,comm,task/<tid>/...}`, generated on each read from the scheduler's records. CPU time is counted per process and per CPU on every tick; the load average uses Linux's 5-second fixed-point decay. Not tracked: resident memory (shown as 0), system time (all time counts as user), page faults. `/proc` is not versioned and undo has nothing of it to restore.
- **Not in U5:** scrollback; undo of pty and terminal state (as in M9d); copy and paste between windows.
- **htop** (3.5.3) runs in the terminal and on M9d's pty driver, exiting like it does on Linux. It needed `capget`/`capset` and the start-up `prctl` options (it drops capabilities through libcap); Jako reports every capability held and accepts any drop, since it checks none. xtask takes htop from the host's `PATH`, or from `build/host-extra/root/usr/bin` (an Arch package unpacked there, checksum-checked against the repository index).

### ADR-0051 — M13a: the hardware baseline, polled first
- **Status:** Decided (2026-12-09, M13a).
- **ACPI without an interpreter.** `jako-acpi` (host-tested) parses the FADT, the MCFG and the HPET table, and finds `\_S5`'s two sleep types by decoding only `Name (_S5, Package () {...})` in the DSDT or an SSDT. Power-off writes `SLP_TYP | SLP_EN` to PM1a/PM1b (after `SMI_CMD`/`ACPI_ENABLE` if the firmware left ACPI mode off); reset uses the FADT's reset register (I/O, memory or PCI config space), then 0xCF9 and the i8042. A full AML interpreter is not planned for M13a.
- **x2APIC is asked for, not forced.** Limine's MP request carries the x2APIC flag, so a CPU that has it runs in it (as firmware on many machines from 2016 on already does). Every APIC access goes through one module that uses MSRs in x2APIC mode (one-write ICR, full 32-bit ids) and MMIO otherwise. Under KVM with `-cpu host` every run is now x2APIC; TCG runs stay xAPIC, so both are tested.
- **AHCI and NVMe behind the existing block layer.** Their disks are numbered after the virtio disks, and everything above (`data`, `bootdisk`, `docs`, bundles) still decides a disk's role by its contents. NVMe namespaces with 4 KiB blocks take M12's single-sector writes as a read-modify-write of one block, which the device writes atomically.
- **Polled, for now.** AHCI, NVMe and xHCI complete by polling: disk requests spin (5 s deadline) under the drive's lock; USB events are drained on CPU 0's 1 ms tick. This is simple and correct, and fast enough for a desktop, but a disk request holds a CPU while it runs. MSI/MSI-X completion (the roadmap's wording) is the first follow-up, when a measurement shows the cost.
- **USB: boot protocol on root ports.** xHCI with the firmware handoff, scratchpads, one event ring; keyboards and mice in boot protocol only. A keyboard report becomes the PS/2 set-1 scancodes of what changed, fed to the same decoder as the i8042, so keymaps, modifiers and Ctrl+Alt+Delete behave the same. Not yet: hubs (a laptop's built-in keyboard is on the i8042 or I2C, not USB; external keyboards through a hub or dock are not seen), hot-plug, report protocol.
- **PS/2 only if the platform has it.** The FADT's `IAPC_BOOT_ARCH` 8042 flag decides whether the i8042 is touched at all.
- **Time.** The CMOS RTC (taken as UTC; the FADT's century register when present) gives wall-clock time; `CLOCK` realtime, Linux `CLOCK_REALTIME`, `gettimeofday` and `time` use it. The TSC rate comes from CPUID 0x15 when stated, else the PIT, else the HPET (when the PIT is gated); `tsc=pit|hpet` forces one for tests.
- **PCI.** All 256 buses are scanned (once) through 0xCF8/0xCFC. The MCFG is parsed but not used: no device here needs extended configuration space yet.
- **The hardware report** (`hw::report`, `HW_REPORT` = 27) is printed at boot (`jako: hw: ...`) and shown as "This computer" in Settings; on a real machine without a serial port, the panel is how the report is read.
- **Not tested:** 32-bit UEFI. `BOOTIA32.EFI` has been on the ISO since M0, but the build host has no IA32 OVMF, so no run boots through it.

### ADR-0052 — M13b: the installer is the live system
- **Status:** Decided (2026-12-09, M13b).
- **One image.** The installer is the ordinary hybrid ISO booted with `jako.install` on its command line. Everything the installed system needs is already in memory: the kernel file (Limine's executable-file request) and the initramfs module. So the installer reads no USB stick or DVD, and needs no USB-storage or CD driver. The image carries the boot loader files under `/install` (Limine for 64- and 32-bit UEFI and for BIOS).
- **One layout, one writer.** `jako_disk::install` writes the whole disk: GPT with a protective MBR, the BIOS boot partition (partition 1, before 1 MiB), a 512 MiB FAT32 ESP and JakoFS for the rest (in whole MiB), left blank for the first boot to format. The kernel's installer and `cargo xtask disk` use it, so the images the tests boot are written exactly as an installed disk. Disk and partition GUIDs are random per install (fixed for xtask images).
- **`limine bios-install` is not ported; its output is.** For this layout the MBR boot code and stage 2 that `bios-install` writes depend only on where the BIOS boot partition is, which is fixed. xtask runs `bios-install` once on a scratch image and ships the 440 bytes of boot code and stage 2 in `/install`; the installer copies them. A full port is needed only if the layout ever varies (installing into an existing partition table), which M13b does not do.
- **Whole disks only, for now.** The roadmap's "or an existing empty partition" is left: it needs `bios-install`'s partition-table logic and resizing-free placement into someone else's GPT. Disks in use by the running system (its boot disk, its `/data` disk) are refused. On the live boot, blank disks are never auto-formatted as data disks (`jako.install` turns M11's test-kernel formatting off), so they stay targets.
- **The installed command line** is the live one without `gen=`, `jako.install` and arguments after `--`, with each `install.KEY=V` taking the place of `KEY=...` (how the tests give the installed system its own `test=`).
- **UEFI boot entries are not written.** The installed disk boots through the fallback path `\EFI\BOOT\BOOTX64.EFI` (and `BOOTIA32.EFI`), which every UEFI machine in the target range tries for a disk with no entry. Writing a `Boot####` entry needs the UEFI runtime services, which Jako does not call yet; it is left to the M12 `BootNext` work, which needs them too.
- **Text first.** The text-mode installer is `install` in `jsh` (`install` lists the disks; `install N yes` erases disk N and installs), over the `INSTALL` system call. The graphical one is U6.
- **4K-sector disks** are written in 512-byte units through the block layer (an NVMe namespace with 4 KiB blocks does a read-modify-write). The GPT is therefore at 512-byte LBAs, which firmware for a 4Kn disk does not read: 4Kn disks are not supported yet.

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

### OPEN-08 — Ring-0 WASM (software isolation) → closed in ADR-0049
- **Recommendation:** **not for now.** Ring 3 with hardware isolation (ADR-0002). Revisit after M7 if the cost of crossing between user and kernel space dominates.

### OPEN-09 — Syscall ABI shape → synchronous for now, ADR-0049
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

### OPEN-15 — Writable versioned filesystem (needed for M8b file undo) → in memory: ADR-0033
- **Current state:** M6 added a non-persistent versioned RAM filesystem (ADR-0028). M8 made it copy-on-write with snapshots (ADR-0033). The persistent filesystem is still open (M9).
- **Recommendation:** a copy-on-write filesystem whose inode version counters double as snapshot generations (in the spirit of ZFS/btrfs snapshots), so undo and speculation validation share one mechanism.
- **Alternative:** a write-ahead journal with undo records. That is simpler, but undo depth is then bounded by the journal size.

### OPEN-13 — CI hosting → decided in ADR-0022
- **Repository:** https://github.com/TumanyanH/jako (since 2026-11-29).
- **Open:** hosted CI. `cargo xtask ci` needs QEMU, OVMF, Limine 12.x, xorriso and cargo-deny on the runner.
- **Recommendation:** a GitHub Actions workflow on Ubuntu that installs those packages and runs `cargo xtask ci`.

### OPEN-16 — Names and boundaries of the four domains → decided in ADR-0035
- **Proposal (2026-12-05):** four domains: the system image, configuration overrides, durable data, and ephemeral scratch. Linux paths are projected onto them (ARCHITECTURE §15).
- **Recommendation:** **`/os`, `/cfg`, `/data`, `/scratch`.** The first proposal used `/sys` and `/var` or `/run`, but those names already mean something else to Linux programs: `/sys` is sysfs, `/var` is persistent state and `/run` is per-boot runtime state. Reusing them would make `ls /sys` show two different things in a Linux shell and in the native shell. None of the four recommended names collides with a Linux path.
- **Also recommended:**
  - `/tmp` is scoped per session and inherited by child processes, not scoped per trust domain. Per domain would break `make` (bash and gcc are different apps).
  - `/var/tmp` lives in `/scratch/boot`, so unlike on Linux it does not survive a reboot. This is a deliberate break: nothing durable belongs in a temp directory.
- **Alternatives:**
  - the original names: rejected because of the collisions above;
  - long names (`/system`, `/config`): clearer, but more typing in a shell, and `/system` looks like Android;
  - symbolic links on disk instead of a projection: they clutter the native tree and leak the Linux layout into the native view.

### OPEN-17 — The persistent filesystem: own JakoFS vs. an existing one → decided in ADR-0036
- **Recommendation:** **our own JakoFS**, extending ADR-0033. Its inode versions have to be the same counters that speculation validates and undo restores (OPEN-15). No existing filesystem exposes that, and porting ext4 or btrfs would bring large C-derived code into the kernel.
  - The scope is deliberately small: a CoW B-tree, extents, a superblock ring, checksums, subvolumes, snapshots and reflinks.
  - Left out: RAID, compression, deduplication and online resize.
- **Risk:** a crash-consistent filesystem is the riskiest thing in the platform phase. It is mitigated the way M6 was: the crate is portable, a simulated device injects a crash at every write, and `fsck` runs against a model.
- **Checksums:** crc32c on metadata and data blocks (it is fast and hardware-assisted). The `/os` image is covered by a signed Merkle root (M12).
- **Alternatives:**
  - ext4 with a journal: proven, but has no snapshots, and its versions are not ours;
  - btrfs compatibility: huge, and it still wouldn't share versions with speculation;
  - read-only support for ext4 later, to import data: worth having, but not as the system filesystem.

### OPEN-18 — Rolling back an upgrade when the boot loader doesn't count boots → decided in ADR-0037
- **Problem:** Limine boots whatever `limine.conf` names as default. It has no boot counter on BIOS, so a new kernel that panics early would boot again and again.
- **Recommendation:** two layers:
  1. **Userland generations** (most upgrades): the kernel itself picks the `/os` generation, using a try counter in the JakoFS superblock, and falls back without the boot loader's help.
  2. **Kernel changes:** revert first, confirm later. The new kernel's first act once the ESP is writable is to set the default back to the previous good entry. Only after the health check does it make itself the default.
     - A panic before that point loops. The Limine menu stays visible with a timeout and always lists the previous generations, so a loop is recoverable by hand.
     - This window is documented, not hidden. Keeping it short means writing the ESP very early in boot.
- **Alternatives:**
  - our own small stage between Limine and the kernel that counts boots: it closes the window, but adds a boot component to maintain;
  - a boot counter in UEFI variables: UEFI only.

### OPEN-19 — Installer scope and partition layout → decided in ADR-0038
- **Recommendation:**
  - **GPT** with a protective MBR: a BIOS boot partition, a FAT32 ESP shared by BIOS and UEFI, and JakoFS;
  - install to a whole disk or to an existing empty partition;
  - drivers: virtio-blk and AHCI first, NVMe next;
  - `limine bios-install` ported to Rust in the installer.
  - BIOS is the path that must pass the test, and UEFI also has to boot the same disk.
- **Open sub-question:** do we also support an MBR partition table, for very old BIOS machines that reject GPT disks? Recommendation: not unless a real target machine needs it.
- **Alternatives:**
  - BIOS only, with an MBR and no ESP: saves one partition, but makes UEFI a second installer later;
  - resizing existing partitions for dual boot: risky to other systems' data, and out of scope.

### OPEN-20 — UI stack: where rendering and text live (U1, U3)
- **Recommendation:**
  - The compositor stays in user space (as in M8c), with shared-memory surfaces as kernel objects.
  - Rendering is software rendering with a small 2D library: tiny-skia or our own, depending on whether it builds for `jako-rt`, and its license must be compatible.
  - Text uses a pure-Rust TrueType rasterizer (fontdue or ab_glyph, both MIT/Apache) and simple shaping first.
  - SVG icons are rasterized on the host at intake (ARCHITECTURE §16), so the OS needs no SVG renderer until there's a reason.
- **Alternatives:**
  - porting a Wayland compositor: needs most of Linux (M9) first, and still needs our undo integration;
  - GPU acceleration now: no portable driver story, and the framebuffer path is enough for U6.

### OPEN-21 — Design assets: format, licensing and where they are reviewed
- **Recommendation:** the contract in ARCHITECTURE §16:
  - code names slots and tokens, never files;
  - a theme is data (`theme.toml` and its files);
  - there is a host-side intake (`cargo xtask assets intake`);
  - a license file is required for every batch;
  - the format is additive only.
  - An intake can happen at any milestone, and a design checkpoint is held at each UI milestone.
- **Open:** the token schema itself (names and scales). Recommendation: draft it in U1 from the first real asset batch, rather than invent it now.

### OPEN-22 — Workspace snapshots: copies or copy-on-write → decided in ADR-0049
- **Now (U4):** a snapshot is a full copy of the workspace's files in `/data/snapshots`.
- **Recommendation:** keep the user-visible layout, but let JakoFS share unchanged blocks between a workspace and its snapshots (reflinks), once workspaces grow beyond what copying handles quickly. Decide when M12's generation machinery exists, since both need block sharing.
