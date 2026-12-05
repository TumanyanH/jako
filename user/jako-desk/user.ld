/* SPDX-License-Identifier: GPL-2.0-only */
/* Static user-space executable layout for native Jako programs (x86_64). */
OUTPUT_FORMAT(elf64-x86-64)
ENTRY(_start)

PHDRS
{
    text    PT_LOAD FLAGS(5);   /* R X */
    rodata  PT_LOAD FLAGS(4);   /* R   */
    data    PT_LOAD FLAGS(6);   /* R W */
    note    PT_NOTE FLAGS(4);   /* the Jako brand (ADR-0034) */
}

SECTIONS
{
    . = 0x400000;

    .text : { *(.text .text.*) } :text

    . = ALIGN(4096);
    .rodata : { *(.rodata .rodata.*) } :rodata

    /* Brands the file as a native Jako program; unbranded ELFs run under
       the Linux personality. Note: namesz 5, descsz 4, type 1, "Jako\0",
       desc = ABI version 1. */
    .note.jako : ALIGN(4) {
        LONG(5) LONG(4) LONG(1)
        BYTE(0x4A) BYTE(0x61) BYTE(0x6B) BYTE(0x6F) BYTE(0) BYTE(0) BYTE(0) BYTE(0)
        LONG(1)
    } :rodata :note

    . = ALIGN(4096);
    .data : { *(.data .data.*) *(.got .got.*) } :data
    .bss : { *(.bss .bss.*) *(COMMON) } :data

    /DISCARD/ : { *(.eh_frame*) *(.note .note.*) *(.comment) }
}
