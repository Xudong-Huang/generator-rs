.file	"asm_x86_pe.S"

/* 32 bit COFF decorates cdecl symbols with a leading underscore */
.text
.p2align 4,,15
.globl	_prefetch_asm
_prefetch_asm:
    mov eax, [esp + 4]
    prefetcht2 [eax]
    ret

.text
.p2align 4,,15
.globl	_bootstrap_green_task
_bootstrap_green_task:
    /* The i386 ABI passes the arguments on the stack, so unlike x86_64 we
       have to build the frame of the init fn here. It expects esp + 4 to be
       16 byte aligned on entry, that is esp % 16 == 12. */
    and esp, -16                 /* esp % 16 == 0 */
    lea esp, [esp - 24]
    mov [esp + 8], ebx           /* first argument */
    mov [esp + 12], esi          /* second argument */
    mov dword ptr [esp + 4], 0   /* the init fn never returns, no return address */
    mov [esp], edi               /* the ret below jumps here */
    ret

.text
.p2align 4,,15
.globl	_swap_registers
_swap_registers:
    /* read both arguments before esp is switched over */
    mov eax, [esp + 4]  /* out_regs */
    mov edx, [esp + 8]  /* in_regs */

    mov [eax + 0*4], ebx
    mov [eax + 1*4], esp
    mov [eax + 2*4], ebp
    mov [eax + 3*4], esi
    mov [eax + 4*4], edi

    /* save the thread information block fields that describe the stack */
    mov ecx, fs:[0x00]  /* current SEH chain */
    mov [eax + 5*4], ecx
    mov ecx, fs:[0x04]  /* current stack base */
    mov [eax + 6*4], ecx
    mov ecx, fs:[0x08]  /* current stack limit */
    mov [eax + 7*4], ecx
    mov ecx, fs:[0x0E0C] /* current deallocation stack */
    mov [eax + 8*4], ecx

    mov ebx, [edx + 0*4]
    mov esp, [edx + 1*4]
    mov ebp, [edx + 2*4]
    mov esi, [edx + 3*4]
    mov edi, [edx + 4*4]

    mov ecx, [edx + 8*4] /* restore deallocation stack */
    mov fs:[0x0E0C], ecx
    mov ecx, [edx + 7*4] /* restore stack limit */
    mov fs:[0x08], ecx
    mov ecx, [edx + 6*4] /* restore stack base */
    mov fs:[0x04], ecx
    mov ecx, [edx + 5*4] /* restore SEH chain */
    mov fs:[0x00], ecx

    /* the saved esp points at the return address, the caller pops the
       arguments itself */
    pop ecx
    jmp ecx

.text
.p2align 4,,15
.globl	_seh_resume_trampoline
_seh_resume_trampoline:
    /* Entered from a modified exception context: eax is the exception chain
       to install, edx is the resume address. The exception handler's own
       epilogue restores the chain it saw on entry, so the chain of the
       context being resumed has to be installed here, after that epilogue
       ran. */
    mov fs:[0x00], eax
    jmp edx

/* int call_on_stack(void *new_sp, int (*f)(void *), void *arg)
 *
 * cdecl: new_sp at [esp + 4], f at [esp + 8], arg at [esp + 12]. Calls
 * f(arg) with esp switched to new_sp, then restores the caller's stack and
 * returns f's result.
 */
.text
.p2align 4,,15
.globl	_call_on_stack
_call_on_stack:
    push esi
    mov esi, esp
    mov eax, [esp + 16]   /* arg */
    mov edx, [esp + 12]   /* f */
    mov ecx, [esp + 8]    /* new_sp */
    mov esp, ecx
    and esp, -16
    sub esp, 12
    push eax
    call edx
    mov esp, esi
    pop esi
    ret
