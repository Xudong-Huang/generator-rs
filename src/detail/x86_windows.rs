use crate::detail::{align_down, mut_offset};
use crate::stack::Stack;

// first argument is task handle, second is thunk ptr
pub type InitFn = extern "C" fn(usize, *mut usize) -> !;

pub extern "C" fn gen_init(a1: usize, a2: *mut usize) -> ! {
    super::gen::gen_init_impl(a1, a2)
}

std::arch::global_asm!(include_str!("asm/asm_x86_pe.S"));

extern "C" {
    pub fn bootstrap_green_task();
    pub fn prefetch_asm(data: *const usize);
    pub fn swap_registers(out_regs: *mut Registers, in_regs: *const Registers);
    pub fn seh_resume_trampoline();
}

#[inline]
pub fn prefetch(data: *const usize) {
    unsafe { prefetch_asm(data) }
}

#[repr(C)]
#[derive(Debug)]
pub struct Registers {
    // The order matches the loads and stores in asm/asm_x86_pe.S
    //  0: ebx
    //  1: esp
    //  2: ebp
    //  3: esi
    //  4: edi
    //  5: SEH chain (fs:[0x00])
    //  6: stack base (fs:[0x04])
    //  7: stack limit (fs:[0x08])
    //  8: deallocation stack (fs:[0xE0C])
    pub(crate) gpr: [usize; 9],
}

impl Registers {
    pub fn new() -> Registers {
        Registers { gpr: [0; 9] }
    }

    #[inline]
    pub fn prefetch(&self) {
        let ptr = self.gpr[ESP] as *const usize;
        unsafe {
            prefetch(ptr); // ESP
            prefetch(ptr.add(16)); // ESP + 64
        }
    }
}

const EBX: usize = 0;
const ESP: usize = 1;
const EBP: usize = 2;
const ESI: usize = 3;
const EDI: usize = 4;
const SEH_CHAIN: usize = 5;
const STACK_BASE: usize = 6;
const STACK_LIMIT: usize = 7;
const STACK_DEALLOC: usize = 8;

pub fn initialize_call_frame(
    regs: &mut Registers,
    fptr: InitFn,
    arg: usize,
    arg2: *mut usize,
    stack: &Stack,
) {
    let sp = align_down(stack.end());

    // These registers are frobbed by bootstrap_green_task into the right
    // location so we can invoke the "real init function", `fptr`.
    regs.gpr[EBX] = arg;
    regs.gpr[ESI] = arg2 as usize;
    regs.gpr[EDI] = fptr as usize;

    // Last base pointer on the stack should be 0
    regs.gpr[EBP] = 0;

    // The SEH records live on the stack, so the generator needs its own chain.
    // It cannot simply be rooted at -1: SEHOP validates that every exception
    // chain ends at the thread's final exception handler, and treats a bare
    // -1 chain as overwritten without dispatching to any handler (so
    // `catch_unwind` could never catch a panic on the generator stack).
    // Copy the live terminator handler into a record of our own.
    let final_handler = final_exception_handler();
    let seh_record = mut_offset(sp, -2);
    regs.gpr[SEH_CHAIN] = seh_record as usize;

    regs.gpr[STACK_BASE] = stack.begin() as usize + stack.size() * std::mem::size_of::<usize>();
    regs.gpr[STACK_LIMIT] = stack.begin() as usize;
    // The base of the stack's mapping is the guard page. Pointing
    // DeallocationStack at it tells the kernel the stack cannot grow any
    // further, so a guard-page fault is reported as EXCEPTION_STACK_OVERFLOW
    // instead of the kernel sometimes consuming the guard page and retrying
    // the access (which would swallow the overflow).
    regs.gpr[STACK_DEALLOC] = stack.begin() as usize - crate::stack::sys::page_size();

    // setup the init stack
    // this is prepared for the swap context
    regs.gpr[ESP] = mut_offset(sp, -4) as usize;

    unsafe {
        // leave enough space for RET
        *mut_offset(sp, -4) = bootstrap_green_task as *const () as usize;
        *mut_offset(sp, -3) = 0;
        // SEHOP terminator record, rooted at -1 like the thread's real one
        *seh_record = usize::MAX;
        *mut_offset(sp, -1) = final_handler;
    }
}

/// Return the handler of the thread's final exception registration record.
///
/// This is the handler SEHOP expects at the end of every exception chain.
/// The chain is plain (unencoded) on x86, so it can be walked from the TEB.
fn final_exception_handler() -> usize {
    let mut node: usize;
    unsafe {
        std::arch::asm!("mov {node}, fs:[0]", node = out(reg) node);
        loop {
            // Nothing to copy if the thread has no registration frames (or
            // already has a bare -1 chain); a -1 root matches the thread's
            // own behavior in that case.
            if node == usize::MAX {
                return usize::MAX;
            }
            let prev = *(node as *const usize);
            if prev == usize::MAX {
                return *((node + std::mem::size_of::<usize>()) as *const usize);
            }
            node = prev;
        }
    }
}
