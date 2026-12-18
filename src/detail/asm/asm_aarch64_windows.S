.text
.globl prefetch
.align 2
prefetch:
    .seh_proc prefetch
    .seh_endprologue
    prfm pldl1keep, [x0]
    ret
    .seh_endproc

.text
.globl bootstrap_green_task
.align 2
bootstrap_green_task:
    .seh_proc bootstrap_green_task
    .seh_endprologue
    mov x0, x19   // arg0
    mov x1, x20   // arg1
    mov x30, #0   // clear LR
    ret x21
    .seh_endproc

/* Register layout matches Registers in aarch64_windows.rs:
 *    0: x19
 *    8: fp (x29)
 *   16: pc (x30/lr, the resume address)
 *   24: sp
 *   32: x20
 *   40: x21
 *   48: x22
 *   56: x23
 *   64: x24
 *   72: x25
 *   80: x26
 *   88: x27
 *   96: x28
 *  104: padding
 *  112: d8 ... 168: d15
 *  176: TEB StackBase
 *  184: TEB StackLimit
 *  192: TEB DeallocationStack
 */
.text
.globl swap_registers
.align 2
swap_registers:
    .seh_proc swap_registers
    .seh_endprologue

    /* save x19/x29, the resume address and the stack pointer */
    stp x19, x29, [x0, #0]
    str x30, [x0, #16]
    mov x2, sp
    str x2, [x0, #24]

    stp x20, x21, [x0, #32]
    stp x22, x23, [x0, #48]
    stp x24, x25, [x0, #64]
    stp x26, x27, [x0, #80]
    str x28, [x0, #96]

    stp d8,  d9,  [x0, #112]
    stp d10, d11, [x0, #128]
    stp d12, d13, [x0, #144]
    stp d14, d15, [x0, #160]

    /* save the current stack bookkeeping fields from the TEB */
    ldr x9, [x18, #0x08] // StackBase
    str x9, [x0, #176]
    ldr x9, [x18, #0x10] // StackLimit
    str x9, [x0, #184]
    ldr x9, [x18, #0x1478] // DeallocationStack
    str x9, [x0, #192]

    /* load the target context */
    ldp x19, x29, [x1, #0]
    ldr x30, [x1, #16]
    ldr x2, [x1, #24]
    mov sp, x2

    ldp x20, x21, [x1, #32]
    ldp x22, x23, [x1, #48]
    ldp x24, x25, [x1, #64]
    ldp x26, x27, [x1, #80]
    ldr x28, [x1, #96]

    ldp d8,  d9,  [x1, #112]
    ldp d10, d11, [x1, #128]
    ldp d12, d13, [x1, #144]
    ldp d14, d15, [x1, #160]

    /* install the target context's stack bookkeeping in the TEB */
    ldr x9, [x1, #176] // StackBase
    str x9, [x18, #0x08]
    ldr x9, [x1, #184] // StackLimit
    str x9, [x18, #0x10]
    ldr x9, [x1, #192] // DeallocationStack
    str x9, [x18, #0x1478]

    br x30
    .seh_endproc

/* int call_on_stack(void *new_sp, int (*f)(void *), void *arg)
 *
 * Calls f(arg) with sp switched to new_sp, then restores the caller's stack
 * and returns f's result. x19 and x30 are saved on the old stack.
 */
.text
.globl call_on_stack
.align 2
call_on_stack:
    .seh_proc call_on_stack
    .seh_endprologue
    stp x19, x30, [sp, #-16]!
    mov x19, sp
    mov x9, x1
    mov x10, x0
    mov x0, x2
    mov sp, x10
    blr x9
    mov sp, x19
    ldp x19, x30, [sp], #16
    ret
    .seh_endproc
