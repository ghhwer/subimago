# Several harts at once, in S-mode under the native SBI: hart 0 starts the others with
# HSM hart_start; every hart then bumps an AMO counter, an LR/SC counter and a counter guarded by a
# spinlock (plain load, add, store inside it), and reports in. Hart 0 checks the totals: any lost
# update means the machine's atomics or its memory ordering are broken. Prints "P" or "F".
#include "start.S"
.equ HARTS, 4
.equ N_AMO, 400000
.equ N_LRSC, 300000
.equ N_LOCK, 150000

.section .text.init
.globl _start
_start:
    # a0 = hart id, a1 = opaque (the hart's stack top for secondaries; unused on hart 0)
    bnez a0, secondary
    # start harts 1..HARTS-1 at `secondary`
    li s1, 1
1:  li a7, 0x48534d          # HSM
    li a6, 0                 # hart_start(hartid, start_addr, opaque)
    mv a0, s1
    la a1, secondary
    li a2, 0
    ecall
    bnez a0, bad
    addi s1, s1, 1
    li t0, HARTS
    blt s1, t0, 1b
    li a0, 0
secondary:
    mv s0, a0                # hart id
    la s2, counters
    # ---- AMO counter
    li t0, N_AMO
    li t1, 1
1:  amoadd.w x0, t1, 0(s2)
    addi t0, t0, -1
    bnez t0, 1b
    # ---- LR/SC counter
    li t0, N_LRSC
    addi s3, s2, 4
1:  lr.w t1, 0(s3)
    addi t1, t1, 1
    sc.w t2, t1, 0(s3)
    bnez t2, 1b
    addi t0, t0, -1
    bnez t0, 1b
    # ---- lock-protected plain counter (and one 64-bit LR/SC on a doubleword)
    li t0, N_LOCK
    addi s4, s2, 8           # lock word
    addi s5, s2, 12          # the counter
    li t3, 1
1:  amoswap.w.aq t1, t3, 0(s4)
    bnez t1, 1b
    lw t2, 0(s5)
    addi t2, t2, 1
    sw t2, 0(s5)
    amoswap.w.rl x0, x0, 0(s4)
    addi t0, t0, -1
    bnez t0, 1b
    # ---- report in
    addi t0, s2, 16
    amoadd.w x0, t3, 0(t0)
    bnez s0, park
    # hart 0: wait for all (a lost update in the counter would leave it waiting for ever: give up)
    li t4, 1 << 28
1:  lw t1, 16(s2)
    li t2, HARTS
    beq t1, t2, 2f
    addi t4, t4, -1
    bnez t4, 1b
    j bad
2:
    fence r, r
    lw t1, 0(s2)
    li t2, HARTS * N_AMO
    bne t1, t2, bad
    lw t1, 4(s2)
    li t2, HARTS * N_LRSC
    bne t1, t2, bad
    lw t1, 12(s2)
    li t2, HARTS * N_LOCK
    bne t1, t2, bad
    li a7, 1
    li a0, 'P'
    ecall
    j done
park:
    wfi
    j park
bad:
    li a7, 1
    li a0, 'F'
    ecall
done:
    li a7, 0x53525354
    li a6, 0
    li a0, 0
    li a1, 0
    ecall
1:  j 1b
.section .data
.balign 64
counters: .space 64
