// External interrupt path: UART receive -> GIC (interrupt 33) -> IRQ -> the handler echoes the byte in upper
// case and ends. The test types "q".
    .include "start.inc"
    .section .text.start, "ax"
    .global _start
_start:
    adr x0, vectors
    msr vbar_el1, x0
    GIC_ON
    movz x0, #(GICD >> 16), lsl #16
    mov w1, #2                  // interrupt 33 is bit 1 of word 1
    str w1, [x0, #0x84]         // group 1
    str w1, [x0, #0x104]        // enabled
    movz x2, #(UART >> 16), lsl #16
    mov w1, #1
    strb w1, [x2, #1]           // IER: data available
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
    mrs x0, S3_0_C12_C12_0      // ICC_IAR1_EL1: which one
    cmp x0, #33
    b.ne bad
    movz x2, #(UART >> 16), lsl #16
    ldrb w1, [x2]               // drops the interrupt
    sub w1, w1, #32
    strb w1, [x2]
    msr S3_0_C12_C12_1, x0      // ICC_EOIR1_EL1
    FINISH 0
bad:
    FINISH 2
