use crate::detail::{align_down, mut_offset};
use crate::stack::Stack;

std::arch::global_asm!(include_str!("asm/asm_s390x_sysv_elf.S"));

// first argument is task handle, second is thunk ptr
pub type InitFn = extern "C" fn(usize, *mut usize) -> !;

pub extern "C" fn gen_init(a1: usize, a2: *mut usize) -> ! {
    super::gen::gen_init_impl(a1, a2)
}

extern "C" {
    pub fn bootstrap_green_task();
    pub fn prefetch(data: *const usize);
}

/// Register state shared by both s390x switch backends.
///
/// The first ten slots hold everything either implementation needs, in the
/// order written by asm/asm_s390x_sysv_elf.S (and the STMG/LMG register
/// range): r6--r13, the return address r14 (the address to resume at) and the
/// stack pointer r15. r7/r8/r9 also hold the arguments and entry point
/// consumed by `bootstrap_green_task` when a fresh context is resumed.
///
/// The default backend additionally stores the callee-saved floating point
/// registers f8--f15. The `clobber_abi` backend declares r6--r13 and f8--f15
/// clobbered in its inline asm instead, so the compiler spills any live value
/// to the context's own stack before the switch and reloads it when the
/// context resumes; the saved stack pointer keeps those slots alive. It saves
/// only the resume address, sp and r11 by hand: r11 is the frame pointer, so
/// it cannot be named as an asm operand.
#[repr(C)]
#[derive(Debug, Default)]
pub struct Registers {
    // Callee-saved general purpose registers. r7/r8/r9 hold the arguments
    // and entry point consumed by `bootstrap_green_task` when a fresh context
    // is resumed; in the default backend they are also ordinary callee-saved
    // registers. r11 is the frame pointer.
    r6: usize,
    r7: usize,
    r8: usize,
    r9: usize,
    r10: usize,
    r11: usize,
    r12: usize,
    r13: usize,
    // r14: address to jump to when the context is resumed
    pc: usize,
    // stack pointer (r15)
    sp: usize,
    // Callee-saved floating point registers, used by the default backend only.
    f8: usize,
    f9: usize,
    f10: usize,
    f11: usize,
    f12: usize,
    f13: usize,
    f14: usize,
    f15: usize,
}

const _: () = assert!(std::mem::offset_of!(Registers, r6) == 0);
const _: () = assert!(std::mem::offset_of!(Registers, r7) == 8);
const _: () = assert!(std::mem::offset_of!(Registers, r9) == 24);
const _: () = assert!(std::mem::offset_of!(Registers, r11) == 40);
const _: () = assert!(std::mem::offset_of!(Registers, r13) == 56);
const _: () = assert!(std::mem::offset_of!(Registers, pc) == 64);
const _: () = assert!(std::mem::offset_of!(Registers, sp) == 72);
const _: () = assert!(std::mem::offset_of!(Registers, f8) == 80);
const _: () = assert!(std::mem::offset_of!(Registers, f15) == 136);
const _: () = assert!(std::mem::size_of::<Registers>() == 144);

// The ELF ABI requires every caller to reserve a 160 byte register save area
// at the stack pointer, the callee stores r6-r15 and f0-f6 into it.
const LINKAGE_AREA: isize = (160 / std::mem::size_of::<usize>()) as isize;

impl Registers {
    #[inline]
    pub fn prefetch(&self) {
        let ptr = self.sp as *const usize;
        unsafe {
            prefetch(ptr); // SP
            prefetch(ptr.add(8)); // SP + 64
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
    // leave room for the register save area the generator entry point writes to
    let sp = mut_offset(align_down(stack.end()), -LINKAGE_AREA);

    // terminate the back chain
    unsafe { *sp = 0 };

    // These registers are frobbed by bootstrap_green_task into the right
    // location so we can invoke the "real init function", `fptr`.
    regs.r7 = arg;
    regs.r8 = arg2 as usize;
    regs.r9 = fptr as usize;

    regs.pc = bootstrap_green_task as *const () as usize;

    // setup the init stack
    // this is prepared for the swap context
    regs.sp = sp as usize;
}

// Default implementation: `swap_registers` lives in the .S file and writes
// the whole callee-saved register set to and from `Registers`.
#[cfg(not(feature = "clobber_abi"))]
extern "C" {
    pub fn swap_registers(out_regs: *mut Registers, in_regs: *const Registers);
}

/// Suspend the current context into `out_regs` and resume `in_regs`.
///
/// The compiler already knows which registers are caller-saved through
/// `clobber_abi("C")`, and r6--r13 and f8--f15 are declared clobbers too, so
/// values live in them are spilled to the current stack (which the saved `sp`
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
        // Save the resume address, sp and r11. r11 is the frame pointer, so it
        // cannot be named as an asm operand.
        "larl %r0, 2f",
        "stg %r0, 64(%r2)",
        "lgr %r1, %r15",
        "stg %r1, 72(%r2)",
        "stg %r11, 40(%r2)",

        // Load the target context. r7/r8/r9 carry the bootstrap arguments for
        // a freshly initialized context; on later switches their stale values
        // are harmless because r6--r13 are declared clobbered below and r11 is
        // restored by hand.
        "lg %r7, 8(%r3)",
        "lg %r8, 16(%r3)",
        "lg %r9, 24(%r3)",
        "lg %r11, 40(%r3)",
        "lg %r1, 72(%r3)",
        "lgr %r15, %r1",
        "lg %r1, 64(%r3)",
        "br %r1",

        // Resuming this context lands here, with sp and r11 restored.
        "2:",

        // r2 = out_regs, r3 = in_regs. The compiler may treat both as
        // clobbered after the asm thanks to clobber_abi.
        in("r2") out_regs,
        in("r3") in_regs,

        // Callee-saved registers that are not carried in the context. The
        // compiler spills live values to the context's stack and reloads them
        // when execution returns to `2:`. r11 is excluded because it cannot be
        // named as an asm operand, so the asm saves and restores it above.
        lateout("r6") _, lateout("r7") _, lateout("r8") _, lateout("r9") _,
        lateout("r10") _, lateout("r12") _, lateout("r13") _,
        lateout("f8") _, lateout("f9") _, lateout("f10") _, lateout("f11") _,
        lateout("f12") _, lateout("f13") _, lateout("f14") _, lateout("f15") _,

        // r0--r5, r14, f0--f7, the access registers and the condition code.
        clobber_abi("C"),
    );
}
