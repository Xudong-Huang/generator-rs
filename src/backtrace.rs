//! Best-effort backtrace for generator stack overflows.
//!
//! The overflow handler runs on the faulting thread (on an alternate signal
//! stack on Unix, or on the overflowed stack on Windows) and must not
//! allocate, so it only records the faulting instruction pointer, stack
//! pointer, frame pointer and (on Windows x86_64) the nonvolatile registers
//! in the generator's [`Context`]. The backtrace is walked and printed later,
//! back on the parent stack, by [`print_overflow`]: the generator frames are
//! still intact there because an overflow abandons them without unwinding,
//! and the stack mapping stays alive until the generator is dropped or
//! re-initialized.
//!
//! Frames are walked with the frame pointer chain where the ABI provides one,
//! and with `RtlVirtualUnwind` on Windows x86_64, which uses unwind tables.
//! The printed frames include a concrete symbolizer command (with
//! `rustfilt` for demangling) for each module so the addresses can be mapped
//! back to source files.

use crate::rt::{Context, FaultRegs};
use crate::stack::Stack;

/// Maximum number of frames printed for one overflow.
const MAX_FRAMES: usize = 64;

/// How one frame address was resolved for printing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(all(unix, not(target_os = "aix"))),
    allow(dead_code, reason = "symbol names are only resolved on Unix")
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
    // Offsets of the frames in the form each platform's symbolizer expects,
    // grouped by module file, so the exact symbolizer command can be printed
    // for each module.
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
            eprintln!("  {}", symbolize_command(file, offsets));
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

/// Build the command that resolves the given offsets to source files and
/// lines, demangling Rust symbol names through `rustfilt`.
///
/// On Unix and Windows MSVC the offsets are module-relative addresses:
/// `addr2line` expects them for ELF, and `llvm-symbolizer --relative-address`
/// expects them for relocated PDBs and DWARF images. Windows GNU `addr2line`
/// instead expects the image virtual address (preferred image base plus the
/// module-relative address).
fn symbolize_command(file: &str, offsets: &[usize]) -> String {
    use std::fmt::Write as _;

    #[cfg(all(windows, target_env = "msvc"))]
    let mut cmd = format!(
        "llvm-symbolizer --obj={} --relative-address --inlines",
        windows_quote(file)
    );
    #[cfg(all(windows, not(target_env = "msvc")))]
    let mut cmd = format!("addr2line -e {} -f -i", windows_quote(file));
    #[cfg(not(windows))]
    let mut cmd = format!("addr2line -e {} -f -i", shell_quote(file));

    for &offset in offsets {
        // Writing to a String cannot fail.
        let _ = write!(cmd, " 0x{offset:x}");
    }
    cmd.push_str(" | rustfilt");
    cmd
}

