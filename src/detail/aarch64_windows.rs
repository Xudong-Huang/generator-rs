use crate::detail::align_down;
use crate::stack::Stack;

// first argument is task handle, second is thunk ptr
pub type InitFn = extern "C" fn(usize, *mut usize) -> !;

pub extern "C" fn gen_init(a1: usize, a2: *mut usize) -> ! {
    super::gen::gen_init_impl(a1, a2)
}

std::arch::global_asm!(include_str!("asm/asm_aarch64_windows.S"));

extern "C" {
    pub fn bootstrap_green_task();
    pub fn prefetch(data: *const usize);
}

/// Register state shared by both aarch64 Windows switch backends.
///
/// The layout mirrors the aarch64 Unix one: the first fields hold everything
/// either implementation needs on every switch: x19 (LLVM's base pointer), the
/// frame pointer, the address to resume at, the stack pointer, and the
/// x20/x21 bootstrap arguments used when a fresh context is resumed.
///
/// Windows additionally switches the stack bookkeeping fields of the TEB
/// (`StackBase`, `StackLimit` and `DeallocationStack`) with the context, so the
/// kernel and the exception handler always see the stack that is currently
/// running.
///
/// The default backend additionally stores the remaining callee-saved
/// registers. The `clobber_abi` backend declares those clobbered in its inline
/// asm instead, so the compiler spills any live value to the context's own
/// stack before the switch and reloads it when the context resumes; the saved
/// stack pointer keeps those slots alive.
#[repr(C)]
#[derive(Debug, Default)]
pub struct Registers {
    // x19 is LLVM's base pointer: it cannot be named as an asm clobber, so
    // both backends save and restore it by hand.
    pub(crate) x19: usize,
    // frame pointer (x29)
    pub(crate) fp: usize,
    // x30/lr: address to jump to when the context is resumed
    pub(crate) pc: usize,
    // stack pointer
    pub(crate) sp: usize,
    // x20/x21 hold the arguments consumed by `bootstrap_green_task` when a
    // fresh context is resumed; in the default backend they are also ordinary
    // callee-saved registers.
    pub(crate) x20: usize,
    pub(crate) x21: usize,
    // Remaining callee-saved registers, used by the default backend only.
    pub(crate) x22: usize,
    pub(crate) x23: usize,
    pub(crate) x24: usize,
    pub(crate) x25: usize,
    pub(crate) x26: usize,
    pub(crate) x27: usize,
    pub(crate) x28: usize,
    // keeps d8 16-byte aligned so the pairs below can use aligned stores
    _pad: usize,
    // low 64 bits of v8--v15
    pub(crate) d: [usize; 8],
    // TEB stack bookkeeping: StackBase, StackLimit and DeallocationStack.
    pub(crate) stack_base: usize,
    pub(crate) stack_limit: usize,
    pub(crate) dealloc_stack: usize,
}

const _: () = assert!(std::mem::offset_of!(Registers, x19) == 0);
const _: () = assert!(std::mem::offset_of!(Registers, fp) == 8);
const _: () = assert!(std::mem::offset_of!(Registers, pc) == 16);
const _: () = assert!(std::mem::offset_of!(Registers, sp) == 24);
const _: () = assert!(std::mem::offset_of!(Registers, x20) == 32);
const _: () = assert!(std::mem::offset_of!(Registers, x21) == 40);
const _: () = assert!(std::mem::offset_of!(Registers, x22) == 48);
const _: () = assert!(std::mem::offset_of!(Registers, x28) == 96);
const _: () = assert!(std::mem::offset_of!(Registers, d) == 112);
const _: () = assert!(std::mem::offset_of!(Registers, stack_base) == 176);
const _: () = assert!(std::mem::offset_of!(Registers, stack_limit) == 184);
const _: () = assert!(std::mem::offset_of!(Registers, dealloc_stack) == 192);
const _: () = assert!(std::mem::size_of::<Registers>() == 200);

