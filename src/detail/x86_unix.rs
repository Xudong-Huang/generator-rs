use crate::detail::{align_down, mut_offset};
use crate::stack::Stack;

// first argument is task handle, second is thunk ptr
pub type InitFn = extern "C" fn(usize, *mut usize) -> !;

pub extern "C" fn gen_init(a1: usize, a2: *mut usize) -> ! {
    super::gen::gen_init_impl(a1, a2)
}

std::arch::global_asm!(include_str!("asm/asm_x86_sysv_elf.S"));

extern "C" {
    pub fn bootstrap_green_task();
    pub fn prefetch(data: *const usize);
}

/// Register state shared by both x86 switch backends.
///
/// The first five slots hold the callee-saved registers:
///
///  0: ebx
///  1: esp
///  2: ebp
///  3: esi
///  4: edi
///
/// The default backend saves and restores all five on every switch, in that
/// order (matching asm/asm_x86_sysv_elf.S). The `clobber_abi` backend declares
/// ebx and edi clobbered in its inline asm instead, so the compiler spills any
/// live value to the context's own stack before the switch and reloads it when
/// the context resumes; the saved stack pointer keeps those slots alive. esi
/// and ebp are LLVM's base and frame pointers, so the inline asm cannot name
/// them and saves and restores those two by hand. The ebx, esi and edi slots
/// hold the arguments consumed by `bootstrap_green_task` when a fresh context
/// is resumed.
#[repr(C)]
#[derive(Debug, Default)]
pub struct Registers {
    gpr: [usize; 8],
}

impl Registers {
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

    // setup the init stack
    // this is prepared for the swap context
    regs.gpr[ESP] = mut_offset(sp, -2) as usize;

    unsafe {
        // leave enough space for RET
        *mut_offset(sp, -2) = bootstrap_green_task as *const () as usize;
        *mut_offset(sp, -1) = 0;
    }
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
/// `clobber_abi("C")`, and ebx and edi are declared clobbers too, so values
/// live in them are spilled to the current stack (which the saved `sp`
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
        // LLVM cannot name its base and frame pointers as operands, so the asm
        // saves and restores them above.
        lateout("ebx") _, lateout("edi") _,

        // eax, ecx, edx, the caller-saved vector and x87 registers, the
        // direction flag and the condition flags.
        clobber_abi("C"),
        options(att_syntax),
    );
}
