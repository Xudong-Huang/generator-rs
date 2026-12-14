use crate::detail::{align_down, gen};
use crate::stack::Stack;

// first argument is task handle, second is thunk ptr
pub type InitFn = extern "C" fn(usize, *mut usize) -> !;

pub extern "C" fn gen_init(a1: usize, a2: *mut usize) -> ! {
    gen::gen_init_impl(a1, a2)
}

std::arch::global_asm!(include_str!("asm/asm_riscv64_c_elf.S"));

extern "C" {
    pub fn bootstrap_green_task();
    pub fn prefetch(data: *const usize);
}

/// Register state shared by both riscv64 switch backends.
///
/// The first fourteen slots hold the callee-saved general registers either
/// implementation needs, in the order written by asm/asm_riscv64_c_elf.S:
/// s2--s11, fp (s0), s1, sp and ra (the address to resume at). s2/s3/s4 also
/// hold the arguments consumed by `bootstrap_green_task` when a fresh context
/// is resumed.
///
/// The default backend additionally stores the callee-saved floating point
/// registers fs0--fs11. The `clobber_abi` backend declares s2--s11 and
/// fs0--fs11 clobbered in its inline asm instead, so the compiler spills any
/// live value to the context's own stack before the switch and reloads it when
/// the context resumes; the saved stack pointer keeps those slots alive. It
/// saves only the resume address (in the ra slot), sp, fp and s1 by hand: fp
/// is the frame pointer and s1 is used internally by LLVM, so neither can be
/// named as an asm operand.
#[repr(C)]
#[derive(Debug, Default)]
pub struct Registers {
    // s2/s3/s4 hold the arguments consumed by `bootstrap_green_task` when a
    // fresh context is resumed; in the default backend they are also ordinary
    // callee-saved registers.
    s2: usize,
    s3: usize,
    s4: usize,
    // Remaining callee-saved general registers, used by the default backend
    // only.
    s5: usize,
    s6: usize,
    s7: usize,
    s8: usize,
    s9: usize,
    s10: usize,
    s11: usize,
    // frame pointer (s0/x8)
    fp: usize,
    // s1 is used internally by LLVM, so the clobber_abi backend saves it by
    // hand and the default backend stores it as an ordinary callee-saved
    // register.
    s1: usize,
    // stack pointer (x2)
    sp: usize,
    // ra: address to jump to when the context is resumed
    pc: usize,
    // Callee-saved floating point registers, used by the default backend only.
    fs0: usize,
    fs1: usize,
    fs2: usize,
    fs3: usize,
    fs4: usize,
    fs5: usize,
    fs6: usize,
    fs7: usize,
    fs8: usize,
    fs9: usize,
    fs10: usize,
    fs11: usize,
}

const _: () = assert!(std::mem::offset_of!(Registers, s2) == 0);
const _: () = assert!(std::mem::offset_of!(Registers, s11) == 72);
const _: () = assert!(std::mem::offset_of!(Registers, fp) == 80);
const _: () = assert!(std::mem::offset_of!(Registers, s1) == 88);
const _: () = assert!(std::mem::offset_of!(Registers, sp) == 96);
const _: () = assert!(std::mem::offset_of!(Registers, pc) == 104);
const _: () = assert!(std::mem::offset_of!(Registers, fs0) == 112);
const _: () = assert!(std::mem::offset_of!(Registers, fs11) == 200);
const _: () = assert!(std::mem::size_of::<Registers>() == 208);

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
    regs.s2 = arg;
    regs.s3 = arg2 as usize;
    regs.s4 = fptr as usize;

    regs.fp = sp as usize;
    regs.s1 = 0;
    regs.sp = sp as usize;
    regs.pc = bootstrap_green_task as *const () as usize;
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
/// `clobber_abi("C")`, and s2--s11 and fs0--fs11 are declared clobbers too, so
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
        // Save the resume address, sp, fp and s1. fp is the frame pointer and
        // s1 is used internally by LLVM, so neither can be named as an asm
        // operand.
        "lla t0, 2f",
        "sd t0, 104(a0)",
        "sd sp, 96(a0)",
        "sd s0, 80(a0)",
        "sd s1, 88(a0)",

        // Load the target context. s2/s3/s4 carry the bootstrap arguments for
        // a freshly initialized context; on later switches their stale values
        // are harmless because s2--s11 are declared clobbered below and s1 is
        // restored by hand.
        "ld s0, 80(a1)",
        "ld s1, 88(a1)",
        "ld s2, 0(a1)",
        "ld s3, 8(a1)",
        "ld s4, 16(a1)",
        "ld t0, 96(a1)",
        "mv sp, t0",
        "ld t1, 104(a1)",
        "jr t1",

        // Resuming this context lands here, with sp, fp and s1 restored.
        "2:",

        // a0 = out_regs, a1 = in_regs. The compiler may treat both as
        // clobbered after the asm thanks to clobber_abi.
        in("a0") out_regs,
        in("a1") in_regs,

        // Callee-saved registers that are not carried in the context. The
        // compiler spills live values to the context's stack and reloads them
        // when execution returns to `2:`. fp and s1 are excluded because they
        // cannot be named as asm operands, so the asm saves and restores them
        // above.
        lateout("s2") _, lateout("s3") _, lateout("s4") _, lateout("s5") _,
        lateout("s6") _, lateout("s7") _, lateout("s8") _, lateout("s9") _,
        lateout("s10") _, lateout("s11") _,
        lateout("f8") _, lateout("f9") _,
        lateout("f18") _, lateout("f19") _, lateout("f20") _, lateout("f21") _,
        lateout("f22") _, lateout("f23") _, lateout("f24") _, lateout("f25") _,
        lateout("f26") _, lateout("f27") _,

        // ra, t0--t6, a0--a7, the caller-saved floating point registers and
        // the vector state.
        clobber_abi("C"),
    );
}
