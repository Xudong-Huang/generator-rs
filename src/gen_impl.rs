//! # generator
//!
//! Rust generator implementation
//!

use crate::detail::gen_init;
use crate::reg_context::RegContext;
use crate::rt::{
    Context, ContextStack, Error, REF_ACTIVE, REF_CANCELLED, REF_IDLE, REF_STATE_MASK,
};
use crate::scope::Scope;
use crate::stack::{overflow, Func, Stack, StackBox};

use std::any::Any;
use std::fmt;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::panic;
use std::thread;

/// The default stack size for generators, in `usize` words.
///
/// On a 64-bit target this is 4096 words (32 KiB); on a 32-bit target it is
/// 8192 words (also 32 KiB). The public `*_opt` constructors take their
/// `size` argument in the same unit (`usize` words).
///
/// The usable stack is rounded up to a multiple of the target's page size,
/// and requests below one page are rounded up to it. On Windows the stack
/// mapping also includes the guard page and stack guarantee pages below the
/// usable stack; these are not part of the requested size.
pub const DEFAULT_STACK_SIZE: usize = 0x8000 / std::mem::size_of::<usize>();

#[inline(always)]
pub(crate) fn unlikely(b: bool) -> bool {
    if b {
        std::hint::cold_path()
    }
    b
}

/// Leaks `value` without running its destructor.
///
/// Unlike `std::mem::forget`, this has no `T: Forget` bound, so it can leak a
/// `!Forget` generator; callers must uphold the contract of the proposed
/// `std::mem::forget_unchecked`: the value's destructor will never run, so any
/// borrows it holds must not be invalidated while it could still be used.
#[inline]
unsafe fn forget_unchecked<T>(value: T) {
    let mut slot = std::mem::MaybeUninit::<T>::uninit();
    // SAFETY: `slot` is valid for writes, and `MaybeUninit` has no destructor,
    // so `value` is never dropped.
    unsafe {
        std::ptr::write(slot.as_mut_ptr(), value);
    }
}

/// the generator obj type, the functor passed to it must be Send
///
/// Dropping a suspended generator force-unwinds its body before releasing
/// the stack: the body is resumed with a `Cancel` panic at its yield point
/// (even when the dropping thread is itself unwinding a panic), so the
/// destructors of all stack-local values run. A body that catches the panic
/// cannot stay suspended; every further yield attempt re-raises it.
pub struct GeneratorObj<'a, A, T, const LOCAL: bool> {
    gen: StackBox<GeneratorImpl<'a, A, T>>,
}

/// the generator type, the functor passed to it must be Send
///
/// `A` is an input to the generator body, so the type is invariant in it:
/// the input lifetime cannot be shortened after the generator is created.
///
/// A `Generator` is `Send` when `A` and `T` are `Send`, but the compiler
/// cannot see which values the body keeps on its stack across a yield. Only
/// move a suspended generator to another thread if those values are `Send`
/// and no aliases of them remain on the originating thread; see the notes on
/// the `Send` impl below.
///
/// ```compile_fail
/// use generator::Generator;
///
/// fn shorten<'b>(
///     g: Generator<'static, &'static str, u32>,
/// ) -> Generator<'static, &'b str, u32> {
///     g
/// }
/// ```
#[cfg_attr(
    feature = "nightly",
    doc = r#"
With the `nightly` feature, generators are `!Forget`: a suspended body may
still borrow data for `'a`, so its destructor must run to unwind it before
that data can be invalidated. Passing a generator to an API that requires
`T: Forget` is therefore rejected:

```compile_fail
#![feature(forget_trait)]
fn assert_forget<T: std::marker::Forget>() {}

let g = generator::Gn::<()>::new_scoped(|_| ());
assert_forget(g);
```
"#
)]
pub type Generator<'a, A, T> = GeneratorObj<'a, A, T, false>;

// A generator may borrow data for `'a`, and it keeps its body's live locals on
// its own stack until it is dropped. Its `Drop` impl force-unwinds the
// suspended body, which runs those locals' destructors before the borrows
// end. Forgetting a generator skips that unwinding and lets the borrowed data
// be invalidated while the body (or a thread it spawned) may still use it
// (issue #59). Under nightly, opt out of `Forget` so `std::mem::forget` and
// other APIs that may forget a value reject a generator once the compiler
// enforces the `Forget` trait.
//
// The impl is emitted through a macro so the unstable `!Trait` syntax is not
// seen when the `nightly` feature is disabled: the feature gate is checked
// before `#[cfg]` strips items and would otherwise warn.
#[cfg(feature = "nightly")]
macro_rules! impl_generator_not_forget {
    () => {
        impl<'a, A, T, const LOCAL: bool> !std::marker::Forget for GeneratorObj<'a, A, T, LOCAL> {}
    };
}
#[cfg(feature = "nightly")]
impl_generator_not_forget!();

// The stack handles are thread-affine (`Rc`): they all live in the generator's
// own stack allocation, so moving the generator moves the access to them too
// and the non-atomic counts are never touched from several threads at once.
//
// `A: Send`, `T: Send` and `F: Send` (enforced by the constructors) are not
// sufficient on their own: the functor's `Send` bound only covers its
// captures, while a suspended generator's stack holds the body's live locals,
// which the type system cannot see. Moving a suspended generator to another
// thread is only safe when every value alive on its stack across a yield is
// `Send` and no alias of such a value is left on the originating thread - the
// same rule a future must obey to be `Send`.
unsafe impl<A: Send, T: Send> Send for Generator<'static, A, T> {}

