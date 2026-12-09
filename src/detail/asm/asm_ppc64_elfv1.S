// PowerPC64 big-endian (ELFv1 ABI) context switching.
//
// Big-endian glibc Linux uses the ELFv1 ABI, in which a function symbol names a
// descriptor in `.opd` (entry point, TOC base, environment pointer) and calls
// reach the code through that descriptor. `global_asm!` passes the text
// straight to LLVM's integrated assembler, which does not add descriptors for
// hand-written functions the way the compiler does, so each global function
// below gets an explicit descriptor.
//
// Register names use the assembler-native `%rN`/`%fN`/`%vN` syntax because
// `global_asm!` does not run a C preprocessor.

.section .opd,"aw",@progbits
.globl prefetch
.type prefetch,@function
.p2align 3
prefetch:
    .quad .Lprefetch
    .quad .TOC.@tocbase
    .quad 0

.text
.p2align 4
.Lprefetch:
    // NOTE: dcbt prefetches data, not instructions!
    dcbt 0, %r3
    blr
.size prefetch, . - .Lprefetch


.section .opd,"aw",@progbits
.globl bootstrap_green_task
.type bootstrap_green_task,@function
.p2align 3
bootstrap_green_task:
    .quad .Lbootstrap_green_task
    .quad .TOC.@tocbase
    .quad 0

.text
.p2align 4
.Lbootstrap_green_task:
    // setting parameters from loaded non-volatile regs
    mr %r3, %r14
    mr %r4, %r15

    // %r16 holds the address of the target function's descriptor:
    // 0(%r16) is its entry point, 8(%r16) its TOC base. Jumping into the
    // descriptor itself would execute its data, so entry and TOC are loaded
    // the same way an indirect call through a function pointer does.
    ld %r2, 8(%r16)
    ld %r12, 0(%r16)
    mtctr %r12
    bctr
.size bootstrap_green_task, . - .Lbootstrap_green_task


.section .opd,"aw",@progbits
.globl swap_registers
.type swap_registers,@function
.p2align 3
swap_registers:
    .quad .Lswap_registers
    .quad .TOC.@tocbase
    .quad 0

