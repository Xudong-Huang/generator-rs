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

use std::ffi::c_void;
use std::sync::Once;

const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;

/// Minimum size of the abandoned frame region above the faulting stack
/// pointer for the handler to run there.
///
/// When the kernel delivers the overflow it clears the guard page and lowers
/// `StackLimit`, leaving the cleared guard page and the writable stack
/// guarantee page below `Stack::begin()` (up to 0x2000 bytes) for the
/// exception dispatcher and handler. Only switch to the abandoned frames when
/// they give at least that much: a recursive overflow faults at the bottom of
/// the usable stack, leaving the whole abandoned stack available, while a
/// fault higher up leaves the unused usable stack below the faulting SP
/// available.
const ABANDONED_STACK_MIN: usize = 0x2000;

extern "C" {
    /// Call `f(arg)` on the stack whose top is `new_sp`.
    ///
    /// `new_sp` must be 16-byte aligned and point into writable mapped memory
    /// that can be used as a stack. Implemented in the Windows assembly files
    /// for each architecture.
    fn call_on_stack(
        new_sp: usize,
        f: unsafe extern "C" fn(*mut c_void) -> i32,
        arg: *mut c_void,
    ) -> i32;
}

unsafe extern "system" fn vectored_handler(exception_info: *mut EXCEPTION_POINTERS) -> i32 {
    let info = &*exception_info;
    let rec = &(*info.ExceptionRecord);
    let context = &mut (*info.ContextRecord);

    #[cfg(target_arch = "x86")]
    let fault_sp = context.Esp as usize;
    #[cfg(target_arch = "x86_64")]
    let fault_sp = context.Rsp as usize;
    #[cfg(target_arch = "aarch64")]
    let fault_sp = context.Sp as usize;

    // A stack guard-page fault reaches us as EXCEPTION_STACK_OVERFLOW: the
    // kernel clears the guard page and delivers the exception on the
    // overflowed stack, where the cleared guard page and the writable stack
    // guarantee page below it give the exception dispatcher and this handler
    // room to run. The faulting stack pointer or address lands in the guard
    // region below `Stack::begin()`.
    //
    // An access violation is still accepted as a fallback: on some systems a
    // write to the guard region may be reported this way, and then the
    // faulting address is the only way to recognize the overflow.
    let overflow = if rec.ExceptionCode == EXCEPTION_STACK_OVERFLOW as u32 {
        let guard = guard::current();
        guard.contains(&fault_sp)
            || (rec.NumberParameters >= 2 && guard.contains(&rec.ExceptionInformation[1]))
    } else if rec.ExceptionCode == EXCEPTION_ACCESS_VIOLATION as u32 {
        rec.NumberParameters >= 2 && guard::overflow_page().contains(&rec.ExceptionInformation[1])
    } else {
        false
    };

    if overflow {
        // The overflow abandons the generator's frames. If the faulting SP
        // is at the bottom of the usable stack, the frames between it and
        // `Stack::end()` are a large writable region: run the handler there
        // instead of on the few pages below `Stack::begin()`. Otherwise the
        // fault happened higher up and the unused stack below it is already
        // available to the handler.
        let guard = guard::current();
        let abandoned = guard.end.saturating_sub(fault_sp);
        if abandoned >= ABANDONED_STACK_MIN {
            let new_sp = (guard.end & !(16 - 1)).saturating_sub(0x10);
            call_on_stack(new_sp, handle_overflow, exception_info.cast::<c_void>())
        } else {
            handle_overflow(exception_info.cast::<c_void>())
        }
    } else {
        EXCEPTION_CONTINUE_SEARCH
    }
}

