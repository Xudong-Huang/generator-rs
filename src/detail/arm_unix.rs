use crate::detail::{align_down, gen};
use crate::stack::Stack;

// first argument is task handle, second is thunk ptr
pub type InitFn = extern "aapcs" fn(usize, *mut usize) -> !;

pub extern "aapcs" fn gen_init(a1: usize, a2: *mut usize) -> ! {
    gen::gen_init_impl(a1, a2)
}

std::arch::global_asm!(include_str!("asm/asm_arm_aapcs_elf.S"));

extern "aapcs" {
    pub fn bootstrap_green_task();
    pub fn prefetch(data: *const usize);
}

/// Register state shared by both ARM switch backends.
///
/// The first ten fields hold everything either implementation needs on every
/// switch, in the order written by asm/asm_arm_aapcs_elf.S: r4--r10 and fp
/// (r11), the callee-saved general registers, sp, and pc (the lr slot holding
/// the address to resume at).
///
/// The default backend additionally stores the callee-saved floating point
/// registers s16--s31. The `clobber_abi` backend declares those, and the
/// remaining callee-saved general registers, clobbered in its inline asm
/// instead, so the compiler spills any live value to the context's own stack
/// before the switch and reloads it when the context resumes; the saved
/// stack pointer keeps those slots alive. It stores only the registers it
/// cannot name as asm operands (r6, r7 and r11), the resume address and the
/// stack pointer.
///
/// r4, r5 and r6 hold the arguments consumed by `bootstrap_green_task` when
/// a fresh context is resumed; in the default backend they are also ordinary
/// callee-saved registers.
#[repr(C)]
#[derive(Debug, Default)]
pub struct Registers {
    // r4/r5/r6 hold the arguments consumed by `bootstrap_green_task` when a
    // fresh context is resumed; in the default backend they are also ordinary
    // callee-saved registers.
    r4: usize,
    r5: usize,
    r6: usize,
    // Remaining callee-saved general registers.
    r7: usize,
    r8: usize,
    r9: usize,
    r10: usize,
    // frame pointer (r11)
    fp: usize,
    // stack pointer
    sp: usize,
    // lr slot: address to resume at, or the bootstrap trampoline
    pc: usize,
    // Callee-saved floating point registers, used by the default backend only.
    s16: usize,
    s17: usize,
    s18: usize,
    s19: usize,
    s20: usize,
    s21: usize,
    s22: usize,
    s23: usize,
    s24: usize,
    s25: usize,
    s26: usize,
    s27: usize,
    s28: usize,
    s29: usize,
    s30: usize,
    s31: usize,
}

const _: () = assert!(std::mem::offset_of!(Registers, r4) == 0);
const _: () = assert!(std::mem::offset_of!(Registers, r5) == 4);
const _: () = assert!(std::mem::offset_of!(Registers, r6) == 8);
const _: () = assert!(std::mem::offset_of!(Registers, r7) == 12);
const _: () = assert!(std::mem::offset_of!(Registers, r10) == 24);
const _: () = assert!(std::mem::offset_of!(Registers, fp) == 28);
const _: () = assert!(std::mem::offset_of!(Registers, sp) == 32);
const _: () = assert!(std::mem::offset_of!(Registers, pc) == 36);
const _: () = assert!(std::mem::offset_of!(Registers, s16) == 40);
const _: () = assert!(std::mem::offset_of!(Registers, s31) == 100);
const _: () = assert!(std::mem::size_of::<Registers>() == 104);

