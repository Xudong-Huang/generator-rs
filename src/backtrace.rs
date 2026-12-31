//! Best-effort backtrace for generator stack overflows.
//!
//! The overflow handler runs on the faulting thread (on an alternate signal
//! stack on Unix, or on the overflowed stack on Windows) and must not
//! allocate, so it only records the faulting instruction pointer, stack
//! pointer and frame pointer in the generator's [`Context`]. The backtrace is
//! walked and printed later, back on the parent stack, by [`print_overflow`]:
//! the generator frames are still intact there because an overflow abandons
//! them without unwinding, and the stack mapping stays alive until the
//! generator is dropped or re-initialized.

use crate::rt::{Context, FaultRegs};
use crate::stack::Stack;

/// Maximum number of frames printed for one overflow.
const MAX_FRAMES: usize = 64;

/// How one frame address was resolved for printing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(all(unix, not(target_os = "aix"))),
    allow(dead_code, reason = "symbol resolution is only available on Unix")
)]
enum Frame {
    /// The address was printed with a symbol name.
    Named,
    /// The address was printed with a mangled symbol name.
    Mangled,
    /// The address was printed without a symbol name.
    Unnamed,
}

/// Walk the abandoned frames of `stack` and print a best-effort backtrace.
///
/// Called on the parent stack after the overflow handler has switched back,
/// where allocating and calling into libc is safe again.
#[cold]
#[inline(never)]
pub(crate) fn print_overflow(context: &Context, stack: &Stack) {
    let regs = context.overflow_regs;
    if regs.pc == 0 {
        eprintln!(
            "note: stack backtrace is not available on this platform; \
             run the program under a debugger to locate the overflowing call"
        );
        return;
    }

    // The generator starts with its stack pointer at `align_down(stack.end())`;
    // all frames live below that address and above `stack.begin()`.
    let lo = stack.begin() as usize;
    let hi = (stack.end() as usize) & !(16 - 1);
    let frames = collect_frames(regs, lo, hi);

    eprintln!("stack backtrace:");
    let mut named = false;
    let mut mangled = false;
    // Module-relative offsets of the frames, grouped by module file, so the
    // exact `addr2line` command can be printed for each module.
    let mut modules: Vec<(String, Vec<usize>)> = Vec::new();
    for (index, &addr) in frames.iter().enumerate() {
        let (frame, module) = print_frame(index, addr);
        match frame {
            Frame::Named => named = true,
            Frame::Mangled => {
                named = true;
                mangled = true;
            }
            Frame::Unnamed => {}
        }
        if let Some((file, offset)) = module {
            if let Some((_, offsets)) = modules.iter_mut().find(|(name, _)| *name == file) {
                offsets.push(offset);
            } else {
                modules.push((file, vec![offset]));
            }
        }
    }

    if !modules.is_empty() {
        eprintln!("note: locate source files with:");
        for (file, offsets) in &modules {
            eprintln!("  {}", addr2line_command(file, offsets));
        }
    }

    if mangled {
        eprintln!("note: symbol names are mangled; use `rustfilt` or `c++filt` to demangle them");
    }

    if frames.len() <= 1 {
        print_no_call_stack_hint();
    } else if !named && modules.is_empty() {
        print_no_symbols_hint();
    }
}

/// Build the `addr2line` command that resolves the given module-relative
/// offsets to source files and lines, demangling Rust symbol names through
/// `rustfilt`.
fn addr2line_command(file: &str, offsets: &[usize]) -> String {
    use std::fmt::Write as _;

    let mut cmd = format!("addr2line -e {} -f -i", shell_quote(file));
    for &offset in offsets {
        // Writing to a String cannot fail.
        let _ = write!(cmd, " 0x{offset:x}");
    }
    cmd.push_str(" | rustfilt");
    cmd
}

/// Quote `arg` for a POSIX shell when it contains characters that would be
/// interpreted by the shell.
fn shell_quote(arg: &str) -> String {
    let safe = !arg.is_empty()
        && arg.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b'+' | b':' | b'=')
        });
    if safe {
        return arg.to_string();
    }

    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

