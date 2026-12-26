// Prints a line over the UART and ends.
    .include "start.inc"
    .section .text.start, "ax"
    .global _start
_start:
    adr x0, text
    movz x1, #(UART >> 16), lsl #16
1:  ldrb w2, [x0], #1
    cbz w2, 2f
    strb w2, [x1]
    b 1b
2:  FINISH 0
text: .asciz "hello from subimago\n"