impl<'a, A, T> Generator<'a, A, T> {
    /// init a heap based generator with scoped closure
    pub fn scoped_init<F>(&mut self, f: F)
    where
        for<'scope> F: FnOnce(Scope<'scope, 'a, A, T>) -> T + Send + 'a,
        T: Send + 'a,
        A: Send + 'a,
    {
        self.gen.scoped_init(f);
    }

    /// init a heap based generator
    // it can be used to re-init a 'done' generator before it is dropped
    pub fn init_code<F: FnOnce() -> T + Send + 'a>(&mut self, f: F)
    where
        T: Send + 'a,
    {
        self.gen.init_code(f);
    }
}

/// the local generator type, can't Send
///
/// Unlike [`Generator`], it accepts non-`Send` closures, but the result
/// cannot be moved to another thread:
///
/// ```compile_fail
/// fn assert_send<T: Send>(_: T) {}
///
/// let g = generator::Gn::<()>::new_scoped_local(|_s| 1u32);
/// assert_send(g); // `LocalGenerator` is not `Send`
/// ```
pub type LocalGenerator<'a, A, T> = GeneratorObj<'a, A, T, true>;

impl<'a, A, T> LocalGenerator<'a, A, T> {
    /// init a heap based generator with scoped closure
    pub fn scoped_init<F>(&mut self, f: F)
    where
        for<'scope> F: FnOnce(Scope<'scope, 'a, A, T>) -> T + 'a,
        T: 'a,
        A: 'a,
    {
        self.gen.scoped_init(f);
    }
}

/// A generator that cannot borrow non-`'static` data.
///
/// Unlike [`Generator`] and [`LocalGenerator`], `StaticGenerator` has no
/// lifetime parameter: it can only be created from `'static` closures and
/// values, so its body can never hold a borrow that outlives the generator's
/// lifetime. Forgetting it therefore only leaks its stack and the resources
/// on it, which is safe; with the `nightly` feature it implements `Forget`,
/// while [`Generator`] and [`LocalGenerator`] are `!Forget`.
///
/// `StaticGenerator` derefs to the underlying `GeneratorObj`, so all
/// generator operations (`resume`, `send`, `cancel`, ...) are available
/// directly. `LOCAL` selects the [`LocalGenerator`]-style variant that
/// accepts non-`Send` closures; use [`StaticLocalGenerator`] for that.
#[cfg_attr(
    feature = "nightly",
    doc = r#"
With the `nightly` feature, `StaticGenerator` implements `Forget`:

```
#![feature(forget_trait)]
fn assert_forget<T: std::marker::Forget>() {}

assert_forget::<generator::StaticGenerator<(), ()>>();
```
"#
)]
pub struct StaticGenerator<A, T, const LOCAL: bool = false>
where
    A: 'static,
    T: 'static,
{
    gen: GeneratorObj<'static, A, T, LOCAL>,
}

/// A `'static` local generator that can be forgotten and cannot be sent to
/// another thread.
///
/// See [`StaticGenerator`].
pub type StaticLocalGenerator<A, T> = StaticGenerator<A, T, true>;

// A `StaticGenerator` wraps a `GeneratorObj<'static, ...>`, whose closure and
// values cannot borrow non-`'static` data, so forgetting it only leaks the
// stack and its resources. Because this type has no lifetime parameter, the
// positive impl does not specialize on `'static` and does not conflict with
// the negative impl on `GeneratorObj`.
#[cfg(feature = "nightly")]
unsafe impl<A: 'static, T: 'static, const LOCAL: bool> std::marker::Forget
    for StaticGenerator<A, T, LOCAL>
{
}

impl<A: 'static, T: 'static, const LOCAL: bool> Deref for StaticGenerator<A, T, LOCAL> {
    type Target = GeneratorObj<'static, A, T, LOCAL>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.gen
    }
}

impl<A: 'static, T: 'static, const LOCAL: bool> DerefMut for StaticGenerator<A, T, LOCAL> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.gen
    }
}

impl<A: 'static, T: 'static, const LOCAL: bool> StaticGenerator<A, T, LOCAL> {
    /// Consumes the `StaticGenerator`, returning a wrapped raw pointer.
    ///
    /// The pointer owns the generator and its stack. It must be reclaimed
    /// exactly once with [`from_raw`](Self::from_raw) on the matching
    /// generator type, or leaked deliberately. Unlike `GeneratorObj::into_raw`,
    /// this is safe: a `StaticGenerator` has no non-`'static` borrows to
    /// invalidate if it is leaked.
    #[inline]
    pub fn into_raw(self) -> *mut usize {
        self.gen.into_raw_inner()
    }

    /// Constructs a `StaticGenerator` from a raw pointer.
    ///
    /// # Safety
    ///
    /// `raw` must be a non-null pointer returned by
    /// [`into_raw`](Self::into_raw) (or by `into_raw` on a `GeneratorObj` with
    /// `'a = 'static`), reconstructed exactly once with the same `A`, `T` and
    /// `LOCAL` parameters it was created with. Reconstructing a pointer from a
    /// generator with a shorter lifetime would let its borrowed data be
    /// invalidated while the generator is still alive.
    #[inline]
    pub unsafe fn from_raw(raw: *mut usize) -> Self {
        Self {
            gen: GeneratorObj::from_raw(raw),
        }
    }
}

