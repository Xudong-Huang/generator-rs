use crate::detail::align_down;
use crate::stack::Stack;

cfg_select! {
    any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ) => {
        std::arch::global_asm!(include_str!("asm/asm_aarch64_aapcs_macho.S"));
    }
    _ => {
        std::arch::global_asm!(include_str!("asm/asm_aarch64_aapcs_elf.S"));
    }
}

// first argument is task handle, second is thunk ptr
pub type InitFn = extern "C" fn(usize, *mut usize) -> !;

pub extern "C" fn gen_init(a1: usize, a2: *mut usize) -> ! {
    super::gen::gen_init_impl(a1, a2)
}

extern "C" {
    pub fn bootstrap_green_task();
    pub fn prefetch(data: *const usize);
}

/// Default implementation: `swap_registers` lives in the .S file and writes
/// the whole callee-saved register set to and from `Registers`.
#[cfg(not(feature = "clobber_abi"))]
mod full {
    use super::{align_down, bootstrap_green_task, prefetch, InitFn, Stack};

    extern "C" {
        pub fn swap_registers(out_regs: *mut Registers, in_regs: *const Registers);
    }

    #[repr(C)]
    #[derive(Debug)]
    pub struct Registers {
        // We save the 13 callee-saved registers:
        //  x19--x28, fp (x29), lr (x30), sp
        // and the 8 callee-saved floating point registers:
        //  d8--d15
        gpr: [usize; 32],
    }

    impl Registers {
        pub fn new() -> Registers {
            Registers { gpr: [0; 32] }
        }

        #[inline]
        pub fn prefetch(&self) {
            let ptr = self.gpr[12] as *const usize;
            unsafe {
                prefetch(ptr); // RSP
                prefetch(ptr.add(8)); // RSP + 8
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
        // Callee-saved registers start at x19
        #[expect(clippy::eq_op)]
        const X19: usize = 19 - 19;
        const X20: usize = 20 - 19;
        const X21: usize = 21 - 19;

        const FP: usize = 29 - 19;
        const LR: usize = 30 - 19;
        const SP: usize = 31 - 19;

        let sp = align_down(stack.end());

        // These registers are frobbed by bootstrap_green_task into the right
        // location so we can invoke the "real init function", `fptr`.
        regs.gpr[X19] = arg;
        regs.gpr[X20] = arg2 as usize;
        regs.gpr[X21] = fptr as usize;

        // Aarch64 current stack frame pointer
        regs.gpr[FP] = sp as usize;

        regs.gpr[LR] = bootstrap_green_task as *const () as usize;

        // setup the init stack
        // this is prepared for the swap context
        regs.gpr[SP] = sp as usize;
    }
}

/// `clobber_abi` implementation: compile the switch inline and let the
/// compiler decide which registers have to be spilled.
#[cfg(feature = "clobber_abi")]
mod clobber_abi {
    use super::{align_down, bootstrap_green_task, prefetch, InitFn, Stack};

    /// Register state of a suspended context.
    ///
    /// Unlike the default backend, this does not store the whole callee-saved
    /// register set. `swap_registers` declares x20--x28 and v8--v15 clobbered
    /// in its inline asm, so the compiler saves the incoming values of those
    /// callee-saved registers in its prologue and spills any live value to the
    /// context's own stack before the switch; the saved stack pointer keeps
    /// those slots alive and the compiler reloads them when the context
    /// resumes. Only the registers LLVM reserves for its own use (x19 and
    /// x29), the stack pointer and the resume address have to be moved through
    /// `Registers`.
    ///
    /// The link register (x30) is also not stored: `clobber_abi("C")` tells
    /// the compiler it is clobbered, so each containing function saves and
    /// restores its own return address, while the `pc` field carries the
    /// address to continue at when the context is resumed.
    #[repr(C)]
    #[derive(Debug)]
    pub struct Registers {
        // x19 is LLVM's base pointer: it cannot be named as an asm clobber, so
        // `swap_registers` saves and restores it by hand.
        x19: usize,
        // frame pointer (x29)
        fp: usize,
        // stack pointer
        sp: usize,
        // address to jump to when the context is resumed
        pc: usize,
        // x20/x21 hold the arguments consumed by `bootstrap_green_task` when
        // the context is first resumed; they are not saved on later switches.
        x20: usize,
        x21: usize,
    }

