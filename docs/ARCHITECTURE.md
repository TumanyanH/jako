<!-- SPDX-License-Identifier: GPL-2.0-only -->
# Jako Architecture

Status: **draft v0.1 (planning)**. Every number in this document is a starting target, not a measurement. Numbers marked *(to measure)* must be validated before anyone relies on them.

## 1. Goals and non-goals

**Goal.** Minimize *perceived interactive latency*, meaning the time from a user-visible trigger (app start, key press, click) to the app's first useful output. Jako does this by doing likely-next work ahead of time, during idle periods, with no observable side effects when it guesses wrong.

**Non-goals for the first release.**
- A user interface or desktop. *(Since M8c there is a first desktop; the full desktop is planned as the UI track U1–U6 in the ROADMAP.)*
- Linux binary compatibility *in the first release*. Apps are WASM with a WASI-style interface. Running unmodified native Linux apps **is** a goal, scheduled after M7 (ADR-0020). Those apps get runtime learning and levels A and B, but no static analysis.
- Neural predictors in the kernel.
- Speculating effectful operations. That will never be a goal.

**Hard constraints.**
- Must run well on 4–16 GB RAM.
- Speculative memory is capped (default 32 MB, configurable 16–64 MB) with per-trust-domain quotas.
- Speculation is governed by power and thermal limits.
- Side-channel aware: one trust domain at a time.
- Traces are private, local, per user, and capped in size.
- x86_64 in QEMU comes first, with architecture-specific code isolated.
- The analyzer, learner, speculation, and recovery crates are portable `no_std` and pass `cargo test` on a Linux host.

## 2. Kernel style: framekernel

We evaluated four styles.

| | Monolithic (Linux) | Microkernel (seL4, Redox) | Framekernel (Asterinas) | Theseus |
|---|---|---|---|---|
| Address spaces for OS services | 1 | many | 1 | 1 (no user/kernel split) |
| Where `unsafe` / TCB lives | everywhere | microkernel (small) | small frame layer | the compiler plus a small core |
| Cost of snapshotting an app's world | cheap (objects are local) | expensive: state is spread across servers, so a distributed snapshot is needed | cheap | cheap |
| Read-set validation cost | direct loads | IPC to each server | direct loads | direct loads |
| Fault isolation between services | none | hardware | language (safe Rust) | language |
| Maturity of model | very high | high | medium (Asterinas, USENIX ATC'25) | research (OSDI'20) |

**Decision (ADR-0002): framekernel.**
- Jako runs in a single kernel address space.
- Every OS service (VM, scheduler, VFS, learner, speculation) is written in **safe Rust**: `#![forbid(unsafe_code)]`.
- Those services sit on a small **frame layer**, `jako-arch-<arch>` behind the safe traits in `jako-hal`. That layer is the only code allowed to use `unsafe`.

