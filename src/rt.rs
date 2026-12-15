//! # generator run time support
//!
//! generator run time context management
//!
use std::any::Any;
use std::cell::Cell;
use std::mem::MaybeUninit;
use std::ptr;
#[cfg(all(not(debug_assertions), any(windows, target_os = "macos")))]
use std::sync::atomic::{compiler_fence, Ordering};

use crate::reg_context::RegContext;

// Run-state values stored in the low bits of `Context::_ref`.
//
// `resume` adds one before switching in and a yield subtracts one, so a
// suspended generator is `REF_IDLE`. If the body returns without yielding,
// the outstanding resume remains and the generator is done. `raw_cancel`
// records `REF_CANCELLED`, which also makes the resumed body panic at its
// yield point. `REF_CANCELLED` is sticky: while it is set, yield points
// refuse to suspend and re-raise instead, so a body that catches the cancel
// panic cannot park itself on a stack that is about to be released.
pub(crate) const REF_IDLE: usize = 0;
pub(crate) const REF_ACTIVE: usize = 1;
pub(crate) const REF_CANCELLED: usize = 2;
pub(crate) const REF_STATE_MASK: usize = 0x3;

thread_local! {
    // each thread has it's own generator context stack
    static ROOT_CONTEXT_P: Cell<*mut Context> = const { Cell::new(ptr::null_mut()) };
    // frees the root context pointed to by `ROOT_CONTEXT_P` when the thread
    // exits. Kept separate from `ROOT_CONTEXT_P` so that the pointer itself
    // (which has no destructor) remains accessible during TLS teardown.
    static ROOT_CONTEXT_OWNER: RootContextOwner = const { RootContextOwner };
}

struct RootContextOwner;

impl Drop for RootContextOwner {
    fn drop(&mut self) {
        let root = ROOT_CONTEXT_P.get();
        if root.is_null() {
            return;
        }
        // Only free the root if no generator is currently running on this
        // thread (i.e. the root is the top of the context stack). Otherwise
        // leak it, since running generators may still reference it.
        if !std::ptr::eq(unsafe { (*root).parent }, root) {
            return;
        }
        ROOT_CONTEXT_P.set(ptr::null_mut());
        drop(unsafe { Box::from_raw(root) });
    }
}

/// yield panic error types
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum Error {
    /// Done panic
    Done,
    /// Cancel panic
    ///
    /// Raised inside a suspended generator to force-unwind its stack when it
    /// is cancelled or dropped; yield points keep re-raising it while the
    /// cancellation is in progress.
    Cancel,
    /// Type mismatch panic
    TypeErr,
    /// Stack overflow panic
    StackErr,
    /// Wrong Context panic
    ContextErr,
}

/// generator context
#[repr(C)]
#[repr(align(128))]
pub struct Context {
    /// generator regs context
    pub regs: RegContext,
    /// child context
    child: *mut Context,
    /// parent context
    pub parent: *mut Context,
    /// passed in para for send
    pub para: MaybeUninit<*mut dyn Any>,
    /// this is just a buffer for the return value
    pub ret: MaybeUninit<*mut dyn Any>,
    /// track generator ref, yield will -1, send will +1
    ///
    /// The low bits hold the run state, see `REF_IDLE`/`REF_ACTIVE`/
    /// `REF_CANCELLED`.
    pub _ref: usize,
    /// context local storage
    pub local_data: *mut u8,
    /// propagate panic
    pub err: Option<Box<dyn Any + Send>>,
    /// cached stack guard for fast path
    pub stack_guard: (usize, usize),
    /// the overflow handler already reported an overflow for this stack
    ///
    /// The bottom-of-stack sentinel used by the drop-time usage check is
    /// destroyed by an overflow, so that check can no longer tell a full
    /// stack from an overflowed one. This flag stays set once the handler
    /// has delivered `Error::StackErr` for this context.
    pub overflowed: bool,
}

impl Context {
    /// return a default generator context
    pub fn new() -> Context {
        Context {
            regs: RegContext::empty(),
            para: MaybeUninit::zeroed(),
            ret: MaybeUninit::zeroed(),
            _ref: REF_ACTIVE, // not idle: nothing has been installed yet
            err: None,
            child: ptr::null_mut(),
            parent: ptr::null_mut(),
            local_data: ptr::null_mut(),
            stack_guard: (0, 0),
            overflowed: false,
        }
    }

    /// judge it's generator context
    #[inline]
    pub fn is_generator(&self) -> bool {
        !std::ptr::eq(self.parent, self)
    }

