// PowerPC (32-bit big-endian, SysV ELF ABI) context switching.
//
// Callee-saved state: the general purpose registers %r14-%r31, the floating
// point registers %f14-%f31, the condition register, the link register and
// the stack pointer. %r2 is the thread pointer reserved by the ABI, and
// %r13 the small data area pointer; both belong to the thread rather than to
// the context, so they are left untouched (that also keeps TLS working when
// a generator is resumed on another thread).
//
// `Registers` layout:
//   0:    lr
//   1:    cr
//   2:    r1 (stack pointer)
//   3-20: r14-r31
// The 18 non-volatile floating point registers %f14-%f31 start at offset
// 88 (the compiler pads the 21 words before them to an 8-byte boundary).
//
// `global_asm!` does not run a C preprocessor, so register names use the
// assembler-native `%rN`/`%fN` syntax.

.text
.globl prefetch
.type prefetch,@function
.p2align 2
prefetch:
    // NOTE: dcbt prefetches data, not instructions!
    dcbt 0, %r3
    blr
.size prefetch, . - prefetch


.text
.globl bootstrap_green_task
.type bootstrap_green_task,@function
.p2align 2
bootstrap_green_task:
    // setting parameters from loaded non-volatile regs
    mr %r3, %r14
    mr %r4, %r15
    mtctr %r16
    bctr
.size bootstrap_green_task, . - bootstrap_green_task


.text
.globl swap_registers
.type swap_registers,@function
.p2align 2
swap_registers:
    // save non-volatile registers to the buffer in Registers (%r3)
    // load non-volatile registers from new context buffer given via %r4

    // save link & control registers
    mflr %r0
    stw %r0, 0(%r3)
    stw %r0, 4(%r1)
    mfcr %r0
    stw %r0, 4(%r3)

    // saving non-volatile gprs:
    stw %r1,  8(%r3)  // stack pointer
    stw %r14, 12(%r3) // local vars
    stw %r15, 16(%r3)
    stw %r16, 20(%r3)
    stw %r17, 24(%r3)
    stw %r18, 28(%r3)
    stw %r19, 32(%r3)
    stw %r20, 36(%r3)
    stw %r21, 40(%r3)
    stw %r22, 44(%r3)
    stw %r23, 48(%r3)
    stw %r24, 52(%r3)
    stw %r25, 56(%r3)
    stw %r26, 60(%r3)
    stw %r27, 64(%r3)
    stw %r28, 68(%r3)
    stw %r29, 72(%r3)
    stw %r30, 76(%r3)
    stw %r31, 80(%r3) // end local vars

    // save non-volatile floating point registers
    stfd %f14,  88(%r3)
    stfd %f15,  96(%r3)
    stfd %f16, 104(%r3)
    stfd %f17, 112(%r3)
    stfd %f18, 120(%r3)
    stfd %f19, 128(%r3)
    stfd %f20, 136(%r3)
    stfd %f21, 144(%r3)
    stfd %f22, 152(%r3)
    stfd %f23, 160(%r3)
    stfd %f24, 168(%r3)
    stfd %f25, 176(%r3)
    stfd %f26, 184(%r3)
    stfd %f27, 192(%r3)
    stfd %f28, 200(%r3)
    stfd %f29, 208(%r3)
    stfd %f30, 216(%r3)
    stfd %f31, 224(%r3) // end local vars (fp)

    // begin restoration

    // restore floating point registers
    lfd %f14,  88(%r4)
    lfd %f15,  96(%r4)
    lfd %f16, 104(%r4)
    lfd %f17, 112(%r4)
    lfd %f18, 120(%r4)
    lfd %f19, 128(%r4)
    lfd %f20, 136(%r4)
    lfd %f21, 144(%r4)
    lfd %f22, 152(%r4)
    lfd %f23, 160(%r4)
    lfd %f24, 168(%r4)
    lfd %f25, 176(%r4)
    lfd %f26, 184(%r4)
    lfd %f27, 192(%r4)
    lfd %f28, 200(%r4)
    lfd %f29, 208(%r4)
    lfd %f30, 216(%r4)
    lfd %f31, 224(%r4) // end of fp restore

    // restore gpr registers; %r4 stays a valid base register because it is
    // outside of the restored %r14-%r31 range
    lwz %r1,  8(%r4)  // start of gpr restore
    lwz %r14, 12(%r4)
    lwz %r15, 16(%r4)
    lwz %r16, 20(%r4)
    lwz %r17, 24(%r4)
    lwz %r18, 28(%r4)
    lwz %r19, 32(%r4)
    lwz %r20, 36(%r4)
    lwz %r21, 40(%r4)
    lwz %r22, 44(%r4)
    lwz %r23, 48(%r4)
    lwz %r24, 52(%r4)
    lwz %r25, 56(%r4)
    lwz %r26, 60(%r4)
    lwz %r27, 64(%r4)
    lwz %r28, 68(%r4)
    lwz %r29, 72(%r4)
    lwz %r30, 76(%r4)
    lwz %r31, 80(%r4) // end of gpr restore

    // restore/load the condition and link registers
    lwz %r0, 4(%r4)
    mtcr %r0
    lwz %r0, 0(%r4) // new link register
    mtlr %r0

    blr
.size swap_registers, . - swap_registers

/* Mark that we don't need executable stack. */
.section .note.GNU-stack,"",%progbits
