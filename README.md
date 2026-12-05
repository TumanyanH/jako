<!-- SPDX-License-Identifier: GPL-2.0-only -->
# Jako

**Jako is an intent-driven, speculative-execution operating system kernel written in Rust.**

Its one goal is to cut *perceived interactive latency*. While the machine is idle, Jako predicts what an application will do next. It then pre-computes or pre-fetches that work inside isolated copy-on-write sandboxes. When a prediction turns out right, the precomputed result is committed and the app gets its answer immediately. When it turns out wrong, the work is discarded and nothing reaches disk, the network, or any other external state.

> **Status: pre-alpha.** Milestones M0–M8 are done:
> - the kernel boots under Limine in QEMU (BIOS and UEFI), on 1 or more CPUs (SMP, with core scheduling for trust domains);
> - it runs ring-3 processes with preemptive four-class scheduling, copy-on-write and capability-checked syscalls;
> - it runs **WASI WebAssembly apps**: ordinary Rust `std` programs, interpreted by wasmi inside a ring-3 runtime, with a read-only initramfs, a writable `/tmp`, and a document disk on virtio-blk at `/docs`;
> - the **learner** predicts the next file operation of real programs. On traces of nvim, sh, make and git, it ranks the actual next operation in its top 3 90–97% of the time ([`docs/results/M4.md`](docs/results/M4.md));
> - the kernel **speculates**. It memoizes predicted `stat` results (validated against versioned read-sets) and prefetches the pages of predicted files into a per-domain tier during think time. Every result is byte-identical to a fresh call.
> - **whole-system undo** (M8). Every key the user presses is a step. Before delivering the key, the kernel takes one atomic copy-on-write checkpoint of every process (memory, registers, handles), the `/tmp` filesystem and the pipes between processes.
>   - **F12** takes the whole machine back one step, up to 5 steps. That includes a small desktop (a compositor, a shell and a notepad, all ring-3 processes), which redraws the screen pixel-identical to how it was.
>   - Console output, the clock and random numbers are never rolled back. Undo reports them instead. Try it with `cargo xtask run --desktop --kvm`.
>
> First measurement ([`docs/results/M7.md`](docs/results/M7.md)): on slow storage, jdocs starts 6.3 ms faster (19.8 → 13.5 ms, p50) and opens the next note 1.0 ms faster (9.9 → 8.8 ms), with 81% of speculative branches useful. On fast storage the gain is gone, as expected. A randomized control shows the waste rising. See [`docs/ROADMAP.md`](docs/ROADMAP.md).

Jako is meant as a **base kernel** that others build distributions on, the way Linux relates to its distros. A user interface is out of scope for now, but the architecture is designed so it won't block one later.

## How it works (one paragraph)

Apps ship as **WebAssembly** with a WASI-style syscall interface.
- At install time, an **analyzer** finds every syscall site. It classifies each one as pure, read-only, volatile, or effectful, and extracts *program slices*: the minimal code that computes a syscall's arguments.
- At runtime, a **learner** traces syscalls per process, keyed by trigger events. From those traces it builds small probabilistic **intent graphs** (counters and Markov chains, KB to a few MB, no neural models in the kernel).
- When a core is idle and the power budget allows, the **speculation engine** runs confident, non-effectful predictions in a COW sandbox, under an attenuated capability set and a hard memory cap.
- When the app makes the real request, Jako validates the branch's **read-set**. If nothing it read has changed, the result is committed. Otherwise the branch is rolled back.

Effectful operations (writes, network, IPC to other apps) are **never** executed speculatively.

See [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) for the full design.

## Documents

| Document | What it covers |
|---|---|
| [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) | Subsystems, data flow, commit protocol, the definition of "effectful", the security model, risks |
| [`docs/INTENT_API.md`](docs/INTENT_API.md) | First draft of the optional app-facing intent/hint API |
| [`docs/SYSCALLS.md`](docs/SYSCALLS.md) | The system call ABI: calls, handles, errno values, exit codes |
| [`docs/ROADMAP.md`](docs/ROADMAP.md) | Milestones M0–M9, each with a "done when" test |
| [`docs/results/`](docs/results/) | Measured results per milestone (M4: learner accuracy) |
| [`docs/DECISIONS.md`](docs/DECISIONS.md) | Architecture decision log, both decided and open |
| [`docs/THREAT_MODEL.md`](docs/THREAT_MODEL.md) | Threat-model review of speculation (M6): threats, mitigations, evidence, gaps |
| [`CONTRIBUTING.md`](CONTRIBUTING.md) | DCO sign-off, coding style, SPDX headers, `unsafe` rules |

## Repository layout

```
kernel/   jako-kernel (bin), jako-hal (safe traits), jako-arch-x86_64 (the only unsafe crate)
crates/   portable no_std crates, host-testable: abi, core, mm, intent-graph, learner, analyzer,
          speculation, recovery, wasm, intent-api, linux (the Linux personality, M9a)
user/     ring-3 native code: jako-rt (syscalls, heap, entry) and jako-wasmrt (/sbin/wasmrt)
apps/     example WASI apps (hello, cat, spin), built for wasm32-wasip1
initramfs/ files copied into the initramfs as-is (e.g. /etc/motd)
tools/    jako-trace-harness: Linux tracer (eBPF via aya, or ptrace) that records real-app
          traces into learner fixtures and evaluates the learner on them
xtask/    build automation (cargo xtask ...)
docs/     design documents
LICENSES/ license texts and the Jako syscall note
```

