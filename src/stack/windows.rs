//! # Windows coroutine stack layout
//!
//! ```text
//! high addresses
//!   +------------------------------------------+
//!   | GeneratorImpl, Context, Func blocks      |  bump allocated from the top
//!   +------------------------------------------+
//!   | sp = align_down(Stack::end())            |
//!   | generator frames (grow downwards)        |  PAGE_READWRITE
//!   +------------------------------------------+  <- Stack::begin(), TEB StackLimit
//!   | guard page                               |  PAGE_READWRITE | PAGE_GUARD
//!   +------------------------------------------+
//!   | stack guarantee pages (STACK_GUARANTEE)  |  PAGE_READWRITE
//!   +------------------------------------------+  <- TEB DeallocationStack, mapping base
//! low addresses
//! ```
//!
//! The guard region below `Stack::begin()` is one guard page plus the stack
//! guarantee pages. Only the page directly below `Stack::begin()` is marked
//! `PAGE_GUARD`; it catches the overflow and is cleared by the kernel when it
//! delivers `EXCEPTION_STACK_OVERFLOW`, which makes it writable for the
//! exception dispatcher and the vectored exception handler. The guarantee
//! pages below it remain writable so they can keep running on the overflowed
//! stack without hitting another guard page (the same role as an alternate
//! signal stack on Unix). `DeallocationStack` is anchored at the mapping base
//! so the stack cannot grow into the guarantee region during normal execution.

use std::io;
use std::mem;
use std::os::raw::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

#[allow(
    non_snake_case,
    non_upper_case_globals,
    non_camel_case_types,
    dead_code,
    clippy::all
)]
mod windows_bindings;

use windows_bindings::{
    GetSystemInfo, VirtualAlloc, VirtualFree, VirtualProtect, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE,
    PAGE_GUARD, PAGE_READWRITE,
};

use super::SysStack;

#[path = "overflow_windows.rs"]
pub mod overflow;

/// Bytes of stack guarantee reserved below the guard page.
///
/// Windows delivers a stack-overflow exception on the overflowed stack, using
/// a stack guarantee region to run the exception dispatcher and vectored
/// handlers. The dispatcher saves the faulting thread's full XSTATE area on
/// that stack on CPUs that enable extended state: AVX-512 adds ~2.5 KiB and
/// AMX (XCR0 bits 17-18, common on newer Xeon hosts) grows the XSAVE area to
/// 0x2b00 bytes, which alone exceeds the 8 KiB a single guard and guarantee
/// page provide and kills the process with `STATUS_STACK_OVERFLOW` before any
/// handler runs. Match Rust's own runtime (`SetThreadStackGuarantee(0x5000)`)
/// so the dispatcher plus a debug-build handler fit even when the faulting
/// stack pointer is at the bottom of the usable stack.
const STACK_GUARANTEE: usize = 0x5000;

/// Size of the stack guarantee region in bytes, rounded up to whole pages so
/// the guarded region stays page aligned.
fn guarantee_size() -> usize {
    STACK_GUARANTEE.next_multiple_of(page_size())
}

/// Size of the guard region below the usable stack: one guard page plus the
/// stack guarantee pages.
///
/// The guard page detects the overflow, and the guarantee pages give Windows
/// room to deliver the exception and run its handlers once the stack is
/// exhausted (the same role as an alternate signal stack on Unix).
pub fn guard_size() -> usize {
    page_size() + guarantee_size()
}

pub unsafe fn allocate_stack(size: usize) -> io::Result<SysStack> {
    // `size` includes the guard page and rounding slack added by
    // `SysStack::allocate`; reserve the stack guarantee below all of it.
    let total = size
        .checked_add(guarantee_size())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "stack size overflow"))?;
    let ptr = VirtualAlloc(
        std::ptr::null_mut(),
        total,
        (MEM_COMMIT | MEM_RESERVE) as u32,
        PAGE_READWRITE as u32,
    );

    if ptr.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(SysStack::new(ptr.cast::<u8>().add(total).cast(), ptr))
    }
}

pub unsafe fn protect_stack(stack: &SysStack) -> io::Result<SysStack> {
    let page_size = page_size();
    let guarantee = guarantee_size();
    let guard = guard_size();
    let mut old_prot = mem::zeroed();

    debug_assert!(stack.len().is_multiple_of(page_size) && stack.len() != 0);

    // Only the page directly below the usable stack is a guard page. A stack
    // overflow faults on it, and the kernel clears the guard bit when it
    // delivers the stack-overflow exception; the guarantee pages below stay
    // writable so the exception dispatcher and the handler can run on the
    // overflowed stack.
    let guard_page = stack.bottom().cast::<u8>().add(guarantee).cast::<c_void>();
    if VirtualProtect(
        guard_page,
        page_size,
        (PAGE_READWRITE | PAGE_GUARD) as u32,
        &mut old_prot,
    ) == 0
    {
        return Err(io::Error::last_os_error());
    }

    let bottom = stack.bottom().cast::<u8>().add(guard).cast::<c_void>();
    Ok(SysStack::new(stack.top(), bottom))
}

pub unsafe fn deallocate_stack(ptr: *mut c_void, _: usize) {
    let _ = VirtualFree(ptr, 0, MEM_RELEASE as u32);
}

/// Re-arm the guard page of a stack whose generator is being re-initialized.
///
/// Windows clears the `PAGE_GUARD` bit on the guard page when it delivers
/// `EXCEPTION_STACK_OVERFLOW`, so a reused stack would no longer fault there
/// on its next overflow. Restore the protection that `protect_stack` set for
/// the page directly below the usable stack.
pub unsafe fn rearm_guard(stack: &SysStack) -> io::Result<()> {
    let page_size = page_size();
    let mut old_prot = mem::zeroed();
    let guard_page = stack.bottom().cast::<u8>().sub(page_size).cast::<c_void>();
    if VirtualProtect(
        guard_page,
        page_size,
        (PAGE_READWRITE | PAGE_GUARD) as u32,
        &mut old_prot,
    ) == 0
    {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub fn page_size() -> usize {
    static PAGE_SIZE: AtomicUsize = AtomicUsize::new(0);

    let mut ret = PAGE_SIZE.load(Ordering::Relaxed);

    if ret == 0 {
        ret = unsafe {
            let mut info = mem::zeroed();
            GetSystemInfo(&mut info);
            info.dwPageSize as usize
        };

        PAGE_SIZE.store(ret, Ordering::Relaxed);
    }

    ret
}

// Windows does not seem to provide a stack limit API
pub fn min_stack_size() -> usize {
    page_size()
}

// Windows does not seem to provide a stack limit API. Leave room for the
// stack guarantee pages that `allocate_stack` adds to the requested size.
pub fn max_stack_size() -> usize {
    usize::MAX - guarantee_size()
}