impl<A: 'static, T: 'static, const LOCAL: bool> From<GeneratorObj<'static, A, T, LOCAL>>
    for StaticGenerator<A, T, LOCAL>
{
    #[inline]
    fn from(gen: GeneratorObj<'static, A, T, LOCAL>) -> Self {
        Self { gen }
    }
}

impl<A: 'static, T: 'static, const LOCAL: bool> From<StaticGenerator<A, T, LOCAL>>
    for GeneratorObj<'static, A, T, LOCAL>
{
    #[inline]
    fn from(g: StaticGenerator<A, T, LOCAL>) -> Self {
        g.gen
    }
}

impl<T: 'static, const LOCAL: bool> Iterator for StaticGenerator<(), T, LOCAL> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        self.gen.resume()
    }
}

impl<A: 'static, T: 'static, const LOCAL: bool> fmt::Debug for StaticGenerator<A, T, LOCAL> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "StaticGenerator<{}, Output={}, Local={}> {{ ... }}",
            std::any::type_name::<A>(),
            std::any::type_name::<T>(),
            LOCAL
        )
    }
}

impl<'a, A, T, const LOCAL: bool> GeneratorObj<'a, A, T, LOCAL> {
    /// Constructs a `Generator` from a raw pointer.
    ///
    /// # Safety
    ///
    /// `raw` must be a non-null pointer returned by
    /// [`into_raw`](Self::into_raw), and it must be reconstructed only once:
    ///
    /// - reconstructing a pointer twice (or while another handle still owns
    ///   it) causes a double free;
    /// - the pointer must be reconstructed with the same `A`, `T` and
    ///   `LOCAL` parameters it was created with. In particular, a pointer
    ///   obtained from a [`LocalGenerator`] must never be reconstructed as a
    ///   [`Generator`]: the local generator's functor was not required to be
    ///   `Send`, and that requirement cannot be recovered after the closure
    ///   was type-erased;
    /// - the reconstructed `'a` must be the lifetime the generator was
    ///   created with. The erased functor may borrow data for `'a`, and this
    ///   lifetime is what makes the borrow checker keep that data alive until
    ///   the generator (and its destructor) is gone; choosing a different
    ///   lifetime can let the destructor run after the borrowed data has been
    ///   freed.
    #[inline]
    pub unsafe fn from_raw(raw: *mut usize) -> Self {
        GeneratorObj {
            gen: StackBox::from_raw(raw as *mut GeneratorImpl<'a, A, T>),
        }
    }

    /// Consumes the `Generator`, returning a wrapped raw pointer.
    ///
    /// The pointer owns the generator and its stack. It must be reclaimed
    /// exactly once with [`from_raw`](Self::from_raw) on the matching
    /// generator type, or leaked deliberately.
    ///
    /// # Safety
    ///
    /// With the `nightly` feature a generator is `!Forget`: its destructor
    /// must run to unwind the suspended body before data borrowed for `'a`
    /// is invalidated. Because the generator is leaked unless the pointer is
    /// reclaimed, the caller must ensure that the pointer is passed to
    /// [`from_raw`](Self::from_raw) before any data borrowed for `'a` goes
    /// away, or that the generator only borrows `'static` data (so leaking
    /// it cannot invalidate a borrow).
    #[cfg(feature = "nightly")]
    #[inline]
    pub unsafe fn into_raw(self) -> *mut usize {
        self.into_raw_inner()
    }

    /// Consumes the `Generator`, returning a wrapped raw pointer.
    ///
    /// The pointer owns the generator and its stack. It must be reclaimed
    /// exactly once with [`from_raw`](Self::from_raw) on the matching
    /// generator type, or leaked deliberately.
    #[cfg(not(feature = "nightly"))]
    #[inline]
    pub fn into_raw(self) -> *mut usize {
        self.into_raw_inner()
    }

    #[inline]
    fn into_raw_inner(self) -> *mut usize {
        let ret = self.gen.as_ptr() as *mut usize;
        // SAFETY: `into_raw` transfers ownership of the generator to the
        // returned pointer; the caller must reconstruct it with `from_raw`.
        unsafe { forget_unchecked(self) };
        ret
    }

    /// prefetch the generator into cache
    #[inline]
    pub fn prefetch(&self) {
        self.gen.prefetch();
    }

    /// prepare the para that passed into generator before send
    #[inline]
    pub fn set_para(&mut self, para: A) {
        self.gen.set_para(para);
    }

    /// set the generator local data
    ///
    /// Local data is only visible to [`get_local_data`](crate::get_local_data)
    /// inside a coroutine context; setting it does not mark the generator as a
    /// coroutine (use [`Gn::new_coroutine`] /
    /// [`Gn::new_coroutine_opt`] for that).
    #[inline]
    pub fn set_local_data(&mut self, data: *mut u8) {
        self.gen.set_local_data(data);
    }

    /// get the generator local data
    #[inline]
    pub fn get_local_data(&self) -> *mut u8 {
        self.gen.get_local_data()
    }

    /// get the generator panic data
    ///
    /// This only returns something for a coroutine-style generator (one created
    /// with [`Gn::new_coroutine`] / [`Gn::new_coroutine_opt`]): a normal
    /// generator re-raises its panic from `resume` instead, and the error is
    /// consumed there.
    #[inline]
    pub fn get_panic_data(&mut self) -> Option<Box<dyn Any + Send>> {
        self.gen.get_panic_data()
    }

    /// resume the generator without touch the para
    /// you should call `set_para` before this method
    // This is the per-resume hot path for coroutine schedulers; force inlining
    // so LTO heuristics cannot leave the context switch out of line.
    #[inline(always)]
    pub fn resume(&mut self) -> Option<T> {
        self.gen.resume()
    }

    /// resume the generator, passing `para` as the value the next
    /// `get_yield` call returns; returns `None` once the generator is done
    #[inline(always)]
    pub fn raw_send(&mut self, para: Option<A>) -> Option<T> {
        self.gen.raw_send(para)
    }

    /// resume the generator with `para` and return the next yielded value
    ///
    /// # Panics
    ///
    /// Panics if the generator finishes instead of yielding a value.
    pub fn send(&mut self, para: A) -> T {
        self.gen.send(para)
    }

    /// Cancel the generator.
    ///
    /// A suspended generator is force-unwound: it is resumed with a `Cancel`
    /// panic at its yield point, which unwinds its body, runs the destructors
    /// of its stack-local values and finishes it. A body that catches the
    /// panic cannot suspend again: every further yield attempt re-raises it.
    /// A generator that has not started is finished without running its body:
    /// its closure is dropped. Cancelling a generator that is already done
    /// does nothing.
    pub fn cancel(&mut self) {
        self.gen.cancel()
    }

    /// is finished
    #[inline]
    pub fn is_done(&self) -> bool {
        self.gen.is_done()
    }

    /// whether the generator stack has overflowed
    #[inline]
    pub fn is_overflowed(&self) -> bool {
        self.gen.context.overflowed
    }

    /// Get the stack total size and used size, in `usize` words.
    ///
    /// `used` is exact only when the generator was created with an odd stack
    /// size, which enables full usage tracking. Otherwise only a small sample
    /// at the bottom of the stack is checked and `used` is an upper bound
    /// close to the total.
    pub fn stack_usage(&self) -> (usize, usize) {
        self.gen.stack_usage()
    }
}

impl<T, const LOCAL: bool> Iterator for GeneratorObj<'_, (), T, LOCAL> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        self.resume()
    }
}

