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

---

## Open (each has a recommendation)

### OPEN-01 — WASM engine → decided in ADR-0013
- **Original recommendation:** start with **`wasmi`**, an interpreter. It is `no_std`, has built-in fuel metering, and is simple, which makes slice execution and instance snapshotting easy. It is dual `MIT OR Apache-2.0`, so it is GPL-compatible. Move to a faster engine once correctness is established.
- **Alternatives:**
  - Wasmtime with Pulley or Cranelift. `no_std` support exists but depends on a custom platform layer, and it is large and Apache-2.0 WITH LLVM-exception. *License check required: the LLVM exception may not cure the incompatibility between Apache-2.0 and GPL-2.0-only.*
  - Writing our own interpreter: too much work.
  - `wasm3`: C, so unsafe FFI.

### OPEN-02 — Own frame layer vs. reusing Asterinas OSTD
- **Recommendation:** write our **own small frame layer**, inspired by OSTD's API design. COW snapshots, speculative frame pools and version counters need control at the lowest level, and the build should stay plain `cargo` with stable Rust.
- **Alternative:** build on OSTD (MPL-2.0, which is GPL-compatible). That saves months of boot, paging and interrupt work, but brings in a nightly toolchain, the OSDK build tool, and an API we don't control.

### OPEN-03 — Where the analyzer runs
- **Recommendation:** a privileged **user-space WASM service**. `jako-analyzer` compiled to wasm32, and the kernel only consumes a structurally validated manifest. The reason is that parsing untrusted modules should not happen in ring 0.
- **Alternative:** in the kernel, which is simpler early on but puts the parser in the TCB.

### OPEN-04 — Where the learner runs
- **Recommendation:** **online, in the kernel**, which keeps hot-path updates and predictions cheap and bounded. Persistence goes through a per-user store service.
- **Alternative:** fully user-space, which means an IPC round trip on every prediction.

### OPEN-05 — Trace and graph persistence format → decided in ADR-0016
- **Original recommendation:** a versioned, length-prefixed binary format with a checksum, defined in `jako-intent-graph`, which can be decoded with bounded allocations.

### OPEN-07 — Default speculative memory cap
- **Recommendation:** **32 MB** default, configurable between 16 and 64 MB, with per-domain quotas of 50% of the cap. These numbers are to be tuned in M7.

### OPEN-08 — Ring-0 WASM (software isolation)
- **Recommendation:** **not for now.** Ring 3 with hardware isolation (ADR-0002). Revisit after M7 if the cost of crossing between user and kernel space dominates.

### OPEN-09 — Syscall ABI shape
- **Recommendation:** plain synchronous syscalls first, with an io_uring-style batched submission ring considered after M7.
- **Alternative:** ring-first. That gives better throughput, but brings a large attack surface and makes speculation harder to reason about.

### OPEN-10 — Trust-domain granularity
- **Recommendation:** `(user, app id)` now, with a reserved `label` field for later per-window or per-document domains once there is a UI.

### OPEN-11 — Physical frame allocator
- **Current state (M1):** a next-fit bitmap allocator (`jako-mm::BitmapFrameAllocator`), which is simple and verified against a model.
- **Recommendation:** move to a buddy allocator with per-frame metadata (refcount, owner pool) when M2 adds COW refcounts, or once contiguous allocations show up in profiles.

### OPEN-12 — Default confidence threshold and adaptation
- **Recommendation:** 0.6 static for M6, then adaptive per app based on measured precision and the waste ratio in M7.

### OPEN-14 — SMP
- **Current state (M2):** a single CPU is assumed. Supporting more CPUs needs:
  - per-CPU data, via GS and `swapgs`;
  - per-space page-table locks;
  - TLB shootdowns;
  - per-CPU run queues;
  - per-CPU syscall scratch slots.
- **Recommendation:** add SMP after M3 and before M6. Core scheduling for trust domains (ARCHITECTURE §8) needs it.

### OPEN-15 — Writable versioned filesystem (needed for M8b file undo)
- **Recommendation:** a copy-on-write filesystem whose inode version counters double as snapshot generations (in the spirit of ZFS/btrfs snapshots), so undo and speculation validation share one mechanism.
- **Alternative:** a write-ahead journal with undo records. That is simpler, but undo depth is then bounded by the journal size.

### OPEN-13 — CI hosting
- **Repository:** https://github.com/TumanyanH/jako (since 2026-11-29).
- **Open:** hosted CI. `cargo xtask ci` needs QEMU, OVMF, Limine 12.x, xorriso and cargo-deny on the runner.
- **Recommendation:** a GitHub Actions workflow on Ubuntu that installs those packages and runs `cargo xtask ci`.
