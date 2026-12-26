// Start of the self-checking C programs: MMU and caches on with a flat map (as compiled code expects of
// memory), FP on, then main. Any exception ends the run as a failure.
    .section .text.start, "ax"
    .global _start
_start:
    adr x0, vectors
    msr vbar_el1, x0
    mov x0, #(3 << 20)
    msr cpacr_el1, x0
    // One 1 GiB block at 0 (devices) and one at 0x40000000 (RAM).
    adrp x0, l1
    mov x1, #0x401
    str x1, [x0]
    movz x1, #0x4000, lsl #16
    movk x1, #0x701
    str x1, [x0, #8]
    ldr x1, =(25 | 25 << 16 | 1 << 23)
    msr tcr_el1, x1
    mov x1, #0xff
    msr mair_el1, x1
    msr ttbr0_el1, x0
    isb
    mrs x1, sctlr_el1
    orr x1, x1, #1
    msr sctlr_el1, x1
    isb
    ldr x0, =stack_top
    mov sp, x0
    mov x29, #0
    mov x30, #0
    mov w0, #1
    ldr x1, =argv
    mov x2, #0
    bl main
    b exit
    .global exit
exit:
    movz x1, #0x0b00, lsl #16
    mov w2, #0x5555
    cbz w0, 1f
    and w0, w0, #0xff
    lsl w0, w0, #16
    mov w2, #0x3333
    orr w2, w2, w0
1:  str w2, [x1]
2:  wfi
    b 2b

    .balign 2048
vectors:
    .rept 16
    .balign 128
    b fault
    .endr
fault:
    mrs x0, esr_el1
    mrs x1, elr_el1
    mrs x2, far_el1
    ldr x3, =stack_top
    mov sp, x3
    bl report_fault
    mov w0, #99
    b exit
    .data
    .balign 8
name: .asciz "test"
    .balign 8
argv: .quad name, 0
    .bss
    .balign 4096
l1: .skip 4096
