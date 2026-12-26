// The virtual timer (interrupt 27) wakes the core after 50000 ticks, then the firmware (PSCI) powers off.
    .include "start.inc"
    .section .text.start, "ax"
    .global _start
_start:
    adr x0, vectors
    msr vbar_el1, x0
    GIC_ON
    movz x0, #((GICR + 0x10000) >> 16), lsl #16
    mov w1, #(1 << 27)
    str w1, [x0, #0x80]         // group 1
    str w1, [x0, #0x100]        // enabled
    PUTC 'S'
    mov x1, #50000
    msr cntv_tval_el0, x1
    mov x1, #1
    msr cntv_ctl_el0, x1
    msr daifclr, #2
1:  wfi
    b 1b

    .balign 2048
vectors:
    .rept 16
    .balign 128
    b irq
    .endr
irq:
    mrs x0, S3_0_C12_C12_0
    cmp x0, #27
    b.ne bad
    PUTC 'K'
    movz w0, #0x8400, lsl #16   // SYSTEM_OFF
    movk w0, #8
    hvc #0
bad:
    FINISH 2
