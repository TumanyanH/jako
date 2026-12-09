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
| 1 (`handles::ROOT`) | the root of the process's **namespace** (M10, ADR-0035/ADR-0040) | `READ`, `WRITE` |
| 2 (`handles::TMP`) | the session's `/tmp` (`/scratch/session/<id>/tmp`) | `READ`, `WRITE` |
| 3 (`handles::DISPLAY`) | the screen; **only the compositor** gets it (M8c) | `WRITE` |

A native process's namespace has `/os` (the OS image, read-only), `/cfg`, `/data` and `/scratch` (writable), and `/docs` while a document disk is attached (M7; its inode numbers have bit 62 set). A Linux process gets the Linux view of ARCHITECTURE §15.3. The root handle carries `WRITE`, but what a path reaches decides whether it can be written: the image and the namespace's own directories give `ReadOnly`.

Paths are walked one component at a time. A symbolic link is followed where it is found, at most 40 per walk (`Loop`). A relative target continues from the link's directory. An absolute target restarts at the namespace root, but only for a walk that starts there: from any other directory handle it is `NotCapable`.

Rights of handles opened later:
- a file opened for writing (`WRITE`, `CREATE` or `TRUNCATE`) gets `READ` and `WRITE`;
- a tmpfs or overlay directory inherits `WRITE` from the directory handle it was opened through;
- everything else gets `READ`.

Every syscall that takes a handle checks its rights first:
- a missing handle gives `BadHandle`;
- a handle without the required right gives `Perm`.

A directory handle grants **only its subtree**. A leading `/` in a path means the handle's own directory, and `..` above it fails with `NotCapable`. At a namespace root, `/..` is `/`.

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
| 10 | `CLOCK` | clock id | nanoseconds | 0 is monotonic and 1 is realtime: Unix time from the CMOS RTC read at boot (taken as UTC) plus the monotonic clock (M13a). |
| 11 | `RANDOM` | ptr, len (at most 4096) | 0 | **Not cryptographically secure** (splitmix64 over the TSC, re-seeded from `rdrand` where the CPU has it). Jako has no vetted entropy pool yet. Re-seeded after every undo restore (M8), so restored processes never see numbers handed out after their step. |
| 12 | `MAP_ANON` | len | address | Maps zeroed read/write pages. Successive calls return adjacent ranges. Limit: 256 MiB per process, beyond that `NoMem`. |
| 13 | `SEEK` | handle, offset (i64), whence | new offset | `whence`: 0 = set, 1 = current, 2 = end. Files only. |
| 14 | `ARGS` | ptr, len | full length | Copies the argument string (UTF-8, space-separated). |
| 15 | `UNLINK` | dir, path_ptr, path_len | 0 | Needs `READ` and `WRITE` on `dir`. Removes a file or an empty directory (otherwise `NotEmpty`). The initramfs and the `/tmp` mount point give `ReadOnly`. |
| 16 | `SLEEP` | nanoseconds | 0 | Blocks for at least that long, rounded up to the 1 ms tick. |
| 17 | `SPEC_COUNTERS` | out_ptr | 0 | Writes the caller's speculation abort counters (ADR-0026): four u64, by class: stale, mismatch, budget, policy. Nothing finer is visible. |
| 18 | `INPUT_READ` | — | key code | Blocks until the scripted keyboard (M7, `kernel/.../input.rs`) releases the next key. `NoEnt` when the session's script is done. |
| 19 | `MARK` | kind, value | 0 | Kind 0: the current step is rendered, `value` is a checksum of it. This is the end point of M7's trigger-to-render latency. Kind 1: the compositor put a frame on screen (M8c). Other kinds give `Inval`. |
| 20 | `PIPE_OPEN` | name_ptr, name_len | handle | Opens the named pipe, creating it if needed (M8; at most 32 pipes, names up to 32 bytes). The handle has `READ` and `WRITE`. `READ` blocks until there is at least one byte. `WRITE` is all-or-nothing: it gives `Again` if the whole message does not fit in the pipe's 64 KiB. |
| 21 | `DISPLAY` | handle, op, a, b, c | value | Needs a display handle with `WRITE`. `op` 0 `INFO`: `width << 32 \| height`. `op` 1 `PRESENT` (ptr, stride, rect): copy pixels (`0x00RRGGBB`) from the caller's memory to the screen rectangle `rect` (`x \| y << 16 \| w << 32 \| h << 48`, clipped to the screen); `ptr` is the rectangle's top-left pixel, rows are `stride` pixels apart, and stride 0 repeats one row. `op` 2 `VOLATILE` (rect): screen comparisons skip that rectangle (a clock). |
| 22 | `UNDO_STATUS` | handle, out_ptr, out_len | full length | Needs the display handle. One UTF-8 line: how many steps undo can go back, and what the last restore could not undo (M8). |
| 23 | `CFG_DIFF` | root, out_ptr, out_len | full length | Needs a namespace root handle with `READ` (`Perm` for any other directory). What the configuration layer changes in `/etc` (M10), one line per path: `A` added, `M` modified or `D` removed, a space, and the path relative to `/etc`. |
| 24 | `LAUNCH` | see `jako_abi::sys::LAUNCH` | | The compositor starts an app (U3). |
| 25 | `PTY_SPAWN` | cmd_ptr, cmd_len, size, notify | master handle | U5, ADR-0050. `size` is `cols \| rows << 16`. `notify` must be a pipe handle with `WRITE`: the kernel writes the 2-byte key code `PTY_READY` into it when the master has output after being empty, and once when the program's side hangs up. The command is a path and arguments; a Linux program gets the pty as its controlling terminal and `TERM=xterm-256color`, a native one as its console. `READ` on the master gives `Again` when there is nothing to read and 0 after the hang-up. |
| 26 | `PTY_SIZE` | master, size | 0 | Sets the pty's size (`cols \| rows << 16`); the foreground job gets `SIGWINCH`. |
| 27 | `HW_REPORT` | out_ptr, out_len | full length | M13a. The hardware report, UTF-8, one `key: value` per line: CPU, CPUs and APIC mode, memory, firmware, TSC source, ACPI (S5, reset), PS/2, each disk (bus, size), each USB HID device. "This computer" in Settings shows it. |
| 28 | `INSTALL` | op, disk, out_ptr, out_len | full length | M13b. Op 0: the disks, one line each (`disk N: BUS SIZE MiB, HOLDS`, with `(in use)` for the boot and data disks). Op 1: erase all of disk `disk` and install Jako on it (GPT, BIOS boot, ESP, JakoFS); the text is the steps, ending in `done: ...` or `error: ...`. Disks in use are refused. `install` in `jsh`. |