    /// get current generator send para
    #[inline]
    pub fn get_para<A>(&mut self) -> Option<A>
    where
        A: Any,
    {
        let para = unsafe {
            let para_ptr = *self.para.as_mut_ptr();
            assert!(!para_ptr.is_null());
            &mut *para_ptr
        };
        match para.downcast_mut::<Option<A>>() {
            Some(v) => v.take(),
            None => type_error::<A>("get yield type mismatch error detected"),
        }
    }

    /// set current generator send para
    #[inline]
    pub fn set_para<A: Any>(&mut self, data: A) {
        let para = unsafe {
            let para_ptr = *self.para.as_mut_ptr();
            assert!(!para_ptr.is_null());
            &mut *para_ptr
        };
        match para.downcast_mut::<Option<A>>() {
            Some(para) => *para = Some(data),
            None => type_error::<A>("set yield type mismatch error detected"),
        }
    }

    /// set current generator return value
    #[inline]
    pub fn set_ret<T>(&mut self, v: T)
    where
        T: Any,
    {
        let ret = unsafe {
            let ret_ptr = *self.ret.as_mut_ptr();
            assert!(!ret_ptr.is_null());
            &mut *ret_ptr
        };
        match ret.downcast_mut::<Option<T>>() {
            Some(r) => *r = Some(v),
            None => type_error::<T>("set return type mismatch error detected"),
        }
    }
}

/// Coroutine managing environment
pub struct ContextStack {
    pub(crate) root: *mut Context,
}

impl ContextStack {
    #[cold]
    fn init_root() -> *mut Context {
        let root = Box::into_raw(Box::new(Context::new()));
        // SAFETY: `root` was just allocated by `Box::into_raw`, so it is valid
        // and uniquely owned here. Writing through the raw pointer (instead of
        // through a `&mut` derived from it) keeps the provenance stored in
        // `parent` valid: a write through the `&mut` would invalidate the
        // raw-pointer tag taken from it, and `top()` would later retag from
        // that dead tag.
        unsafe {
            (*root).parent = root; // init top to current
        }
        ROOT_CONTEXT_P.set(root);
        // Touch the owner so its destructor is registered and frees `root` at
        // thread exit. If the owner was already destroyed (we're being called
        // during TLS teardown), the root is simply leaked.
        let _ = ROOT_CONTEXT_OWNER.try_with(|_| ());
        root
    }

    /// get the current context stack
    ///
    /// WORKAROUND for Rust 1.89+ compiler optimization bug on macOS/Windows
    /// The thread-local access can be incorrectly optimized in release builds,
    /// causing ROOT_CONTEXT_P.get() to return stale or incorrect values.
    #[inline(never)] // Prevent inlining to ensure TLS access is correct
    pub fn current() -> ContextStack {
        cfg_select! {
            all(not(debug_assertions), any(windows, target_os = "macos")) => {
                // Use a volatile-style read for the TLS value.
                compiler_fence(Ordering::SeqCst);
                let r = std::hint::black_box(ROOT_CONTEXT_P.get());
                compiler_fence(Ordering::SeqCst);

                let root = if r.is_null() {
                    std::hint::black_box(Self::init_root())
                } else {
                    r
                };
            }
            _ => {
                let r = ROOT_CONTEXT_P.get();
                let root = if r.is_null() { Self::init_root() } else { r };
            }
        }

        ContextStack { root }
    }

    /// Get the current context stack without creating the root context when
    /// the calling thread has none.
    ///
    /// Signal and exception handlers use this: they run on the faulting
    /// thread, which may still hold the allocator lock, so they must not
    /// allocate. Like [`Self::current`], the TLS read carries the workaround
    /// for the compiler optimization bug on macOS/Windows.
    #[cfg(not(target_os = "fuchsia"))] // used only by `guard`, which Fuchsia lacks
    #[inline(never)] // Prevent inlining to ensure TLS access is correct
    pub(crate) fn try_current() -> Option<ContextStack> {
        cfg_select! {
            all(not(debug_assertions), any(windows, target_os = "macos")) => {
                // Use a volatile-style read for the TLS value.
                compiler_fence(Ordering::SeqCst);
                let r = std::hint::black_box(ROOT_CONTEXT_P.get());
                compiler_fence(Ordering::SeqCst);

                if r.is_null() {
                    None
                } else {
                    Some(ContextStack { root: r })
                }
            }
            _ => {
                let r = ROOT_CONTEXT_P.get();

                if r.is_null() {
                    None
                } else {
                    Some(ContextStack { root: r })
                }
            }
        }
    }

