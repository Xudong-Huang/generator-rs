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
//!   | stack guarantee page (STACK_GUARANTEE)   |  PAGE_READWRITE | PAGE_GUARD
//!   +------------------------------------------+
//!   | uncommitted page                         |  MEM_RESERVE
//!   +------------------------------------------+  <- TEB DeallocationStack, mapping base
//! low addresses
//! ```
//!
//! This mirrors the layout Windows gives a normal thread stack (as reported
//! by `VirtualQuery`): the page at `DeallocationStack` is reserved but
//! uncommitted, and the pages directly below `Stack::begin()` are a
//! contiguous `PAGE_GUARD` region made of one guard page plus the stack
//! guarantee page. The first access below `Stack::begin()` faults on the
//! guard page and is delivered as `EXCEPTION_STACK_OVERFLOW`. When the kernel
//! delivers that exception it clears `PAGE_GUARD` across the whole guard
//! region and lowers `StackLimit` to its bottom, so the exception dispatcher
//! and the vectored exception handler can run on the overflowed stack (the
//! same role as an alternate signal stack on Unix). The uncommitted page at
//! the mapping base keeps `DeallocationStack` anchored below the guard
//! region and gives the handler a floor below the guarantee page. Once the
//! kernel reaches the handler, the overflow has abandoned the generator's
//! frames, and the handler moves to them when the stack is exhausted so the
//! guarantee page only has to cover the exception dispatcher.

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
    GetSystemInfo, VirtualAlloc, VirtualFree, VirtualProtect, MEM_COMMIT, MEM_DECOMMIT,
    MEM_RELEASE, MEM_RESERVE, PAGE_GUARD, PAGE_READWRITE,
};

use super::SysStack;

#[path = "overflow_windows.rs"]
pub mod overflow;

/// Bytes of stack guarantee reserved below the guard page.
///
/// Windows delivers a stack-overflow exception on the overflowed stack, so
/// the kernel and user-mode exception dispatcher need room below the guard
/// page to build `EXCEPTION_RECORD` and `CONTEXT` (about 3 KiB) before the
/// vectored handler runs. The handler continues on the abandoned generator
/// frames when the faulting stack pointer is at the bottom of the stack, so
/// one guarantee page is enough; Rust's own runtime asks for 0x5000 because
/// its handler formats a message while still on the overflowed stack.
const STACK_GUARANTEE: usize = 0x1000;

/// Size of the stack guarantee region in bytes, rounded up to whole pages so
/// the guarded region stays page aligned.
fn guarantee_size() -> usize {
    STACK_GUARANTEE.next_multiple_of(page_size())
}

/// Size of the guarded region directly below the usable stack: one guard page
/// plus the stack guarantee page.
///
/// The guard page detects the overflow, and the guarantee page gives Windows
/// room to deliver the exception and run its dispatcher once the stack is
/// exhausted (the same role as an alternate signal stack on Unix). All of the
/// region is `PAGE_READWRITE | PAGE_GUARD`, like a thread stack: the kernel
/// clears `PAGE_GUARD` across it when it delivers `EXCEPTION_STACK_OVERFLOW`.
fn guard_region_size() -> usize {
    page_size() + guarantee_size()
}

/// Size of the area below the usable stack: the uncommitted page at the
/// mapping base (`DeallocationStack`) plus the guard region.
pub fn guard_size() -> usize {
    page_size() + guard_region_size()
}

pub unsafe fn allocate_stack(size: usize) -> io::Result<SysStack> {
    // `size` includes the guard region and rounding slack added by
    // `SysStack::allocate`; add room for the uncommitted bottom page and the
    // stack guarantee page below the guard page.
    let total = size
        .checked_add(page_size())
        .and_then(|size| size.checked_add(guarantee_size()))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "stack size overflow"))?;
    let ptr = VirtualAlloc(
        std::ptr::null_mut(),
        total,
        (MEM_COMMIT | MEM_RESERVE) as u32,
        PAGE_READWRITE as u32,
    );

    if ptr.is_null() {
        return Err(io::Error::last_os_error());
    }

    // Leave the page at the mapping base uncommitted like a thread stack's
    // `DeallocationStack` page; the rest stays committed for the guard region
    // and usable stack.
    if VirtualFree(ptr, page_size(), MEM_DECOMMIT as u32) == 0 {
        let err = io::Error::last_os_error();
        let _ = VirtualFree(ptr, 0, MEM_RELEASE as u32);
        return Err(err);
    }

    Ok(SysStack::new(ptr.cast::<u8>().add(total).cast(), ptr))
}

pub unsafe fn protect_stack(stack: &SysStack) -> io::Result<SysStack> {
    let page_size = page_size();
    let guard_region = guard_region_size();
    let guard = guard_size();
    let mut old_prot = mem::zeroed();

    debug_assert!(stack.len().is_multiple_of(page_size) && stack.len() != 0);

    // Mark the whole region directly below the usable stack as `PAGE_GUARD`,
    // matching a thread stack. The first fault catches the overflow, and the
    // kernel clears `PAGE_GUARD` across the guard page and the guarantee page
    // when it delivers `EXCEPTION_STACK_OVERFLOW`, so the dispatcher and the
    // handler can run on the overflowed stack. The reserved page below the
    // guard region stays uncommitted.
    let guard_start = stack.bottom().cast::<u8>().add(page_size).cast::<c_void>();
    if VirtualProtect(
        guard_start,
        guard_region,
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

/// Re-arm the guard region of a stack whose generator is being re-initialized.
///
/// Windows clears `PAGE_GUARD` across the guard region when it delivers
/// `EXCEPTION_STACK_OVERFLOW`, so a reused stack would no longer fault there
/// on its next overflow. Restore the protection that `protect_stack` set for
/// the guard page and the stack guarantee page below the usable stack.
pub unsafe fn rearm_guard(stack: &SysStack) -> io::Result<()> {
    let guard_region = guard_region_size();
    let mut old_prot = mem::zeroed();
    let guard_start = stack
        .bottom()
        .cast::<u8>()
        .sub(guard_region)
        .cast::<c_void>();
    if VirtualProtect(
        guard_start,
        guard_region,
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
// uncommitted bottom page and the stack guarantee page that `allocate_stack`
// adds to the requested size.
pub fn max_stack_size() -> usize {
    usize::MAX - page_size() - guarantee_size()
}