Reasons:
1. Speculation needs to snapshot, version and validate many kernel objects on the latency-critical path. In a microkernel those objects are spread across servers, and every validation becomes IPC. Speculator (Nightingale et al., SOSP'05) needed explicit cross-process dependency tracking for exactly this reason.
2. The "`unsafe` only in one small hardware layer" requirement *is* the framekernel definition.
3. Portability: a new architecture means a new `jako-arch-*` crate that implements `jako-hal`.

What we take from Theseus is its approach to state: rollback state is owned by explicit objects, never by hidden globals. We do not take its single-privilege-level design. **Apps run in ring 3 with hardware isolation.** Running WASM in ring 0 with software isolation (as Nebulet did) is faster but exposes the kernel to Spectre-class attacks from app code. It is recorded as a possible later option (see DECISIONS).

Residual risk: language-based isolation does not stop a *logic* bug in one safe service from corrupting another's state. We mitigate this with small, explicit state machines (see §9) and with property tests on the host.

## 3. Component map

```mermaid
flowchart TB
  subgraph User["User space (ring 3)"]
    APP["WASM app<br/>(optionally uses jako-intent-api)"]
    ANA["Analyzer service<br/>(jako-analyzer compiled to wasm32)"]
    STORE["Per-user trace store service"]
  end
  subgraph Kernel["Kernel (ring 0) — safe Rust"]
    SYS["Syscall layer<br/>(jako-abi)"]
    WASM["jako-wasm<br/>engine adapter"]
    TR["Trace ring buffers"]
    LRN["jako-learner"]
    IG["jako-intent-graph"]
    SPEC["jako-speculation"]
    REC["jako-recovery"]
    VM["VM / COW"]
    SCHED["Scheduler<br/>(Speculative class)"]
    GOV["Budget governor<br/>(power / thermal / memory)"]
    CAP["Capability tables"]
  end
  subgraph Frame["Frame layer — the only unsafe code"]
    HAL["jako-hal traits"]
    ARCH["jako-arch-x86_64"]
  end
  APP --> SYS --> WASM
  SYS --> TR --> LRN --> IG --> SPEC
  ANA -- "intent manifest" --> SYS
  SPEC --> VM & SCHED & CAP & REC
  GOV --> SPEC
  LRN <--> STORE
  VM & SCHED --> HAL --> ARCH
```

### Crate list

| Crate | Kind | Portable / host-testable | Notes |
|---|---|---|---|
| `jako-kernel` | bin | no | Entry point and wiring: processes and syscalls; the VFS (the OS image, the tmpfs with the writable domains, the `/docs` disk, devices) and namespaces (M10); the virtio-blk driver and page cache (ADR-0031); `spec`, the in-kernel learner and speculation engine on the syscall path, levels A and B (ADR-0030, ADR-0031); the scripted keyboard and the M7 session runner; whole-system undo (`undo`, ADR-0032), named pipes, the display service and the desktop session (M8). Forbids `unsafe`. |
| `jako-hal` | lib | yes | Safe traits: `PageTable`, `FrameAlloc`, `InterruptController`, `Timer`, `CpuLocal`, `UserContext`. |
| `jako-arch-x86_64` | lib | no | Limine handoff, 4-level paging, GDT/TSS/IDT, LAPIC/IOAPIC, TSC/HPET, context switch, user entry. |
| `jako-abi` | lib | yes | Syscall numbers, `Errno`, handles, rights. `MIT OR Apache-2.0`. |
| `jako-core` | lib | yes | Scheduler policy (classes, run queues) and capability handle tables (ADR-0010). |
| `jako-fs` | lib | yes | Read-only filesystem: ustar reader/writer, inode tree with version counters, capability-scoped lookup (ADR-0014); the writable versioned tmpfs (ADR-0028) with copy-on-write snapshots (ADR-0033) and symbolic links; the namespace path walker (`ns`) and overlay directories (`overlay`) of M10 (ADR-0040). |
| `jako-theme` | lib | yes | Themes (ADR-0039): the theme file, design tokens and asset slots with generated fallbacks, font atlases, a glyph rasterizer, images and a canvas. `MIT OR Apache-2.0`. |
| `jako-mm` | lib | yes | Memory-management algorithms: frame allocator now; COW refcounts and speculative quota pools later (ADR-0009). |
| `jako-intent-graph` | lib | yes | Intent-graph types (template nodes, roots, first- and second-order edges) and a bounded, checksummed binary encoding (ADR-0016). |
| `jako-learner` | lib | yes | Path templating, episodes, counter and Markov predictors with decay and memory caps, the trace fixture format, and prequential evaluation (ADR-0017). |
| `jako-analyzer` | lib | yes | Static WASM analysis. Also builds for wasm32. |
| `jako-speculation` | lib | yes | Branch engine behind a `SnapshotProvider` trait, mocked on the host. |
| `jako-recovery` | lib | yes | Errors, state machines, journals, fallible arenas. |
| `jako-wasm` | lib | yes | Engine adapter (see DECISIONS: the WASM engine choice). |
| `jako-intent-api` | lib | yes | App SDK. `MIT OR Apache-2.0`. |
| `jako-linux` | lib | yes | The Linux personality's portable half (M9a, ADR-0034): syscall effect table, errno, initial stack, fd table, paths, memory map. The kernel half is `jako-kernel::linux`. |
| `user/jako-rt` | user lib | ring 3 | User-space syscalls, entry point, heap, panic handler. The only user-space `unsafe` code. `MIT OR Apache-2.0` (ADR-0015). |
| `user/jako-wasmrt` | user bin | ring 3 | `/sbin/wasmrt`: runs WASI modules on `jako-wasm`. |
| `user/jako-desk` | user bins | ring 3 | The desktop: `/sbin/jwm` (compositor, themed since U1), `/bin/jsh` (shell), `/bin/jnote` (notepad), talking over named pipes (ADR-0032). |
| `apps/*` | wasm32-wasip1 | — | Example apps (`hello`, `cat`, `spin`), ordinary Rust `std` programs. `MIT OR Apache-2.0`. |
| `jako-trace-harness` | host bin | Linux only | Records real-app syscall traces (eBPF via `aya`, or unprivileged ptrace) into learner fixtures and evaluates the learner on them (ADR-0005, ADR-0018). Its nightly-only eBPF programs live in `ebpf/`. |
| `xtask` | host bin | — | Build, ISO, QEMU, and checks. |

Changes from the initial proposal:
- **Added `jako-hal`**, for portability.
- **Added `jako-abi`**, a stable, permissively licensed uapi analogue.
- **Added `jako-wasm`**, to isolate the engine choice.
- **Added `jako-mm`** (in M1), so allocation algorithms are host-testable safe code (ADR-0009).
- **Added `jako-core`** (in M2), for the scheduler policy and capability tables (ADR-0010).
- **Added `jako-fs`, `user/jako-rt`, `user/jako-wasmrt` and `apps/`** (in M3), for the initramfs, the ring-3 WASM runtime and the example apps (ADR-0014, ADR-0015).
- **Added `jako-trace-harness`.** In M4 it got a ptrace backend next to eBPF, and a scripted corpus recorder (ADR-0018).
- **No separate sandbox crate.** COW sandboxes are a kernel VM feature exposed to `jako-speculation` through a trait, which keeps the engine host-testable.

## 4. End-to-end data flow

```mermaid
flowchart LR
  I[Install / update] --> A[Analyze<br/>time-budgeted]
  A --> M[(Intent manifest<br/>per module hash)]
  A -. idle refinement .-> A
  R[Run app] --> T[Trace syscalls<br/>keyed by trigger]
  T --> L[Learn:<br/>templates, episodes,<br/>counters / Markov]
  M --> G[(Intent graph)]
  L --> G
  G --> P[Predict<br/>next nodes + confidence]
  P --> AD{Admit?<br/>confidence, budget,<br/>quota, domain}
  AD -- no --> X[Skip]
  AD -- yes --> S[Speculate in<br/>COW sandbox]
  S --> W[Wait for real request]
  W --> V{Validate<br/>read-set}
  V -- valid --> C[Commit]
  V -- stale / mismatch --> RB[Rollback / discard]
  C --> L
  RB --> L
```

1. **Install.** A module is identified by its content hash. The analyzer runs with a time budget (default 2 s *(to tune)*) and emits a partial manifest. While the machine is idle it keeps refining. On any module update the hash changes and the manifest is regenerated. Stale manifests are never used.
2. **Learn.** Every syscall from a traced process is pushed into a per-CPU ring buffer as `(pid, trigger_id, syscall, normalized args, result class, timestamp)`. The learner drains the buffer off the hot path.
3. **Predict.** On a trigger (app start, input event, syscall completion), the predictor walks the intent graph and proposes candidate nodes with a confidence.
4. **Admit.** A candidate is admitted only if all of these hold:
   - its confidence is at or above the threshold (default 0.6, adaptive *(to tune)*);
   - it is speculable (not effectful);
   - the CPU-token, memory and power budgets allow it;
   - its trust domain is the one currently allowed to speculate.
5. **Speculate.** The candidate runs in a branch, which gets a COW sandbox, an attenuated capability set, a fuel budget, and an arena on quota frames.
6. **Validate and commit, or roll back.** See §6.

## 5. Speculation levels

Jako stages speculation by how much state a commit adopts.

| Level | What runs ahead | What is committed | Prior work | Milestone |
|---|---|---|---|---|
| **A. Prefetch** | Pure lookups: `stat`, `readdir`, path resolution, file page reads | Warm cache entries, promoted from the per-domain speculative tier into the shared caches | SpecHint (Chang & Gibson, OSDI'99) | M6 |
| **B. Result memoization** | Slices and pure syscall results | Stored results handed back when the app issues the matching syscall | Speculative precomputation / p-slices (Collins et al., ISCA'01; Zilles & Sohi) | M6 |
| **C. Branch adoption** | A COW fork of the whole WASM instance, run ahead on a predicted input | The entire branch state replaces the app's state | Speculator (SOSP'05) | post-M7 stretch |

Level A gives little benefit when caches are already hot and needs the least machinery. Level C has the largest potential and the highest risk, and it may never pay off (see §12).

## 6. Commit protocol (read-set validation)

Jako uses optimistic concurrency control (Kung & Robinson, 1981) applied to kernel objects.

- **Object versions.** Every speculable kernel object carries a monotonic `version: u64`, bumped on every mutation. This covers inodes, directory entries, file page ranges, handle tables, IPC endpoints, and environment and config objects. Versions never wrap in practice.
- **Branch record:**
  ```text
  Branch {
    domain: TrustDomainId,
    trigger: TriggerKey,           // e.g. (app, InputClass::OpenKey) or AppStart
    cap_generation: u64,           // capability table generation at fork
    args: ArgsDigest,              // for level B: the exact syscall args predicted
    read_set: [(ObjectId, version)],
    buffered: [EffectRecord],      // in program order, never applied by the branch
    state: BranchState,
  }
  ```
- **Commit check**, performed when the real request arrives. All of these must hold:
  1. `domain` equals the requester's domain;
  2. the trigger or args match exactly (level B compares the real syscall arguments byte-for-byte with `args`);
  3. `cap_generation` is unchanged, meaning no rights were revoked;
  4. every `(id, v)` in `read_set` still has version `v`;
  5. the branch is in state `Parked`.

  If any check fails, the branch is aborted and the request runs normally. **Correctness never depends on prediction quality.**
- **Atomicity.** Validation never takes a global lock.
  - Level A promotes one object at a time. Its version check and the promotion happen inside that object's own critical section.
  - Levels B and C take shared (read) locks on every read-set object, in `ObjectId` order to avoid deadlock. They check all versions and deliver the result (B) or adopt the branch state (C) while holding those locks, then release them. Read-sets are small (capped, default 64 entries *(to tune)*), so this stays cheap. A branch whose read-set exceeds the cap is marked non-committable.
- **Buffered effects.** These are never applied by the branch. If an adopted branch (level C) contains buffered effects, they are **replayed for real, in program order**, as part of the commit. If any replay fails, everything rolls back to the pre-commit snapshot. This is the inverse of external synchrony (Rethink the Sync, Nightingale et al., OSDI'06): nothing becomes externally visible until real, non-speculative execution would have made it visible. TxOS (Porter et al., SOSP'09) informs the isolation semantics. We deliberately do not implement general transactional writes.
- **Invariant.** A committed result is byte-identical to the result non-speculative execution would have produced at commit time. This is the core M6 test.

## 7. What counts as "effectful"

An operation is **effectful** if any one of these holds:

1. **Persistent mutation.** It changes state that outlives the sandbox: file data, metadata (mtime, atime, size, links), directory entries, persistent config.
2. **External observability.** It can be observed outside the branch's trust domain: network send (including connect and DNS), IPC to another app or service, device I/O, audio, display, logging to a shared sink.
3. **Destructive consumption.** It consumes from a shared queue: socket `recv`, pipe read, input-event dequeue, accept.
4. **Shared-state advance.** It advances state that others observe: reading a cryptographic RNG that advances a shared pool, timers or alarms registered with the kernel.

Operation classes:

| Class | Meaning | Speculative treatment |
|---|---|---|
| `Pure` | Computation only, deterministic | Run |
| `ReadOnly` | Idempotent read of versioned kernel objects | Run, record in read-set |
| `Volatile` | Non-repeatable value (wall clock, monotonic time, randomness) | Allowed only if the app declares a tolerance (intent API). Otherwise the branch becomes non-committable at that point and parks |
| `Effectful{Buffer}` | Writes local to the app's own domain, e.g. its private temp files | Captured in the branch's COW view, so later branch reads see it. Never applied, only replayed at level C commit |
| `Effectful{Skip}` | Everything else effectful | The branch stops (parks) before it |

**Default is `Effectful{Skip}`.** The analyzer and the learner may only *prove* an operation into a cheaper class. App hints cannot override this classification (see INTENT_API).

## 8. Security model

### Capabilities
- Each process holds a handle table. A handle carries an object reference and a rights bitmask (`READ`, `WRITE`, `EXEC`, `MAP`, `SEND`, `RECV`, `DUP`, `TRANSFER`, …), in the style of seL4 capabilities and Zircon handles. There is no ambient authority: a process can reach only what its handles reach.
- A **speculative branch receives an attenuated copy** of the table:
  - `WRITE`, `SEND`, and `TRANSFER` rights are removed;
  - network handles are removed;
  - IPC endpoints to other domains are removed.
  - Attenuation is enforced by the capability layer, not by trusting the speculation engine to behave.
- Revocation bumps `cap_generation`, which invalidates any parked branch.

### Trust domains

```mermaid
flowchart LR
  subgraph D1["Trust domain = (user, app id, label)"]
    P1[process] --- B1[spec branch]
    C1[(spec cache tier D1)]
  end
  subgraph D2["Other domain"]
    P2[process]
  end
  B1 -. no handles .-> P2
  B1 --> C1
  C1 -- "promote on commit only" --> SC[(shared page cache)]
```

- A trust domain is `(user, app identity, label)`. Speculation runs for **at most one domain per core at a time**, and only on cores whose SMT siblings are idle or running the same domain (core scheduling).
- **Cache and timing mitigations:**
  - IBPB and an L1D flush on every transition into or out of speculative work, where the CPU supports them;
  - VERW-based buffer clearing on the relevant CPUs;
  - timers inside branches coarsened to 1 ms *(to tune)*;
  - a per-domain speculative cache tier. Pages fetched speculatively are visible only to their domain until commit promotes them, so another domain cannot time a lookup to learn what was prefetched;
  - a global kill-switch (`spec=off`) and per-domain opt-out.
- **Honest limit:** these measures reduce side channels but do not eliminate them. Speculation deliberately changes latency, and latency is observable. A same-domain observer learning its own predictions is acceptable. A cross-domain observer is the threat, and the mitigations target that case. The M6 threat-model review is [THREAT_MODEL.md](THREAT_MODEL.md). It also lists which of these measures are built and which come later.

### Privacy of traces
- Traces and graphs are **private user data**.
- They are stored only on the local machine, per user, in a store owned by that user's domain.
- The store is capped (default 8 MB per user *(to tune)*) and old entries age out by exponential decay.
- A wipe command and a per-app opt-out are provided.
- Nothing is sent off the machine by the kernel. Optional AI-based diagnostics can only live in user space and must ask for their own capabilities.

## 9. Deterministic recovery

- **Explicit errors.** `jako-abi::Errno` at the ABI boundary and typed error enums inside the kernel. No stringly-typed errors.
- **Small state machines.** Each branch follows exactly this machine, with transitions as total functions in `jako-recovery`:

```mermaid
stateDiagram-v2
  [*] --> Proposed
  Proposed --> Admitted: admission ok
  Proposed --> Aborted: budget / domain / class
  Admitted --> Running: scheduled (Speculative class)
  Running --> Parked: reached slice end / effect boundary / fuel out
  Running --> Aborted: memory pressure / fault / preempt-drop
  Parked --> Validating: real request arrives
  Parked --> Aborted: timeout / invalidated / pressure
  Validating --> Committed: read-set valid
  Validating --> Aborted: stale / mismatch
  Committed --> [*]
  Aborted --> [*]
```

- **Clean rollback.** A branch owns exactly two things: its COW page set and its arena, both on quota frames. Aborting a branch releases them, with nothing else to undo, because the branch never mutates shared state.
- **Fallible allocation.**
  - Every speculative path uses `try_reserve` and arena allocation. Allocation failure becomes `Aborted(OutOfQuota)`, never a panic.
  - Speculative crates `deny` `unwrap`, `expect`, `panic!` and unchecked indexing (clippy).
- `panic = "abort"`. A kernel panic halts and dumps state to serial. It is never used for control flow.
- `unsafe` code exists only in `jako-arch-*` (see CONTRIBUTING).

## 10. Kernel subsystems

### Boot (x86_64)
- Limine boot protocol, through the `limine` crate.
- The higher-half kernel is linked by a custom linker script.
- `jako-arch-x86_64` owns `_start` through `entry_point!` (ADR-0008). It parses the Limine responses and calls the safe `kernel_main(BootInfo)`.
  - Done in M0: bootloader info and firmware type.
  - Coming in M1: memory map, HHDM offset, RSDP and framebuffer, plus GDT, TSS and IDT setup.

### Memory
- Physical frame allocator: a buddy allocator in `jako-mm` (M5b, ADR-0023). Each frame has a 16-byte metadata entry holding its state, its COW refcount, an owner tag and the free-list links. It replaced the M1 bitmap allocator and the separate refcount table.
- Real x86_64 4-level page tables (5-level later).
- **COW:** shared pages are mapped read-only with a software-available PTE bit marking them COW. On a write fault the kernel copies the page if refcount > 1, otherwise flips it to writable.
  - `fork` and `snapshot` share all user pages COW.
  - A speculative snapshot is the same mechanism, except its new frames come from the **speculative pool**.
- Kernel heap: a slab allocator over frames, plus `alloc`.
- **Speculative pool:** a hard cap (default 32 MB, range 16–64 MB) split into per-domain quotas. Under memory pressure (normal free memory below the watermark) every branch is aborted immediately in LIFO order before any normal allocation can fail.

### Interrupts and timers
- LAPIC timer in TSC-deadline mode, with HPET or PIT as calibration fallback.
- IOAPIC for devices.
- Interrupt entry stubs are naked functions (stable Rust) in the arch crate.

### Scheduler
- Classes in strict priority: `Interactive > Normal > Background > Speculative`, across all CPUs.
- Since M5b there is one run queue per CPU (`jako-core::smp`, ADR-0023/0029):
  - an idle or lower-class CPU steals higher-class work;
  - equal-class work rotates across CPUs when a quantum ends;
  - a task may be pinned to a CPU;
  - core scheduling keeps speculative work off a CPU whose SMT sibling runs another trust domain, and evicts it when such a sibling starts.
- Speculative tasks run only when a core has nothing else to run. They are preempted at the next tick or IPI as soon as non-speculative work becomes runnable. Target preemption latency is under 50 µs *(to measure)*.
- A preempted branch may be parked or dropped, depending on how much progress it made.
- A **budget governor** issues speculative CPU tokens each period. Tokens shrink to zero on battery below a threshold, under thermal pressure, or when the measured waste ratio exceeds a limit. In QEMU these inputs are simulated, and ACPI battery and thermal support comes later.
- Interactive boost: the process that received the latest input event gets the `Interactive` class for a short window.

### WASM runtime
- `jako-wasm` wraps one engine (see DECISIONS: start with an interpreter).
- WASM linear memory is ordinary user memory, so COW snapshotting of an instance costs nothing extra.
- Fuel metering bounds every speculative run.
- Each app runs as a ring-3 process hosting its WASM instance. The engine runs in the app's own address space, so the kernel's TCB does not include the engine.

## 11. Analyzer and learner

### Analyzer (install-time "decompiler")

1. Parse and validate the module with `wasmparser`.
2. Build the call graph and per-function CFGs. Identify imports from WASI or Jako modules as **syscall sites**.
3. Classify each site:
   - the import's base class comes from a table;
   - it is refined by argument analysis. For example, `path_open` with read-only flags is `ReadOnly`, while `path_open` with `O_CREAT` is `Effectful`.
4. **Backward-slice** each argument through the WASM stack, locals, globals and, conservatively, linear memory. Pointer arguments (paths, buffers) need the slice to compute the bytes in memory, so we slice through the stores that wrote them. Ambiguous aliasing makes the slice "unbounded", which means the site falls back to runtime learning.
5. Emit a manifest. It contains, per site: class, and slice. The slice is a validated postfix expression of at most 64 tokens over constants, the root function's entry parameters and globals, and linear-memory loads (ADR-0019). The kernel evaluates it with a bounded evaluator against a COW snapshot of the instance (ADR-0027). The manifest is keyed by the module hash.

The analyzer runs as a **user-space WASM service**. `jako-analyzer` is `no_std` and compiles to wasm32. Parsing untrusted modules therefore never happens in ring 0, and the kernel validates the manifest's structure before using it. On the host, the same crate is unit-tested with `cargo test`.

### Learner
- **Path templating:** `/home/alice/notes/2026-11-29.md` → `/home/<user>/notes/<date>.md`. The rules recognize user, date, number, hash or uuid, and extension classes.
- **Episodes:** traces are split at trigger events and at idle gaps longer than a threshold.
- **Predictors** (all bounded):
  - per-trigger frequency counters;
  - first- and second-order Markov chains over syscall templates, with backoff to lower orders and to overall frequency (M4, ADR-0017);
  - a DAG merge of frequent episodes, with edge probabilities and decay (not yet implemented).
- **Memory:** a few KB to a few MB per app, with a global cap. Least-recently-useful apps are evicted first.
- **Where it runs:** online, in the kernel (cheap updates and predictions on the hot path), persisted through the per-user store service, which only stores bytes that the kernel decodes and validates (ADR-0024).
- **Feedback:** every commit and abort is fed back, so a predictor's confidence is calibrated on observed hit rate rather than raw frequency (M6; `Learner::step` already reports where each actual operation ranked).
- **Measured (M4, host, scripted sessions of 4 real programs):** top-3 next-operation accuracy is 90.6–96.9% overall and 74.4–88.3% on user-data paths, with models of 70–380 KB per app. Order matters: with operations shuffled within each session, top-3 falls to about 5%. See `docs/results/M4.md`.

## 12. Risks and open questions

Status labels below: **Risk** means it may not work. **Open** means we haven't decided yet.

1. **Risk – the benefit may be small on fast hardware.** With NVMe and warm caches, levels A and B may save only microseconds. The gains are expected under cold caches, slow media (SD cards, network filesystems, HDDs), and compute-heavy startup. The M7 demo must also report a fast-storage configuration.
2. **Risk – slicing through linear memory is hard.** Rust and C compiled to WASM keep most data in linear memory, so many slices will be imprecise or unbounded. The fallback is runtime learning plus level A.
3. **Risk – accuracy for input-driven behavior is unknown.** Level C depends on predicting *which* input comes next. It may be useful only for highly repetitive workflows.
4. **Risk – energy waste.** Wrong predictions burn CPU and power. We measure the waste ratio, and the governor reduces speculation when it rises.
5. **Risk – side channels.** These are mitigated, not eliminated (see §8). A threat-model review is due before M6 ends.
6. **Risk – validation overhead.** Version counters on every object, plus read-set checks, cost something on every syscall even when speculation is off. The budget is under 2% overhead on syscall microbenchmarks *(to measure)*.
7. **Risk – scope.** A kernel, a WASM runtime, an analyzer and a learner add up to a multi-year effort. We reuse crates (Limine, `wasmparser`, an existing WASM engine) and keep milestones small.
8. **Risk – language-based isolation.** A logic bug in a safe service can still corrupt kernel state (see §2).
9. **Open – license compatibility of dependencies.**
   - The kernel is GPL-2.0-only.
   - **Apache-2.0-only** crates are *not* compatible with GPL-2.0-only. MIT, BSD, ISC, Zlib, and dual `MIT OR Apache-2.0` crates are fine. MPL-2.0 is compatible unless the file is marked "Incompatible With Secondary Licenses".
   - A `cargo-deny` license policy lands in M0.
10. **Open – ABI style.** io_uring (Axboe, 2019) shows that a shared-ring, batched ABI greatly cuts syscall overhead, and also that it is a large attack surface. Jako starts with a plain synchronous syscall ABI and may add a batched submission ring later.
11. **Decided – native binaries (ADR-0020).** Unmodified Linux x86_64 apps through a Linux ABI personality, starting after M7 (ROADMAP M9). They get runtime learning and levels A and B only. **Risk:** the scope is large. Asterinas needed years to cover about 200 syscalls. M9a (static binaries, ADR-0034) is built: an unbranded static ELF runs as a Linux process, and busybox runs unmodified.
12. **Open – the ring-0 WASM option** (see §2).
13. **Open – multi-user trust domains**, i.e. how the label component is assigned (per app vs. per window or document). This matters once a UI exists.

## 14. Design rule: all state is snapshot-able (for M8 undo)

Whole-system undo (ROADMAP M8) works only if **every** piece of state can be checkpointed and restored. That covers user memory, kernel objects and, later, the compositor and filesystem. The rule, effective now:
1. **Kernel state lives in explicitly owned objects** with version counters (§6), never in hidden globals or caches that can't be rebuilt.
2. **Every kernel object type implements checkpoint and restore**, or is explicitly marked *external*: network, devices, clock, RNG. External state is reported on restore, never faked.
3. **Device drivers re-initialize** hardware after a restore. They don't try to restore hardware registers.
4. **Restore re-seeds the RNG** and never moves the clock backwards.

The same mechanism serves speculation: a branch is a checkpoint that may be adopted (§5, level C), and undo restores a checkpoint that was already committed.

**Built in M8 (ADR-0032, ADR-0033):**
- Checkpointed: user address spaces (COW), registers (a thread blocked in a syscall is saved just before it and re-executes it), handle tables, the tmpfs (COW), and named pipes.
- External, reported or redrawn: the console (serial output is listed as not undone), the clock, the RNG (re-seeded), the display (the compositor redraws it), the document disk (read-only), and the input queue.
- Speculative state is discarded on restore, the way a cache would be.
- The learner keeps what it learned. Its model is derived from what the user did, undone steps included, and it is not machine state an app can observe.

## 13. Not blocking a future UI

- Input events are first-class **triggers**, so a future compositor or shell only has to deliver input through the kernel's input queue, with event classes. M8c added a first compositor and shell (`user/jako-desk`). They get input through a pipe the kernel writes key events into, and draw through the display handle.
- The `Interactive` scheduling class and interactive boost already exist.
- Display output is effectful (§7), so it is never speculated. Pre-rendering into a private, domain-local buffer is allowed: it counts as `Effectful{Buffer}` and is committed only via level C.
- Trust-domain labels have room for per-window or per-document granularity.

## 15. Storage and namespaces: the four domains (planned, M10–M12; ADR-0035, ADR-0036)

### 15.1 Why
The classic Unix layout grew from 1970s disks and conventions: `/etc`, `/var`, `/usr/local`, `/opt`, `/srv`, `/run` and `/tmp`. It mixes the OS, configuration, user data and disposable state. That makes upgrades, rollback, backups and cleanup guesswork. Jako sorts every file into one of four domains, by **who owns it and how long it lives**, not by tradition. Linux programs still see the classic tree, as a projection (§15.3).

### 15.2 The domains (native view)

| Domain | Holds | Lifetime | Snapshots and rollback | Written by |
|---|---|---|---|---|
| `/os` | The OS image: kernel modules, programs, libraries, defaults (`/os/defaults/...`), themes (`/os/share/themes`) | One generation (`/os/<gen>`, read-only, Merkle-verified) | Whole generations, at boot (M12) | Only the updater |
| `/cfg` | Overrides on top of the defaults: `/cfg/system/...` and `/cfg/users/<user>/...` | Durable | Every change is a version: diff against the defaults, roll back to any version, snapshotted with each upgrade | Settings, admins, and Linux writes to `/etc` (copy-up) |
| `/data` | User files and workspaces (`/data/users/<user>/...`), app state (`/data/apps/<app>/...`), durable OS state (`/data/system/...`), locally installed tools (`/data/local`) | Durable | Per subvolume, by the user. An OS rollback restores only `/data/system` | Users and apps |
| `/scratch` | Temporary files, caches, runtime state | Has a lifespan: `boot`, `session/<id>`, `cache/<app>` (droppable) | Never backed up. Undo covers it, as it covers the tmpfs today | Anyone with a scope |

Rules:
- **Nothing outside `/os` is needed to boot.** Deleting `/cfg` resets the configuration to the defaults. Deleting `/scratch` loses nothing durable.
- **Configuration is plain files.** "Declarative" means the effective configuration is always *defaults + overrides*, and `cfg diff` shows exactly what the user changed. No new configuration language.
- **Uninstalling an app** removes `/data/apps/<app>`, `/cfg/*/apps/<app>` and `/scratch/cache/<app>`, and nothing else is left behind.

### 15.3 The Linux view (projection)
A Linux process gets a namespace whose names map onto the same objects:

| Linux path | Source |
|---|---|
| `/usr`, `/bin`, `/sbin`, `/lib`, `/lib64` | `/os/<gen>/linux/usr` (usr-merged, read-only) |
| `/etc` | overlay: `/os/defaults/etc` under `/cfg/system/etc`. A write copies up into `/cfg` |
| `/home/<user>`, `/root` | `/data/users/<user>` |
| `/usr/local`, `/opt`, `/srv` | `/data/local`, `/data/opt`, `/data/srv` |
| `/var/lib`, `/var/log`, `/var/spool`, `/var/mail` | `/data/system/var/...` |
| `/var/cache` | `/scratch/cache/system` |
| `/tmp` | `/scratch/session/<id>/tmp` |
| `/var/tmp` | `/scratch/boot/vartmp` (Linux expects it to survive a reboot; Jako honestly does not, see OPEN-16) |
| `/run`, `/var/run` | `/scratch/boot/run` |
| `/proc`, `/sys`, `/dev` | synthetic, generated by the kernel |
| `/mnt`, `/media` | `/scratch/boot/mnt` (mount points are runtime state) |

The projection is resolved by the namespace layer, not by symbolic links on disk, so the native tree stays clean. A developer in a Linux shell sees a normal Linux system, and the native file manager shows only the four domains.

### 15.4 Namespaces are capabilities
- A namespace is a table of `name → directory handle (with rights)`. It is a kernel object, inherited like handles, and it can only be narrowed. There is no ambient root.
- A **container or sandbox** is just a narrower namespace: a project directory, a private `/scratch` scope, and a read-only `/os`. Nothing new is needed in the kernel.
- Trust domains (§8) and namespaces are separate. A domain decides who may speculate with whom. A namespace decides what can be named.

### 15.5 JakoFS (M11)
The ADR-0033 tmpfs, made persistent:
- a CoW B-tree with extents, dynamic inodes, a superblock ring and transaction generations;
- a checksum on every block;
- subvolumes and O(1) snapshots;
- reflinks;
- a key id reserved per extent, for later encryption.

Through the Linux personality, it behaves like a Linux filesystem: owners and modes, timestamps in nanoseconds, hard and symbolic links, atomic renames, sparse files, xattrs, locks, `fsync`, shared `mmap` (the full list is in ADR-0036). What is compatible is the semantics, not the on-disk format. Data moves to and from Linux through FAT32 and ext4, which Jako also reads.

Inode versions are the same counters speculation validates (§6), and snapshot generations are what undo and rollback restore (§14). One mechanism serves speculation, undo, snapshots and upgrades.

### 15.6 Three time scales of going back

| Scale | Mechanism | Scope |
|---|---|---|
| Seconds | Undo steps (M8): a COW checkpoint of the whole machine | Everything in RAM, including `/scratch` and open transactions |
| Hours to days | JakoFS snapshots (M11) | A subvolume: a workspace, `/cfg`, ... |
| OS versions | Generations (M12) | `/os`, with the matching `/cfg` and `/data/system` snapshot |

## 16. UI and the design-asset contract (planned, UI track U1–U6)
Design assets (icons, themes, wallpapers, fonts, cursors, sounds, component styles, mockups) may arrive **at any milestone**. They must never force an architecture change. The contract:

1. **Code names slots and tokens, never files.**
   - Tokens are colors, type scale, spacing, radii, elevation and motion durations.
   - Slots are named assets: `icon/app/<id>`, `icon/action/<name>`, `icon/mime/<type>`, `icon/status/<name>`, `wallpaper/default`, `cursor/<name>`, `font/ui`, `font/mono`, ...
   - Every slot has a generated fallback, so a missing asset never breaks a build or a test.
2. **Themes are data.**
   - A theme is a directory: `theme.toml` (the tokens and the slot map) plus its files.
   - It lives in the repository as `assets/themes/<name>/` and is installed at `/os/share/themes/<name>`. User overrides go in `/cfg/users/<user>/theme`.
   - The compositor and the toolkit read the theme at runtime, so restyling never touches the kernel or app code.
3. **Intake** (`cargo xtask assets intake <dir>`). A batch dropped into `assets/incoming/<date>-<name>/` is:
   - inventoried;
   - mapped to slots and tokens (a proposed `theme.toml` diff to review);
   - converted on the host (SVG rasterized at the sizes each slot needs, fonts subset), so the OS doesn't need an SVG renderer early on;
   - checked for a license that allows redistribution (`spdx-check` is extended to `assets/`).

   The intake ends with a report of the slots still missing. Mockups go to `assets/mockups/` as references for the UI work and are not shipped.
4. **Additive only.** A new batch can add tokens and slots, and replace assets. Removing a slot needs an ADR. Each UI milestone has a design checkpoint that reviews the current theme against its slots, but an intake can happen at any time and blocks nothing.
5. **Tests stay theme-independent.** Pixel tests (M8c) capture their references at runtime, and U1 renders the same UI under two themes.

## References

- Nightingale, Chen, Flinn. *Speculative Execution in a Distributed File System* (Speculator). SOSP 2005.
- Nightingale, Veeraraghavan, Chen, Flinn. *Rethink the Sync*. OSDI 2006.
- Porter, Hofmann, Rossbach, Benn, Witchel. *Operating System Transactions* (TxOS). SOSP 2009.
- Chang, Gibson. *Automatic I/O Hint Generation through Speculative Execution* (SpecHint). OSDI 1999.
- Collins et al. *Speculative Precomputation: Long-range Prefetching of Delinquent Loads*. ISCA 2001.
- Zilles, Sohi. *Execution-based Prediction Using Speculative Slices*. ISCA 2001.
- Boos, Liyanage, Ijaz, Zhong. *Theseus: an Experiment in Operating System Structure and State Management*. OSDI 2020.
- Peng et al. *Asterinas: A Linux ABI-Compatible, Rust-Based Framekernel OS with a Small and Sound TCB*. USENIX ATC 2025.
- Klein et al. *seL4: Formal Verification of an OS Kernel*. SOSP 2009.
- Redox OS project documentation.
- Kung, Robinson. *On Optimistic Methods for Concurrency Control*. TODS 1981.
- Axboe. *Efficient IO with io_uring*. 2019.
