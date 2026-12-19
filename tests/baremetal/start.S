# Shared bare-metal helpers. Memory map: UART 0x10000000, CLINT 0x2000000,
# PLIC 0xc000000, test finisher 0x100000.
.equ UART,     0x10000000
.equ CLINT,    0x02000000
.equ PLIC,     0x0c000000
.equ FINISHER, 0x00100000

.macro PASS
    li t6, FINISHER
    li t5, 0x5555
    sw t5, 0(t6)
1:  j 1b
.endm

.macro FAIL code
    li t6, FINISHER
    li t5, ((\code << 16) | 0x3333)
    sw t5, 0(t6)
1:  j 1b
.endm

# print the NUL-terminated string at a0
puts:
    li t0, UART
1:  lbu t1, 0(a0)
    beqz t1, 2f
    sb t1, 0(t0)
    addi a0, a0, 1
    j 1b
2:  ret
