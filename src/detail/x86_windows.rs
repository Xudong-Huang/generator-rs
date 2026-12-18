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
    pub fn seh_resume_trampoline();
}

#[inline]
pub fn prefetch(data: *const usize) {
    unsafe { prefetch_asm(data) }
}

/// Register state shared by both x86 Windows switch backends.
///
/// The field order matches the order the default backend saves and restores
/// them in asm/asm_x86_pe.S: the five callee-saved registers first, followed
/// by the thread information block fields describing the stack.
///
/// The default backend saves and restores all five registers and the TEB
/// fields on every switch. The `clobber_abi` backend declares ebx and edi
/// clobbered in its inline asm instead, so the compiler spills any live value
/// to the context's own stack before the switch and reloads it when the
/// context resumes; the saved stack pointer keeps those slots alive. esi and
/// ebp are reserved by LLVM as its internal and frame pointers, so the inline
/// asm cannot name them and saves and restores those two by hand. The ebx,
/// esi and edi fields hold the arguments consumed by `bootstrap_green_task`
/// when a fresh context is resumed. Both backends switch the TEB fields and
/// store the address to resume at in the stack slot the saved stack pointer
/// points to, so the overflow handler can resume a parent context saved by
/// either backend.
#[repr(C)]
#[derive(Debug, Default)]
pub struct Registers {
    // ebx holds the first bootstrap argument (the task handle). It is also
    // LLVM's base pointer, so it cannot be named as an asm operand and both
    // backends save and restore it by hand.
    pub(crate) ebx: usize,
    // stack pointer; the address to resume at is stored in the slot it points
    // to
    pub(crate) sp: usize,
    // frame pointer (ebp)
    pub(crate) ebp: usize,
    // esi and edi hold the second and third bootstrap arguments (the thunk
    // pointer and the init function) when a fresh context is resumed. edi is
    // declared clobbered by the `clobber_abi` backend; esi is saved by hand
    // because LLVM reserves it.
    pub(crate) esi: usize,
    pub(crate) edi: usize,
    // SEH chain (fs:[0x00])
    pub(crate) seh_chain: usize,
    // TEB stack bookkeeping: StackBase, StackLimit and DeallocationStack.
    pub(crate) stack_base: usize,
    pub(crate) stack_limit: usize,
    pub(crate) dealloc_stack: usize,
}

const _: () = assert!(std::mem::offset_of!(Registers, ebx) == 0);
const _: () = assert!(std::mem::offset_of!(Registers, sp) == 4);
const _: () = assert!(std::mem::offset_of!(Registers, ebp) == 8);
const _: () = assert!(std::mem::offset_of!(Registers, esi) == 12);
const _: () = assert!(std::mem::offset_of!(Registers, edi) == 16);
const _: () = assert!(std::mem::offset_of!(Registers, seh_chain) == 20);
const _: () = assert!(std::mem::offset_of!(Registers, stack_base) == 24);
const _: () = assert!(std::mem::offset_of!(Registers, stack_limit) == 28);
const _: () = assert!(std::mem::offset_of!(Registers, dealloc_stack) == 32);
const _: () = assert!(std::mem::size_of::<Registers>() == 36);

impl Registers {
    #[inline]
    pub fn prefetch(&self) {
        let ptr = self.sp as *const usize;
        unsafe {
            prefetch(ptr); // ESP
            prefetch(ptr.add(16)); // ESP + 64
        }
    }
}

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
    regs.ebx = arg;
    regs.esi = arg2 as usize;
    regs.edi = fptr as usize;

    // Last base pointer on the stack should be 0
    regs.ebp = 0;

    // The SEH records live on the stack, so the generator needs its own chain.
    // It cannot simply be rooted at -1: SEHOP validates that every exception
    // chain ends at the thread's final exception handler, and treats a bare
    // -1 chain as overwritten without dispatching to any handler (so
    // `catch_unwind` could never catch a panic on the generator stack).
    // Copy the live terminator handler into a record of our own.
    let final_handler = final_exception_handler();
    let seh_record = mut_offset(sp, -2);
    regs.seh_chain = seh_record as usize;

    regs.stack_base = stack.begin() as usize + stack.size() * std::mem::size_of::<usize>();
    regs.stack_limit = stack.begin() as usize;
    // The base of the stack's mapping is the uncommitted page below the guard
    // region, like a thread stack's DeallocationStack page. Pointing
    // DeallocationStack at it tells the kernel the stack cannot grow any
    // further, so a guard-page fault is reported as EXCEPTION_STACK_OVERFLOW
    // instead of the kernel sometimes consuming the guard page and retrying
    // the access (which would swallow the overflow).
    regs.dealloc_stack = stack.begin() as usize - crate::stack::sys::guard_size();

    // setup the init stack
    // this is prepared for the swap context
    regs.sp = mut_offset(sp, -4) as usize;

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

