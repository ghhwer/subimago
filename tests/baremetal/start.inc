// Shared by the bare-metal programs: the machine's addresses, and how a program ends.
    .equ UART, 0x09000000
    .equ GICD, 0x08000000
    .equ GICR, 0x080a0000
    .equ FINISHER, 0x0b000000

    .macro PUTC c
    mov w10, #\c
    movz x11, #(UART >> 16), lsl #16
    strb w10, [x11]
    .endm

    // Exit code \code (0: passed), through the test finisher.
    .macro FINISH code
    movz x11, #(FINISHER >> 16), lsl #16
    .if \code
    ldr w10, =(\code << 16 | 0x3333)
    .else
    mov w10, #0x5555
    .endif
    str w10, [x11]
9:  b 9b
    .endm

    // Take group 1 interrupts of any priority on this core.
    .macro GIC_ON
    movz x11, #(GICD >> 16), lsl #16
    mov w10, #0x12              // affinity routing, group 1
    str w10, [x11]
    movz x11, #(GICR >> 16), lsl #16
    movk x11, #(GICR & 0xffff)
    str wzr, [x11, #0x14]       // GICR_WAKER: awake
    mov x10, #7
    msr S3_0_C12_C12_5, x10     // ICC_SRE_EL1
    mov x10, #0xff
    msr S3_0_C4_C6_0, x10       // ICC_PMR_EL1
    mov x10, #1
    msr S3_0_C12_C12_7, x10     // ICC_IGRPEN1_EL1
    isb
    .endm
