# External interrupt path: UART RX -> PLIC (source 10) -> MEIP -> handler echoes
# the received byte back (uppercased) and finishes. The harness injects "q".
#include "start.S"
.section .text.init
.globl _start
_start:
    la t0, handler
    csrw mtvec, t0
    li t0, PLIC
    li t1, 1
    sw t1, 40(t0)           # priority[10] = 1
    li t1, (1 << 10)
    li t2, 0x2000
    add t2, t2, t0
    sw t1, 0(t2)            # enable src 10 for context 0 (M)
    li t2, 0x200000
    add t2, t2, t0
    sw zero, 0(t2)          # threshold 0
    li t0, UART
    li t1, 1
    sb t1, 1(t0)            # IER: receive data available
    li t0, 0x800            # MEIE
    csrs mie, t0
    csrsi mstatus, 8
1:  wfi
    j 1b
.balign 4
handler:
    csrr t0, mcause
    li t1, (1 << 63) | 11
    bne t0, t1, bad
    li t0, PLIC
    li t2, 0x200000
    add t2, t2, t0
    lw t3, 4(t2)            # claim
    li t4, 10
    bne t3, t4, bad
    li t0, UART
    lbu t1, 0(t0)           # read the byte (drops the RX interrupt)
    addi t1, t1, -32        # to upper case
    sb t1, 0(t0)
    sw t3, 4(t2)            # complete
    PASS
bad:
    FAIL 2
