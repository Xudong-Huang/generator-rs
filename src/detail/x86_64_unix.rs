use crate::detail::{align_down, mut_offset};
use crate::stack::Stack;

// first argument is task handle, second is thunk ptr
pub type InitFn = extern "sysv64" fn(usize, *mut usize) -> !;

pub extern "sysv64" fn gen_init(a1: usize, a2: *mut usize) -> ! {
    super::gen::gen_init_impl(a1, a2)
}

cfg_select! {
    target_os = "macos" => {
        std::arch::global_asm!(include_str!("asm/asm_x86_64_sysv_macho.S"));
    }
    _ => {
        std::arch::global_asm!(include_str!("asm/asm_x86_64_sysv_elf.S"));
    }
}

extern "sysv64" {
    pub fn bootstrap_green_task();
    pub fn prefetch(data: *const usize);
}

/// Register state shared by both x86_64 switch backends.
///
/// The first cache line holds everything either implementation needs on every
/// switch: rbx (LLVM's base pointer), the frame pointer, the address to resume
/// at, the stack pointer, and the r12/r13/r14 bootstrap arguments used when a
/// fresh context is resumed.
///
/// The default backend additionally stores the remaining callee-saved
/// register, r15. The `clobber_abi` backend declares r12--r15 clobbered in its
/// inline asm instead, so the compiler spills any live value to the context's
/// own stack before the switch and reloads it when the context resumes; the
/// saved stack pointer keeps those slots alive.
#[repr(C)]
#[derive(Debug, Default)]
pub struct Registers {
    // rbx is LLVM's base pointer: it cannot be named as an asm operand, so
    // both backends save and restore it by hand.
    rbx: usize,
    // frame pointer (rbp)
    rbp: usize,
    // address to jump to when the context is resumed
    pc: usize,
    // stack pointer
    sp: usize,
    // r12/r13/r14 hold the arguments consumed by `bootstrap_green_task` when
    // a fresh context is resumed; in the default backend they are also
    // ordinary callee-saved registers.
    r12: usize,
    r13: usize,
    r14: usize,
    // Remaining callee-saved register, used by the default backend only.
    r15: usize,
}

const _: () = assert!(std::mem::offset_of!(Registers, rbx) == 0);
const _: () = assert!(std::mem::offset_of!(Registers, rbp) == 8);
const _: () = assert!(std::mem::offset_of!(Registers, pc) == 16);
const _: () = assert!(std::mem::offset_of!(Registers, sp) == 24);
const _: () = assert!(std::mem::offset_of!(Registers, r12) == 32);
const _: () = assert!(std::mem::offset_of!(Registers, r13) == 40);
const _: () = assert!(std::mem::offset_of!(Registers, r14) == 48);
const _: () = assert!(std::mem::offset_of!(Registers, r15) == 56);
const _: () = assert!(std::mem::size_of::<Registers>() == 64);

impl Registers {
    #[inline]
    pub fn prefetch(&self) {
        let ptr = self.sp as *const usize;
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
    let sp = align_down(stack.end());

    // bootstrap_green_task moves these into the C argument registers and
    // jumps to the "real init function", `fptr`.
    regs.r12 = arg;
    regs.r13 = arg2 as usize;
    regs.r14 = fptr as usize;

    // Last base pointer on the stack should be 0
    regs.rbp = 0;

    // x86_64 has no link register: both backends jump through this slot.
    regs.pc = bootstrap_green_task as *const () as usize;

    // setup the init stack
    // this is prepared for the swap context. bootstrap_green_task writes the
    // init function address at [rsp] and returns through it, so reserve the
    // return-address slot below the top of the stack (this also keeps the
    // saved stack pointer 16-byte aligned).
    regs.sp = mut_offset(sp, -2) as usize;
}

// Default implementation: `swap_registers` lives in the .S file and writes
// the whole callee-saved register set to and from `Registers`.
#[cfg(not(feature = "clobber_abi"))]
extern "sysv64" {
    pub fn swap_registers(out_regs: *mut Registers, in_regs: *const Registers);
}

/// Suspend the current context into `out_regs` and resume `in_regs`.
///
/// The compiler already knows which registers are caller-saved through
/// `clobber_abi("C")`, and r12--r15 are declared clobbers too, so values live
/// in them are spilled to the current stack (which the saved `sp` preserves)
/// instead of being written to the context.
///
/// # Safety
///
/// `in_regs` must hold a previously saved or initialized register set, and
/// `out_regs` and `in_regs` must not alias.
#[cfg(feature = "clobber_abi")]
#[inline(always)]
pub unsafe fn swap_registers(out_regs: *mut Registers, in_regs: *const Registers) {
    core::arch::asm!(
        // Save rbx/rbp, the resume address and the stack pointer.
        "mov [rdi], rbx",
        "mov [rdi + 8], rbp",
        "lea rax, [rip + 2f]",
        "mov [rdi + 16], rax",
        "mov [rdi + 24], rsp",

        // Load the target context. r12/r13/r14 carry the bootstrap arguments
        // for a freshly initialized context; on later switches their stale
        // values are harmless because all four are declared clobbered below.
        "mov rbx, [rsi]",
        "mov rbp, [rsi + 8]",
        "mov r12, [rsi + 32]",
        "mov r13, [rsi + 40]",
        "mov r14, [rsi + 48]",
        "mov rsp, [rsi + 24]",
        "jmp qword ptr [rsi + 16]",

        // Resuming this context lands here, with rbx, rbp and rsp restored.
        "2:",

        // rdi = out_regs, rsi = in_regs. The compiler may treat both as
        // clobbered after the asm thanks to clobber_abi.
        in("rdi") out_regs,
        in("rsi") in_regs,

        // Callee-saved registers that are not carried in the context. The
        // compiler spills live values to the context's stack and reloads them
        // when execution returns to `2:`. rbx and rbp are excluded because
        // they cannot be named as asm operands (LLVM reserves them for its
        // base/frame pointers), so the asm saves and restores them above.
        lateout("r12") _, lateout("r13") _, lateout("r14") _, lateout("r15") _,

        // rax, rcx, rdx, rsi, rdi, r8--r11, the caller-saved vector and
        // mask/x87 registers, the direction flag and the condition flags.
        clobber_abi("C"),
    );
}