    /// get the top context
    #[inline]
    pub fn top(&self) -> &'static mut Context {
        // SAFETY: `self.root` points to the leaked thread root, whose
        // `parent` is either the root itself or a live context. Both are
        // stable allocations, and no other reference to the parent is held
        // across this retag.
        unsafe { &mut *(*self.root).parent }
    }

    /// get the coroutine context
    #[cfg_attr(
        all(not(debug_assertions), any(windows, target_os = "macos")),
        inline(never)
    )]
    #[cfg_attr(
        not(all(not(debug_assertions), any(windows, target_os = "macos"))),
        inline
    )]
    pub fn co_ctx(&self) -> Option<&'static mut Context> {
        // Walk the parent links as raw pointers: creating a `&mut` to the
        // root just to compare or read `local_data` would alias `root.parent`
        // when the stack is empty.
        let mut ctx = unsafe { (*self.root).parent };
        cfg_select! {
            all(not(debug_assertions), any(windows, target_os = "macos")) => {
                // Ensure the root pointer is valid before searching.
                compiler_fence(Ordering::SeqCst);
                // Prevent optimization issues when reading the top context.
                ctx = std::hint::black_box(ctx);
            }
            _ => {}
        }

        while !std::ptr::eq(ctx, self.root) {
            // SAFETY: every context on the parent chain is a live allocation
            // held by the context stack or by a suspended generator.
            if unsafe { !(*ctx).local_data.is_null() } {
                // SAFETY: as above; the returned reference is the running
                // coroutine context.
                return Some(unsafe { &mut *ctx });
            }
            ctx = unsafe { (*ctx).parent };
        }
        // not find any coroutine
        None
    }

    /// push the context to the thread context list
    #[inline]
    pub fn push_context(&self, ctx: *mut Context) {
        // Link the nodes through raw pointers only. Taking `&mut` references
        // to `self.root` and its parent would create two mutable references
        // to the same context when the stack is empty (`root.parent == root`).
        // SAFETY: `self.root` points to the thread root, `ctx` points to a
        // live context owned by the pushing generator, and `root.parent` is
        // the current top context.
        unsafe {
            let top = (*self.root).parent;
            let new_top = (*ctx).parent;

            // link top and new ctx
            (*top).child = ctx;
            (*ctx).parent = top;

            // save the new top
            (*self.root).parent = new_top;
        }
    }

    /// pop the context from the thread context list and return it's parent context
    #[inline]
    pub fn pop_context(&self, ctx: *mut Context) -> &'static mut Context {
        // SAFETY: `self.root` points to the thread root, `ctx` is the
        // currently running context, and `ctx.parent` is the context that
        // resumed it. Raw pointers avoid overlapping mutable references when
        // the parent is the root itself.
        unsafe {
            let parent = (*ctx).parent;

            // save the old top in ctx's parent
            (*ctx).parent = (*self.root).parent;
            // unlink ctx and it's parent
            (*parent).child = ptr::null_mut();

            // save the new top
            (*self.root).parent = parent;

            &mut *parent
        }
    }
}

#[inline]
#[cold]
fn type_error<A>(msg: &str) -> ! {
    eprintln!("{msg}, expected type: {}", std::any::type_name::<A>());
    std::panic::panic_any(Error::TypeErr)
}

/// check the current context if it's generator
#[cfg_attr(
    all(not(debug_assertions), any(windows, target_os = "macos")),
    inline(never)
)]
#[cfg_attr(
    not(all(not(debug_assertions), any(windows, target_os = "macos"))),
    inline
)]
pub fn is_generator() -> bool {
    let env = ContextStack::current();

    #[cfg(all(not(debug_assertions), any(windows, target_os = "macos")))]
    {
        compiler_fence(Ordering::SeqCst);
    }

    // SAFETY: `env.root` points to the leaked thread root. Reading `child`
    // through the raw pointer avoids creating an aliasing `&mut` to the root.
    unsafe { !(*env.root).child.is_null() }
}

/// get the current context local data
/// only coroutine support local data
#[cfg_attr(
    all(not(debug_assertions), any(windows, target_os = "macos")),
    inline(never)
)]
#[cfg_attr(
    not(all(not(debug_assertions), any(windows, target_os = "macos"))),
    inline
)]
pub fn get_local_data() -> *mut u8 {
    let env = ContextStack::current();

    #[cfg(all(not(debug_assertions), any(windows, target_os = "macos")))]
    {
        compiler_fence(Ordering::SeqCst);
    }

    env.co_ctx().map_or(ptr::null_mut(), |ctx| ctx.local_data)
}

