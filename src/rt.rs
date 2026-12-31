//! # generator run time support
//!
//! generator run time context management
//!
use std::any::Any;
use std::cell::Cell;
use std::ptr::{self, NonNull};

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
pub(crate) const REF_IDLE: u32 = 0;
pub(crate) const REF_ACTIVE: u32 = 1;
pub(crate) const REF_CANCELLED: u32 = 2;
pub(crate) const REF_STATE_MASK: u32 = 0x3;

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

/// A type-erased pointer to a generator's `Option<D>` input or output slot.
///
/// `None` means no slot has been bound. Only the deprecated non-scoped API
/// binds the slots, through [`Context::bind_slots`]; scoped generators keep
/// their input and output slots in `Scope` instead.
#[derive(Clone, Copy)]
struct Slot(Option<NonNull<dyn Any>>);

impl Slot {
    /// A slot that has not been bound to a generator's slot.
    const UNBOUND: Slot = Slot(None);

    /// Bind this slot to a generator's concrete `Option<D>` slot.
    fn bind<D: Any>(&mut self, slot: &mut Option<D>) {
        let any: &mut dyn Any = slot;
        self.0 = NonNull::new(ptr::from_mut(any));
    }

    /// Borrow the bound `Option<D>`, panicking if the slot is unbound or
    /// holds a different type.
    #[inline]
    fn downcast_mut<D: Any>(&mut self, msg: &str) -> &mut Option<D> {
        let Some(bound) = self.0.as_mut() else {
            unbound_slot(msg)
        };
        // SAFETY: `bind` only stores pointers to the `Option<D>` slots of
        // the generator that owns this context, which outlive the context's
        // use, and the downcast below checks the slot's type before it is
        // accessed.
        let any: &mut dyn Any = unsafe { bound.as_mut() };
        match any.downcast_mut::<Option<D>>() {
            Some(slot) => slot,
            None => type_error::<D>(msg),
        }
    }

    /// Take the value out of the bound `Option<D>`.
    #[inline]
    fn take<D: Any>(&mut self, msg: &str) -> Option<D> {
        self.downcast_mut::<D>(msg).take()
    }

    /// Store `value` in the bound `Option<D>`.
    #[inline]
    fn set<D: Any>(&mut self, value: D, msg: &str) {
        *self.downcast_mut::<D>(msg) = Some(value);
    }
}

/// Panic for an unbound slot. Kept out of line and cold so the formatted
/// panic setup is not hoisted into the hot yield path.
#[cold]
#[inline(never)]
fn unbound_slot(msg: &str) -> ! {
    panic!("{msg}: no slot bound to this context");
}

/// Nonvolatile general-purpose registers recorded at the fault on Windows
/// x86_64.
///
/// Windows x64 has no frame pointer chain to walk; the abandoned frames are
/// unwound with `RtlVirtualUnwind`, which needs the nonvolatile registers the
/// unwind codes may restore or use as a frame register.
#[cfg(all(windows, target_arch = "x86_64"))]
#[derive(Debug, Copy, Clone, Default)]
pub struct NonvolatileRegs {
    pub rbx: usize,
    pub rsi: usize,
    pub rdi: usize,
    pub r12: usize,
    pub r13: usize,
    pub r14: usize,
    pub r15: usize,
}

/// Registers recorded by the stack overflow handler at the faulting
/// instruction.
///
/// The handler runs on the faulting thread and must not allocate, so it only
/// stores these raw values. The abandoned frames are walked and the backtrace
/// is printed later, back on the parent stack, by
/// [`crate::backtrace::print_overflow`]. All fields are zero on targets where
/// the handler cannot read the faulting context.
#[derive(Debug, Copy, Clone, Default)]
pub struct FaultRegs {
    /// Instruction pointer of the faulting instruction.
    pub pc: usize,
    /// Stack pointer at the fault.
    pub sp: usize,
    /// Frame pointer at the fault (0 when not available).
    pub fp: usize,
    /// Nonvolatile registers for `RtlVirtualUnwind` (Windows x86_64 only).
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub nonvolatile: NonvolatileRegs,
}