impl Registers {
    #[inline]
    pub fn prefetch(&self) {
        let ptr = self.sp as *const usize;
        unsafe {
            prefetch(ptr); // SP
            prefetch(ptr.add(1)); // SP + 4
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
    regs.r4 = arg;
    regs.r5 = arg2 as usize;
    regs.r6 = fptr as usize;

    // arm current stack frame pointer
    regs.fp = sp as usize;

    // bootstrap_green_task branches here through r6
    regs.pc = bootstrap_green_task as *const () as usize;

    // setup the init stack
    // this is prepared for the swap context
    regs.sp = sp as usize;
}

// Default implementation: `swap_registers` lives in the .S file and writes
// the whole callee-saved register set to and from `Registers`.
#[cfg(not(feature = "clobber_abi"))]
extern "aapcs" {
    pub fn swap_registers(out_regs: *mut Registers, in_regs: *const Registers);
}

/// Suspend the current context into `out_regs` and resume `in_regs`.
///
/// The caller-saved registers are declared clobbered explicitly instead of
/// with `clobber_abi("C")`: the C ABI clobber list also contains d16--d31,
/// which do not exist on the vfp3d16 targets (armv7 Linux and Android), and
/// naming them makes rustc warn about clobbering reserved registers on every
/// build. They are declared only under `cfg(target_feature = "d32")`, which
/// rustc exposes for ARM targets on nightly only; a NEON (d32) target
/// therefore needs a nightly compiler to get the full clobber set.
///
/// # Safety
///
/// `in_regs` must hold a previously saved or initialized register set, and
/// `out_regs` and `in_regs` must not alias.
#[cfg(feature = "clobber_abi")]
#[inline(always)]
pub unsafe fn swap_registers(out_regs: *mut Registers, in_regs: *const Registers) {
    // d16--d31 are caller-saved, but only exist on targets with 32 double
    // registers (NEON/vfp4). Naming them in the clobber list on vfp3d16
    // targets makes rustc warn, so each cfg variant passes its own list.
    macro_rules! swap_registers_asm {
        ($out:ident, $inp:ident, $($d32:tt)*) => {
            core::arch::asm!(
                // Save r6, r7 and r11, the resume address and the stack
                // pointer. r6 is used internally by LLVM, and r7 and r11 are
                // the frame pointers in Thumb and ARM mode respectively, so
                // they cannot be named as asm operands.
                "bl 1f",
                "1:",
                // `bl` loads lr with the address of `1:` (with the low bit
                // set in Thumb mode), so adding the fixed distance to `2:`
                // yields the resume address in either instruction set.
                "add r2, lr, #(2f - 1b)",
                "str r2, [r0, #36]",  // pc
                "str r6, [r0, #8]",   // r6
                "str r7, [r0, #12]",  // r7
                "str r11, [r0, #28]", // fp
                "mov r2, sp",
                "str r2, [r0, #32]",  // sp

                // Load the target context. r4/r5/r6 carry the bootstrap
                // arguments for a freshly initialized context; on later
                // switches their stale values are harmless because r4 and r5
                // are declared clobbered below and r6/r7 are restored by
                // hand.
                "ldr r4, [r1, #0]",
                "ldr r5, [r1, #4]",
                "ldr r6, [r1, #8]",
                "ldr r7, [r1, #12]",
                "ldr r11, [r1, #28]",
                "ldr r2, [r1, #32]",
                "mov sp, r2",
                "ldr r2, [r1, #36]",
                "bx r2",

                // Resuming this context lands here, with r6, r7, r11 and sp
                // restored by the asm.
                "2:",

                // r0 = out_regs, r1 = in_regs. Both are written by the switch.
                inout("r0") $out => _,
                inout("r1") $inp => _,

                // Callee-saved registers that are not carried in the context.
                // The compiler spills live values to the context's stack and
                // reloads them when execution returns to `2:`. r6, r7 and r11
                // are excluded because they cannot be named as asm operands,
                // so the asm saves and restores them above.
                lateout("r4") _, lateout("r5") _,
                lateout("r8") _, lateout("r9") _, lateout("r10") _,

                // Caller-saved registers: the values found here after a
                // context resumes belong to the context that ran in between.
                lateout("r2") _, lateout("r3") _, lateout("r12") _, lateout("lr") _,
                lateout("d0") _, lateout("d1") _, lateout("d2") _, lateout("d3") _,
                lateout("d4") _, lateout("d5") _, lateout("d6") _, lateout("d7") _,

                // Callee-saved floating point registers, spilled by the
                // compiler like the general registers above.
                lateout("d8") _, lateout("d9") _, lateout("d10") _, lateout("d11") _,
                lateout("d12") _, lateout("d13") _, lateout("d14") _, lateout("d15") _,

                // Caller-saved d16--d31, only on targets that have them.
                $($d32)*
            )
        };
    }

    #[cfg(not(target_feature = "d32"))]
    swap_registers_asm!(out_regs, in_regs,);

    #[cfg(target_feature = "d32")]
    swap_registers_asm!(
        out_regs, in_regs,
        lateout("d16") _, lateout("d17") _, lateout("d18") _, lateout("d19") _,
        lateout("d20") _, lateout("d21") _, lateout("d22") _, lateout("d23") _,
        lateout("d24") _, lateout("d25") _, lateout("d26") _, lateout("d27") _,
        lateout("d28") _, lateout("d29") _, lateout("d30") _, lateout("d31") _,
    );
}