#[cfg(not(target_os = "fuchsia"))]
pub mod guard {
    use crate::rt::ContextStack;
    use crate::stack::sys::page_size;
    use std::ops::Range;

    pub type Guard = Range<usize>;

    /// The guard page at the bottom of the stack that is currently running.
    ///
    /// This must not allocate: it is called from the signal and exception
    /// handlers, on the faulting thread, which may hold the allocator lock.
    /// A thread without a context has no guard of ours, so the returned
    /// range is empty; that makes the caller fall through to the previously
    /// installed handler.
    pub fn current() -> Guard {
        try_current().unwrap_or(0..0)
    }

    /// [`current`] for signal and exception handlers: returns `None` when the
    /// calling thread has no context instead of an empty range.
    ///
    /// [`ContextStack::current`] creates the root context when the calling
    /// thread has none, which allocates; this only reads the TLS pointer.
    pub(crate) fn try_current() -> Option<Guard> {
        // The guard belongs to the stack that is currently executing, which is
        // the top context. `root.child` is only the outermost generator: a
        // nested generator (or a coroutine resumed from another generator)
        // runs on a different mapping, so its overflow would be checked
        // against the wrong guard.
        let (start, end) = ContextStack::try_current()?.top().stack_guard;

        // This runs from the signal/exception handler, so it must not panic.
        // The root context (and anything that was never initialized) has a
        // zero guard.
        if start == 0 {
            return None;
        }

        Some(start - page_size()..end)
    }

    /// The guard page at the bottom of the stack that is currently running.
    ///
    /// Windows reports an access to the read-only guard page as an access
    /// violation when the access is a write, so the faulting address (which
    /// lies in this page) is the only way to recognize it as an overflow.
    #[cfg(windows)]
    pub fn overflow_page() -> Guard {
        // Do not create the root context here, either: this runs inside the
        // exception handler, where allocating is unsafe (see `try_current`).
        let Some(ctx) = ContextStack::try_current() else {
            return 0..0;
        };
        let (start, _) = ctx.top().stack_guard;

        if start == 0 {
            return 0..0;
        }

        start - page_size()..start
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use std::ptr;

    #[test]
    fn test_is_context() {
        // this is the root context
        assert!(!is_generator());
    }

    /// Exercise the stack link operations without switching stacks, so they
    /// can also be checked under Miri (the real generator switch uses
    /// assembly, which Miri cannot execute).
    #[test]
    fn test_context_stack_push_pop() {
        let env = ContextStack::current();

        // An off-stack context points its `parent` at itself; pushing it
        // makes it the new top.
        let ctx = Box::into_raw(Box::new(Context::new()));
        unsafe {
            (*ctx).parent = ctx;
        }

        env.push_context(ctx);
        assert!(is_generator());
        assert!(std::ptr::eq(env.top() as *const Context, ctx));

        // A context without local data is not a coroutine context.
        assert!(env.co_ctx().is_none());
        unsafe {
            (*ctx).local_data = ptr::dangling_mut::<u8>();
        }
        assert!(std::ptr::eq(
            env.co_ctx().expect("coroutine context") as *const Context,
            ctx
        ));

        let parent = env.pop_context(ctx);
        assert!(std::ptr::eq(parent as *const Context, env.root));
        assert!(!is_generator());

        unsafe {
            // Off-stack again: the self marker was restored.
            assert!(std::ptr::eq((*ctx).parent, ctx));
            drop(Box::from_raw(ctx));
        }
    }

    #[test]
    #[cfg(not(target_os = "fuchsia"))]
    fn test_overflow() {
        use crate::*;
        use std::panic::catch_unwind;

        // test signal mask
        for _ in 0..2 {
            let result = catch_unwind(|| {
                let mut g = Gn::new_scoped(move |_s: Scope<(), ()>| {
                    let guard = super::guard::current();

                    // Write to the guard page instead of reading it: Windows
                    // reports a write to the read-only guard page as an access
                    // violation, and unlike a read it can never be silently
                    // retried after the kernel consumes the guard bit.
                    unsafe { std::ptr::write_volatile(guard.start as *mut usize, 0) };

                    panic!("the guard page access should have overflowed the stack");
                });

                g.next();
            });

            assert!(matches!(
                result.map_err(|err| *err.downcast::<Error>().unwrap()),
                Err(Error::StackErr)
            ));
        }
    }
}
