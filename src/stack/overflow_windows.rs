// windows-bindgen 0.103 no longer re-exports the ARM64 context struct as `CONTEXT`.
#[cfg(target_arch = "aarch64")]
use super::windows_bindings::ARM64_NT_CONTEXT as CONTEXT;
#[cfg(not(target_arch = "aarch64"))]
use super::windows_bindings::CONTEXT;
#[cfg(target_arch = "x86")]
use crate::detail::seh_resume_trampoline;

use super::windows_bindings::{
    AddVectoredExceptionHandler, GetStdHandle, WriteFile, EXCEPTION_ACCESS_VIOLATION,
    EXCEPTION_POINTERS, EXCEPTION_STACK_OVERFLOW, STD_ERROR_HANDLE,
};
use crate::rt::{guard, Context, ContextStack};

use std::sync::Once;

unsafe extern "system" fn vectored_handler(exception_info: *mut EXCEPTION_POINTERS) -> i32 {
    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
    const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;

    let info = &*exception_info;
    let rec = &(*info.ExceptionRecord);
    let context = &mut (*info.ContextRecord);

    #[cfg(target_arch = "x86")]
    let fault_sp = context.Esp as usize;
    #[cfg(target_arch = "x86_64")]
    let fault_sp = context.Rsp as usize;
    #[cfg(target_arch = "aarch64")]
    let fault_sp = context.Sp as usize;

    // A read of the read-only guard page reaches us as a stack overflow,
    // because the kernel converts a stack guard-page fault below the stack
    // limit. A write does not: the read-only protection is checked first, so
    // it is reported as an access violation instead. The stack pointer can
    // still be far above the guard page in that case, so the faulting address
    // is the only way to recognize the overflow.
    let overflow = if rec.ExceptionCode == EXCEPTION_STACK_OVERFLOW as u32 {
        guard::current().contains(&fault_sp)
    } else if rec.ExceptionCode == EXCEPTION_ACCESS_VIOLATION as u32 {
        rec.NumberParameters >= 2 && guard::overflow_page().contains(&rec.ExceptionInformation[1])
    } else {
        false
    };

    if overflow {
        // formatting/locking via eprintln! is unsafe while running on the
        // overflowed stack, so write the message directly
        let msg = b"\ncoroutine has overflowed its stack\n";
        let mut written = 0u32;
        let handle = GetStdHandle(STD_ERROR_HANDLE);
        let _ = WriteFile(
            handle,
            msg.as_ptr().cast(),
            msg.len() as u32,
            &mut written,
            std::ptr::null_mut(),
        );

        let env = ContextStack::current();
        let cur = env.top();
        cur.err = Some(Box::new(crate::Error::StackErr));
        cur.overflowed = true;

        context_init(env.pop_context(cur as *mut _), context);

        //yield_now();

        EXCEPTION_CONTINUE_EXECUTION
    } else {
        EXCEPTION_CONTINUE_SEARCH
    }
}

unsafe fn init() {
    AddVectoredExceptionHandler(1, Some(vectored_handler));
}

pub fn init_once() {
    static INIT_ONCE: Once = Once::new();

    INIT_ONCE.call_once(|| unsafe {
        init();
    })
}

#[cfg(target_arch = "x86_64")]
unsafe fn context_init(parent: &mut Context, context: &mut CONTEXT) {
    // Both switch backends save the address to resume at (the instruction
    // after the context switch) and the stack pointer at suspend time, so the
    // parent can be resumed exactly where it was interrupted.
    let regs = &parent.regs.regs;

    context.Rbx = regs.rbx as u64;
    context.Rsp = regs.sp as u64;
    context.Rbp = regs.rbp as u64;
    context.R12 = regs.r12 as u64;
    context.R13 = regs.r13 as u64;
    context.R14 = regs.r14 as u64;
    context.R15 = regs.r15 as u64;
    context.Rip = regs.pc as u64;

    let teb: usize;

    unsafe {
        std::arch::asm!(
        "mov {0}, gs:[0x30]",
        out(reg) teb
        );
    }

    *((teb + 0x08) as *mut usize) = regs.stack_base;
    *((teb + 0x10) as *mut usize) = regs.stack_limit;
    *((teb + 0x1478) as *mut usize) = regs.dealloc_stack;
}