/// Collect the faulting instruction pointer followed by the return addresses
/// of its callers.
///
/// Only reads within `lo..hi`, which is the mapped generator stack; the guard
/// page sits below `lo`. A frame pointer that is missing, outside the stack,
/// or does not form a chain of increasing addresses ends the walk, so the
/// worst a stale register can do is produce a short or bogus chain.
fn collect_frames(regs: FaultRegs, lo: usize, hi: usize) -> Vec<usize> {
    let mut frames = Vec::new();
    if regs.pc != 0 {
        frames.push(regs.pc);
    }

    // A frame pointer below the current stack pointer cannot belong to the
    // call chain; this rejects a register left over from other uses (for
    // example RBP in a build without frame pointers).
    let mut fp = regs.fp;
    if fp == 0 || fp < regs.sp {
        return frames;
    }

    while frames.len() < MAX_FRAMES {
        let Some((prev_fp, ret)) = read_frame(fp, lo, hi) else {
            break;
        };
        if ret != 0 {
            frames.push(ret);
        }
        // Callers sit at higher addresses. A chain that does not move up, or
        // that leaves the stack, is corrupt or has reached the top.
        if prev_fp <= fp || prev_fp >= hi {
            break;
        }
        fp = prev_fp;
    }
    frames
}

/// Read one frame record as `(previous frame pointer, return address)`.
///
/// x86, x86_64, aarch64 and arm frame pointers point at the record itself:
/// `[fp]` holds the caller's frame pointer and `[fp + word]` the return
/// address (the saved link register on aarch64 and arm).
///
/// Windows x86_64 is excluded: the x64 ABI unwinds with pdata/xdata unwind
/// information rather than a frame pointer chain, and LLVM's frame pointer
/// points into the middle of the frame (`lea rbp, [rsp + offset]`), so `[rbp]`
/// is a local, not the caller's frame pointer.
///
/// Returns `None` when `fp` does not point at a frame record inside the
/// stack.
#[cfg(any(
    target_arch = "x86",
    target_arch = "aarch64",
    target_arch = "arm",
    all(target_arch = "x86_64", not(windows))
))]
fn read_frame(fp: usize, lo: usize, hi: usize) -> Option<(usize, usize)> {
    let word = std::mem::size_of::<usize>();
    let end = fp.checked_add(2 * word)?;
    if fp < lo || !fp.is_multiple_of(word) || end > hi {
        return None;
    }
    // SAFETY: `lo..hi` is the generator stack mapping, which is readable
    // (only the guard page below `lo` is inaccessible), and the bounds check
    // above keeps both reads inside it.
    let prev_fp = unsafe { *(fp as *const usize) };
    let ret = unsafe { *((fp + word) as *const usize) };
    #[cfg(target_arch = "arm")]
    let ret = {
        // Thumb return addresses carry bit 0 as the instruction-set selector.
        ret & !1
    };
    Some((prev_fp, ret))
}

/// Read one frame record as `(previous frame pointer, return address)`.
///
/// RISC-V and LoongArch frame pointers point at the base of the frame: the
/// saved frame pointer is at `fp - 2 * word` and the return address at
/// `fp - word`.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
fn read_frame(fp: usize, lo: usize, hi: usize) -> Option<(usize, usize)> {
    let word = std::mem::size_of::<usize>();
    if !fp.is_multiple_of(word) || fp < lo.checked_add(2 * word)? || fp > hi {
        return None;
    }
    // SAFETY: `lo..hi` is the generator stack mapping, which is readable
    // (only the guard page below `lo` is inaccessible), and the bounds check
    // above keeps both reads inside it.
    let prev_fp = unsafe { *((fp - 2 * word) as *const usize) };
    let ret = unsafe { *((fp - word) as *const usize) };
    Some((prev_fp, ret))
}

/// Frame walking is not implemented for this target (Windows x86_64, or an
/// architecture whose frame layout is not handled); only the faulting
/// instruction pointer is printed.
#[cfg(any(
    all(windows, target_arch = "x86_64"),
    not(any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "riscv64",
        target_arch = "loongarch64"
    ))
))]
fn read_frame(_fp: usize, _lo: usize, _hi: usize) -> Option<(usize, usize)> {
    None
}