impl Registers {
    #[inline]
    pub fn prefetch(&self) {
        let ptr = self.sp as *const usize;
        unsafe {
            prefetch(ptr); // SP
            prefetch(ptr.add(1)); // SP + 8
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

    // bootstrap_green_task moves these into the C argument registers and
    // jumps to the "real init function", `fptr`.
    regs.x19 = arg;
    regs.x20 = arg2 as usize;
    regs.x21 = fptr as usize;

    // Aarch64 current stack frame pointer
    regs.fp = sp as usize;

    // the default backend loads this slot into x30 and returns through it
    regs.pc = bootstrap_green_task as *const () as usize;

    // setup the init stack
    // this is prepared for the swap context
    regs.sp = sp as usize;

    regs.stack_base = stack.end() as usize;
    regs.stack_limit = stack.begin() as usize;
    // The base of the stack's mapping is the uncommitted page below the guard
    // region, like a thread stack's DeallocationStack page. Pointing
    // DeallocationStack at it tells the kernel the stack cannot grow any
    // further, so a guard-page fault is reported as EXCEPTION_STACK_OVERFLOW
    // instead of the kernel sometimes consuming the guard page and retrying
    // the access (which would swallow the overflow).
    regs.dealloc_stack = stack.begin() as usize - crate::stack::sys::guard_size();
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
/// `clobber_abi("C")`, and the remaining callee-saved registers are declared
/// clobbers too, so values live in them are spilled to the current stack
/// (which the saved `sp` preserves) instead of being written to the context.
///
/// The TEB stack bookkeeping fields are swapped by hand. x18 holds the TEB
/// pointer and is reserved on Windows, so the compiler never allocates it and
/// the asm can name it directly.
///
/// # Safety
///
/// `in_regs` must hold a previously saved or initialized register set, and
/// `out_regs` and `in_regs` must not alias.
#[cfg(feature = "clobber_abi")]
#[inline(always)]
pub unsafe fn swap_registers(out_regs: *mut Registers, in_regs: *const Registers) {
    core::arch::asm!(
        // Save x19/x29, the resume address and the stack pointer.
        "adr x3, 2f",
        "stp x19, x29, [x0]",
        "str x3, [x0, #16]",
        "mov x3, sp",
        "str x3, [x0, #24]",

        // Save the current stack bookkeeping fields from the TEB.
        "ldr x3, [x18, #0x08]",
        "str x3, [x0, #176]",
        "ldr x3, [x18, #0x10]",
        "str x3, [x0, #184]",
        "ldr x3, [x18, #0x1478]",
        "str x3, [x0, #192]",

        // Install the target context's stack bookkeeping in the TEB.
        "ldr x3, [x1, #176]",
        "str x3, [x18, #0x08]",
        "ldr x3, [x1, #184]",
        "str x3, [x18, #0x10]",
        "ldr x3, [x1, #192]",
        "str x3, [x18, #0x1478]",

        // Load the target context. x20/x21 carry the bootstrap arguments for
        // a freshly initialized context; on later switches their stale values
        // are harmless because both registers are declared clobbered below.
        "ldp x19, x29, [x1]",
        "ldr x20, [x1, #32]",
        "ldr x21, [x1, #40]",
        "ldr x3, [x1, #24]",
        "mov sp, x3",
        "ldr x3, [x1, #16]",
        "br x3",

        // Resuming this context lands here, with x19, x29 and sp restored.
        "2:",

        // x0 = out_regs, x1 = in_regs. The compiler may treat both as
        // clobbered after the asm thanks to clobber_abi.
        in("x0") out_regs,
        in("x1") in_regs,

        // Callee-saved registers that are not carried in the context. The
        // compiler spills live values to the context's stack and reloads them
        // when execution returns to `2:`. x19 and x29 are excluded because
        // LLVM reserves them for its base/frame pointers.
        lateout("x20") _, lateout("x21") _, lateout("x22") _, lateout("x23") _,
        lateout("x24") _, lateout("x25") _, lateout("x26") _, lateout("x27") _,
        lateout("x28") _,
        lateout("v8") _, lateout("v9") _, lateout("v10") _, lateout("v11") _,
        lateout("v12") _, lateout("v13") _, lateout("v14") _, lateout("v15") _,

        // x0--x17, x30 (lr), the caller-saved vector registers and the
        // condition flags. x18 is reserved on Windows, where it points at the
        // TEB, and clobber_abi leaves it out of the list.
        clobber_abi("C"),
    );
}
