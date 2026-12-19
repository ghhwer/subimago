#include "start.S"
.section .text.init
.globl _start
_start:
    la a0, msg
    call puts
    PASS
msg: .asciz "hello from subimago\n"
