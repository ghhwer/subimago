# M-mode timer interrupt: arm mtimecmp, WFI (the machine fast-forwards time),
# handler prints 'T' and finishes.
#include "start.S"
.section .text.init
.globl _start
_start:
    la t0, handler
    csrw mtvec, t0
    li t0, CLINT + 0x4000   # mtimecmp
    li t1, 50000            # ~5 ms of guest time
    sd t1, 0(t0)
    li t0, 0x80             # MTIE
    csrs mie, t0
    csrsi mstatus, 8        # MIE
    wfi
1:  j 1b
.balign 4
handler:
    csrr t0, mcause
    li t1, (1 << 63) | 7
    bne t0, t1, bad
    li t0, UART
    li t1, 'T'
    sb t1, 0(t0)
    li t0, CLINT + 0x4000
    li t1, -1
    sd t1, 0(t0)            # disarm
    PASS
bad:
    FAIL 1
