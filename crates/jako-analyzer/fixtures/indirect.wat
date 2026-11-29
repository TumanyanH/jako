;; SPDX-License-Identifier: GPL-2.0-only
;; Imports reached through a table, and tail calls.
(module
  (type $w (func (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (type $w)))
  (import "wasi_snapshot_preview1" "fd_read" (func $fd_read (type $w)))
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 2048) "hi\n")
  (data (i32.const 2064) "\00\08\00\00\03\00\00\00")
  (table 3 funcref)
  (elem (i32.const 0) $fd_write $fd_read $mine)

  (func $mine (type $w)
    i32.const 0
  )

  ;; Reached by a tail call; tail-calls the import.
  (func $tail (param i32) (result i32)
    local.get 0 i32.const 2064 i32.const 1 i32.const 4000
    return_call $fd_write ;; @site fd_write EffectfulSkip
  )

  (func (export "_start")
    ;; Index 0 is fd_write, but any import of type $w in the table could be
    ;; the target.
    i32.const 1 i32.const 2064 i32.const 1 i32.const 4000
    i32.const 0
    call_indirect (type $w) ;; @site indirect:fd_write,fd_read EffectfulSkip
    drop
    i32.const 1 i32.const 2064 i32.const 1 i32.const 4000
    i32.const 2
    call_indirect (type $w) ;; @site indirect:fd_write,fd_read EffectfulSkip
    drop
    i32.const 1 call $tail drop
  )
)