impl<A, T, const LOCAL: bool> fmt::Debug for GeneratorObj<'_, A, T, LOCAL> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "Generator<{}, Output={}, Local={}> {{ ... }}",
            std::any::type_name::<A>(),
            std::any::type_name::<T>(),
            LOCAL
        )
    }
}

/// Generator helper
pub struct Gn<A = ()> {
    dummy: PhantomData<A>,
}

impl<A> Gn<A> {
    /// create a scoped generator with default stack size
    ///
    /// The closure must be `Send`, so it cannot capture non-`Send` values;
    /// use [`new_scoped_local`](Self::new_scoped_local) for those.
    ///
    /// ```compile_fail
    /// use generator::Gn;
    /// use std::rc::Rc;
    ///
    /// let rc = Rc::new(0);
    /// let _g = Gn::<()>::new_scoped(move |_s| drop(rc)); // `Rc` is not `Send`
    /// ```
    pub fn new_scoped<'a, T, F>(f: F) -> Generator<'a, A, T>
    where
        for<'scope> F: FnOnce(Scope<'scope, 'a, A, T>) -> T + Send + 'a,
        T: Send + 'a,
        A: Send + 'a,
    {
        Self::new_scoped_opt(DEFAULT_STACK_SIZE, f)
    }

    /// create a scoped local generator with default stack size
    pub fn new_scoped_local<'a, T, F>(f: F) -> LocalGenerator<'a, A, T>
    where
        F: FnOnce(Scope<A, T>) -> T + 'a,
        T: 'a,
        A: 'a,
    {
        Self::new_scoped_opt_local(DEFAULT_STACK_SIZE, f)
    }

    /// create a scoped generator with specified stack size
    ///
    /// `size` is the stack size in `usize` words (not bytes), matching
    /// [`DEFAULT_STACK_SIZE`].
    pub fn new_scoped_opt<'a, T, F>(size: usize, f: F) -> Generator<'a, A, T>
    where
        for<'scope> F: FnOnce(Scope<'scope, 'a, A, T>) -> T + Send + 'a,
        T: Send + 'a,
        A: Send + 'a,
    {
        let mut gen = GeneratorImpl::<A, T>::new(Stack::new(size));
        gen.scoped_init(f);
        Generator { gen }
    }

    /// create a scoped local generator with specified stack size
    ///
    /// `size` is the stack size in `usize` words (not bytes), matching
    /// [`DEFAULT_STACK_SIZE`].
    pub fn new_scoped_opt_local<'a, T, F>(size: usize, f: F) -> LocalGenerator<'a, A, T>
    where
        F: FnOnce(Scope<A, T>) -> T + 'a,
        T: 'a,
        A: 'a,
    {
        let mut gen = GeneratorImpl::<A, T>::new(Stack::new(size));
        gen.scoped_init(f);
        LocalGenerator { gen }
    }

    /// create a static scoped generator with default stack size
    ///
    /// The closure must be `Send` and `'static`, so the generator cannot
    /// borrow non-`'static` data. The returned [`StaticGenerator`] can be
    /// forgotten safely and, with the `nightly` feature, implements `Forget`.
    pub fn new_scoped_static<T, F>(f: F) -> StaticGenerator<A, T>
    where
        for<'scope> F: FnOnce(Scope<'scope, 'static, A, T>) -> T + Send + 'static,
        T: Send + 'static,
        A: Send + 'static,
    {
        Self::new_scoped_opt_static(DEFAULT_STACK_SIZE, f)
    }

