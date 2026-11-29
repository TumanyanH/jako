# SPDX-License-Identifier: GPL-2.0-only
# Assemble: llvm-mc -triple x86_64 -filetype=obj sysprobe.s -o sysprobe.o && llvm-objcopy -O binary --only-section=.text sysprobe.o sysprobe.bin
.intel_syntax noprefix
# sysprobe(handle in rdi, ptr in rsi): write(handle, ptr, 1), then
# exit(-result), so the exit code is the errno (or a huge value on success).
    mov eax, 3          # sys::WRITE
    mov edx, 1
    syscall
    neg rax
    mov rdi, rax
    xor eax, eax        # sys::EXIT
    syscall
    ud2
