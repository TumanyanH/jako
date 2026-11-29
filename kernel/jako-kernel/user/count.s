# SPDX-License-Identifier: GPL-2.0-only
# Assemble: llvm-mc -triple x86_64 -filetype=obj count.s -o count.o && llvm-objcopy -O binary --only-section=.text count.o count.bin
.intel_syntax noprefix
# count(addr in rdi): increment the u64 at [rdi] forever. Never yields.
1:
    inc qword ptr [rdi]
    jmp 1b
