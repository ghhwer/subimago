# S-mode program using the native SBI: console write, set_timer + wfi, shutdown.
# Entered in S-mode (the harness sets it up), so no M-mode setup here.
#include "start.S"
.section .text.init
.globl _start
_start:
    # probe base extension -> impl id nonzero, error 0
    li a7, 0x10
    li a6, 1
    ecall
    bnez a0, bad
    beqz a1, bad
    # legacy putchar 'S'
    li a7, 1
    li a0, 'S'
    ecall
    # TIME set_timer(now + 20000) then wait for the supervisor timer interrupt
    la t0, handler
    csrw stvec, t0
    li t0, 0x20             # STIE
    csrs sie, t0
    csrsi sstatus, 2        # SIE
    rdtime t1
    li t2, 20000
    add a0, t1, t2
    li a7, 0x54494D45
    li a6, 0
    ecall
1:  wfi
    j 1b
.balign 4
handler:
    csrr t0, scause
    li t1, (1 << 63) | 5
    bne t0, t1, bad
    li a7, 1
    li a0, 'K'
    ecall
    # SRST shutdown
    li a7, 0x53525354
    li a6, 0
    li a0, 0
    li a1, 0
    ecall
1:  j 1b
bad:
    li a7, 0x53525354
    li a6, 0
    li a0, 0
    li a1, 1                # reason: system failure
    ecall