    /// create a static scoped local generator with default stack size
    ///
    /// The closure must be `'static`, so the generator cannot borrow
    /// non-`'static` data. The returned [`StaticLocalGenerator`] can be
    /// forgotten safely and, with the `nightly` feature, implements `Forget`.
    pub fn new_scoped_local_static<T, F>(f: F) -> StaticLocalGenerator<A, T>
    where
        for<'scope> F: FnOnce(Scope<'scope, 'static, A, T>) -> T + 'static,
        T: 'static,
        A: 'static,
    {
        Self::new_scoped_opt_local_static(DEFAULT_STACK_SIZE, f)
    }

    /// create a static scoped generator with specified stack size
    ///
    /// `size` is the stack size in `usize` words (not bytes), matching
    /// [`DEFAULT_STACK_SIZE`].
    pub fn new_scoped_opt_static<T, F>(size: usize, f: F) -> StaticGenerator<A, T>
    where
        for<'scope> F: FnOnce(Scope<'scope, 'static, A, T>) -> T + Send + 'static,
        T: Send + 'static,
        A: Send + 'static,
    {
        let mut gen = GeneratorImpl::<A, T>::new(Stack::new(size));
        gen.scoped_init(f);
        StaticGenerator {
            gen: Generator { gen },
        }
    }

    /// create a static scoped local generator with specified stack size
    ///
    /// `size` is the stack size in `usize` words (not bytes), matching
    /// [`DEFAULT_STACK_SIZE`].
    pub fn new_scoped_opt_local_static<T, F>(size: usize, f: F) -> StaticLocalGenerator<A, T>
    where
        for<'scope> F: FnOnce(Scope<'scope, 'static, A, T>) -> T + 'static,
        T: 'static,
        A: 'static,
    {
        let mut gen = GeneratorImpl::<A, T>::new(Stack::new(size));
        gen.scoped_init(f);
        StaticGenerator {
            gen: LocalGenerator { gen },
        }
    }
}

impl<A: Any> Gn<A> {
    /// create a new generator with default stack size
    #[allow(clippy::new_ret_no_self)]
    #[deprecated(since = "0.6.18", note = "please use `scope` version instead")]
    pub fn new<'a, T: Any, F>(f: F) -> Generator<'a, A, T>
    where
        F: FnOnce() -> T + Send + 'a,
    {
        Self::new_opt(DEFAULT_STACK_SIZE, f)
    }

    /// create a new generator with specified stack size
    ///
    /// `size` is the stack size in `usize` words (not bytes), matching
    /// [`DEFAULT_STACK_SIZE`].
    // the `may` library use this API so we can't deprecated it yet.
    pub fn new_opt<'a, T: Any, F>(size: usize, f: F) -> Generator<'a, A, T>
    where
        F: FnOnce() -> T + Send + 'a,
    {
        let mut gen = GeneratorImpl::<A, T>::new(Stack::new(size));
        gen.init_context();
        gen.init_code(f);
        Generator { gen }
    }

    /// create a new static generator with specified stack size
    ///
    /// This is the static counterpart of [`new_opt`](Self::new_opt): it binds
    /// the context slots used by the coroutine helpers
    /// ([`co_yield_with`](crate::co_yield_with),
    /// [`co_get_yield`](crate::co_get_yield),
    /// [`co_set_para`](crate::co_set_para)) and returns a [`StaticGenerator`],
    /// which can be forgotten safely and, with the `nightly` feature,
    /// implements `Forget`. It does not mark the generator as a coroutine; use
    /// [`new_coroutine_opt`](Self::new_coroutine_opt) for that.
    ///
    /// `size` is the stack size in `usize` words (not bytes), matching
    /// [`DEFAULT_STACK_SIZE`].
    pub fn new_opt_static<T: Any, F>(size: usize, f: F) -> StaticGenerator<A, T>
    where
        F: FnOnce() -> T + Send + 'static,
    {
        let mut gen = GeneratorImpl::<A, T>::new(Stack::new(size));
        gen.init_context();
        gen.init_code(f);
        StaticGenerator {
            gen: Generator { gen },
        }
    }

    /// create a new coroutine with default stack size
    ///
    /// A coroutine is a `'static` generator that uses the non-scoped
    /// coroutine API ([`co_yield_with`](crate::co_yield_with),
    /// [`co_get_yield`](crate::co_get_yield),
    /// [`co_set_para`](crate::co_set_para)): its context is marked as a
    /// coroutine so [`is_coroutine`](crate::is_coroutine) returns immediately,
    /// its input/output slots are bound, and a panic in the body is stored for
    /// `get_panic_data` instead of propagating out of `resume`.
    ///
    /// The returned [`StaticGenerator`] can be forgotten safely and, with the
    /// `nightly` feature, implements `Forget`.
    pub fn new_coroutine<T: Any, F>(f: F) -> StaticGenerator<A, T>
    where
        F: FnOnce() -> T + Send + 'static,
    {
        Self::new_coroutine_opt(DEFAULT_STACK_SIZE, f)
    }

