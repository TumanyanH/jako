<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->
# Jako System Call ABI (v0, unstable)

The source of truth is `crates/jako-abi` (`MIT OR Apache-2.0`). This page documents it. Numbers are never reused. Until 1.0 the ABI may change, but every change is made in `jako-abi` and its tests.

## Calling convention (x86_64)

| | Register |
|---|---|
| syscall number | `rax` |
| arguments 1–6 | `rdi`, `rsi`, `rdx`, `r10`, `r8`, `r9` |
| return | `rax`: a value ≥ 0, or `-(errno)` |
| clobbered | `rcx`, `r11` (by the `syscall` instruction) |

Every other register is preserved. Pointers are user virtual addresses. The kernel accesses them with the process's own page permissions, so a pointer to kernel memory, an unmapped page or a read-only page (for output buffers) fails with `Fault`. Reads and writes larger than 64 KiB are served partially, and the return value says how much was done.

## Handles

Every process starts with:

| Handle | Object | Rights |
|---|---|---|
| 0 (`handles::CONSOLE`) | console | `WRITE` |
| 1 (`handles::ROOT`) | root directory of the initramfs | `READ` |
| 2 (`handles::TMP`) | root of the writable RAM filesystem mounted at `/tmp` (ADR-0028, ADR-0030) | `READ`, `WRITE` |

The initramfs is read-only, and `/tmp` is writable. `/tmp` is reachable through `ROOT` as well, read-only: a path through the initramfs root's `tmp` continues in the tmpfs. `..` never leads out of the tmpfs, so `/tmp/..` gives `NotCapable`.

Rights of handles opened later:
- a file opened for writing (`WRITE`, `CREATE` or `TRUNCATE`) gets `READ` and `WRITE`;
- a tmpfs directory inherits `WRITE` from the directory handle it was opened through;
- everything else gets `READ`.

Every syscall that takes a handle checks its rights first:
- a missing handle gives `BadHandle`;
- a handle without the required right gives `Perm`.

A directory handle grants **only its subtree**. A leading `/` in a path means the handle's own directory, and `..` above it fails with `NotCapable`.

## Calls

| # | Name | Arguments | Returns | Notes |
|---|---|---|---|---|
| 0 | `EXIT` | code | — | Never returns. |
| 1 | `DEBUG_PROGRESS` | value | 0 | Test and debug aid. |
| 2 | `YIELD` | — | 0 | |
| 3 | `WRITE` | handle, ptr, len | bytes written | Needs `WRITE`. Writes the console, or a tmpfs file at the handle's offset (a gap is zero-filled). |
| 4 | `READ` | handle, ptr, len | bytes read, 0 at end of file | Needs `READ`. On a directory it fails with `IsDir`. |
| 5 | `OPEN` | dir, path_ptr, path_len, flags | handle | Needs `READ` on `dir`, plus `WRITE` for the flags `WRITE`, `CREATE` or `TRUNCATE` (otherwise `Perm`). Those flags give `ReadOnly` on the initramfs. `CREATE` with `DIRECTORY` creates a directory. `EXCLUSIVE` with `CREATE` gives `Exist` if the name exists. `DIRECTORY` on a file gives `NotDir`. |
| 6 | `CLOSE` | handle | 0 | |
| 7 | `STAT` | dir, path_ptr, path_len, out_ptr | 0 | Writes a `Stat` (32 bytes). May be served from a committed speculative branch (level B, ADR-0030). The result is byte-identical either way. |
| 8 | `FSTAT` | handle, out_ptr | 0 | Writes a `Stat`. Any right on the handle is enough. |
| 9 | `READDIR` | dir, index, out_ptr, out_len | bytes written, 0 past the end | Writes a `DirEntryHeader` (16 bytes) followed by the name. A buffer that is too small gives `Range`. |
| 10 | `CLOCK` | clock id | nanoseconds | 0 is monotonic and 1 is realtime. **Realtime currently equals monotonic** (time since boot), because Jako doesn't read the RTC yet. |
| 11 | `RANDOM` | ptr, len (at most 4096) | 0 | **Not cryptographically secure** (splitmix64 seeded from the TSC). Jako has no hardware entropy source yet. |
| 12 | `MAP_ANON` | len | address | Maps zeroed read/write pages. Successive calls return adjacent ranges. Limit: 256 MiB per process, beyond that `NoMem`. |
| 13 | `SEEK` | handle, offset (i64), whence | new offset | `whence`: 0 = set, 1 = current, 2 = end. Files only. |
| 14 | `ARGS` | ptr, len | full length | Copies the argument string (UTF-8, space-separated). |
| 15 | `UNLINK` | dir, path_ptr, path_len | 0 | Needs `READ` and `WRITE` on `dir`. Removes a file or an empty directory (otherwise `NotEmpty`). The initramfs and the `/tmp` mount point give `ReadOnly`. |
| 16 | `SLEEP` | nanoseconds | 0 | Blocks for at least that long, rounded up to the 1 ms tick. |
| 17 | `SPEC_COUNTERS` | out_ptr | 0 | Writes the caller's speculation abort counters (ADR-0026): four u64, by class: stale, mismatch, budget, policy. Nothing finer is visible. |