    const _: () = assert!(std::mem::offset_of!(Registers, x19) == 0);
    const _: () = assert!(std::mem::offset_of!(Registers, fp) == 8);
    const _: () = assert!(std::mem::offset_of!(Registers, sp) == 16);
    const _: () = assert!(std::mem::offset_of!(Registers, pc) == 24);
    const _: () = assert!(std::mem::offset_of!(Registers, x20) == 32);
    const _: () = assert!(std::mem::offset_of!(Registers, x21) == 40);

    impl Registers {
        pub fn new() -> Registers {
            Registers {
                x19: 0,
                fp: 0,
                sp: 0,
                pc: 0,
                x20: 0,
                x21: 0,
            }
        }

        #[inline]
        pub fn prefetch(&self) {
            let ptr = self.sp as *const usize;
            unsafe {
                prefetch(ptr); // SP
                prefetch(ptr.add(8)); // SP + 8
            }
        }
    }

    /// Suspend the current context into `out_regs` and resume `in_regs`.
    ///
    /// The compiler already knows which registers are caller-saved through
    /// `clobber_abi("C")`, and the remaining callee-saved registers are
    /// declared clobbers too, so values live in them are spilled to the
    /// current stack (which the saved `sp` preserves) instead of being
    /// written to the context.
    ///
    /// # Safety
    ///
    /// `in_regs` must hold a previously saved or initialized register set, and
    /// `out_regs` and `in_regs` must not alias.
    #[inline(always)]
    pub unsafe fn swap_registers(out_regs: *mut Registers, in_regs: *const Registers) {
        core::arch::asm!(
            // Save x19/x29, the resume address and the stack pointer.
            "adr x3, 2f",
            "stp x19, x29, [x0]",
            "str x3, [x0, #24]",
            "mov x3, sp",
            "str x3, [x0, #16]",

            // Load the target context. x20/x21 carry the bootstrap arguments
            // for a freshly initialized context; on later switches their
            // stale values are harmless because both registers are declared
            // clobbered below.
            "ldp x19, x29, [x1]",
            "ldr x20, [x1, #32]",
            "ldr x21, [x1, #40]",
            "ldr x3, [x1, #16]",
            "mov sp, x3",
            "ldr x3, [x1, #24]",
            "br x3",

            // Resuming this context lands here, with x19, x29 and sp restored.
            "2:",

            // x0 = out_regs, x1 = in_regs. The compiler may treat both as
            // clobbered after the asm thanks to clobber_abi.
            in("x0") out_regs,
            in("x1") in_regs,

            // Callee-saved registers that are not carried in the context. The
            // compiler spills live values to the context's stack and reloads
            // them when execution returns to `2:`. x19 and x29 are excluded
            // because LLVM reserves them for its base/frame pointers.
            lateout("x20") _, lateout("x21") _, lateout("x22") _, lateout("x23") _,
            lateout("x24") _, lateout("x25") _, lateout("x26") _, lateout("x27") _,
            lateout("x28") _,
            lateout("v8") _, lateout("v9") _, lateout("v10") _, lateout("v11") _,
            lateout("v12") _, lateout("v13") _, lateout("v14") _, lateout("v15") _,

            // x0--x17, x18 (where allocatable), x30 (lr), the caller-saved
            // vector registers and the condition flags.
            clobber_abi("C"),
        );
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

        regs.pc = bootstrap_green_task as *const () as usize;

        // setup the init stack
        // this is prepared for the swap context
        regs.sp = sp as usize;
    }
}

cfg_select! {
    feature = "clobber_abi" => {
        pub use self::clobber_abi::{initialize_call_frame, swap_registers, Registers};
    }
    _ => {
        pub use self::full::{initialize_call_frame, swap_registers, Registers};
    }
}