/// generator context
///
/// Fields are ordered for the hot yield/resume paths. Coroutines (for example
/// the MAY crate, which uses the non-scoped API) touch `parent`, `para`, `ret`,
/// `_ref`, `is_coroutine` and `local_data` on every yield in addition to
/// `regs`, so those follow `regs`. On x86_64 Unix they fill the cache line
/// after the register context exactly: `_ref` is a `u32` and shares its word
/// with the `is_coroutine` flag, keeping the flag in the hot line. On Windows
/// the larger register context pushes `_ref`, `is_coroutine` and `local_data`
/// into the next line, still together with `err`. `err` is checked when a
/// generator resumes, and `stack_guard`/`overflowed` are only used by the
/// overflow handler and drop path, so they come last.
#[repr(C)]
#[repr(align(128))]
pub struct Context {
    /// generator regs context
    pub regs: RegContext,
    /// parent context
    pub parent: *mut Context,
    /// passed in para for send
    para: Slot,
    /// this is just a buffer for the return value
    ret: Slot,
    /// child context
    child: *mut Context,
    /// track generator ref, yield will -1, send will +1
    ///
    /// The low bits hold the run state, see `REF_IDLE`/`REF_ACTIVE`/
    /// `REF_CANCELLED`.
    pub _ref: u32,
    /// whether this context was created as a coroutine
    ///
    /// Set by the coroutine constructor (`Gn::new_coroutine`).
    pub is_coroutine: bool,
    /// context local storage
    pub local_data: *mut u8,
    /// propagate panic
    pub err: Option<Box<dyn Any + Send>>,
    /// cached stack guard for fast path
    pub stack_guard: (usize, usize),
    /// the overflow handler detected an overflow for this stack
    ///
    /// The bottom-of-stack sentinel used by the drop-time usage check is
    /// destroyed by an overflow, so that check can no longer tell a full
    /// stack from an overflowed one. This flag stays set once the handler has
    /// recorded an overflow for this context; `resume_gen` turns it into
    /// `Error::StackErr` on the parent stack.
    pub overflowed: bool,
    /// faulting registers recorded by the overflow handler
    ///
    /// The handler fills this before yielding out, and `resume_gen` uses it
    /// to walk the abandoned frames and print a best-effort backtrace.
    pub overflow_regs: FaultRegs,
}

// On x86_64 Unix the 64-byte register context is followed by the hot fields
// exactly filling the next cache line; `is_coroutine` shares `_ref`'s word and
// must stay in that line.
#[cfg(all(target_arch = "x86_64", unix))]
const _: () = assert!(std::mem::offset_of!(Context, is_coroutine) < 128);

impl Context {
    /// return a default generator context
    pub fn new() -> Context {
        Context {
            regs: RegContext::empty(),
            parent: ptr::null_mut(),
            para: Slot::UNBOUND,
            ret: Slot::UNBOUND,
            child: ptr::null_mut(),
            _ref: REF_ACTIVE, // not idle: nothing has been installed yet
            is_coroutine: false,
            local_data: ptr::null_mut(),
            err: None,
            stack_guard: (0, 0),
            overflowed: false,
            overflow_regs: FaultRegs::default(),
        }
    }

    /// judge it's generator context
    #[inline]
    pub fn is_generator(&self) -> bool {
        !std::ptr::eq(self.parent, self)
    }

    /// Bind the input and output slots to the generator's concrete
    /// `Option<A>` and `Option<T>` slots.
    ///
    /// Used by the deprecated non-scoped API: `yield_`, `get_yield`,
    /// `yield_with` and the coroutine helpers reach the slots through the
    /// context instead of a `Scope`.
    pub fn bind_slots<A: Any, T: Any>(&mut self, para: &mut Option<A>, ret: &mut Option<T>) {
        self.para.bind(para);
        self.ret.bind(ret);
    }

