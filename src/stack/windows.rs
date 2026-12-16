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
//!   | stack guarantee pages (STACK_GUARANTEE)  |  PAGE_READWRITE | PAGE_GUARD
//!   +------------------------------------------+
//!   | guard page                               |  PAGE_READWRITE | PAGE_GUARD
//!   +------------------------------------------+  <- TEB DeallocationStack, mapping base
//! low addresses
//! ```
//!
//! The guard region below `Stack::begin()` is one guard page plus the stack
//! guarantee pages. All of it is initially `PAGE_READWRITE | PAGE_GUARD`,
//! like a Windows thread stack. When the generator overflows, the kernel
//! converts the guard-page fault into `EXCEPTION_STACK_OVERFLOW` and lowers
//! `StackLimit` into the guarantee pages, so the exception dispatcher and the
//! vectored exception handler can run on the overflowed stack (the same role
//! as an alternate signal stack on Unix). The guarantee pages are therefore
//! usable only for handling the overflow; the page below them remains the
//! guard page that keeps `DeallocationStack` anchored at the mapping base.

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
/// handlers. The dispatcher itself takes about 3 KiB for `CONTEXT`,
/// `EXCEPTION_RECORD` and its frames, so two pages (the smallest size that
/// leaves a useful margin for the handler) is enough; Rust's own runtime asks
/// for 0x5000 because its handler formats a message.
const STACK_GUARANTEE: usize = 0x2000;

/// Size of the stack guarantee region in bytes, rounded up to whole pages so
/// the guarded region stays page aligned.
fn guarantee_size() -> usize {
    STACK_GUARANTEE.next_multiple_of(page_size())
}

/// Size of the inaccessible region below the usable stack: one guard page
/// plus the stack guarantee pages.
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
    let guard = guard_size();
    let mut old_prot = mem::zeroed();

    debug_assert!(stack.len().is_multiple_of(page_size) && stack.len() != 0);

    // Match the protection Windows gives a thread stack's guard pages
    // (`PAGE_READWRITE | PAGE_GUARD`): a write to the guard region is then
    // handled as a stack guard-page fault rather than a plain access
    // violation.
    if VirtualProtect(
        stack.bottom(),
        guard,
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