    /// create a new coroutine with specified stack size
    ///
    /// `size` is the stack size in `usize` words (not bytes), matching
    /// [`DEFAULT_STACK_SIZE`].
    pub fn new_coroutine_opt<T: Any, F>(size: usize, f: F) -> StaticGenerator<A, T>
    where
        F: FnOnce() -> T + Send + 'static,
    {
        let mut gen = GeneratorImpl::<A, T>::new(Stack::new(size));
        gen.init_context();
        gen.context.is_coroutine = true;
        gen.init_code(f);
        StaticGenerator {
            gen: Generator { gen },
        }
    }
}

/// `GeneratorImpl`
///
/// Per-generator state, stored in the first block of the generator's stack
/// (the `stack` module documents the general layout):
///
/// ```text
/// high addresses
///   +-------------------------------------+
///   | GeneratorImpl (+ block header)      |  allocated first, freed last
///   +-------------------------------------+
///   | Context (+ block header)            |  allocated second
///   +-------------------------------------+
///   | Func, the erased closure            |  allocated by install_code
///   +-------------------------------------+
///   | sp = align_down(Stack::end())       |
///   | initial call frame and body frames  |  grow downwards
///   +-------------------------------------+
///   | guard page                          |
///   +-------------------------------------+
/// low addresses
/// ```
///
/// The context is in its own block so that the raw pointers stored in the
/// context stack (including the self-pointer while the generator is
/// suspended) are not covered by `&mut GeneratorImpl` borrows. Blocks are
/// freed LIFO, and the functor block is allocated after the context block, so
/// the fields are declared in that order: `f` (and its block) must drop
/// before `context`.
#[repr(C)]
struct GeneratorImpl<'a, A, T> {
    // stack
    stack: Stack,
    // save the input
    para: Option<A>,
    // save the output
    ret: Option<T>,
    // boxed functor
    f: Option<Func>,
    // run time context, in its own block of this generator's stack; see the
    // struct docs for why it is not embedded and why field order matters
    context: StackBox<Context>,
    // phantom lifetime
    phantom: PhantomData<&'a T>,
    // `A` is an input to the erased closure (`Scope::get_yield` consumes it),
    // so it must be invariant: `para: Option<A>` alone only makes the struct
    // covariant, which would let safe code shorten a `'static` input lifetime
    // and hand a short-lived value to a body compiled for `'static`.
    // `fn(A) -> A` gives that invariance without affecting auto traits or
    // drop order. `T` is output only and may stay covariant.
    input: PhantomData<fn(A) -> A>,
}

impl<A: Any, T: Any> GeneratorImpl<'_, A, T> {
    /// point the deprecated `Context` input/output slots at this generator's
    /// slots, so `yield_`/`get_yield` can reach them without a `Scope`
    fn init_context(&mut self) {
        self.context.bind_slots(&mut self.para, &mut self.ret);
    }
}

impl<'a, A, T> GeneratorImpl<'a, A, T> {
    /// create a new generator backed by `stack`
    fn new(mut stack: Stack) -> StackBox<Self> {
        // the box keeps the stack alive; the mapping is released with the
        // last `Stack` handle
        let stack_box = stack.alloc_uninit_box::<GeneratorImpl<'a, A, T>>();
        // The context goes into a separate block of this same stack (see the
        // field comment for why). It is allocated after the generator block
        // because blocks are freed LIFO; the functor block that `install_code`
        // allocates later is freed before it when `GeneratorImpl` drops.
        let ctx_uninit = stack.alloc_uninit_box::<Context>();

        let context = ctx_uninit.init(Context::new());
        let context_ptr = context.as_ptr();
        // SAFETY: `context_ptr` is this context's final address in the
        // reserved block. The write goes through the raw pointer: a
        // temporary `&mut` would be invalidated by this same store, and the
        // stale tag would later be used through the context stack links.
        unsafe {
            (*context_ptr).parent = context_ptr;
        }

        stack_box.init(GeneratorImpl {
            stack,
            para: None,
            ret: None,
            f: None,
            context,
            phantom: PhantomData,
            input: PhantomData,
        })
    }

    /// prefetch the generator into cache
    #[inline]
    pub fn prefetch(&self) {
        self.context.regs.prefetch();
    }

    /// Reset the run state before installing a new body.
    ///
    /// The input and output slots are cleared here, before `scoped_init`
    /// creates a `Scope` that borrows them: writing through `&mut self` after
    /// that point would invalidate the scope's references. Returns the raw
    /// pointer the body's return value is written to.
    fn prepare_init(&mut self) -> *mut Option<T> {
        // Install the overflow handler before the generator stack is used for
        // the first time. The bootstrap frame runs before `gen_init_impl` gets
        // a chance to install it, so a stack too small for that frame must
        // fault into the handler instead of crashing the process.
        overflow::init_once();

        // make sure the last one is finished
        if self.f.is_none() && self.context._ref == REF_IDLE {
            self.cancel();
        }

        // From here on the generator has no live run. Mark it done before the
        // fallible steps below: dropping a previous functor runs user code,
        // and allocating the new one can panic when it does not fit into the
        // stack. A caught panic must not leave the generator resumable with
        // stale registers.
        //
        // Reset the off-stack marker to this context's own stable address.
        // The value is taken from the context block's raw pointer; a
        // temporary `&mut self.context` would be invalidated by this same
        // write, leaving the stored tag dead.
        self.context.parent = self.context.as_ptr();
        self.context._ref = REF_ACTIVE;

        let _ = self.f.take();

        // The new run must not observe input, output or panic state left over
        // from the previous one: `para` may hold a value the old body never
        // consumed, and a coroutine's `err` is only taken by `get_panic_data`.
        self.para = None;
        self.ret = None;
        self.context.err = None;

        if self.context.overflowed {
            // The previous run overflowed and its frames were abandoned.
            // Reset the stack bookkeeping so the new run starts from the same
            // state as a fresh generator: reclaim the functor block left
            // reserved by the abandoned frames, restore the usage sentinel
            // (which the overflow overwrote), and clear the overflow flag.
            let offset = self.context.end_offset();
            self.stack.reset_after_overflow(offset);
            self.context.overflowed = false;
        }

        &mut self.ret as *mut _
    }

