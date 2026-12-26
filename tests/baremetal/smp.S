// Four cores add to the same counters: with exclusives, with LSE atomics, and under a lock that guards plain
// loads and stores. A lost update shows in the totals. Prints P.
    .include "start.inc"
    .arch armv8-a+lse
    .equ N, 20000
    .section .text.start, "ax"
    .global _start
_start:
    mov x19, #1
1:  movz w0, #0xc400, lsl #16   // CPU_ON
    movk w0, #3
    mov x1, x19
    adr x2, work
    mov x3, #0
    hvc #0
    cbnz x0, bad
    add x19, x19, #1
    cmp x19, #4
    b.ne 1b
    bl work_once
    adrp x0, counters
2:  ldar w1, [x0]               // wait for the others
    cmp w1, #4
    b.ne 2b
    ldr x2, =(4 * N)
    ldr x1, [x0, #64]
    cmp x1, x2
    b.ne bad
    ldr x1, [x0, #128]
    cmp x1, x2
    b.ne bad
    ldp x1, x3, [x0, #256]
    cmp x1, x2
    b.ne bad
    cmp x3, x2
    b.ne bad
    PUTC 'P'
    FINISH 0
bad:
    FINISH 3

work:
    bl work_once
3:  wfi
    b 3b

work_once:
    adrp x0, counters
    add x4, x0, #64
    add x5, x0, #128
    add x6, x0, #192
    add x7, x0, #256
    mov x8, #1
    ldr w9, =N
4:  ldxr x1, [x4]               // exclusives
    add x1, x1, #1
    stxr w2, x1, [x4]
    cbnz w2, 4b
    ldadd x8, xzr, [x5]         // LSE
5:  ldaxr w1, [x6]              // take the lock
    cbnz w1, 5b
    stxr w2, w8, [x6]
    cbnz w2, 5b
    ldp x1, x2, [x7]
    add x1, x1, #1
    add x2, x2, #1
    stp x1, x2, [x7]
    stlr wzr, [x6]
    subs w9, w9, #1
    b.ne 4b
    ldaddal w8, w1, [x0]        // done
    ret

    .bss
    .balign 4096
counters: .skip 4096
