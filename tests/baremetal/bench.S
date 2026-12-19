# Pure ALU/branch loop: 4 instructions x 50M iterations = 200M instructions.
#include "start.S"
.section .text.init
.globl _start
_start:
    li t0, 50000000
1:  addi t0, t0, -1
    add t1, t1, t0
    xor t2, t1, t0
    bnez t0, 1b
    PASS