/// Print one frame, resolving it with `dladdr` where available.
///
/// Returns how the frame was classified and, when the containing module is
/// known, its file and the module-relative offset to pass to `addr2line`.
#[cfg(all(unix, not(target_os = "aix")))]
fn print_frame(index: usize, addr: usize) -> (Frame, Option<(String, usize)>) {
    use std::ffi::CStr;

    // Return addresses point after the call instruction; step back one byte
    // so the lookup stays inside the calling function. The faulting
    // instruction pointer is used as is.
    let lookup = if index == 0 {
        addr
    } else {
        addr.saturating_sub(1)
    };

    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    let resolved = unsafe { libc::dladdr(lookup as *const libc::c_void, &mut info) } != 0;

    let module = if resolved && !info.dli_fname.is_null() {
        let file = unsafe { CStr::from_ptr(info.dli_fname) }.to_string_lossy();
        let offset = lookup.wrapping_sub(info.dli_fbase as usize);
        Some((file.into_owned(), offset))
    } else {
        None
    };

    let symbol = if resolved && !info.dli_sname.is_null() {
        let name = unsafe { CStr::from_ptr(info.dli_sname) }.to_string_lossy();
        let offset = lookup.wrapping_sub(info.dli_saddr as usize);
        Some((name.into_owned(), offset))
    } else {
        None
    };

    match (symbol, module) {
        (Some((name, sym_offset)), Some((file, module_offset))) => {
            eprintln!(
                "{index:4}: 0x{addr:016x} {name}+0x{sym_offset:x} ({file}+0x{module_offset:x})"
            );
            let frame = classify_symbol(&name);
            (frame, Some((file, module_offset)))
        }
        (None, Some((file, module_offset))) => {
            eprintln!("{index:4}: 0x{addr:016x} ({file}+0x{module_offset:x})");
            (Frame::Unnamed, Some((file, module_offset)))
        }
        (Some((name, sym_offset)), None) => {
            eprintln!("{index:4}: 0x{addr:016x} {name}+0x{sym_offset:x}");
            let frame = classify_symbol(&name);
            (frame, None)
        }
        (None, None) => {
            eprintln!("{index:4}: 0x{addr:016x}");
            (Frame::Unnamed, None)
        }
    }
}

#[cfg(all(unix, not(target_os = "aix")))]
fn classify_symbol(name: &str) -> Frame {
    if name.starts_with("_ZN") || name.starts_with("_R") {
        Frame::Mangled
    } else {
        Frame::Named
    }
}

