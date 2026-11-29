<!-- SPDX-License-Identifier: GPL-2.0-only -->
# Contributing to Jako

Jako is in the **planning / pre-alpha** stage. Design discussion is the most valuable contribution right now. Please read `docs/ARCHITECTURE.md` and `docs/DECISIONS.md` first.

## Sign your work: Developer Certificate of Origin

Like Linux, Jako uses the DCO instead of a CLA. Every commit must carry a `Signed-off-by:` line with your real name and an email address you control:

```
Signed-off-by: Random J Developer <random@developer.example.org>
```

`git commit -s` adds the line for you. By signing off, you certify the following:

```
Developer Certificate of Origin
Version 1.1

Copyright (C) 2004, 2006 The Linux Foundation and its contributors.

Everyone is permitted to copy and distribute verbatim copies of this
license document, but changing it is not allowed.


Developer's Certificate of Origin 1.1

By making a contribution to this project, I certify that:

(a) The contribution was created in whole or in part by me and I
    have the right to submit it under the open source license
    indicated in the file; or

(b) The contribution is based upon previous work that, to the best
    of my knowledge, is covered under an appropriate open source
    license and I have the right under that license to submit that
    work with modifications, whether created in whole or in part
    by me, under the same open source license (unless I am
    permitted to submit under a different license), as indicated
    in the file; or

(c) The contribution was provided directly to me by some other
    person who certified (a), (b) or (c) and I have not modified
    it.

(d) I understand and agree that this project and the contribution
    are public and that a record of the contribution (including all
    personal information I submit with it, including my sign-off) is
    maintained indefinitely and may be redistributed consistent with
    this project or the open source license(s) involved.
```

## Licensing and SPDX headers

- **Every source file starts with an SPDX header on its first line.** `cargo xtask spdx-check` enforces this from M0.
  - Rust: `// SPDX-License-Identifier: GPL-2.0-only`
  - TOML, shell, linker scripts: the same identifier, using that language's comment syntax (`#`, `/* */`)
  - Markdown: `<!-- SPDX-License-Identifier: GPL-2.0-only -->`
- Files in `crates/jako-abi` and `crates/jako-intent-api` use `MIT OR Apache-2.0`.
- Don't change a file's license without maintainer agreement and an ADR.
- **New dependencies** must be compatible with GPL-2.0-only. MIT, BSD, ISC, Zlib, `MIT OR Apache-2.0`, and MPL-2.0 are fine. Apache-2.0-*only* and GPL-3.0 are **not**. `cargo-deny` checks this.
- The app-facing crates may only depend on permissively licensed crates.

## Coding style

- `cargo fmt` (see `rustfmt.toml`) and `cargo clippy --workspace -- -D warnings` must be clean.
- Edition 2024, the stable toolchain pinned in `rust-toolchain.toml`, and no nightly features (ADR-0004).
- Portable crates (`crates/*`, `kernel/jako-hal`) are `#![no_std]` with `alloc` only, and must pass `cargo test` on a Linux host. No `std` in their dependencies except under `cfg(test)`.
- Prefer explicit error enums to `bool` or `Option` for failures. Never use strings as errors.
- State that must be rolled back lives in an explicitly owned object, never in a hidden global.
- Commit messages: a subsystem prefix (`mm:`, `spec:`, `learner:`, `docs:`), an imperative summary of at most 72 characters, a body explaining *why*, and `Signed-off-by`.

## Rules for speculative paths

The crates `jako-speculation`, `jako-recovery`, `jako-learner`, `jako-intent-graph`, `jako-analyzer` and `jako-wasm`, and any kernel code that runs on behalf of a speculative branch, must follow these rules:

- **No panics.** `clippy::unwrap_used`, `expect_used`, `panic` and `indexing_slicing` are denied. Use `get()`, checked arithmetic, and `Result`.
- **Fallible allocation only.** Use `Vec::try_reserve`, the branch arena, or fixed-capacity containers. An allocation failure becomes `Aborted(OutOfQuota)`.
- **Never perform an effectful operation.** See ARCHITECTURE §7. If you're unsure whether something is effectful, treat it as effectful.
- Bounded loops and bounded memory. Every speculative computation has a fuel or size limit.

## Rules for `unsafe`

1. **`unsafe` is allowed only in `jako-arch-*` crates (kernel) and in `user/jako-rt` (user space).** Every other crate declares `#![forbid(unsafe_code)]`.
2. Every `unsafe` block has a `// SAFETY:` comment directly above it, explaining why each invariant holds (`clippy::undocumented_unsafe_blocks` is denied). One unsafe operation per block (`clippy::multiple_unsafe_ops_per_block`).
3. Every `unsafe fn` has a `# Safety` doc section listing the caller's obligations. `unsafe_op_in_unsafe_fn` is denied.
4. Unsafe code never leaks out of the arch crate. Each unsafe operation is wrapped in a safe API whose soundness doesn't depend on its callers. The safe traits are defined in `jako-hal`.
5. Changes that add or modify `unsafe` code need review from **two maintainers**, and must say so in the PR title (`[unsafe]`).
6. Prefer `core::ptr::{read,write}_volatile` wrappers, `MaybeUninit`, and typed MMIO structs to raw pointer arithmetic.

## Tests

- Portable logic: unit tests and property tests (`cargo test`).
- Kernel behavior: in-kernel tests run by `cargo xtask test-boot` (from M0).
- Every milestone's "done when" test (docs/ROADMAP.md) must stay green.

## Privacy

Never commit real behavior traces that contain personal paths or data. Fixtures recorded with `jako-trace-harness` must be scrubbed first, as described in the harness documentation once it exists.
