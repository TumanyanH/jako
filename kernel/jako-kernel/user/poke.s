# SPDX-License-Identifier: GPL-2.0-only
# Assemble: llvm-mc -triple x86_64 -filetype=obj poke.s -o poke.o && llvm-objcopy -O binary --only-section=.text poke.o poke.bin
.intel_syntax noprefix
# poke(addr in rdi): write 0x42 to [rdi], then exit(0).
    mov byte ptr [rdi], 0x42
    xor eax, eax
    xor edi, edi
    syscall
    ud2
