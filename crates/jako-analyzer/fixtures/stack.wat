;; SPDX-License-Identifier: GPL-2.0-only
;; Compiled-code patterns: a shadow stack in linear memory, paths and flags
;; stored to it and loaded back, and pointers loaded from a data table.
(module
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (global $sp (mut i32) (i32.const 65536))
  (data (i32.const 1024) "usr/lib/locale")
  ;; A pointer table: { ptr = 1024, len = 14 }.
  (data (i32.const 1100) "\00\04\00\00\0e\00\00\00")
  (data (i32.const 2048) "hi\n")
  (data (i32.const 2064) "\00\08\00\00\03\00\00\00")

  ;; Called first, before anything writes memory: its loads read the
  ;; initial data, so the path slice is exact.
  (func $early
    i32.const 3 i32.const 0
    i32.const 1100 i32.load
    i32.const 1104 i32.load
    i32.const 0 i64.const 2 i64.const 0 i32.const 0 i32.const 4000
    call $path_open ;; @site path_open ReadOnly path="usr/lib/locale"
    drop
  )

  (func (export "_start") (local $p i32)
    call $early
    ;; Prologue: sp -= 32.
    global.get $sp i32.const 32 i32.sub local.tee $p global.set $sp
    ;; "etc/motd" as one i64 store, oflags as an i32 store.
    local.get $p i64.const 0x64746f6d2f637465 i64.store
    local.get $p i32.const 0 i32.store offset=16
    i32.const 3 i32.const 0 local.get $p i32.const 8
    local.get $p i32.load offset=16
    i64.const 2 i64.const 0 i32.const 0
    local.get $p i32.const 24 i32.add
    call $path_open ;; @site path_open ReadOnly path="etc/motd"
    drop
    ;; "tmp/a": built, then a call that may write memory, then used. The
    ;; bytes can no longer be proven; the flags are still constants.
    local.get $p i32.const 0x2f706d74 i32.store
    local.get $p i32.const 0x61 i32.store8 offset=4
    i32.const 1 i32.const 2064 i32.const 1 i32.const 4000
    call $fd_write ;; @site fd_write EffectfulSkip
    drop
    i32.const 3 i32.const 0 local.get $p i32.const 5
    i32.const 0 i64.const 2 i64.const 0 i32.const 0 i32.const 4000
    call $path_open ;; @site path_open ReadOnly path="tmp/a"
    drop
    ;; Flags read from memory the host wrote: fd_write stored its byte
    ;; count (3 = O_CREAT | O_DIRECTORY) at 4000. Truly effectful.
    i32.const 3 i32.const 0 local.get $p i32.const 5
    i32.const 4000 i32.load
    i64.const 2 i64.const 0 i32.const 0 i32.const 4000
    call $path_open ;; @site path_open EffectfulSkip path="tmp/a"
    drop
    ;; Epilogue.
    local.get $p i32.const 32 i32.add global.set $sp
  )
)
