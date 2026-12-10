.text
.globl prefetch
.type prefetch,@function
.align 2
prefetch:
    prfm pldl1keep, [x0]
    ret
.size prefetch,.-prefetch

.text
.globl bootstrap_green_task
.type bootstrap_green_task,@function
.align 2
bootstrap_green_task:
    mov x0, x19   // arg0
    mov x1, x20   // arg1
    mov x30, #0   // clear LR
    ret x21
.size bootstrap_green_task,.-bootstrap_green_task

.text
.globl swap_registers
.type swap_registers,@function
.align 2
swap_registers:
    stp x19, x29, [x0, #0]

    mov x2, sp
    stp x30, x2, [x0, #16]

    stp x20, x21, [x0, #32]
    stp x22, x23, [x0, #48]
    stp x24, x25, [x0, #64]
    stp x26, x27, [x0, #80]
    str x28, [x0, #96]

    stp d8,  d9,  [x0, #112]
    stp d10, d11, [x0, #128]
    stp d12, d13, [x0, #144]
    stp d14, d15, [x0, #160]

    ldp x19, x29, [x1, #0]
    ldp x20, x21, [x1, #32]
    ldp x22, x23, [x1, #48]
    ldp x24, x25, [x1, #64]
    ldp x26, x27, [x1, #80]
    ldr x28, [x1, #96]

    ldr x2, [x1, #24]
    ldr x30, [x1, #16]
    mov sp, x2

    ldp d8,  d9,  [x1, #112]
    ldp d10, d11, [x1, #128]
    ldp d12, d13, [x1, #144]
    ldp d14, d15, [x1, #160]

    br x30
.size swap_registers,.-swap_registers

/* Mark that we don't need executable stack. */
.section .note.GNU-stack,"",%progbits