/// Quote `arg` for cmd.exe, PowerShell and POSIX shells on Windows.
#[cfg(windows)]
fn windows_quote(arg: &str) -> String {
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('"');
    for ch in arg.chars() {
        if ch == '"' {
            quoted.push_str("\\\"");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('"');
    quoted
}

/// Quote `arg` for a POSIX shell when it contains characters that would be
/// interpreted by the shell.
#[cfg(not(windows))]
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
#[cfg(not(all(windows, target_arch = "x86_64")))]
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

/// Collect the faulting instruction pointer followed by the return addresses
/// of its callers using the Win64 unwind tables.
///
/// The faulting registers are loaded into a `CONTEXT` and `RtlVirtualUnwind`
/// walks the abandoned frames. A missing function entry denotes a leaf
/// function, whose return address is at `[rsp]`. The walk stops when the
/// return address is zero, unwinding makes no progress, or the restored stack
/// pointer leaves the generator stack.
#[cfg(all(windows, target_arch = "x86_64"))]
fn collect_frames(regs: FaultRegs, lo: usize, hi: usize) -> Vec<usize> {
    use crate::stack::sys::windows_bindings::{RtlLookupFunctionEntry, RtlVirtualUnwind, CONTEXT};

    // CONTEXT_AMD64 | CONTEXT_CONTROL | CONTEXT_INTEGER | CONTEXT_FLOATING_POINT
    const CONTEXT_FLAGS: u32 = 0x0010_0000 | 0x1 | 0x2 | 0x8;
    const UNW_FLAG_NHANDLER: u32 = 0;

    let mut frames = Vec::new();
    if regs.pc == 0 {
        return frames;
    }
    frames.push(regs.pc);

    let mut ctx = CONTEXT {
        ContextFlags: CONTEXT_FLAGS,
        Rip: regs.pc as u64,
        Rsp: regs.sp as u64,
        Rbp: regs.fp as u64,
        Rbx: regs.nonvolatile.rbx as u64,
        Rsi: regs.nonvolatile.rsi as u64,
        Rdi: regs.nonvolatile.rdi as u64,
        R12: regs.nonvolatile.r12 as u64,
        R13: regs.nonvolatile.r13 as u64,
        R14: regs.nonvolatile.r14 as u64,
        R15: regs.nonvolatile.r15 as u64,
        ..CONTEXT::default()
    };

    while frames.len() < MAX_FRAMES {
        let control_pc = ctx.Rip;
        let prev_rsp = ctx.Rsp;

        let mut image_base = 0u64;
        // SAFETY: `RtlLookupFunctionEntry` only reads the loaded module's
        // unwind tables for `control_pc`.
        let entry =
            unsafe { RtlLookupFunctionEntry(control_pc, &mut image_base, std::ptr::null_mut()) };
        if entry.is_null() {
            // Leaf function: the return address is at the top of the stack.
            let Some(ret) = read_leaf_return(ctx.Rsp as usize, lo, hi) else {
                break;
            };
            ctx.Rip = ret as u64;
            ctx.Rsp = ctx.Rsp.wrapping_add(std::mem::size_of::<usize>() as u64);
        } else {
            let mut handler_data: *mut std::ffi::c_void = std::ptr::null_mut();
            let mut establisher_frame = 0u64;
            // SAFETY: `entry` came from `RtlLookupFunctionEntry` for
            // `control_pc` with its `image_base`, and `ctx` is a full CONTEXT
            // initialized from the faulting registers. The abandoned stack
            // frames remain mapped and readable until the generator is
            // dropped or re-initialized.
            unsafe {
                RtlVirtualUnwind(
                    UNW_FLAG_NHANDLER,
                    image_base,
                    control_pc,
                    entry,
                    &mut ctx,
                    &mut handler_data,
                    &mut establisher_frame,
                    std::ptr::null_mut(),
                );
            }
        }

        // Stop at the end of the chain, when unwinding made no progress, or
        // when the restored stack pointer left the generator stack.
        // Recursive calls can return to the same PC at successively higher
        // stack addresses, so only a non-increasing stack pointer means
        // unwinding made no progress.
        if ctx.Rip == 0 || ctx.Rsp <= prev_rsp {
            break;
        }
        if ctx.Rsp < lo as u64 || ctx.Rsp > hi as u64 {
            break;
        }
        frames.push(ctx.Rip as usize);
    }
    frames
}

/// Read the return address of a leaf function from `[rsp]`.
#[cfg(all(windows, target_arch = "x86_64"))]
fn read_leaf_return(sp: usize, lo: usize, hi: usize) -> Option<usize> {
    let word = std::mem::size_of::<usize>();
    let end = sp.checked_add(word)?;
    if sp < lo || !sp.is_multiple_of(word) || end > hi {
        return None;
    }
    // SAFETY: `lo..hi` is the generator stack mapping, which is readable (the
    // guard page below `lo` was cleared when the overflow was delivered), and
    // the bounds check above keeps the read inside it.
    Some(unsafe { *(sp as *const usize) })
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

/// Frame walking is not implemented for this target (an architecture whose
/// frame layout is not handled); only the faulting instruction pointer is
/// printed.
#[cfg(not(any(
    target_arch = "x86",
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "riscv64",
    target_arch = "loongarch64"
)))]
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

/// Print one frame, resolving the containing module on Windows.
///
/// Windows has no `dladdr`; the module base comes from `GetModuleHandleExW`
/// and its path from `GetModuleFileNameW`. The printed offset is module-relative
/// on MSVC or the image virtual address expected by GNU addr2line.
#[cfg(windows)]
fn print_frame(index: usize, addr: usize) -> (Frame, Option<(String, usize)>) {
    // Return addresses point after the call instruction; step back one byte
    // so the lookup stays inside the calling function. The faulting
    // instruction pointer is used as is.
    let lookup = if index == 0 {
        addr
    } else {
        addr.saturating_sub(1)
    };

    match resolve_module(lookup) {
        Some((file, offset)) => {
            eprintln!("{index:4}: 0x{addr:016x} ({file}+0x{offset:x})");
            (Frame::Unnamed, Some((file, offset)))
        }
        None => {
            eprintln!("{index:4}: 0x{addr:016x}");
            (Frame::Unnamed, None)
        }
    }
}

