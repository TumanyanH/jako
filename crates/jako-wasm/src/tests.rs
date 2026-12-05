// SPDX-License-Identifier: GPL-2.0-only
//! Host tests: real WebAssembly (from WAT) through the WASI layer, against an
//! in-memory platform backed by `jako-fs`.

#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

extern crate std;

use super::*;
use alloc::boxed::Box;
use alloc::string::ToString;
use alloc::vec;
use jako_abi::{FileKind, handles, open_flags};
use jako_fs::tar::{Entry, write};
use jako_fs::{Fs, Ino};

/// Console output plus a tiny handle table over a read-only `Fs`.
struct Mock {
    fs: Fs<'static>,
    console: Vec<u8>,
    open: Vec<Option<(Ino, u64)>>, // index = handle; 0 is the console, 1 the root, 2 (tmp) unused
    slept: Vec<u64>,
    unlinked: Vec<(Handle, String)>,
    keys: Vec<u16>,
    marks: Vec<(u64, u64)>,
}

impl Mock {
    fn new() -> Self {
        let archive = write(&[
            Entry::file("etc/motd", b"Welcome to Jako\n"),
            Entry::file("bin/x", b""),
        ])
        .unwrap();
        let archive: &'static [u8] = Box::leak(archive.into_boxed_slice());
        Self {
            fs: Fs::from_tar(archive).unwrap(),
            console: Vec::new(),
            open: vec![None, Some((Ino::ROOT, 0)), None],
            slept: Vec::new(),
            unlinked: Vec::new(),
            keys: Vec::new(),
            marks: Vec::new(),
        }
    }

    fn obj(&mut self, h: Handle) -> Result<&mut (Ino, u64), Errno> {
        self.open
            .get_mut(h.0 as usize)
            .and_then(Option::as_mut)
            .ok_or(Errno::BadHandle)
    }
}

impl Platform for Mock {
    fn input_read(&mut self) -> Result<u16, Errno> {
        if self.keys.is_empty() {
            Err(Errno::NoEnt)
        } else {
            Ok(self.keys.remove(0))
        }
    }
    fn mark(&mut self, kind: u64, value: u64) -> Result<(), Errno> {
        self.marks.push((kind, value));
        Ok(())
    }
    fn sleep_ns(&mut self, ns: u64) -> Result<(), Errno> {
        self.slept.push(ns);
        Ok(())
    }
    fn unlink(&mut self, dir: Handle, path: &str) -> Result<(), Errno> {
        self.unlinked.push((dir, path.to_string()));
        Ok(())
    }
    fn write(&mut self, h: Handle, data: &[u8]) -> Result<usize, Errno> {
        if h != handles::CONSOLE {
            return Err(Errno::Perm);
        }
        self.console.extend_from_slice(data);
        Ok(data.len())
    }
    fn read(&mut self, h: Handle, buf: &mut [u8]) -> Result<usize, Errno> {
        let (ino, off) = *self.obj(h)?;
        let n = self.fs.read(ino, off, buf)?;
        self.obj(h)?.1 += n as u64;
        Ok(n)
    }
    fn open(&mut self, dir: Handle, path: &str, flags: u64) -> Result<Handle, Errno> {
        if flags & (open_flags::WRITE | open_flags::CREATE | open_flags::TRUNCATE) != 0 {
            return Err(Errno::ReadOnly);
        }
        let (dir, _) = *self.obj(dir)?;
        let ino = self.fs.lookup(dir, path)?;
        if flags & open_flags::DIRECTORY != 0 && self.fs.kind(ino)? != FileKind::Directory {
            return Err(Errno::NotDir);
        }
        self.open.push(Some((ino, 0)));
        Ok(Handle(self.open.len() as u32 - 1))
    }
    fn close(&mut self, h: Handle) -> Result<(), Errno> {
        self.open
            .get_mut(h.0 as usize)
            .and_then(Option::take)
            .map(|_| ())
            .ok_or(Errno::BadHandle)
    }
    fn stat(&mut self, dir: Handle, path: &str) -> Result<Stat, Errno> {
        let (dir, _) = *self.obj(dir)?;
        self.fs.stat(self.fs.lookup(dir, path)?)
    }
    fn fstat(&mut self, h: Handle) -> Result<Stat, Errno> {
        if h == handles::CONSOLE {
            return Ok(Stat {
                kind: FileKind::CharDevice,
                ino: 0,
                size: 0,
                version: 0,
            });
        }
        let (ino, _) = *self.obj(h)?;
        self.fs.stat(ino)
    }
    fn readdir(
        &mut self,
        dir: Handle,
        index: u64,
    ) -> Result<Option<(DirEntryHeader, String)>, Errno> {
        let (dir, _) = *self.obj(dir)?;
        Ok(self.fs.readdir(dir, index)?.map(|(ino, name, kind)| {
            (
                DirEntryHeader {
                    ino: ino.0,
                    kind,
                    name_len: name.len() as u16,
                },
                name.to_string(),
            )
        }))
    }
    fn seek(&mut self, h: Handle, offset: i64, whence: u8) -> Result<u64, Errno> {
        let (ino, cur) = *self.obj(h)?;
        let size = self.fs.stat(ino)?.size as i64;
        let base = match whence {
            0 => 0,
            1 => cur as i64,
            _ => size,
        };
        let pos = u64::try_from(base + offset).map_err(|_| Errno::Inval)?;
        self.obj(h)?.1 = pos;
        Ok(pos)
    }
    fn clock_ns(&mut self, _clock: ClockId) -> Result<u64, Errno> {
        Ok(42)
    }
    fn random(&mut self, buf: &mut [u8]) -> Result<(), Errno> {
        buf.fill(4); // chosen by fair dice roll
        Ok(())
    }
}

