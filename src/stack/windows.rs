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
//!   | stack guarantee pages                    |  PAGE_READWRITE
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
//!
//! The size of the guarantee region adapts to the CPU's XSAVE area, which the
//! exception dispatcher saves on the overflowed stack: one guarantee page on
//! CPUs without AVX-512, two with AVX-512, and four with AMX.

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
pub(crate) mod windows_bindings;

use windows_bindings::{
    GetSystemInfo, VirtualAlloc, VirtualFree, VirtualProtect, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE,
    PAGE_GUARD, PAGE_READWRITE,
};

use super::SysStack;

#[path = "overflow_windows.rs"]
pub mod overflow;

/// Stack bytes needed below the faulting stack pointer beyond the CPU's XSAVE
/// area: the cleared guard page margin, the exception dispatcher's frames, and
/// a debug-build handler. Tuned so a baseline x64 CPU (XSAVE area 0x340 bytes)
/// keeps the original two-page guard region: one guard page plus one guarantee
/// page.
const STACK_DISPATCH_OVERHEAD: usize = 0x1c00;

/// Size of the CPU's XSAVE area for the features enabled in XCR0, or 0 if
/// extended state is unavailable.
fn xstate_size() -> usize {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        #[cfg(target_arch = "x86")]
        use std::arch::x86::{__cpuid, __cpuid_count};
        #[cfg(target_arch = "x86_64")]
        use std::arch::x86_64::{__cpuid, __cpuid_count};

        static XSTATE_SIZE: AtomicUsize = AtomicUsize::new(0);
        let cached = XSTATE_SIZE.load(Ordering::Relaxed);
        if cached != 0 {
            return cached;
        }

        // CPUID leaf 0xD subleaf 0 EBX is the size in bytes of the XSAVE
        // area required by the features enabled in XCR0.
        let size = if __cpuid(0).eax >= 0xd {
            __cpuid_count(0xd, 0).ebx as usize
        } else {
            0
        };
        XSTATE_SIZE.store(size, Ordering::Relaxed);
        size
    }
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    {
        0
    }
}

/// Bytes of stack guarantee reserved below the guard page.
///
/// Windows delivers a stack-overflow exception on the overflowed stack, where
/// the exception dispatcher saves the faulting thread's XSAVE area. That area
/// is 0x340 bytes on baseline x64 CPUs, ~0x980-0xa80 with AVX-512, and 0x2b00
/// with AMX (XCR0 bits 17-18, common on newer Xeon hosts). Size the guard
/// region for the CPU's XSAVE area plus dispatch overhead, rounded up to whole
/// pages, so the region stays page aligned and always includes at least one
/// writable guarantee page below the guard page.
fn guarantee_size() -> usize {
    let page = page_size();
    let needed = xstate_size().saturating_add(STACK_DISPATCH_OVERHEAD);
    let guard = needed.next_multiple_of(page).max(page * 2);
    guard - page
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