/// Resolve `addr` to the containing module's file name and the offset the
/// platform symbolizer expects.
#[cfg(windows)]
fn resolve_module(addr: usize) -> Option<(String, usize)> {
    use crate::stack::sys::windows_bindings::{
        GetModuleFileNameW, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
        GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    };

    let flags = (GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
        | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT) as u32;
    let mut module = std::ptr::null_mut();
    // SAFETY: `addr` is an address in the abandoned generator frames; the
    // lookup only reads the loader's module table.
    let found = unsafe { GetModuleHandleExW(flags, addr as *const u16, &mut module) };
    if found == 0 || module.is_null() {
        return None;
    }
    let base = module as usize;

    let mut buf = vec![0u16; 260];
    let len = loop {
        // SAFETY: `module` is a live module handle and `buf` is writable for
        // `buf.len()` UTF-16 code units.
        let len = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) };
        if len == 0 {
            return None;
        }
        if (len as usize) < buf.len() {
            break len as usize;
        }
        if buf.len() >= 32 * 1024 {
            return None;
        }
        buf.resize(buf.len() * 2, 0);
    };
    let file = String::from_utf16_lossy(&buf[..len]);

    let offset = addr.wrapping_sub(base);
    // Windows updates the mapped PE header's ImageBase when it relocates the
    // image, so GNU addr2line needs the preferred base read from the image on
    // disk. MSVC `llvm-symbolizer` takes the module-relative offset directly.
    #[cfg(all(windows, not(target_env = "msvc")))]
    let offset = preferred_image_base(&file)
        .map(|preferred| offset.wrapping_add(preferred))
        .unwrap_or(offset);
    Some((file, offset))
}

/// Read the preferred image base from the PE file at `path`.
///
/// The loader can overwrite ImageBase in the mapped headers, so the on-disk
/// file is the authoritative source for the address GNU addr2line expects.
#[cfg(all(windows, not(target_env = "msvc")))]
fn preferred_image_base(path: &str) -> Option<usize> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(path).ok()?;
    let mut dos_header = [0u8; 64];
    file.read_exact(&mut dos_header).ok()?;
    if u16::from_le_bytes(dos_header[..2].try_into().ok()?) != 0x5a4d {
        return None;
    }
    let e_lfanew = i32::from_le_bytes(dos_header[0x3c..0x40].try_into().ok()?);
    if !(0..0x1000_0000).contains(&e_lfanew) {
        return None;
    }

    let nt = u64::try_from(e_lfanew).ok()?;
    file.seek(SeekFrom::Start(nt)).ok()?;
    let mut signature = [0u8; 4];
    file.read_exact(&mut signature).ok()?;
    if u32::from_le_bytes(signature) != 0x0000_4550 {
        return None;
    }

    // The optional header follows the 20-byte COFF file header after the
    // 4-byte PE signature.
    let optional = nt + 24;
    file.seek(SeekFrom::Start(optional)).ok()?;
    let mut magic = [0u8; 2];
    file.read_exact(&mut magic).ok()?;
    match u16::from_le_bytes(magic) {
        0x010b => {
            file.seek(SeekFrom::Start(optional + 28)).ok()?;
            let mut image_base = [0u8; 4];
            file.read_exact(&mut image_base).ok()?;
            Some(u32::from_le_bytes(image_base) as usize)
        }
        0x020b => {
            file.seek(SeekFrom::Start(optional + 24)).ok()?;
            let mut image_base = [0u8; 8];
            file.read_exact(&mut image_base).ok()?;
            usize::try_from(u64::from_le_bytes(image_base)).ok()
        }
        _ => None,
    }
}