## Building

```sh
cargo xtask build        # kernel for x86_64-unknown-none  (--release optional)
cargo xtask iso          # hybrid BIOS+UEFI ISO in build/jako.iso
cargo xtask run          # boot in QEMU, serial on stdio (see "Running" below)
cargo xtask test-boot    # headless boot test: BIOS and UEFI, 1 and 4 CPUs
cargo xtask test-host    # cargo test on the portable crates
cargo xtask m9a-reference  # check the M9a busybox cases against the Linux host
cargo xtask demo         # M7: jdocs, speculation off vs. on; writes docs/results/M7.md
cargo xtask spdx-check   # SPDX header + per-path license check
cargo xtask trace-ebpf   # eBPF object for jako-trace-harness (nightly + bpf-linker)
cargo xtask ci           # all of the above plus fmt, clippy -D warnings, cargo-deny
```

Host requirements:
- the Rust toolchain pinned in `rust-toolchain.toml` (stable). Rustup installs it automatically along with the `x86_64-unknown-none` target, `rust-src` and `llvm-tools`;
- `qemu-system-x86_64`;
- `xorriso`;
- Limine 12.x (`/usr/share/limine`, or set `JAKO_LIMINE_DIR`);
- OVMF (`/usr/share/edk2/x64`, or set `JAKO_OVMF_DIR`), for UEFI boots;
- `cargo-deny`;
- the `wasm32-wasip1` Rust target, for the example apps (also listed in `rust-toolchain.toml`).

## Running

`cargo xtask run` builds the ISO and boots it in QEMU, with the serial console on your terminal.

The kernel runs one program from the initramfs and then idles: there is no input or shell yet.
- The default program is `/bin/hello.wasm`.
- Anything after `--` names the program and its arguments. A `.wasm` module runs under `/sbin/wasmrt`. A native Jako ELF (it carries the `Jako` note) runs as itself, and any other static x86_64 ELF runs under the Linux personality (M9a), such as `/bin/busybox`.

Quit with Ctrl-A X. Ctrl-A C switches to the QEMU monitor.

```sh
cargo xtask run                                      # hello.wasm on 1 CPU
cargo xtask run --smp=4 -- /bin/cat.wasm /etc/motd   # another program, 4 CPUs
cargo xtask run --smp=4,cores=2,threads=2 --mem=1G   # 2 SMT cores, 1 GiB
cargo xtask run --kvm --smp=4                        # hardware virtualization
cargo xtask run --exit -- /bin/analyze.wasm /bin/cat.wasm   # power off when done
cargo xtask run --exit -- /bin/busybox sort -n /etc/m9a/numbers.txt   # an unmodified Linux binary
cargo xtask run --exit -- /bin/notes.wasm 12         # the M6 workload; prints speculation counters
cargo xtask run --no-spec --exit -- /bin/notes.wasm 12   # the same with speculation off
cargo xtask run --tests --kvm --smp=4                # the in-kernel tests, interactively
cargo xtask run --kvm --smp=4 --disk=smoke --blk-model=20,2000 --kernel-arg=jako.demo=real
                                                     # M7 jdocs sessions on the small corpus
cargo xtask run --gdb                                # paused, GDB stub on :1234
```

| Option | Effect |
|---|---|
| `--uefi` | boot through OVMF instead of BIOS |
| `--smp=N` | QEMU `-smp` value (default `1`) |
| `--mem=SIZE` | guest memory (default `512M`) |
| `--kvm` | `-accel kvm -cpu host`; needs read/write access to `/dev/kvm` |
| `--gdb` | start paused with a GDB stub on `:1234`; xtask prints the `gdb` command to attach |
| `--tests` | boot the `test-boot` kernel, which runs the in-kernel tests |
| `--exit` | power QEMU off when the program ends; xtask exits 0 only if the program exited with 0 |
| `--no-spec` | boot with speculation off (`spec=off`) |
| `--disk=smoke\|demo\|PATH` | attach a document disk at `/docs`: a generated corpus or a ustar image |
| `--blk-model=MBPS,LAT_US` | slow-media model for that disk (`blk_model=`), e.g. `20,2000` |
| `--kernel-arg=X` | add `X` to the kernel command line (repeatable) |
| `--spec-budget=N` | the speculation governor's budget per 10 ms period (`spec_budget=N`, default 1000; 0 admits nothing) |
| `--release` | release-mode kernel |

xtask passes the program to the kernel through the Limine `cmdline:` (`[jako.exit] [spec=off] [spec_budget=N] [--] PROGRAM ARGS...`).

Programs see a read-only `/` (the initramfs) and a writable, in-memory `/tmp`, which starts empty at each boot.

## License

- **The Jako kernel** is licensed under the **GNU General Public License, version 2 only** (`GPL-2.0-only`), like Linux. See [`LICENSE`](LICENSE) and [`COPYING`](COPYING).
- **Syscall note.** User-space programs that use Jako's system calls and intent/hint API through the normal interfaces are **not** derivative works of the kernel. See [`LICENSES/exceptions/Jako-syscall-note`](LICENSES/exceptions/Jako-syscall-note).
- **App-facing crates.** `jako-abi` (the kernel/user ABI) and `jako-intent-api` (the SDK) are licensed `MIT OR Apache-2.0`, so any application, proprietary or GPL, can link them. See [ADR-0003](docs/DECISIONS.md).
- Every source file carries an `SPDX-License-Identifier` header.