#[cfg(target_arch = "x86")]
unsafe fn context_init(parent: &mut Context, context: &mut CONTEXT) {
    let [ebx, esp, ebp, esi, edi, seh_chain, stack_base, stack_limit, dealloc_stack] =
        parent.regs.regs.gpr;

    // resume as if the parent returned from swap_registers
    let eip = *(esp as *const usize);
    let esp = esp + std::mem::size_of::<usize>();

    context.Ebx = ebx as u32;
    context.Esp = esp as u32;
    context.Ebp = ebp as u32;
    context.Esi = esi as u32;
    context.Edi = edi as u32;
    // The exception handler's epilogue restores the exception chain it was
    // entered with, so the resumed context's chain has to be installed after
    // it returns: the trampoline does that, then jumps to the saved return
    // address.
    context.Eax = seh_chain as u32;
    context.Edx = eip as u32;
    context.Eip = seh_resume_trampoline as *const () as u32;

    let teb: usize;

    unsafe {
        std::arch::asm!("mov {0}, fs:[0x18]", out(reg) teb);
    }

    // The exception chain is installed by `seh_resume_trampoline` instead:
    // the handler's own epilogue restores the chain it was entered with.
    *((teb + 0x04) as *mut usize) = stack_base;
    *((teb + 0x08) as *mut usize) = stack_limit;
    *((teb + 0xE0C) as *mut usize) = dealloc_stack;
}

#[cfg(target_arch = "aarch64")]
unsafe fn context_init(parent: &mut Context, context: &mut CONTEXT) {
    // Must match initialize_call_frame / swap_registers in aarch64_windows.rs
    const X19: usize = 0;
    // X20..X28
    const FP: usize = 10;
    const LR: usize = 11;
    const SP: usize = 12;
    const D_BASE: usize = 14; // d8 starts here (byte offset 112) and ends d15 (byte offset 168)
    const STACK_BASE: usize = 22;
    const STACK_LIMIT: usize = 23;
    const STACK_DEALLOC: usize = 24;

    let gpr = &parent.regs.regs.gpr;

    // Integer + control: x19..x28, fp, lr, sp, pc
    let regs = &mut context.Anonymous.Anonymous;
    regs.X19 = gpr[X19] as u64;
    regs.X20 = gpr[X19 + 1] as u64;
    regs.X21 = gpr[X19 + 2] as u64;
    regs.X22 = gpr[X19 + 3] as u64;
    regs.X23 = gpr[X19 + 4] as u64;
    regs.X24 = gpr[X19 + 5] as u64;
    regs.X25 = gpr[X19 + 6] as u64;
    regs.X26 = gpr[X19 + 7] as u64;
    regs.X27 = gpr[X19 + 8] as u64;
    regs.X28 = gpr[X19 + 9] as u64;
    regs.Fp = gpr[FP] as u64;
    regs.Lr = gpr[LR] as u64;
    context.Sp = gpr[SP] as u64;
    context.Pc = gpr[LR] as u64;

    // Callee-saved FP regs: d8..d15 live in low 64 bits of V[8..16]
    let d_src = (gpr.as_ptr() as *const u64).add(D_BASE);
    for i in 0..8 {
        let bits = *d_src.add(i);
        context.V[8 + i].Anonymous.Low = bits;
        context.V[8 + i].Anonymous.High = 0;
    }

    let teb: usize;
    core::arch::asm!("mov {0}, x18", out(reg) teb);

    *((teb + 0x08) as *mut usize) = gpr[STACK_BASE];
    *((teb + 0x10) as *mut usize) = gpr[STACK_LIMIT];
    *((teb + 0x1478) as *mut usize) = gpr[STACK_DEALLOC];
}