// Default implementation: `swap_registers` lives in the .S file and writes
// the whole callee-saved register set and the TEB fields to and from
// `Registers`.
#[cfg(not(feature = "clobber_abi"))]
extern "C" {
    pub fn swap_registers(out_regs: *mut Registers, in_regs: *const Registers);
}

/// Suspend the current context into `out_regs` and resume `in_regs`.
///
/// The compiler already knows which registers are caller-saved through
/// `clobber_abi("C")`, and ebx and edi are declared clobbers too, so values
/// live in them are spilled to the current stack (which the saved `esp`
/// preserves) instead of being written to the context.
///
/// # Safety
///
/// `in_regs` must hold a previously saved or initialized register set, and
/// `out_regs` and `in_regs` must not alias.
#[cfg(feature = "clobber_abi")]
#[inline(always)]
pub unsafe fn swap_registers(out_regs: *mut Registers, in_regs: *const Registers) {
    core::arch::asm!(
        // Save ebp, esi and the stack pointer. A label's address cannot be
        // taken PC-relatively on i386, so call the next instruction and turn
        // the pushed return address into the label after the switch.
        "calll 2f",
        "2: addl $(4f - 2b), (%esp)",
        "movl %esp, 4(%eax)",
        "movl %ebp, 8(%eax)",
        "movl %esi, 12(%eax)",

        // Save the current stack bookkeeping fields from the TEB.
        "movl %fs:0, %ecx",
        "movl %ecx, 20(%eax)",
        "movl %fs:4, %ecx",
        "movl %ecx, 24(%eax)",
        "movl %fs:8, %ecx",
        "movl %ecx, 28(%eax)",
        "movl %fs:0x0E0C, %ecx",
        "movl %ecx, 32(%eax)",

        // Install the target context's stack bookkeeping in the TEB.
        "movl 32(%edx), %ecx",
        "movl %ecx, %fs:0x0E0C",
        "movl 28(%edx), %ecx",
        "movl %ecx, %fs:8",
        "movl 24(%edx), %ecx",
        "movl %ecx, %fs:4",
        "movl 20(%edx), %ecx",
        "movl %ecx, %fs:0",

        // Load the target context. ebx/esi/edi carry the bootstrap arguments
        // for a freshly initialized context; on later switches their stale
        // values are harmless because ebx and edi are declared clobbered
        // below and esi is restored by hand.
        "movl 0(%edx), %ebx",
        "movl 12(%edx), %esi",
        "movl 16(%edx), %edi",
        "movl 8(%edx), %ebp",
        "movl 4(%edx), %esp",
        "popl %ecx",
        "jmpl *%ecx",

        // Resuming this context lands here, with ebp, esi and esp restored.
        "4:",

        // eax = out_regs, edx = in_regs. The compiler may treat both as
        // clobbered after the asm thanks to clobber_abi.
        in("eax") out_regs,
        in("edx") in_regs,

        // Callee-saved registers that are not carried in the context. The
        // compiler spills live values to the context's stack and reloads them
        // when execution returns to `4:`. esi and ebp are excluded because
        // LLVM cannot name them as operands, so the asm saves and restores
        // them above.
        lateout("ebx") _, lateout("edi") _,

        // eax, ecx, edx, the caller-saved vector and x87 registers, the
        // direction flag and the condition flags.
        clobber_abi("C"),
        options(att_syntax),
    );
}
