;; SPDX-License-Identifier: GPL-2.0-only
;; Control flow: joins, loops, branch tables, dead code and an uncalled
;; function.
(module
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "args_sizes_get" (func $args_sizes_get (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 1024) "etc/motd")
  (data (i32.const 1040) "etc/hosts")

  ;; Never called and not exported.
  (func $dead
    i32.const 3 i32.const 0 i32.const 1024 i32.const 8
    i32.const 0 i64.const 2 i64.const 0 i32.const 0 i32.const 4000
    call $path_open ;; @site path_open ReadOnly
    drop
  )

  (func (export "_start") (local $argc i32) (local $ptr i32) (local $f i32) (local $i i32)
    i32.const 4000 i32.const 4004
    call $args_sizes_get ;; @site args_sizes_get ReadOnly
    drop
    i32.const 4000 i32.load local.set $argc
    ;; if/else picks the path: the join loses it; the flags agree. With one
    ;; argument (argc = 1) the program takes the first arm.
    local.get $argc
    if
      i32.const 1024 local.set $ptr
      i32.const 0 local.set $f
    else
      i32.const 1040 local.set $ptr
      i32.const 0 local.set $f
    end
    i32.const 3 i32.const 0 local.get $ptr i32.const 8
    local.get $f i64.const 2 i64.const 0 i32.const 0 i32.const 4000
    call $path_open ;; @site path_open ReadOnly path="etc/motd"
    drop
    ;; A loop rewrites $f. It is always 0, but the analyzer only knows the
    ;; loop writes it.
    i32.const 0 local.set $i
    loop $l
      local.get $i i32.const 0 i32.and local.set $f
      ;; Inside the loop: constant arguments, run three times. The loop
      ;; calls the host, so its header forgets memory: from here on, paths
      ;; in this function are hints (not exact), while constant flags still
      ;; prove ReadOnly.
      i32.const 3 i32.const 0 i32.const 1024 i32.const 8
      i32.const 0 i64.const 2 i64.const 0 i32.const 0 i32.const 4000
      call $path_open ;; @site path_open ReadOnly path="etc/motd"
      drop
      local.get $i i32.const 1 i32.add local.tee $i
      i32.const 3 i32.lt_u br_if $l
    end
    i32.const 3 i32.const 0 i32.const 1040 i32.const 9
    local.get $f i64.const 2 i64.const 0 i32.const 0 i32.const 4000
    call $path_open ;; @site path_open ReadOnly path="etc/hosts"
    drop
    ;; A branch out of a block skips setting O_TRUNC: the join is unknown.
    i32.const 0 local.set $f
    block $b
      local.get $argc br_if $b
      i32.const 8 local.set $f
    end
    i32.const 3 i32.const 0 i32.const 1024 i32.const 8
    local.get $f i64.const 2 i64.const 0 i32.const 0 i32.const 4000
    call $path_open ;; @site path_open EffectfulSkip path="etc/motd"
    drop
    ;; br_table: every target leaves the same constant flags.
    block $x
      block $y
        local.get $argc
        br_table $x $y $x
      end
    end
    i32.const 3 i32.const 0 i32.const 1040 i32.const 9
    i32.const 0 i64.const 2 i64.const 0 i32.const 0 i32.const 4000
    call $path_open ;; @site path_open ReadOnly path="etc/hosts"
    drop
    return
    ;; Dead code after return: still a site.
    i32.const 1 i32.const 0 i32.const 0 i32.const 0
    call $fd_write ;; @site fd_write EffectfulSkip
    drop
  )
)