const PRELUDE: &str = r#"
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_read" (func $fd_read (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_open"
    (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "proc_exit" (func $proc_exit (param i32)))
  (memory (export "memory") 1)
"#;

fn module(body: &str) -> Vec<u8> {
    let text = std::format!("(module {PRELUDE} {body})");
    wat::parse_str(&text).unwrap()
}

fn run_wat(body: &str) -> (Result<Outcome, RunError>, Mock) {
    run(
        &module(body),
        vec!["prog".to_string(), "arg1".to_string()],
        &Limits::default(),
        Mock::new(),
    )
}

#[test]
fn hello_writes_to_the_console() {
    let (r, mock) = run_wat(
        r#"(data (i32.const 8) "hello\n")
           (func (export "_start")
             (i32.store (i32.const 0) (i32.const 8))
             (i32.store (i32.const 4) (i32.const 6))
             (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 20))))"#,
    );
    assert_eq!(r, Ok(Outcome::Exited(0)));
    assert_eq!(mock.console, b"hello\n");
}

#[test]
fn proc_exit_reports_the_code() {
    let (r, _) = run_wat(r#"(func (export "_start") (call $proc_exit (i32.const 7)))"#);
    assert_eq!(r, Ok(Outcome::Exited(7)));
}

/// Open `path` relative to the root preopen (fd 3) with `rights`, read up to
/// 64 bytes, echo them, exit with path_open's errno.
fn cat_body(path: &str, rights: u64) -> String {
    std::format!(
        r#"(data (i32.const 300) "{path}")
           (func (export "_start") (local $err i32)
             (local.set $err (call $path_open (i32.const 3) (i32.const 0) (i32.const 300) (i32.const {len})
                                (i32.const 0) (i64.const {rights}) (i64.const 0) (i32.const 0) (i32.const 100)))
             (if (local.get $err) (then (call $proc_exit (local.get $err))))
             (i32.store (i32.const 0) (i32.const 200))
             (i32.store (i32.const 4) (i32.const 64))
             (drop (call $fd_read (i32.load (i32.const 100)) (i32.const 0) (i32.const 1) (i32.const 104)))
             (i32.store (i32.const 4) (i32.load (i32.const 104)))
             (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 108))))"#,
        len = path.len()
    )
}

#[test]
fn reads_a_file_through_the_preopen() {
    let (r, mock) = run_wat(&cat_body("etc/motd", 2));
    assert_eq!(r, Ok(Outcome::Exited(0)));
    assert_eq!(mock.console, b"Welcome to Jako\n");
}

#[test]
fn errors_map_to_wasi_errno() {
    assert_eq!(
        run_wat(&cat_body("no/such/file", 2)).0,
        Ok(Outcome::Exited(44))
    ); // ENOENT
    assert_eq!(
        run_wat(&cat_body("../etc/motd", 2)).0,
        Ok(Outcome::Exited(76))
    ); // ENOTCAPABLE
    assert_eq!(
        run_wat(&cat_body("etc/motd", 2 | 64)).0,
        Ok(Outcome::Exited(69))
    ); // EROFS (FD_WRITE right)
    assert_eq!(
        run_wat(&cat_body("etc/motd/x", 2)).0,
        Ok(Outcome::Exited(54))
    ); // ENOTDIR
}

#[test]
fn bad_guest_pointers_are_efault_not_crashes() {
    let (r, mock) = run_wat(
        r#"(func (export "_start")
             (i32.store (i32.const 0) (i32.const 65530))
             (i32.store (i32.const 4) (i32.const 100))
             (call $proc_exit (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 20))))"#,
    );
    assert_eq!(r, Ok(Outcome::Exited(21)));
    assert!(mock.console.is_empty());
}