    /// Install `f` as the generator body and point the registers at it.
    ///
    /// `ret` is the slot returned by [`prepare_init`](Self::prepare_init); it
    /// is captured before any `Scope` borrows that slot.
    fn install_code<F: FnOnce() -> T + 'a>(&mut self, ret: *mut Option<T>, f: F)
    where
        T: 'a,
    {
        // alloc the function on stack
        let func = StackBox::new_fn_once(&self.stack, move || {
            let r = f();
            unsafe { *ret = Some(r) };
        });

        // the function is installed, the generator is ready to start again
        self.f = Some(func);
        self.context._ref = REF_IDLE;

        let guard = (self.stack.begin() as usize, self.stack.end() as usize);
        self.context.stack_guard = guard;
        self.context.regs.init_with(
            gen_init,
            0,
            &mut self.f as *mut _ as *mut usize,
            &self.stack,
        );
    }

    /// init a heap based generator with scoped closure
    fn scoped_init<F>(&mut self, f: F)
    where
        for<'scope> F: FnOnce(Scope<'scope, 'a, A, T>) -> T + 'a,
        T: 'a,
        A: 'a,
    {
        use std::mem::transmute;

        // Clear the slots, and take the return-value pointer, before the new
        // `Scope` borrows them: clearing after `Scope::new` would write into
        // places the scope already mutably borrows, and a pointer taken after
        // it would be invalidated when the body first uses the scope.
        let ret = self.prepare_init();

        // SAFETY: the scope borrows this generator's own para/ret slots,
        // which stay at a fixed address for as long as the generator exists.
        // The transmute only replaces the borrow's lifetime with the
        // generator's `'a`; the `for<'scope>` bound on `F` keeps the scope
        // from escaping the generator body, and `install_code` stores the
        // closure on the generator's own stack.
        let scope: Scope<A, T> = unsafe { transmute(Scope::new(&mut self.para, &mut self.ret)) };
        self.install_code(ret, move || f(scope));
    }

    /// init a heap based generator
    // it can be used to re-init a 'done' generator before it is dropped
    fn init_code<F: FnOnce() -> T + 'a>(&mut self, f: F)
    where
        T: 'a,
    {
        let ret = self.prepare_init();
        self.install_code(ret, f);
    }

    /// resume the generator
    #[inline(always)]
    fn resume_gen(&mut self) {
        let env = ContextStack::current();
        // get the current regs
        let cur = &mut env.top().regs;

        // switch to new context, always use the top context's reg
        // for normal generator self.context.parent == self.context
        // for coroutine self.context.parent == top generator context
        debug_assert!(!self.context.parent.is_null());
        let top = unsafe { &mut *self.context.parent };

        // save current generator context on stack
        env.push_context(self.context.as_ptr());

        // swap to the generator
        RegContext::swap(cur, &top.regs);

        // comes back, check the panic status
        // this would propagate the panic until root context
        // if it's a coroutine just stop propagate
        if self.context.overflowed {
            // The signal/exception handler only records the overflow, since
            // it cannot allocate on the faulting thread. Build the error here,
            // back on the parent stack, and deliver it like any other error.
            self.context.err = Some(Box::new(Error::StackErr));
        }

        if self.context.is_coroutine {
            return;
        }

        if let Some(err) = self.context.err.take() {
            // pass the error to the parent until root
            panic::resume_unwind(err);
        }
    }

    #[inline]
    fn is_started(&self) -> bool {
        // when the f is consumed we think it's running
        self.f.is_none()
    }

    /// prepare the para that passed into generator before send
    #[inline]
    fn set_para(&mut self, para: A) {
        self.para = Some(para);
    }

    /// set the generator local data
    #[inline]
    fn set_local_data(&mut self, data: *mut u8) {
        self.context.local_data = data;
    }

    /// get the generator local data
    #[inline]
    fn get_local_data(&self) -> *mut u8 {
        self.context.local_data
    }

    /// get the generator panic data
    #[inline]
    fn get_panic_data(&mut self) -> Option<Box<dyn Any + Send>> {
        self.context.err.take()
    }

    /// resume the generator without touch the para
    /// you should call `set_para` before this method
    #[inline(always)]
    fn resume(&mut self) -> Option<T> {
        if unlikely(self.is_done()) {
            return None;
        }

        // every time we call the function, increase the ref count
        // yield will decrease it and return will not
        self.context._ref += 1;
        self.resume_gen();

        self.ret.take()
    }

    /// resume the generator, passing `para` to the next `get_yield`
    #[inline(always)]
    fn raw_send(&mut self, para: Option<A>) -> Option<T> {
        if unlikely(self.is_done()) {
            return None;
        }

        // this is the passed in value of the send primitive
        // the yield part would read out this value in the next round
        self.para = para;

        // every time we call the function, increase the ref count
        // yield will decrease it and return will not
        self.context._ref += 1;
        self.resume_gen();

        self.ret.take()
    }

