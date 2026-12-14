use crate::detail::{align_down, mut_offset};
use crate::stack::Stack;

// Big-endian glibc targets use the ELFv1 ABI, while little-endian glibc and
// musl targets use ELFv2; their function descriptors and entry-point
// conventions differ, so each ABI gets its own assembly file.
#[cfg(target_abi = "elfv1")]
std::arch::global_asm!(include_str!("asm/asm_ppc64_elfv1.S"));
#[cfg(not(target_abi = "elfv1"))]
std::arch::global_asm!(include_str!("asm/asm_ppc64le_elf.S"));

// first argument is task handle, second is thunk ptr
pub type InitFn = extern "C" fn(usize, *mut usize) -> !;

pub extern "C" fn gen_init(a1: usize, a2: *mut usize) -> ! {
    super::gen::gen_init_impl(a1, a2);
}

extern "C" {
    pub fn bootstrap_green_task();
    pub fn prefetch(data: *const usize);
}

/// Register state shared by both ppc64 switch backends.
///
/// The first thirty-two slots hold everything the default backend saves, in
/// the order written by asm/asm_ppc64le_elf.S or asm/asm_ppc64_elfv1.S: lr
/// (the address to resume at), cr, sp, the TOC pointer (r2), r12, and
/// r14--r31. r14/r15/r16 also hold the arguments and the entry point consumed
/// by `bootstrap_green_task` when a fresh context is resumed.
///
/// The default backend additionally stores the callee-saved floating point
/// and vector registers f14--f31 and v20--v31. The `clobber_abi` backend
/// declares r14--r29, f14--f31, v20--v31 and the non-volatile condition
/// register fields cr2--cr4 clobbered in its inline asm instead, so the
/// compiler spills any live value to the context's own stack before the
/// switch and reloads it when the context resumes; the saved stack pointer
/// keeps those slots alive. It saves only the resume address, sp, the TOC
/// pointer and r30/r31 by hand: r2 is reserved by the ABI, and r30 and r31
/// (the frame pointer) are used internally by LLVM, so they cannot be named
/// as asm operands.
#[repr(C)]
#[derive(Debug, Default)]
#[allow(improper_ctypes)]
pub struct Registers {
    // lr: address to jump to when the context is resumed
    pc: usize,
    // condition register, used by the default backend only
    cr: usize,
    // stack pointer (r1)
    sp: usize,
    // TOC pointer (r2); r2 is reserved, so the clobber_abi backend saves it
    // by hand and the default backend stores it as an ordinary callee-saved
    // register.
    toc: usize,
    // global entry point (r12), used by the default backend only
    r12: usize,
    // r14/r15/r16 hold the arguments and entry point consumed by
    // `bootstrap_green_task` when a fresh context is resumed; in the default
    // backend they are also ordinary callee-saved registers.
    r14: usize,
    r15: usize,
    r16: usize,
    // Remaining callee-saved general registers, used by the default backend
    // only, except r30/r31 which the clobber_abi backend also saves by hand.
    r17: usize,
    r18: usize,
    r19: usize,
    r20: usize,
    r21: usize,
    r22: usize,
    r23: usize,
    r24: usize,
    r25: usize,
    r26: usize,
    r27: usize,
    r28: usize,
    r29: usize,
    r30: usize,
    r31: usize,
    // unused slots: the hand-written swap starts the floating point array 32
    // words into the context.
    _pad: [usize; 9],
    // all non-volatile floating point registers f14--f31, used by the default
    // backend only
    f: [f64; 18],
    // all non-volatile vector registers v20--v31, used by the default backend
    // only. u128 is used because f128 is not stable on powerpc64 in Rust.
    vr: [u128; 12],
}

const _: () = assert!(std::mem::offset_of!(Registers, pc) == 0);
const _: () = assert!(std::mem::offset_of!(Registers, cr) == 8);
const _: () = assert!(std::mem::offset_of!(Registers, sp) == 16);
const _: () = assert!(std::mem::offset_of!(Registers, toc) == 24);
const _: () = assert!(std::mem::offset_of!(Registers, r12) == 32);
const _: () = assert!(std::mem::offset_of!(Registers, r14) == 40);
const _: () = assert!(std::mem::offset_of!(Registers, r31) == 176);
const _: () = assert!(std::mem::offset_of!(Registers, _pad) == 184);
const _: () = assert!(std::mem::offset_of!(Registers, f) == 256);
const _: () = assert!(std::mem::offset_of!(Registers, vr) == 400);
const _: () = assert!(std::mem::size_of::<Registers>() == 592);

// The address the context starts executing at. On ELFv2 a function pointer is
// already the code entry. On ELFv1 it points to a function descriptor whose
// first word is the entry point (the asm file defines that descriptor for
// bootstrap_green_task).
#[cfg(target_abi = "elfv1")]
fn bootstrap_entry() -> usize {
    unsafe { (bootstrap_green_task as *const () as *const usize).read() }
}

#[cfg(not(target_abi = "elfv1"))]
fn bootstrap_entry() -> usize {
    bootstrap_green_task as *const () as usize
}

// size of the ELF linkage area in words (the same layout in ELFv1 and ELFv2)
const LINKAGE_AREA: isize = 4;