.text
.p2align 4
.Lswap_registers:
    // save non-volatile registers to the buffer in Registers (%r3)
    // load non-volatile registers from new context buffer given via %r4

    // save link & control registers
    mflr %r0
    std %r0,0(%r3)
    std %r0, 2*8(%r1)
    mfcr %r0
    std %r0,1*8(%r3)


    // non-volatile registers: %r1 (fp), %r2 (toc), %r13, %r14-%r31, %f14-%f31, %v20-%v31, vrsave,
    // arguments passed in %r3-%r10, stack
    // => previous reg list (%r3), new reg list (%r4)

    // saving non-volatile gprs:
    std %r1,   2*8(%r3) // stack pointer
    std %r2,   3*8(%r3) // TOC pointer
    std %r12, 4*8(%r3)  // gloabl entrypoint address (GEP)
    std %r14,  5*8(%r3) // local vars
    std %r15,  6*8(%r3)
    std %r16,  7*8(%r3)
    std %r17,  8*8(%r3)
    std %r18, 9*8(%r3)
    std %r19, 10*8(%r3)
    std %r20, 11*8(%r3)
    std %r21, 12*8(%r3)
    std %r22, 13*8(%r3)
    std %r23, 14*8(%r3)
    std %r24, 15*8(%r3)
    std %r25, 16*8(%r3)
    std %r26, 17*8(%r3)
    std %r27, 18*8(%r3)
    std %r28, 19*8(%r3)
    std %r29, 20*8(%r3)
    std %r30, 21*8(%r3)
    std %r31, 22*8(%r3) // end local vars

    // save non-volatile floating point registers
    addi %r3, %r3, 32*8  // start of fp array
    stfd %f14,  0*8(%r3) // local vars (floating point)
    stfd %f15,  1*8(%r3)
    stfd %f16,  2*8(%r3)
    stfd %f17,  3*8(%r3)
    stfd %f18,  4*8(%r3)
    stfd %f19,  5*8(%r3)
    stfd %f20,  6*8(%r3)
    stfd %f21,  7*8(%r3)
    stfd %f22,  8*8(%r3)
    stfd %f23,  9*8(%r3)
    stfd %f24, 10*8(%r3)
    stfd %f25, 11*8(%r3)
    stfd %f26, 12*8(%r3)
    stfd %f27, 13*8(%r3)
    stfd %f28, 14*8(%r3)
    stfd %f29, 15*8(%r3)
    stfd %f30, 16*8(%r3)
    stfd %f31, 17*8(%r3) // end local  vars (fp)

    // and finally the vector registers
    addi %r3, %r3, 18*8 // start of vr area
    li %r6, 0

    stvx %v20, %r3, %r6 // start of vr saving
    addi %r6, %r6, 16
    stvx %v21, %r3, %r6
    addi %r6, %r6, 16
    stvx %v22, %r3, %r6
    addi %r6, %r6, 16
    stvx %v23, %r3, %r6
    addi %r6, %r6, 16
    stvx %v24, %r3, %r6
    addi %r6, %r6, 16
    stvx %v25, %r3, %r6
    addi %r6, %r6, 16
    stvx %v26, %r3, %r6
    addi %r6, %r6, 16
    stvx %v27, %r3, %r6
    addi %r6, %r6, 16
    stvx %v28, %r3, %r6
    addi %r6, %r6, 16
    stvx %v29, %r3, %r6
    addi %r6, %r6, 16
    stvx %v30, %r3, %r6
    addi %r6, %r6, 16
    stvx %v31, %r3, %r6 // end of vr saving

    // begin restoration

    // restore floating point registers
    mr %r5, %r4
    addi %r4, %r4, 32*8  // start of fp array
    lfd %f14,  0*8(%r4) // start of fp restore
    lfd %f15,  1*8(%r4)
    lfd %f16,  2*8(%r4)
    lfd %f17,  3*8(%r4)
    lfd %f18,  4*8(%r4)
    lfd %f19,  5*8(%r4)
    lfd %f20,  6*8(%r4)
    lfd %f21,  7*8(%r4)
    lfd %f22,  8*8(%r4)
    lfd %f23,  9*8(%r4)
    lfd %f24, 10*8(%r4)
    lfd %f25, 11*8(%r4)
    lfd %f26, 12*8(%r4)
    lfd %f27, 13*8(%r4)
    lfd %f28, 14*8(%r4)
    lfd %f29, 15*8(%r4)
    lfd %f30, 16*8(%r4)
    lfd %f31, 17*8(%r4) // end of fp restore

    // restore vector registers
    addi %r4, %r4, 18*8 // start of vr array
    li %r6, 0

    lvx %v20, %r4, %r6 // start of vr restore
    addi %r6, %r6, 16
    lvx %v21, %r4, %r6
    addi %r6, %r6, 16
    lvx %v22, %r4, %r6
    addi %r6, %r6, 16
    lvx %v23, %r4, %r6
    addi %r6, %r6, 16
    lvx %v24, %r4, %r6
    addi %r6, %r6, 16
    lvx %v25, %r4, %r6
    addi %r6, %r6, 16
    lvx %v26, %r4, %r6
    addi %r6, %r6, 16
    lvx %v27, %r4, %r6
    addi %r6, %r6, 16
    lvx %v28, %r4, %r6
    addi %r6, %r6, 16
    lvx %v29, %r4, %r6
    addi %r6, %r6, 16
    lvx %v30, %r4, %r6
    addi %r6, %r6, 16
    lvx %v31, %r4, %r6 // end of vr restore

    // restore gpr registers
    mr %r4, %r5
    ld %r1,   2*8(%r4) // start of gpr restore
    ld %r2,   3*8(%r4)
    ld %r12, 4*8(%r4)
    ld %r14,  5*8(%r4)
    ld %r15,  6*8(%r4)
    ld %r16,  7*8(%r4)
    ld %r17,  8*8(%r4)
    ld %r18, 9*8(%r4)
    ld %r19, 10*8(%r4)
    ld %r20, 11*8(%r4)
    ld %r21, 12*8(%r4)
    ld %r22, 13*8(%r4)
    ld %r23, 14*8(%r4)
    ld %r24, 15*8(%r4)
    ld %r25, 16*8(%r4)
    ld %r26, 17*8(%r4)
    ld %r27, 18*8(%r4)
    ld %r28, 19*8(%r4)
    ld %r29, 20*8(%r4)
    ld %r30, 21*8(%r4)
    ld %r31, 22*8(%r4) // end of gpr restore

    // restore/load lr and ctr registers
    ld %r0, 8(%r4)
    mtcr %r0
    ld %r0, 0(%r4) // new link register
    mtlr %r0

    blr
.size swap_registers, . - .Lswap_registers

/* Mark that we don't need executable stack. */
.section .note.GNU-stack,"",%progbits
