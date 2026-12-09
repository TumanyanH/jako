;; SPDX-License-Identifier: GPL-2.0-only
;; @norun: imports from a non-WASI module, and uses exception handling.
;;
;; The interpreter does not model exceptions, so it stops tracking values
;; in `$throws`. Sites there are still found and stay conservative. An
;; import from an unknown module is always EffectfulSkip.
(module
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sched_yield" (func $sched_yield (result i32)))
  (import "env" "custom" (func $custom (param i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 1024) "etc/motd")
  (tag $e)

  (func $throws
    ;; Before the try_table: still interpreted.
    i32.const 3 i32.const 0 i32.const 1024 i32.const 8
    i32.const 0 i64.const 2 i64.const 0 i32.const 0 i32.const 4000
    call $path_open ;; @site path_open ReadOnly path="etc/motd"
    drop
    block $h
      try_table (catch $e $h)
        call $sched_yield ;; @site sched_yield Pure
        drop
        throw $e
      end
    end
    ;; After the try_table: the interpreter has bailed.
    i32.const 3 i32.const 0 i32.const 1024 i32.const 8
    i32.const 0 i64.const 2 i64.const 0 i32.const 0 i32.const 4000
    call $path_open ;; @site path_open ReadOnly path="etc/motd"
    drop
  )

  (func (export "_start")
    call $throws
    i32.const 7
    call $custom ;; @site custom EffectfulSkip
    drop
  )
)
