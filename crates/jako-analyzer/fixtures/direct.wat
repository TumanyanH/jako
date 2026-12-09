;; SPDX-License-Identifier: GPL-2.0-only
;; Direct calls with constant arguments: one call per WASI class.
;;
;; Ground truth: each `;; @site` comment labels the call on its line with the
;; import, its true class, and (for a path argument) every path the call
;; passes when the program runs.
(module
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_filestat_get" (func $path_filestat_get (param i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "clock_time_get" (func $clock_time_get (param i32 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "random_get" (func $random_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sched_yield" (func $sched_yield (result i32)))
  (import "wasi_snapshot_preview1" "args_sizes_get" (func $args_sizes_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "proc_exit" (func $proc_exit (param i32)))
  (memory (export "memory") 1)
  (data (i32.const 1024) "etc/motd")
  (data (i32.const 1040) "etc/hosts")
  (data (i32.const 1056) "tmp/new.txt")
  (data (i32.const 2048) "hi\n")
  (data (i32.const 2064) "\00\08\00\00\03\00\00\00")
  (func (export "_start")
    ;; Read-only open: no create/trunc, rights = fd_read.
    i32.const 3 i32.const 0 i32.const 1024 i32.const 8
    i32.const 0 i64.const 2 i64.const 0 i32.const 0 i32.const 4000
    call $path_open ;; @site path_open ReadOnly path="etc/motd"
    drop
    ;; O_CREAT with write rights.
    i32.const 3 i32.const 0 i32.const 1056 i32.const 11
    i32.const 1 i64.const 66 i64.const 0 i32.const 0 i32.const 4000
    call $path_open ;; @site path_open EffectfulSkip path="tmp/new.txt"
    drop
    ;; No flags, but the rights include fd_write.
    i32.const 3 i32.const 0 i32.const 1040 i32.const 9
    i32.const 0 i64.const 64 i64.const 0 i32.const 0 i32.const 4000
    call $path_open ;; @site path_open EffectfulSkip path="etc/hosts"
    drop
    ;; Read-only flags and rights, but O_APPEND in fdflags.
    i32.const 3 i32.const 0 i32.const 1040 i32.const 9
    i32.const 0 i64.const 2 i64.const 0 i32.const 1 i32.const 4000
    call $path_open ;; @site path_open EffectfulSkip path="etc/hosts"
    drop
    i32.const 3 i32.const 0 i32.const 1040 i32.const 9 i32.const 4000
    call $path_filestat_get ;; @site path_filestat_get ReadOnly path="etc/hosts"
    drop
    i32.const 1 i32.const 2064 i32.const 1 i32.const 4000
    call $fd_write ;; @site fd_write EffectfulSkip
    drop
    i32.const 1 i64.const 0 i32.const 4000
    call $clock_time_get ;; @site clock_time_get Volatile
    drop
    i32.const 4000 i32.const 8
    call $random_get ;; @site random_get Volatile
    drop
    call $sched_yield ;; @site sched_yield Pure
    drop
    i32.const 4000 i32.const 4004
    call $args_sizes_get ;; @site args_sizes_get ReadOnly
    drop
    i32.const 0
    call $proc_exit ;; @site proc_exit EffectfulSkip
  )
)