## Wire structures (little-endian)

`Stat` (32 bytes):

| Offset | Field |
|---|---|
| 0 | `kind` u8 (1 = regular file, 2 = directory, 3 = character device, 4 = symbolic link) |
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
| 18 | `Again` | a pipe has no room for the whole message | 6 `EAGAIN` |
| 19 | `Loop` | more than 40 symbolic links in one walk (M10) | 32 `ELOOP` |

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

Jako's own calls are in the import module `jako` (M7):
- `input_read() -> i32`: `INPUT_READ`; -1 when the script is done;
- `mark(kind: i32, value: i64) -> i32`: `MARK`.

No other name in that module links.

`poll_oneoff` supports clock subscriptions only (that is what `sleep` uses); an fd subscription gets an immediate `ENOTSUP` event.

WASI functions Jako doesn't implement are linked as stubs returning `ENOSYS`. Imports from any module other than `wasi_snapshot_preview1` are rejected.

## The desktop and undo (M8)

The desktop (`jako.desktop` on the kernel command line, `cargo xtask run --desktop`) is three native programs (ADR-0032):
- `/sbin/jwm`, the compositor, which holds the display handle;
- `/bin/jsh`, a shell;
- `/bin/jnote`, a notepad for `/tmp/note.txt`.

They talk through pipes:
- `wm` carries records to the compositor:
  - from the kernel, input events as 4 bytes `[0xFF, 0, code lo, code hi]` (`jako_abi::keys`);
  - from clients, window messages as `[0xC1, kind, window, len lo, len hi, text...]`, where kind 1 is hello (the title), 2 is the window text and 3 is bye;
- `key.N` carries 2-byte key codes to window N's client.

Key codes are ASCII, plus:
- `REDRAW` (0xF000): redraw everything, sent after every undo restore;
- `TICK` (0xF001): one second passed;
- `UNDO` (0xF00C, the F12 key): the kernel takes this one itself.

Every key is an undo step: the kernel checkpoints the whole machine before it delivers the key. F12 goes back one step, for every process at once. A thread that was blocked in a syscall when its step was taken comes back just *before* that syscall and executes it again. So every blocking call blocks before it consumes or changes anything:
- `READ` on a pipe, before it takes bytes;
- `INPUT_READ`, before it takes a key;
- `READ` on `/docs`, before it moves the offset;
- `SLEEP`, which sleeps its whole duration again.

Console output, the clock and random numbers are never rolled back (ARCHITECTURE §14).

## The Linux personality (M9a)

A static x86_64 ELF *without* the `Jako` ELF note runs as a Linux process (ADR-0034). Native programs carry the note (namesz 5, descsz 4, type 1, name `Jako`, desc = ABI version 1), which the user-space linker scripts emit.

A Linux process uses the Linux x86_64 ABI, not the calls above: the Linux system call numbers, `-errno` returns, the psABI initial stack (`argv`, `envp`, auxiliary vector) and the FS base for TLS (`arch_prctl`). It holds the same handles as a native process, and every path resolves through them, so it can write only below `/tmp`.

Handled in M9a:
- **files:** `read`, `write`, `readv`, `writev`, `pread64`, `pwrite64`, `open`, `openat`, `close`, `lseek`, `stat`, `lstat`, `fstat`, `newfstatat`, `access`, `faccessat`, `faccessat2`, `readlink`, `readlinkat`, `getdents64`, `sendfile`, `ftruncate`, `fsync`, `fdatasync`, `sync`, `fcntl`, `dup`, `dup2`, `dup3`, `ioctl` (always `ENOTTY`);
- **directories:** `getcwd`, `chdir`, `fchdir`, `mkdir`, `mkdirat`, `rmdir`, `unlink`, `unlinkat`, `umask`;
- **memory:** `brk`, `mmap` (anonymous only), `munmap`, `mprotect`, `madvise`;
- **process:** `exit`, `exit_group`, `getpid`, `gettid`, `getppid`, `getpgrp`, `getuid`, `geteuid`, `getgid`, `getegid`, `getgroups`, `set_tid_address`, `set_robust_list`, `arch_prctl`, `uname`, `getrlimit`, `prlimit64` (read only), `sched_getaffinity`, `sched_yield`;
- **signals (recorded, not delivered until M9c):** `rt_sigaction`, `rt_sigprocmask`, `sigaltstack`; `kill`, `tkill`, `tgkill` to the process itself run the signal's default action;
- **time and randomness:** `clock_gettime`, `clock_getres`, `gettimeofday`, `time`, `nanosleep`, `clock_nanosleep`, `getrandom`.

Every other call returns `-ENOSYS` and is logged once per process. The effect class of every known call is in `jako_linux::nr::TABLE`.