    /// get current generator send para
    #[inline]
    pub fn get_para<A>(&mut self) -> Option<A>
    where
        A: Any,
    {
        self.para.take("get yield type mismatch error detected")
    }

    /// set current generator send para
    #[inline]
    pub fn set_para<A: Any>(&mut self, data: A) {
        self.para
            .set(data, "set yield type mismatch error detected");
    }

    /// set current generator return value
    #[inline]
    pub fn set_ret<T>(&mut self, v: T)
    where
        T: Any,
    {
        self.ret.set(v, "set return type mismatch error detected");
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
    /// Kept out of line so the TLS read is not folded into the caller across a
    /// context switch: inlining it made `ROOT_CONTEXT_P.get()` return null on
    /// a resumed generator stack in release builds (observed on Windows and
    /// working around the same Rust 1.89+ optimizer issue on macOS).
    #[inline(never)] // Prevent inlining to ensure TLS access is correct
    pub fn current() -> ContextStack {
        let r = ROOT_CONTEXT_P.get();
        let root = if r.is_null() { Self::init_root() } else { r };

        ContextStack { root }
    }

    /// Get the current context stack without creating the root context when
    /// the calling thread has none.
    ///
    /// Signal and exception handlers use this: they run on the faulting
    /// thread, which may still hold the allocator lock, so they must not
    /// allocate.
    #[cfg(not(target_os = "fuchsia"))] // used only by `guard`, which Fuchsia lacks
    #[inline(never)] // Prevent inlining to ensure TLS access is correct
    pub(crate) fn try_current() -> Option<ContextStack> {
        let root = ROOT_CONTEXT_P.get();

        if root.is_null() {
            None
        } else {
            Some(ContextStack { root })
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
    #[inline]
    pub fn co_ctx(&self) -> Option<&'static mut Context> {
        // Walk the parent links as raw pointers: creating a `&mut` to the
        // root just to compare or read `local_data` would alias `root.parent`
        // when the stack is empty.
        let mut ctx = unsafe { (*self.root).parent };

        while !std::ptr::eq(ctx, self.root) {
            // SAFETY: every context on the parent chain is a live allocation
            // held by the context stack or by a suspended generator.
            if unsafe { (*ctx).is_coroutine } {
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
#[inline]
pub fn is_generator() -> bool {
    let env = ContextStack::current();

    // SAFETY: `env.root` points to the leaked thread root. Reading `child`
    // through the raw pointer avoids creating an aliasing `&mut` to the root.
    unsafe { !(*env.root).child.is_null() }
}

/// check if the current context is a coroutine
///
/// Coroutines created with `Gn::new_coroutine` carry a flag on their context,
/// so this returns immediately for the running coroutine without walking the
/// context stack. When the running context is a normal generator nested inside
/// a coroutine, this walks the context stack to find the enclosing coroutine,
/// matching `co_ctx`.
#[inline]
pub fn is_coroutine() -> bool {
    let env = ContextStack::current();

    // SAFETY: `env.root` points to the leaked thread root, and `parent` is
    // the currently running context (the root itself on a plain thread).
    let top = unsafe { (*env.root).parent };
    if unsafe { (*top).is_coroutine } {
        return true;
    }
    if ptr::eq(top, env.root) {
        return false;
    }
    env.co_ctx().is_some()
}

/// get the current context local data
///
/// Only coroutines support local data; this returns null outside a coroutine
/// context.
#[inline]
pub fn get_local_data() -> *mut u8 {
    let env = ContextStack::current();
    env.co_ctx().map_or(ptr::null_mut(), |ctx| ctx.local_data)
}

#[cfg(not(target_os = "fuchsia"))]
pub mod guard {
    use crate::rt::ContextStack;
    use std::ops::Range;

    pub type Guard = Range<usize>;

    /// The guard region at the bottom of the stack that is currently running,
    /// including the usable stack mapped above it.
    ///
    /// This must not allocate: it is called from the signal and exception
    /// handlers, on the faulting thread, which may hold the allocator lock.
    /// A thread without a context has no guard of ours, so the returned
    /// range is empty; that makes the caller fall through to the previously
    /// installed handler.
    pub fn current() -> Guard {
        let Some((start, end)) = stack_guard() else {
            return 0..0;
        };

        start - crate::stack::sys::guard_size()..end
    }

    /// The guarded stack range of the top context.
    ///
    /// Returns `None` when the calling thread has no context, or one that was
    /// never initialized. Unlike [`ContextStack::current`], this does not
    /// create the root context, which allocates: it is used by the signal and
    /// exception handlers, where the faulting thread may hold the allocator
    /// lock.
    fn stack_guard() -> Option<(usize, usize)> {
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

        Some((start, end))
    }

    /// The guard region below the stack that is currently running.
    ///
    /// Windows normally reports a fault in the guard region as
    /// `EXCEPTION_STACK_OVERFLOW`. Some systems may still report it as an
    /// access violation, in which case the faulting address lies in this
    /// range; that is the only way to recognize the overflow there.
    #[cfg(windows)]
    pub fn overflow_page() -> Guard {
        let Some((start, _)) = stack_guard() else {
            return 0..0;
        };

        start - crate::stack::sys::guard_size()..start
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
        assert!(!is_coroutine());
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

        // A plain generator context is not a coroutine.
        assert!(!is_coroutine());
        assert!(env.co_ctx().is_none());

        // The coroutine flag marks it as a coroutine.
        unsafe {
            (*ctx).is_coroutine = true;
        }
        assert!(is_coroutine());
        assert!(std::ptr::eq(
            env.co_ctx().expect("coroutine context") as *const Context,
            ctx
        ));
        unsafe {
            (*ctx).is_coroutine = false;
        }
        assert!(!is_coroutine());

        // Local data alone no longer marks a coroutine.
        unsafe {
            (*ctx).local_data = ptr::dangling_mut::<u8>();
        }
        assert!(!is_coroutine());
        assert!(env.co_ctx().is_none());

        let parent = env.pop_context(ctx);
        assert!(std::ptr::eq(parent as *const Context, env.root));
        assert!(!is_generator());
        assert!(!is_coroutine());

        unsafe {
            // Off-stack again: the self marker was restored.
            assert!(std::ptr::eq((*ctx).parent, ctx));
            drop(Box::from_raw(ctx));
        }
    }

    #[test]
    fn test_context_io_slots() {
        use std::panic::{catch_unwind, AssertUnwindSafe};

        let mut ctx = Context::new();
        let mut para: Option<u32> = None;
        let mut ret: Option<u32> = None;
        ctx.bind_slots(&mut para, &mut ret);

        ctx.set_para(7u32);
        assert_eq!(ctx.get_para::<u32>(), Some(7));
        assert_eq!(ctx.get_para::<u32>(), None);
        ctx.set_ret(9u32);

        // a fresh context has no bound slots and must panic instead of
        // dereferencing a null pointer
        let mut unbound = Context::new();
        assert!(catch_unwind(AssertUnwindSafe(|| {
            unbound.set_ret(1u32);
        }))
        .is_err());

        // the bound slots are the ones the generator owns
        assert_eq!(para, None);
        assert_eq!(ret, Some(9));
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
                    // The guard page is the page directly below the usable
                    // stack; the page below it is writable stack guarantee
                    // space for the overflow handler.
                    let guard_page = guard.start + crate::stack::sys::guard_size()
                        - crate::stack::sys::page_size();

                    // Touch the guard page directly instead of recursing
                    // until the stack runs out.
                    unsafe { std::ptr::write_volatile(guard_page as *mut usize, 0) };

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