    /// resume with `para` and return the next yielded value
    fn send(&mut self, para: A) -> T {
        let ret = self.raw_send(Some(para));
        ret.expect("generator finished instead of yielding")
    }

    /// cancel the generator without any check
    #[inline]
    fn raw_cancel(&mut self) {
        // tell the func to panic
        // so that we can stop the inner func
        self.context._ref = REF_CANCELLED;
        // NOTE: the `Cancel` control-flow panic raised inside the generator is
        // caught and silenced by `gen_init_impl`'s `catch_unwind_filter`, so we
        // must NOT touch the global panic hook here. Doing `panic::set_hook`
        // would race with other threads (the hook is process-global) and could
        // swallow unrelated panics or leave the hook in a broken state.
        // let old = panic::take_hook();
        // panic::set_hook(Box::new(|_| {}));
        self.resume_gen();
        // panic::set_hook(old);
    }

    /// Force-unwind a suspended run until its body has left its stack.
    ///
    /// Resuming with `raw_cancel` makes the body panic at its yield point, so
    /// unwinding runs the destructors of every stack-local value. A body that
    /// catches that panic cannot suspend again (the yield points re-raise
    /// while the context is cancelled), but should it manage to park itself
    /// anyway, inject the cancel again: dropping the generator is about to
    /// release the stack, and a body still living on it would leak its
    /// resources.
    fn force_unwind(&mut self) {
        loop {
            self.raw_cancel();

            // `raw_cancel` returns once the body has either suspended or
            // reached the generator root. A body that reached the root leaves
            // the context cancelled (the root yields without touching
            // `_ref`); a body that is still suspended leaves it active.
            if self.context._ref & REF_STATE_MASK != REF_ACTIVE {
                break;
            }
        }
    }

    /// Cancel the generator.
    ///
    /// A suspended run is force-unwound with a `Cancel` panic that unwinds its
    /// stack; a run that never started is dropped without being executed.
    fn cancel(&mut self) {
        if self.is_done() {
            return;
        }

        // consume the fun if it's not started
        if !self.is_started() {
            self.f.take();
            self.context._ref = REF_ACTIVE;
        } else {
            self.force_unwind();
        }
    }

    /// is finished
    #[inline]
    fn is_done(&self) -> bool {
        self.is_started() && (self.context._ref & REF_STATE_MASK) != REF_IDLE
    }

    /// get stack total size and used size in word
    fn stack_usage(&self) -> (usize, usize) {
        (self.stack.size(), self.stack.get_used_size())
    }
}

impl<A, T> Drop for GeneratorImpl<'_, A, T> {
    fn drop(&mut self) {
        if self.context.overflowed {
            // The overflow handler yielded out of the generator without
            // unwinding its frames, so the functor block allocated by
            // `init_code` is still reserved. Tell the stack bookkeeping not to
            // enforce the LIFO check for this box. The frames themselves were
            // abandoned; there is no valid stack left to resume or unwind.
            self.stack.abandon();
            return;
        }

        if !self.is_started() {
            // not started yet, just drop the gen
            return;
        }

        // Force-unwind the suspended body so that all stack-local values are
        // dropped before the stack is released. This also happens while the
        // thread is already unwinding another panic: the `Cancel` panic is
        // caught at the generator root (`gen_init_impl`'s
        // `catch_unwind_filter`) and never escapes into the outer unwind, so
        // it cannot abort the process.
        if !self.is_done() {
            trace!("generator is not done while drop");
            self.force_unwind();
        }

        assert!(self.is_done());

        let (total_stack, used_stack) = self.stack_usage();
        if used_stack < total_stack {
            // here we should record the stack in the class
            // next time will just use
            // set_stack_size::<F>(used_stack);
        } else if !self.context.overflowed && !thread::panicking() {
            // Only surface the overflow here when the guard-page handler did
            // not already deliver it through `context.err`: a caller that
            // caught that error must be able to drop the generator normally.
            // The flag also stays set because the sentinel this check relies
            // on is destroyed by an overflow; it can be set during the
            // force-unwind above as well. A drop that runs while the thread is
            // unwinding must not raise a second panic over the first one.
            // This check is the fallback for a stack that was filled to the
            // bottom without faulting.
            error!("stack overflow detected!");
            panic::panic_any(Error::StackErr);
        }
    }
}

#[cfg(test)]
#[cfg(not(target_os = "fuchsia"))]
mod test {
    use super::*;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    #[test]
    fn test_overflow_marks_the_context() {
        // not a tail call, so release builds cannot turn it into a loop
        #[inline(never)]
        fn exhaust(n: usize) -> usize {
            let buf = [0u8; 512];
            std::hint::black_box(&buf);
            if n == usize::MAX {
                return 0;
            }
            let r = exhaust(n + 1);
            std::hint::black_box(r.wrapping_add(buf[0] as usize))
        }

        let mut g = Gn::<()>::new_opt(16, || exhaust(0));
        assert!(!g.is_overflowed());

        let result = catch_unwind(AssertUnwindSafe(|| g.next()));
        assert!(result.is_err());
        assert!(matches!(
            result.map_err(|err| *err.downcast::<Error>().unwrap()),
            Err(Error::StackErr)
        ));

        // the handler must remember that it reported the overflow, so that
        // dropping the generator does not panic a second time
        assert!(g.is_overflowed());
    }
}
