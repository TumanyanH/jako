;; SPDX-License-Identifier: GPL-2.0-only
;; Syscalls behind wrapper functions: arguments reach the site as
;; parameters and are resolved through the call edges, up to the root.
(module
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 1024) "etc/motd")
  (data (i32.const 1040) "etc/hosts")
  (data (i32.const 1060) "tmp/x")
  (data (i32.const 1070) "a/b/c")

  ;; Always read-only: every caller passes constant flags of 0.
  (func $open_ro (param $ptr i32) (param $len i32) (result i32)
    i32.const 3 i32.const 0 local.get $ptr local.get $len
    i32.const 0 i64.const 2 i64.const 0 i32.const 0 i32.const 4000
    call $path_open ;; @site path_open ReadOnly path="etc/motd" path="etc/hosts"
  )

  ;; Two levels of wrapper.
  (func $via (param $ptr i32) (param $len i32)
    local.get $ptr local.get $len call $open_ro drop
  )

  ;; Flags from the caller: one caller passes O_CREAT.
  (func $open_flags (param $ptr i32) (param $len i32) (param $oflags i32) (result i32)
    i32.const 3 i32.const 0 local.get $ptr local.get $len
    local.get $oflags i64.const 2 i64.const 0 i32.const 0 i32.const 4000
    call $path_open ;; @site path_open EffectfulSkip path="etc/motd" path="tmp/x"
  )

  ;; Exported: the host may call it with any flags.
  (func $api (export "open_api") (param $ptr i32) (param $len i32) (param $oflags i32) (result i32)
    i32.const 3 i32.const 0 local.get $ptr local.get $len
    local.get $oflags i64.const 2 i64.const 0 i32.const 0 i32.const 4000
    call $path_open ;; @site path_open EffectfulSkip path="etc/hosts"
  )

  ;; Recursive: resolution is cut off at the depth limit, but the flags
  ;; are constants in the function itself.
  (func $rec (param $n i32)
    local.get $n
    if
      local.get $n i32.const 1 i32.sub call $rec
    end
    i32.const 3 i32.const 0 i32.const 1070 i32.const 5
    i32.const 0 i64.const 2 i64.const 0 i32.const 0 i32.const 4000
    call $path_open ;; @site path_open ReadOnly path="a/b/c"
    drop
  )

  (func (export "_start")
    i32.const 1024 i32.const 8 call $open_ro drop
    i32.const 1040 i32.const 9 call $via
    i32.const 1024 i32.const 8 i32.const 0 call $open_flags drop
    i32.const 1060 i32.const 5 i32.const 1 call $open_flags drop
    i32.const 1040 i32.const 9 i32.const 0 call $api drop
    i32.const 2 call $rec
  )
)