#[test]
fn fuel_exhaustion_stops_the_module() {
    let limits = Limits {
        fuel: 10_000,
        ..Limits::default()
    };
    let wasm = module(r#"(func (export "_start") (loop $l (br $l)))"#);
    let (r, _) = run(&wasm, vec![], &limits, Mock::new());
    assert_eq!(r, Ok(Outcome::OutOfFuel));
}

#[test]
fn traps_are_reported() {
    let (r, _) = run_wat(r#"(func (export "_start") unreachable)"#);
    assert!(matches!(r, Ok(Outcome::Trap(_))), "{r:?}");
}

#[test]
fn unknown_wasi_functions_return_enosys() {
    let wasm = wat::parse_str(
        r#"(module
             (import "wasi_snapshot_preview1" "sock_accept" (func $accept (param i32 i32 i32) (result i32)))
             (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
             (memory (export "memory") 1)
             (func (export "_start") (call $exit (call $accept (i32.const 0) (i32.const 0) (i32.const 0)))))"#,
    )
    .unwrap();
    assert_eq!(
        run(&wasm, vec![], &Limits::default(), Mock::new()).0,
        Ok(Outcome::Exited(52))
    );
}

#[test]
fn non_wasi_imports_are_rejected() {
    let wasm = wat::parse_str(r#"(module (import "env" "evil" (func)) (func (export "_start")))"#)
        .unwrap();
    assert_eq!(
        run(&wasm, vec![], &Limits::default(), Mock::new()).0,
        Err(RunError::UnsupportedImport("env::evil".to_string()))
    );
}

#[test]
fn memory_limit_is_enforced() {
    // 2000 pages = 125 MiB > the 64 MiB default cap.
    let wasm = wat::parse_str(r#"(module (memory 2000) (func (export "_start")))"#).unwrap();
    assert!(matches!(
        run(&wasm, vec![], &Limits::default(), Mock::new()).0,
        Err(RunError::Link(_))
    ));
}

#[test]
fn invalid_modules_and_missing_start() {
    assert!(matches!(
        run(b"\0asm garbage", vec![], &Limits::default(), Mock::new()).0,
        Err(RunError::Invalid(_))
    ));
    let wasm = wat::parse_str("(module)").unwrap();
    assert_eq!(
        run(&wasm, vec![], &Limits::default(), Mock::new()).0,
        Err(RunError::NoStart)
    );
}

#[test]
fn args_are_visible() {
    let wasm = wat::parse_str(
        r#"(module
             (import "wasi_snapshot_preview1" "args_sizes_get" (func $sizes (param i32 i32) (result i32)))
             (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
             (memory (export "memory") 1)
             (func (export "_start")
               (drop (call $sizes (i32.const 0) (i32.const 4)))
               ;; exit(argc * 100 + total_bytes)
               (call $exit (i32.add (i32.mul (i32.load (i32.const 0)) (i32.const 100)) (i32.load (i32.const 4))))))"#,
    )
    .unwrap();
    let args = vec!["prog".to_string(), "arg1".to_string()];
    assert_eq!(
        run(&wasm, args, &Limits::default(), Mock::new()).0,
        Ok(Outcome::Exited(210))
    );
}

#[test]
fn errno_mapping_covers_every_code() {
    for (e, w) in [
        (Errno::NoEnt, 44),
        (Errno::NotCapable, 76),
        (Errno::ReadOnly, 69),
        (Errno::BadHandle, 8),
    ] {
        assert_eq!(wasi_errno(e), w);
    }
}

/// The real Rust `std` apps from `apps/`, if `JAKO_WASM_APPS` points at their
/// build directory (`cargo xtask test-host` sets it). Same WASI code as on Jako.
#[test]
fn real_std_apps_when_built() {
    let Ok(dir) = std::env::var("JAKO_WASM_APPS") else {
        std::eprintln!("JAKO_WASM_APPS not set; skipping");
        return;
    };
    let load = |name: &str| std::fs::read(std::format!("{dir}/{name}.wasm")).unwrap();
    let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();

    let (r, mock) = run(
        &load("hello"),
        args(&["/bin/hello.wasm"]),
        &Limits::default(),
        Mock::new(),
    );
    assert_eq!(r, Ok(Outcome::Exited(0)));
    assert_eq!(mock.console, b"Hello from WASM on Jako!\n");

    let (r, mock) = run(
        &load("cat"),
        args(&["/bin/cat.wasm", "/etc/motd"]),
        &Limits::default(),
        Mock::new(),
    );
    assert_eq!(r, Ok(Outcome::Exited(0)));
    assert_eq!(mock.console, b"Welcome to Jako\n");

    let (r, mock) = run(
        &load("cat"),
        args(&["/bin/cat.wasm", "/no/such/file"]),
        &Limits::default(),
        Mock::new(),
    );
    assert_eq!(r, Ok(Outcome::Exited(1)));
    assert_eq!(
        std::str::from_utf8(&mock.console).unwrap(),
        "cat: /no/such/file: errno 44\n"
    );

    let limits = Limits {
        fuel: 1_000_000,
        ..Limits::default()
    };
    let (r, _) = run(
        &load("spin"),
        args(&["/bin/spin.wasm"]),
        &limits,
        Mock::new(),
    );
    assert_eq!(r, Ok(Outcome::OutOfFuel));
}

#[test]
fn poll_oneoff_sleeps_for_the_earliest_clock() {
    // Two relative clock subscriptions (5 ms and 9 ms): sleep 5 ms, report one event.
    let wasm = wat::parse_str(
        r#"(module
             (import "wasi_snapshot_preview1" "poll_oneoff" (func $poll (param i32 i32 i32 i32) (result i32)))
             (memory (export "memory") 1)
             (func (export "_start")
               (i64.store (i32.const 0) (i64.const 0xAA))        ;; userdata
               (i32.store8 (i32.const 8) (i32.const 0))          ;; clock
               (i32.store (i32.const 16) (i32.const 1))          ;; monotonic
               (i64.store (i32.const 24) (i64.const 5000000))
               (i64.store (i32.const 48) (i64.const 0xBB))
               (i32.store8 (i32.const 56) (i32.const 0))
               (i32.store (i32.const 64) (i32.const 1))
               (i64.store (i32.const 72) (i64.const 9000000))
               (if (call $poll (i32.const 0) (i32.const 200) (i32.const 2) (i32.const 400))
                 (then unreachable))
               (if (i32.ne (i32.load (i32.const 400)) (i32.const 1)) (then unreachable))
               (if (i64.ne (i64.load (i32.const 200)) (i64.const 0xAA)) (then unreachable))
               (if (i32.load16_u (i32.const 208)) (then unreachable))))"#,
    )
    .unwrap();
    let (r, mock) = run(&wasm, vec![], &Limits::default(), Mock::new());
    assert_eq!(r, Ok(Outcome::Exited(0)));
    assert_eq!(mock.slept, vec![5_000_000]);
}

#[test]
fn path_unlink_file_goes_to_the_platform() {
    let wasm = wat::parse_str(
        r#"(module
             (import "wasi_snapshot_preview1" "path_unlink_file" (func $unlink (param i32 i32 i32) (result i32)))
             (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
             (memory (export "memory") 1)
             (data (i32.const 16) "a.txt")
             (func (export "_start") (call $exit (call $unlink (i32.const 4) (i32.const 16) (i32.const 5)))))"#,
    )
    .unwrap();
    let (r, mock) = run(&wasm, vec![], &Limits::default(), Mock::new());
    assert_eq!(r, Ok(Outcome::Exited(0)));
    assert_eq!(mock.unlinked, vec![(handles::TMP, "a.txt".to_string())]);
}

#[test]
fn jako_input_and_marks() {
    // Mark each key (code + 100) until the script ends (-1).
    let wasm = wat::parse_str(
        r#"(module
             (import "jako" "input_read" (func $read (result i32)))
             (import "jako" "mark" (func $mark (param i32 i64) (result i32)))
             (memory (export "memory") 1)
             (func (export "_start") (local $k i32)
               (block $done
                 (loop $l
                   (local.set $k (call $read))
                   (br_if $done (i32.lt_s (local.get $k) (i32.const 0)))
                   (drop (call $mark (i32.const 0) (i64.extend_i32_s (i32.add (local.get $k) (i32.const 100)))))
                   (br $l)))))"#,
    )
    .unwrap();
    let mut mock = Mock::new();
    mock.keys = vec![3, 1, 4];
    let (r, mock) = run(&wasm, vec![], &Limits::default(), mock);
    assert_eq!(r, Ok(Outcome::Exited(0)));
    assert_eq!(mock.marks, vec![(0, 103), (0, 101), (0, 104)]);
    // Other names in the jako module are still rejected.
    let bad = wat::parse_str(
        r#"(module (import "jako" "launch_missiles" (func)) (func (export "_start")))"#,
    )
    .unwrap();
    assert!(matches!(
        run(&bad, vec![], &Limits::default(), Mock::new()).0,
        Err(RunError::UnsupportedImport(_))
    ));
}
