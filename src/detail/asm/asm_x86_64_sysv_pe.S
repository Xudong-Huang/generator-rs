.file	"asm_x86_64_sysv_pe.S"
.text
.p2align 4,,15
.globl	prefetch_asm
.def	prefetch_asm;	.scl	2;	.type	32;	.endef
.seh_proc	prefetch_asm
prefetch_asm:
.seh_endprologue
    prefetcht2 [rdi]
    ret
.seh_endproc

.section .drectve
.ascii " -export:\"prefetch_asm\""

.text
.p2align 4,,15
.globl	bootstrap_green_task
.def	bootstrap_green_task;	.scl	2;	.type	32;	.endef
.seh_proc	bootstrap_green_task
bootstrap_green_task:
.seh_endprologue
    mov rdi, r12     /* setup the function arg */
    mov rsi, r13     /* setup the function arg */
    and rsp, -16     /* align the stack pointer */
    mov [rsp], r14   /* this is the new return adrress */
    ret
.seh_endproc

.section .drectve
.ascii " -export:\"bootstrap_green_task\""

/* Register layout matches Registers in x86_64_windows.rs:
 *   0*8: rbx
 *   1*8: rbp
 *   2*8: pc (resume address)
 *   3*8: sp
 *   4*8: r12
 *   5*8: r13
 *   6*8: r14
 *   7*8: r15
 *   8*8: TEB StackBase
 *   9*8: TEB StackLimit
 *  10*8: TEB DeallocationStack
 */
.text
.p2align 4,,15
.globl	swap_registers
.def	swap_registers;	.scl	2;	.type	32;	.endef
.seh_proc	swap_registers
swap_registers:
.seh_endprologue
    /* save rbx/rbp and the remaining callee-saved registers, the resume
     * address and the stack pointer */
    mov [rdi + 0*8], rbx
    mov [rdi + 1*8], rbp
    mov rax, [rsp]         /* return address pushed by the call */
    mov [rdi + 2*8], rax
    lea rax, [rsp + 8]     /* stack pointer as it will be after the return */
    mov [rdi + 3*8], rax
    mov [rdi + 4*8], r12
    mov [rdi + 5*8], r13
    mov [rdi + 6*8], r14
    mov [rdi + 7*8], r15

    /* save the current stack bookkeeping fields from the TEB */
    mov r10, gs:[0x30]
    mov rax, [r10 + 0x08]
    mov [rdi + 8*8], rax
    mov rax, [r10 + 0x10]
    mov [rdi + 9*8], rax
    mov rax, [r10 + 0x1478]
    mov [rdi + 10*8], rax

    /* install the target context's stack bookkeeping in the TEB */
    mov rax, [rsi + 8*8]
    mov [r10 + 0x08], rax
    mov rax, [rsi + 9*8]
    mov [r10 + 0x10], rax
    mov rax, [rsi + 10*8]
    mov [r10 + 0x1478], rax

    /* load the target context */
    mov rbx, [rsi + 0*8]
    mov rbp, [rsi + 1*8]
    mov r12, [rsi + 4*8]
    mov r13, [rsi + 5*8]
    mov r14, [rsi + 6*8]
    mov r15, [rsi + 7*8]
    mov rsp, [rsi + 3*8]
    jmp qword ptr [rsi + 2*8]
.seh_endproc

.section .drectve
.ascii " -export:\"swap_registers\""
.text

/* int call_on_stack(void *new_sp, int (*f)(void *), void *arg)
 *
 * Calls f(arg) with the stack pointer switched to new_sp, then restores the
 * caller's stack and returns f's result. The saved stack pointer lives in the
 * 16 bytes above the shadow space so no nonvolatile register is needed.
 * new_sp must be 16-byte aligned and below the mapped region's top.
 */
.text
.p2align 4,,15
.globl	call_on_stack
.def	call_on_stack;	.scl	2;	.type	32;	.endef
.seh_proc call_on_stack
call_on_stack:
.seh_endprologue
    mov r9, rsp
    mov rsp, rcx
    sub rsp, 48
    mov [rsp + 32], r9
    mov rcx, r8
    call rdx
    mov rsp, [rsp + 32]
    ret
.seh_endproc
