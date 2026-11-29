# SPDX-License-Identifier: GPL-2.0-only
# Assemble: llvm-mc -triple x86_64 -filetype=obj spin.s -o spin.o && llvm-objcopy -O binary --only-section=.text spin.o spin.bin
.intel_syntax noprefix
# spin(count in rdi): report progress every 65536 iterations; exit after
# `count` reports (0 = forever).
    mov r12, rdi
    xor ebx, ebx
1:  inc rbx
    test ebx, 0xFFFF
    jnz 1b
    mov eax, 1          # sys::DEBUG_PROGRESS
    mov rdi, rbx
    syscall
    test r12, r12
    jz 1b
    dec r12
    jnz 1b
    xor eax, eax        # sys::EXIT
    xor edi, edi
    syscall
    ud2