impl Registers {
    pub fn prefetch(&self) {
        unsafe {
            prefetch(&self.pc);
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
    // Leave room for the ELF linkage area (back chain, CR, LR and TOC save
    // words). The entry function saves LR into `16(sp)`, which must not land
    // on the data stored right above the stack end.
    let sp = mut_offset(sp, -LINKAGE_AREA);

    regs.sp = sp as usize;

    // parameters passed in non-volatile regs and moved to ABI regs in bootstrap_green_task
    regs.r14 = arg;
    regs.r15 = arg2 as usize;
    regs.r16 = fptr as usize;

    let entry = bootstrap_entry();
    regs.pc = entry;
    regs.r12 = entry;
}

// Default implementation: `swap_registers` lives in the .S file and writes
// the whole callee-saved register set to and from `Registers`.
#[cfg(not(feature = "clobber_abi"))]
extern "C" {
    #[allow(improper_ctypes)] // allow declaring u128 in Registers (since f128 is not stable yet)
    pub fn swap_registers(out_regs: *mut Registers, in_regs: *const Registers);
}

/// Suspend the current context into `out_regs` and resume `in_regs`.
///
/// The compiler already knows which registers are caller-saved through
/// `clobber_abi("C")`, and r14--r29, f14--f31, v20--v31 and cr2--cr4 are
/// declared clobbers too, so values live in them are spilled to the current
/// stack (which the saved `sp` preserves) instead of being written to the
/// context.
///
/// # Safety
///
/// `in_regs` must hold a previously saved or initialized register set, and
/// `out_regs` and `in_regs` must not alias.
#[cfg(feature = "clobber_abi")]
#[inline(always)]
pub unsafe fn swap_registers(out_regs: *mut Registers, in_regs: *const Registers) {
    core::arch::asm!(
        // Save the resume address, sp, the TOC pointer and r30/r31. r2 is
        // reserved by the ABI, and r30 and r31 (the frame pointer) are used
        // internally by LLVM, so they cannot be named as asm operands. `bl`
        // puts the address of `1:` in lr; adding the distance to `2:` yields
        // the resume address. r5 is a clobbered scratch register: r0 cannot
        // be used as the base of addi, where it means the literal zero.
        "bl 1f",
        "1: mflr %r5",
        "addi %r5, %r5, (2f - 1b)",
        "std %r5, 0(%r3)",
        "mr %r0, %r1",
        "std %r0, 16(%r3)",
        "std %r2, 24(%r3)",
        "std %r30, 168(%r3)",
        "std %r31, 176(%r3)",

        // Load the target context. r14/r15/r16 carry the bootstrap arguments
        // for a freshly initialized context; on later switches their stale
        // values are harmless because r14--r29 are declared clobbered below
        // and r30/r31 are restored by hand.
        "ld %r30, 168(%r4)",
        "ld %r31, 176(%r4)",
        "ld %r14, 40(%r4)",
        "ld %r15, 48(%r4)",
        "ld %r16, 56(%r4)",
        "ld %r2, 24(%r4)",
        "ld %r0, 16(%r4)",
        "mr %r1, %r0",
        "ld %r0, 0(%r4)",
        "mtlr %r0",
        "blr",

        // Resuming this context lands here, with sp, the TOC pointer and
        // r30/r31 restored.
        "2:",

        // r3 = out_regs, r4 = in_regs. The compiler may treat both as
        // clobbered after the asm thanks to clobber_abi.
        in("r3") out_regs,
        in("r4") in_regs,

        // Callee-saved registers that are not carried in the context. The
        // compiler spills live values to the context's stack and reloads them
        // when execution returns to `2:`. r30/r31 are excluded because they
        // cannot be named as asm operands, so the asm saves and restores them
        // above.
        lateout("r14") _, lateout("r15") _, lateout("r16") _, lateout("r17") _,
        lateout("r18") _, lateout("r19") _, lateout("r20") _, lateout("r21") _,
        lateout("r22") _, lateout("r23") _, lateout("r24") _, lateout("r25") _,
        lateout("r26") _, lateout("r27") _, lateout("r28") _, lateout("r29") _,

        // Callee-saved floating point, vector registers and the non-volatile
        // condition register fields (the C ABI covers cr0, cr1 and cr5--cr7).
        lateout("f14") _, lateout("f15") _, lateout("f16") _, lateout("f17") _,
        lateout("f18") _, lateout("f19") _, lateout("f20") _, lateout("f21") _,
        lateout("f22") _, lateout("f23") _, lateout("f24") _, lateout("f25") _,
        lateout("f26") _, lateout("f27") _, lateout("f28") _, lateout("f29") _,
        lateout("f30") _, lateout("f31") _,
        lateout("v20") _, lateout("v21") _, lateout("v22") _, lateout("v23") _,
        lateout("v24") _, lateout("v25") _, lateout("v26") _, lateout("v27") _,
        lateout("v28") _, lateout("v29") _, lateout("v30") _, lateout("v31") _,
        lateout("cr2") _, lateout("cr3") _, lateout("cr4") _,

        // r0, r3--r12, f0--f13, the volatile condition register fields, ctr,
        // lr and xer.
        clobber_abi("C"),
    );
}