## Wire structures (little-endian)

`Stat` (32 bytes):

| Offset | Field |
|---|---|
| 0 | `kind` u8 (1 = regular file, 2 = directory, 3 = character device) |
| 1 | 7 bytes of padding |
| 8 | `ino` u64 |
| 16 | `size` u64 |
| 24 | `version` u64. The version counter (ARCHITECTURE §6); constant on the read-only initramfs. In the tmpfs it is the inode's metadata version, and the inode number has bit 63 set. |

`DirEntryHeader` (16 bytes):

| Offset | Field |
|---|---|
| 0 | `ino` u64 |
| 8 | `kind` u8 |
| 9 | 1 byte of padding |
| 10 | `name_len` u16 |
| 12 | 4 bytes of padding |

The name follows the header directly.

## Error codes (`Errno`)

| Value | Name | Meaning | WASI errno seen by modules |
|---|---|---|---|
| 1 | `NoSys` | no such syscall | 52 `ENOSYS` |
| 2 | `Inval` | invalid argument | 28 `EINVAL` |
| 3 | `Fault` | bad user pointer | 21 `EFAULT` |
| 4 | `NoMem` | out of memory | 48 `ENOMEM` |
| 5 | `Perm` | handle lacks the right | 63 `EPERM` |
| 6 | `BadHandle` | no such handle | 8 `EBADF` |
| 7 | `OutOfQuota` | quota exhausted | 19 `EDQUOT` |
| 8 | `NoEnt` | no such file or directory | 44 `ENOENT` |
| 9 | `NotDir` | not a directory | 54 `ENOTDIR` |
| 10 | `IsDir` | is a directory | 31 `EISDIR` |
| 11 | `ReadOnly` | read-only filesystem | 69 `EROFS` |
| 12 | `NameTooLong` | path > 4096 bytes or a component > 255 bytes | 37 `ENAMETOOLONG` |
| 13 | `NotCapable` | path escapes the handle's directory | 76 `ENOTCAPABLE` |
| 14 | `Range` | output buffer too small | 68 `ERANGE` |
| 15 | `Exist` | the name already exists | 20 `EEXIST` |
| 16 | `NotEmpty` | the directory is not empty | 55 `ENOTEMPTY` |
| 17 | `NoSpace` | the filesystem is full (size or inode cap) | 51 `ENOSPC` |

## Process exit codes with a fixed meaning (`jako_abi::exit`)

These are set by `/sbin/wasmrt`. Any other value is the module's own exit code.

| Code | Meaning |
|---|---|
| 125 | `RUNTIME_ERROR`: bad runtime usage |
| 126 | `BAD_MODULE`: the module can't be read, validated or linked |
| 134 | `TRAP`: the module trapped |
| 137 | `OUT_OF_FUEL`: the fuel budget was used up |

## Running WebAssembly

`/sbin/wasmrt` is a native ring-3 program. It takes the argument string `[--fuel=N] /path/module.wasm [args...]`:
1. it loads the module through `OPEN` and `READ`;
2. it runs it on wasmi with fuel metering and a 64 MiB memory cap;
3. it maps WASI preview-1 calls onto the syscalls above.

The module sees:
- fd 0: empty stdin;
- fds 1 and 2: the console;
- fd 3: the root directory, pre-opened as `/`;
- fd 4: the writable `/tmp`, pre-opened as `/tmp` (WASI libc picks the longest matching pre-open).

`poll_oneoff` supports clock subscriptions only (that is what `sleep` uses); an fd subscription gets an immediate `ENOTSUP` event.

WASI functions Jako doesn't implement are linked as stubs returning `ENOSYS`. Imports from any module other than `wasi_snapshot_preview1` are rejected.