/// Print one frame as a raw address: symbol resolution is not available.
#[cfg(not(any(all(unix, not(target_os = "aix")), windows)))]
fn print_frame(index: usize, addr: usize) -> (Frame, Option<(String, usize)>) {
    eprintln!("{index:4}: 0x{addr:016x}");
    (Frame::Unnamed, None)
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn print_no_call_stack_hint() {
    eprintln!(
        "note: call stack unavailable (could not unwind past the faulting \
         frame); run the program under a debugger to see its callers"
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

    /// Build faulting registers, leaving platform-specific fields at zero.
    fn fault_regs(pc: usize, sp: usize, fp: usize) -> FaultRegs {
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            FaultRegs {
                pc,
                sp,
                fp,
                nonvolatile: Default::default(),
            }
        }
        #[cfg(not(all(windows, target_arch = "x86_64")))]
        {
            FaultRegs { pc, sp, fp }
        }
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
        let regs = fault_regs(PC, lo, lo);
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
        let regs = fault_regs(PC, lo, lo + 2 * word);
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
    fn windows_x64_walks_leaf_frames_and_stops_at_zero() {
        // `PC` is not inside a loaded module, so it is treated as a leaf
        // function whose return address sits at `[rsp]`. Repeated return
        // addresses represent recursion at different stack depths.
        let stack: [usize; 16] = std::array::from_fn(|i| match i {
            0 | 1 => 0x1234,
            _ => 0,
        });
        let word = std::mem::size_of::<usize>();
        let lo = stack.as_ptr() as usize;
        let hi = (lo + stack.len() * word) & !(16 - 1);
        let regs = fault_regs(PC, lo, 0);
        assert_eq!(collect_frames(regs, lo, hi), vec![PC, 0x1234, 0x1234]);
    }

    #[cfg(not(all(windows, target_arch = "x86_64")))]
    #[test]
    fn stops_without_a_frame_pointer() {
        let regs = fault_regs(PC, 0x2000, 0);
        assert_eq!(collect_frames(regs, 0x1000, 0x4000), vec![PC]);
    }

    #[cfg(not(all(windows, target_arch = "x86_64")))]
    #[test]
    fn rejects_frame_pointer_below_stack_pointer() {
        let regs = fault_regs(PC, 0x2000, 0x1000);
        assert_eq!(collect_frames(regs, 0x1000, 0x4000), vec![PC]);
    }

    #[test]
    fn builds_symbolize_command() {
        #[cfg(not(windows))]
        {
            assert_eq!(
                symbolize_command("/tmp/bin", &[0x416a7, 0x10]),
                "addr2line -e /tmp/bin -f -i 0x416a7 0x10 | rustfilt"
            );
            assert_eq!(
                symbolize_command("/tmp/my bin", &[0x1]),
                "addr2line -e '/tmp/my bin' -f -i 0x1 | rustfilt"
            );
            assert_eq!(shell_quote("/tmp/it's"), "'/tmp/it'\\''s'");
        }
        #[cfg(all(windows, target_env = "msvc"))]
        {
            assert_eq!(
                symbolize_command(r"C:\bin\app.exe", &[0x400016a7, 0x10]),
                "llvm-symbolizer --obj=\"C:\\bin\\app.exe\" --relative-address --inlines 0x400016a7 0x10 | rustfilt"
            );
            assert_eq!(
                symbolize_command(r"C:\my bin\app.exe", &[0x1]),
                "llvm-symbolizer --obj=\"C:\\my bin\\app.exe\" --relative-address --inlines 0x1 | rustfilt"
            );
        }
        #[cfg(all(windows, not(target_env = "msvc")))]
        {
            assert_eq!(
                symbolize_command(r"C:\bin\app.exe", &[0x400016a7, 0x10]),
                "addr2line -e \"C:\\bin\\app.exe\" -f -i 0x400016a7 0x10 | rustfilt"
            );
            assert_eq!(
                symbolize_command(r"C:\my bin\app.exe", &[0x1]),
                "addr2line -e \"C:\\my bin\\app.exe\" -f -i 0x1 | rustfilt"
            );
        }
    }

    #[cfg(not(all(windows, target_arch = "x86_64")))]
    #[test]
    fn stops_on_out_of_range_frame_pointer() {
        let stack = [0usize; 16];
        let word = std::mem::size_of::<usize>();
        let lo = stack.as_ptr() as usize;
        let hi = (lo + 8 * word) & !(16 - 1);
        let regs = fault_regs(PC, lo, hi + word);
        assert_eq!(collect_frames(regs, lo, hi), vec![PC]);
    }
}