/// Finish handling a stack overflow, recording it and resuming the parent.
///
/// Runs on the abandoned generator frames when they are large enough, or on
/// the dispatcher's stack otherwise.
unsafe extern "C" fn handle_overflow(arg: *mut c_void) -> i32 {
    let exception_info = arg.cast::<EXCEPTION_POINTERS>();
    let info = &*exception_info;
    let context = &mut (*info.ContextRecord);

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
    // Only record the overflow here: the handler runs on the faulting
    // thread, which may hold the allocator lock, so it must not allocate.
    // `resume_gen` builds `Error::StackErr` after switching back to the
    // parent stack.
    cur.overflowed = true;

    // Resume the parent through the OS's exception return path instead of
    // calling `yield_now()`. This handler runs inside the exception
    // dispatcher on the overflowed stack, so swapping contexts out of it
    // would abandon the dispatcher's frames and per-thread exception
    // state without unwinding them. On x86 the handler's epilogue also
    // restores the SEH chain it was entered with (the overflowed
    // generator's), so the parent would resume with `fs:[0]` still
    // pointing into the abandoned stack; `context_init` routes through
    // `seh_resume_trampoline` to reinstall the parent's chain. The
    // dispatcher's context restore does not update the TEB stack fields
    // (which the kernel changed while delivering the overflow), so
    // `context_init` writes those from the parent's saved registers.
    // Rewriting the CONTEXT and returning CONTINUE_EXECUTION lets ntdll
    // unwind the dispatcher and resume the parent exactly where its
    // `swap_registers` call returned.
    context_init(env.pop_context(cur as *mut _), context);

    EXCEPTION_CONTINUE_EXECUTION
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
        std::arch::asm!("mov {0}, gs:[0x30]", out(reg) teb);
    }

    *((teb + 0x08) as *mut usize) = regs.stack_base;
    *((teb + 0x10) as *mut usize) = regs.stack_limit;
    *((teb + 0x1478) as *mut usize) = regs.dealloc_stack;
}

#[cfg(target_arch = "x86")]
unsafe fn context_init(parent: &mut Context, context: &mut CONTEXT) {
    // Both switch backends save the stack pointer at suspend time and store
    // the address to resume at in the slot it points to, so the parent can be
    // resumed exactly where it was interrupted.
    let regs = &parent.regs.regs;

    // resume as if the parent returned from swap_registers
    let eip = *(regs.sp as *const usize);
    let esp = regs.sp + std::mem::size_of::<usize>();

    context.Ebx = regs.ebx as u32;
    context.Esp = esp as u32;
    context.Ebp = regs.ebp as u32;
    context.Esi = regs.esi as u32;
    context.Edi = regs.edi as u32;
    // The exception handler's epilogue restores the exception chain it was
    // entered with, so the resumed context's chain has to be installed after
    // it returns: the trampoline does that, then jumps to the saved return
    // address.
    context.Eax = regs.seh_chain as u32;
    context.Edx = eip as u32;
    context.Eip = seh_resume_trampoline as *const () as u32;

    let teb: usize;

    unsafe {
        std::arch::asm!("mov {0}, fs:[0x18]", out(reg) teb);
    }

    // The exception chain is installed by `seh_resume_trampoline` instead:
    // the handler's own epilogue restores the chain it was entered with.
    *((teb + 0x04) as *mut usize) = regs.stack_base;
    *((teb + 0x08) as *mut usize) = regs.stack_limit;
    *((teb + 0xE0C) as *mut usize) = regs.dealloc_stack;
}

#[cfg(target_arch = "aarch64")]
unsafe fn context_init(parent: &mut Context, context: &mut CONTEXT) {
    // Both switch backends save the address to resume at (the instruction
    // after the context switch) and the stack pointer at suspend time, so the
    // parent can be resumed exactly where it was interrupted. The remaining
    // callee-saved registers are only meaningful to the default backend: the
    // `clobber_abi` backend spills them to the parent's stack, so the values
    // restored here are harmless whatever they are.
    let regs = &parent.regs.regs;

    // Integer + control: x19..x28, fp, lr, sp, pc
    let ctx = &mut context.Anonymous.Anonymous;
    ctx.X19 = regs.x19 as u64;
    ctx.X20 = regs.x20 as u64;
    ctx.X21 = regs.x21 as u64;
    ctx.X22 = regs.x22 as u64;
    ctx.X23 = regs.x23 as u64;
    ctx.X24 = regs.x24 as u64;
    ctx.X25 = regs.x25 as u64;
    ctx.X26 = regs.x26 as u64;
    ctx.X27 = regs.x27 as u64;
    ctx.X28 = regs.x28 as u64;
    ctx.Fp = regs.fp as u64;
    ctx.Lr = regs.pc as u64;
    context.Sp = regs.sp as u64;
    context.Pc = regs.pc as u64;

    // Callee-saved FP regs: d8..d15 live in low 64 bits of V[8..16]
    for (i, bits) in regs.d.iter().enumerate() {
        context.V[8 + i].Anonymous.Low = *bits as u64;
        context.V[8 + i].Anonymous.High = 0;
    }

    let teb: usize;
    core::arch::asm!("mov {0}, x18", out(reg) teb);

    *((teb + 0x08) as *mut usize) = regs.stack_base;
    *((teb + 0x10) as *mut usize) = regs.stack_limit;
    *((teb + 0x1478) as *mut usize) = regs.dealloc_stack;
}