/// Print one frame as a raw address: symbol resolution is not available.
#[cfg(not(all(unix, not(target_os = "aix"))))]
fn print_frame(index: usize, addr: usize) -> (Frame, Option<(String, usize)>) {
    eprintln!("{index:4}: 0x{addr:016x}");
    (Frame::Unnamed, None)
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn print_no_call_stack_hint() {
    eprintln!(
        "note: call stack unavailable on Windows x64 (it unwinds with unwind \
         tables, not a frame pointer chain); run the program under a debugger \
         to see the callers of the address above"
    );
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
fn print_no_call_stack_hint() {
    eprintln!(
        "note: call stack unavailable (no usable frame pointer); \
         rebuild with `-C force-frame-pointers=yes` for a full backtrace"
    );
}

#[cfg(all(unix, not(target_os = "aix")))]
fn print_no_symbols_hint() {
    eprintln!(
        "note: symbol names are not available for these addresses; use \
         `addr2line -e <file> <offset>` (or `llvm-symbolizer`) with the \
         file+offset entries above"
    );
}

#[cfg(not(all(unix, not(target_os = "aix"))))]
fn print_no_symbols_hint() {
    eprintln!(
        "note: symbol names are not resolved on this platform; run the program \
         under a debugger or use your toolchain's symbolizer on the addresses above"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const PC: usize = 0x2000;

    /// Fake return address for frame `i`. Even so the ARM Thumb-bit clearing
    /// (`& !1`) leaves it unchanged.
    #[cfg(any(
        target_arch = "x86",
        target_arch = "aarch64",
        target_arch = "arm",
        all(target_arch = "x86_64", not(windows)),
        target_arch = "riscv64",
        target_arch = "loongarch64"
    ))]
    fn fake_ret(i: usize) -> usize {
        0x1000 + i * 2
    }

    /// Build a synthetic stack of `depth` frames using the frame record
    /// layout of this target. Returns the backing storage (kept alive by the
    /// caller), the stack bounds and the faulting registers.
    #[cfg(any(
        target_arch = "x86",
        target_arch = "aarch64",
        target_arch = "arm",
        all(target_arch = "x86_64", not(windows))
    ))]
    fn build_stack(depth: usize) -> (Vec<usize>, usize, usize, FaultRegs) {
        let word = std::mem::size_of::<usize>();
        let mut stack = vec![0usize; depth * 2 + 4];
        let lo = stack.as_ptr() as usize;
        let hi = (lo + stack.len() * word) & !(16 - 1);
        for i in 0..depth {
            let prev = if i + 1 < depth {
                lo + (i + 1) * 2 * word
            } else {
                0
            };
            stack[i * 2] = prev;
            stack[i * 2 + 1] = fake_ret(i);
        }
        let regs = FaultRegs {
            pc: PC,
            sp: lo,
            fp: lo,
        };
        (stack, lo, hi, regs)
    }

    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    fn build_stack(depth: usize) -> (Vec<usize>, usize, usize, FaultRegs) {
        let word = std::mem::size_of::<usize>();
        let mut stack = vec![0usize; (depth + 2) * 2 + 2];
        let lo = stack.as_ptr() as usize;
        let hi = (lo + stack.len() * word) & !(16 - 1);
        for i in 0..depth {
            // Frame `i`'s record is at `lo + i * 2 * word`; its frame pointer
            // is `lo + (i + 1) * 2 * word` (the old stack pointer), so the
            // saved frame pointer sits at `[fp - 2 * word]` and the return
            // address at `[fp - word]`.
            let prev = if i + 1 < depth {
                lo + (i + 2) * 2 * word
            } else {
                0
            };
            stack[i * 2] = prev;
            stack[i * 2 + 1] = fake_ret(i);
        }
        let regs = FaultRegs {
            pc: PC,
            sp: lo,
            fp: lo + 2 * word,
        };
        (stack, lo, hi, regs)
    }

    #[cfg(any(
        target_arch = "x86",
        target_arch = "aarch64",
        target_arch = "arm",
        all(target_arch = "x86_64", not(windows)),
        target_arch = "riscv64",
        target_arch = "loongarch64"
    ))]
    #[test]
    fn walks_frame_pointer_chain() {
        const DEPTH: usize = 8;
        let (_stack, lo, hi, regs) = build_stack(DEPTH);

        let mut expected = vec![PC];
        expected.extend((0..DEPTH).map(fake_ret));
        assert_eq!(collect_frames(regs, lo, hi), expected);
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn windows_x64_reports_only_the_faulting_address() {
        let stack = vec![0usize; 16];
        let word = std::mem::size_of::<usize>();
        let lo = stack.as_ptr() as usize;
        let hi = (lo + stack.len() * word) & !(16 - 1);
        // Even a stack pointer that looks like a frame record is not walked:
        // the x64 ABI has no frame pointer chain.
        let regs = FaultRegs {
            pc: PC,
            sp: lo,
            fp: lo,
        };
        assert_eq!(collect_frames(regs, lo, hi), vec![PC]);
    }

    #[test]
    fn stops_without_a_frame_pointer() {
        let regs = FaultRegs {
            pc: PC,
            sp: 0x2000,
            fp: 0,
        };
        assert_eq!(collect_frames(regs, 0x1000, 0x4000), vec![PC]);
    }

    #[test]
    fn rejects_frame_pointer_below_stack_pointer() {
        let regs = FaultRegs {
            pc: PC,
            sp: 0x2000,
            fp: 0x1000,
        };
        assert_eq!(collect_frames(regs, 0x1000, 0x4000), vec![PC]);
    }

    #[test]
    fn builds_addr2line_command() {
        assert_eq!(
            addr2line_command("/tmp/bin", &[0x416a7, 0x10]),
            "addr2line -e /tmp/bin -f -i 0x416a7 0x10 | rustfilt"
        );
        assert_eq!(
            addr2line_command("/tmp/my bin", &[0x1]),
            "addr2line -e '/tmp/my bin' -f -i 0x1 | rustfilt"
        );
        assert_eq!(shell_quote("/tmp/it's"), "'/tmp/it'\\''s'");
    }

    #[test]
    fn stops_on_out_of_range_frame_pointer() {
        let stack = [0usize; 16];
        let word = std::mem::size_of::<usize>();
        let lo = stack.as_ptr() as usize;
        let hi = (lo + 8 * word) & !(16 - 1);
        let regs = FaultRegs {
            pc: PC,
            sp: lo,
            fp: hi + word,
        };
        assert_eq!(collect_frames(regs, lo, hi), vec![PC]);
    }
}
