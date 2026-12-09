use crate::detail::{align_down, mut_offset};
use crate::stack::Stack;

std::arch::global_asm!(include_str!("asm/asm_powerpc_sysv_elf.S"));

// first argument is task handle, second is thunk ptr
pub type InitFn = extern "C" fn(usize, *mut usize) -> !;

pub extern "C" fn gen_init(a1: usize, a2: *mut usize) -> ! {
    super::gen::gen_init_impl(a1, a2);
}

extern "C" {
    pub fn bootstrap_green_task();
    pub fn prefetch(data: *const usize);
    pub fn swap_registers(out_regs: *mut Registers, in_regs: *const Registers);
}

#[repr(C)]
#[derive(Debug)]
pub struct Registers {
    // array of the non-volatile registers saved by swap_registers. in order:
    // 0:    lr
    // 1:    cr
    // 2:    fp (r1)
    // 3-20: r14-r31
    // r2 (the thread pointer) and r13 (the small data area pointer) belong to
    // the thread rather than to the context, so they are not part of this
    // struct and swap_registers leaves them alone.
    // we use r14 and r15 to store the parameters when initialising a call
    // frame. r16 carries the entry point of the bootstrap function.
    gpr: [usize; 21],

    // all non-volatile floating point registers (14-31). The compiler aligns
    // these to offset 88; asm_powerpc_sysv_elf.S saves them there.
    fp: [f64; 18],
}

const _: () = assert!(std::mem::offset_of!(Registers, fp) == 88);

// register indices:
const REG_LR: usize = 0;
const REG_FP: usize = 2;
const REG_R14: usize = 3; // used to pass parameters on initialisation
const REG_R15: usize = 4; // used to pass parameters on initialisation
const REG_R16: usize = 5; // used to pass parameters on initialisation

// size of the ELF linkage area in words. The entry function only saves LR at
// 4(sp), but rounding the reservation up to 16 bytes keeps the stack pointer
// 16-byte aligned as the ABI requires.
const LINKAGE_AREA: isize = 4;

impl Registers {
    pub fn new() -> Self {
        Self {
            gpr: [0; 21],
            fp: [0.0; 18],
        }
    }

    pub fn prefetch(&self) {
        unsafe {
            prefetch(&self.gpr[0]);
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
    // stack grows towards lower addresses (downward)
    let end = stack.end();
    let sp = align_down(end);
    // Leave room for the linkage area above the entry stack pointer: the
    // entry function saves LR at 4(sp), which must not land on the data
    // stored right above the stack end.
    let sp = mut_offset(sp, -LINKAGE_AREA);

    regs.gpr[REG_FP] = sp as usize;

    // parameters passed in non-volatile regs and moved to ABI regs in bootstrap_green_task
    regs.gpr[REG_R14] = arg;
    regs.gpr[REG_R15] = arg2 as usize;
    regs.gpr[REG_R16] = fptr as usize;

    regs.gpr[REG_LR] = bootstrap_green_task as *const () as usize;
}
