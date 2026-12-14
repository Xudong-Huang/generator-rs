use crate::detail::align_down;
use crate::stack::Stack;

std::arch::global_asm!(include_str!("asm/asm_loongarch64_sysv_elf.S"));

// first argument is task handle, second is thunk ptr
pub type InitFn = extern "C" fn(usize, *mut usize) -> !;

pub extern "C" fn gen_init(a1: usize, a2: *mut usize) -> ! {
    super::gen::gen_init_impl(a1, a2)
}

extern "C" {
    pub fn bootstrap_green_task();
    pub fn prefetch(data: *const usize);
}

/// Register state shared by both loongarch64 switch backends.
///
/// The first twelve slots hold the callee-saved general registers either
/// implementation needs, in the order written by asm/asm_loongarch64_sysv_elf.S:
/// ra (the address to resume at), sp, fp, and s0--s8. s0/s1/s2 also hold the
/// arguments consumed by `bootstrap_green_task` when a fresh context is
/// resumed.
///
/// The default backend additionally stores the callee-saved floating point
/// registers fs0--fs7. The `clobber_abi` backend declares s0--s7 and fs0--fs7
/// clobbered in its inline asm instead, so the compiler spills any live value
/// to the context's own stack before the switch and reloads it when the
/// context resumes; the saved stack pointer keeps those slots alive. It saves
/// only sp, fp and s8 by hand: fp is the frame pointer and s8 (r31) is used
/// internally by LLVM, so neither can be named as an asm operand.
#[repr(C, align(16))]
#[derive(Debug, Default)]
pub struct Registers {
    // ra: address to jump to when the context is resumed
    pc: usize,
    // stack pointer (r3)
    sp: usize,
    // frame pointer (r22/fp)
    fp: usize,
    // s0/s1/s2 hold the arguments consumed by `bootstrap_green_task` when a
    // fresh context is resumed; in the default backend they are also ordinary
    // callee-saved registers.
    s0: usize,
    s1: usize,
    s2: usize,
    // Remaining callee-saved general registers, used by the default backend
    // only, except s8 which the clobber_abi backend also saves by hand.
    s3: usize,
    s4: usize,
    s5: usize,
    s6: usize,
    s7: usize,
    s8: usize,
    // Callee-saved floating point registers, used by the default backend only.
    fs0: usize,
    fs1: usize,
    fs2: usize,
    fs3: usize,
    fs4: usize,
    fs5: usize,
    fs6: usize,
    fs7: usize,
}

const _: () = assert!(std::mem::offset_of!(Registers, pc) == 0);
const _: () = assert!(std::mem::offset_of!(Registers, sp) == 8);
const _: () = assert!(std::mem::offset_of!(Registers, fp) == 16);
const _: () = assert!(std::mem::offset_of!(Registers, s0) == 24);
const _: () = assert!(std::mem::offset_of!(Registers, s2) == 40);
const _: () = assert!(std::mem::offset_of!(Registers, s8) == 88);
const _: () = assert!(std::mem::offset_of!(Registers, fs0) == 96);
const _: () = assert!(std::mem::offset_of!(Registers, fs7) == 152);
const _: () = assert!(std::mem::size_of::<Registers>() == 160);

impl Registers {
    #[inline]
    pub fn prefetch(&self) {
        let ptr = self.sp as *const usize;
        unsafe {
            prefetch(ptr); // SP
            prefetch(ptr.add(8)); // SP + 8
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
    regs.s0 = arg;
    regs.s1 = arg2 as usize;
    regs.s2 = fptr as usize;

    // LoongArch64 current stack frame pointer
    regs.fp = sp as usize;

    // both backends enter bootstrap_green_task through this slot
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
/// `clobber_abi("C")`, and s0--s7 and fs0--fs7 are declared clobbers too, so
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
        // Save the resume address, sp, fp and s8. fp is the frame pointer and
        // s8 (r31) is used internally by LLVM, so neither can be named as an
        // asm operand.
        "la.local $t0, 2f",
        "st.d $t0, $a0, 0",
        "st.d $sp, $a0, 8",
        "st.d $fp, $a0, 16",
        "st.d $s8, $a0, 88",

        // Load the target context. s0/s1/s2 carry the bootstrap arguments for
        // a freshly initialized context; on later switches their stale values
        // are harmless because s0--s7 are declared clobbered below and s8 is
        // restored by hand.
        "ld.d $fp, $a1, 16",
        "ld.d $s8, $a1, 88",
        "ld.d $s0, $a1, 24",
        "ld.d $s1, $a1, 32",
        "ld.d $s2, $a1, 40",
        "ld.d $t0, $a1, 8",
        "move $sp, $t0",
        "ld.d $t1, $a1, 0",
        "jirl $zero, $t1, 0",

        // Resuming this context lands here, with sp, fp and s8 restored.
        "2:",

        // a0 = out_regs, a1 = in_regs. The compiler may treat both as
        // clobbered after the asm thanks to clobber_abi.
        in("$a0") out_regs,
        in("$a1") in_regs,

        // Callee-saved registers that are not carried in the context. The
        // compiler spills live values to the context's stack and reloads them
        // when execution returns to `2:`. fp and s8 are excluded because they
        // cannot be named as asm operands, so the asm saves and restores them
        // above.
        lateout("$s0") _, lateout("$s1") _, lateout("$s2") _, lateout("$s3") _,
        lateout("$s4") _, lateout("$s5") _, lateout("$s6") _, lateout("$s7") _,
        lateout("$fs0") _, lateout("$fs1") _, lateout("$fs2") _, lateout("$fs3") _,
        lateout("$fs4") _, lateout("$fs5") _, lateout("$fs6") _, lateout("$fs7") _,

        // a0--a7, t0--t8, ra, the caller-saved floating point and fcc
        // registers.
        clobber_abi("C"),
    );
}
