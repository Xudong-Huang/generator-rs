#![allow(deprecated)]
#![allow(unused_assignments)]
#![cfg_attr(feature = "nightly", feature(forget_trait))]
#![cfg_attr(feature = "nightly", allow(incomplete_features))]

extern crate generator;

use generator::*;

// Under the `nightly` feature borrowing generators are `!Forget`, so safe
// code cannot leak a suspended generator and the borrows its body holds
// (issue #59), while `StaticGenerator` is `Forget`. `Generator` would satisfy
// both impls below if it implemented `Forget`, leaving the
// `AmbiguousIfForget<_>` argument ambiguous and failing to compile; with the
// negative impl only the blanket impl applies.
#[cfg(feature = "nightly")]
const _: fn() = || {
    trait AmbiguousIfForget<A> {
        fn marker() {}
    }
    impl<T: ?Sized> AmbiguousIfForget<()> for T {}
    impl<T: ?Sized + std::marker::Forget> AmbiguousIfForget<u8> for T {}

    fn assert_forget<T: std::marker::Forget>() {}

    let _ = <Generator<'static, (), ()> as AmbiguousIfForget<_>>::marker;
    let _ = <LocalGenerator<'static, (), ()> as AmbiguousIfForget<_>>::marker;
    assert_forget::<StaticGenerator<(), ()>>();
    assert_forget::<StaticLocalGenerator<(), ()>>();
};

// Exhausts the current stack without relying on tail-call optimization, so
// release builds cannot turn it into a loop.
//
// The buffer write is volatile and uses a black-boxed index. That keeps the
// whole 512-byte frame allocated and touched through a plain store, without
// making the compiler keep a buffer pointer or counter in callee-saved
// registers across the recursive call. On macOS x86_64 (where CI runs the
// tests under Rosetta on arm64 runners), Rosetta aborts with an EmulateForward
// error when a guard-page fault lands on a prologue push, as happens when the
// release compiler saves callee-saved registers in the prologue. This form
// leaves only the frame-pointer push before the plain stack touch.
#[cfg(not(target_os = "fuchsia"))]
#[inline(never)]
fn overflow_stack(n: usize) -> usize {
    let mut buf = std::mem::MaybeUninit::<[u8; 512]>::uninit();
    unsafe {
        let idx = std::hint::black_box(n & 511);
        std::ptr::write_volatile((buf.as_mut_ptr() as *mut u8).add(idx), n as u8);
    }
    if n == usize::MAX {
        return 0;
    }
    let r = overflow_stack(n + 1);
    std::hint::black_box(r)
}

// Panic messages are formatted, and backtraced when `RUST_BACKTRACE` is set,
// on the generator's own stack. Cancelling or dropping a suspended generator
// also panics on that stack to unwind the body. Panic tests need room for
// that: on a minimal stack the panic path overflows, and the overflow handler
// yields out without unwinding, so the body's destructors never run. That is
// what a 16 KiB stack does on macOS in debug builds.
const PANIC_TEST_STACK_SIZE: usize = DEFAULT_STACK_SIZE * 2;

#[test]
fn test_return() {
    let mut g = Gn::new_scoped(|_s| 42u32);
    assert_eq!(g.next(), Some(42));
    assert!(g.is_done());
}

#[test]
fn generator_is_done() {
    let mut g = Gn::<()>::new(|| {
        yield_with(());
    });

    g.next();
    assert!(!g.is_done());
    g.next();
    assert!(g.is_done());
}

#[test]
fn generator_is_done1() {
    let mut g = Gn::new_scoped(|mut s| {
        s.yield_(2);
        done!();
    });

    assert_eq!(g.next(), Some(2));
    assert!(!g.is_done());
    assert_eq!(g.next(), None);
    assert!(g.is_done());
}

#[test]
fn generator_is_done_with_drop() {
    let mut g = Gn::new_scoped(|mut s| {
        s.yield_(String::from("string"));
        done!();
    });

    assert_eq!(g.next(), Some(String::from("string")));
    assert!(!g.is_done());
    assert_eq!(g.next(), None);
    assert!(g.is_done());
}

#[test]
fn test_yield_a() {
    let mut g = Gn::<i32>::new(|| {
        let r: i32 = yield_(10).unwrap();
        r * 2
    });

    // first start the generator
    let i = g.raw_send(None).unwrap();
    assert_eq!(i, 10);
    let i = g.send(3);
    assert_eq!(i, 6);
    assert!(g.is_done());
}

#[test]
#[should_panic(expected = "generator finished instead of yielding")]
fn test_send_after_finish() {
    let mut g = Gn::<()>::new_opt(0x800, || 1u32);
    assert_eq!(g.next(), Some(1));
    assert!(g.is_done());
    g.send(());
}

#[test]
fn test_yield_with() {
    let mut g = Gn::new(|| {
        yield_with(10);
        20
    });

    // the para type could be deduced here
    let i = g.send(());
    assert!(i == 10);

    let j = g.next();
    assert!(j.unwrap() == 20);
}

#[test]
#[should_panic]
fn test_yield_with_type_error() {
    let mut g = Gn::<()>::new(|| {
        // yield_with::<i32>(10);
        yield_with(10u32);
        20i32
    });

    g.next();
}

#[test]
#[should_panic]
fn test_get_yield_type_error() {
    let mut g = Gn::<u32>::new(|| {
        get_yield::<i32>();
    });

    g.send(10);
}

#[test]
#[should_panic]
fn test_deep_yield_with_type_error() {
    let mut g = Gn::<()>::new(|| {
        let mut g = Gn::<()>::new(|| {
            yield_with(0);
        });
        g.next();
    });

    g.next();
}

#[test]
fn test_scoped() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let x = Rc::new(RefCell::new(10));

    let x1 = x.clone();
    let mut g = Gn::<()>::new_scoped_local(move |mut s| {
        *x1.borrow_mut() = 20;
        s.yield_with(());
        *x1.borrow_mut() = 5;
    });

    g.next();
    assert!(*x.borrow() == 20);

    g.next();
    assert!(*x.borrow() == 5);

    assert!(g.is_done());
}

#[test]
fn test_scoped_1() {
    let mut x = 10;
    {
        let mut g = Gn::<()>::new(|| {
            x = 5;
        });
        g.next();
    }

    assert!(x == 5);
}

#[test]
fn test_scoped_yield() {
    let mut g = Gn::new_scoped(|mut s| {
        let mut i = 0;
        loop {
            let v = s.yield_(i);
            i += 1;
            match v {
                Some(x) => {
                    // dbg!(x, i);
                    assert_eq!(x, i);
                }
                None => {
                    // for elegant exit
                    break;
                }
            }
        }
        20usize
    });

    // start g
    g.raw_send(None);

    for i in 1..100 {
        let data: usize = g.send(i);
        assert_eq!(data, i);
    }

    // quit g
    g.raw_send(None);
}

#[test]
fn test_inner_ref() {
    let mut g = Gn::<()>::new_scoped(|mut s| {
        // setup something
        let mut x: u32 = 10;

        // return internal ref not compiled because the
        // lifetime of internal ref is smaller than the generator
        // but the generator interface require the return type's
        // lifetime bigger than the generator

        // the x memory remains on heap even returned!
        // the life time of x is associated with the generator
        // however modify this internal value is really unsafe
        // but this is useful pattern for setup and teardown
        // which can be put in the same place
        unsafe {
            let mut_ref: &mut u32 = std::mem::transmute(&mut x);
            s.yield_unsafe(mut_ref);
        };

        // this was modified by the invoker
        assert!(x == 5);
        // teardown happened when the generator get dropped
        done!()
    });

    // use the resource setup from generator
    let a = g.next().unwrap();
    assert!(*a == 10);
    *a = 5;
    // a keeps valid until the generator dropped
}

#[test]
fn test_drop() {
    let mut x = 10;
    {
        let mut g = Gn::<()>::new(|| {
            x = 1;
            yield_with(());
            x = 5;
        });
        g.send(());
    }

    assert!(x == 1);
}

#[test]
fn test_ill_drop() {
    let mut x = 10u32;
    {
        Gn::<u32>::new(|| {
            x = 5;
            // here we got None from drop
            x = get_yield().unwrap_or(0);
        });
        // not started the gen, change nothing
    }

    assert!(x == 10);
}

#[test]
fn test_loop_drop() {
    let mut x = 10u32;
    {
        let mut g = Gn::<()>::new(|| -> () {
            x = 5;
            loop {
                yield_with(());
            }
        });
        g.send(());
        // here the generator drop will cancel the loop
    }

    assert!(x == 5);
}

#[test]
fn test_panic_inside() {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    let mut x = 10;
    {
        let mut wrapper = AssertUnwindSafe(&mut x);
        if let Err(panic) = catch_unwind(move || {
            let mut g = Gn::<()>::new(|| {
                **wrapper = 5;
                panic!("panic inside!");
            });
            g.resume();
        }) {
            match panic.downcast_ref::<&str>() {
                // why can't get the message here?? is it lost?
                Some(msg) => println!("get panic: {msg:?}"),
                None => println!("can't get panic message"),
            }
        }
        // wrapper dropped here
    }

    assert!(x == 5);
}

#[test]
#[allow(unreachable_code)]
fn test_cancel() {
    let mut g = Gn::<()>::new(|| {
        let mut i = 0;
        loop {
            yield_with(i);
            i += 1;
        }
        i
    });

    loop {
        let i = g.next().unwrap();
        if i > 10 {
            g.cancel();
            break;
        }
    }

    assert!(g.is_done());

    // a cancelled generator can be re-initialized
    g.init_code(|| 1i32);
    assert_eq!(g.next(), Some(1));
    assert!(g.is_done());
}

#[test]
fn test_cancel_not_started() {
    let mut g = Gn::<()>::new_opt(0x800, || 1u32);
    assert!(!g.is_done());

    // cancelling a generator that never ran consumes its functor
    g.cancel();
    assert!(g.is_done());
    assert_eq!(g.next(), None);

    // and the generator is still usable afterwards
    g.init_code(|| 2u32);
    assert_eq!(g.next(), Some(2));
    assert!(g.is_done());
}

#[test]
fn test_cancel_coroutine_prompts() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    struct Guard(Arc<AtomicBool>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let ran = Arc::new(AtomicBool::new(false));
    let ran_in_body = ran.clone();
    let unwound = Arc::new(AtomicBool::new(false));
    let guard_unwound = unwound.clone();
    // cancelling resumes the body with a panic to unwind it, which needs the
    // same stack headroom as any other panic inside a generator
    let mut g = Gn::<()>::new_coroutine(PANIC_TEST_STACK_SIZE, move || {
        let _guard = Guard(guard_unwound);
        co_yield_with(0u32);
        // must not run: the coroutine is canceled while suspended here
        ran_in_body.store(true, Ordering::SeqCst);
        co_yield_with(1u32);
        2u32
    });

    assert_eq!(g.next(), Some(0));
    g.cancel();
    assert!(g.is_done());
    assert!(!ran.load(Ordering::SeqCst));
    assert!(
        unwound.load(Ordering::SeqCst),
        "cancel did not unwind the suspended body"
    );
}

#[test]
fn test_cancel_coroutine_cannot_be_swallowed() {
    use std::panic::catch_unwind;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    struct Guard(Arc<AtomicBool>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let unwound = Arc::new(AtomicBool::new(false));
    let guard_unwound = unwound.clone();
    let mut g = Gn::<()>::new_coroutine(PANIC_TEST_STACK_SIZE, move || {
        let _guard = Guard(guard_unwound);
        // The canceled coroutine resumes inside this call with a `Cancel`
        // panic. Swallow it and try to suspend again: the second yield must
        // re-raise `Cancel` instead of parking a body whose generator already
        // reports done.
        let _ = catch_unwind(|| co_yield_with(0u32));
        co_yield_with(1u32);
        2u32
    });

    assert_eq!(g.next(), Some(0));
    g.cancel();
    assert!(g.is_done());
    assert!(
        unwound.load(Ordering::SeqCst),
        "swallowed Cancel left the body suspended"
    );
    assert_eq!(g.next(), None);
}

#[test]
fn test_drop_coroutine_does_not_run_user_code() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    struct Guard(Arc<AtomicBool>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let ran = Arc::new(AtomicBool::new(false));
    let ran_in_body = ran.clone();
    let unwound = Arc::new(AtomicBool::new(false));
    let guard_unwound = unwound.clone();
    {
        // dropping resumes the body with a panic to unwind it, which needs
        // the same stack headroom as any other panic inside a generator
        let mut g = Gn::<()>::new_coroutine(PANIC_TEST_STACK_SIZE, move || {
            let _guard = Guard(guard_unwound);
            co_yield_with(0u32);
            ran_in_body.store(true, Ordering::SeqCst);
            1u32
        });
        assert_eq!(g.next(), Some(0));
        // dropped while suspended: the body must unwind (so the guard's
        // destructor runs), not resume past the yield
    }
    assert!(!ran.load(Ordering::SeqCst));
    assert!(
        unwound.load(Ordering::SeqCst),
        "drop did not unwind the suspended body"
    );
}

#[test]
fn test_drop_force_unwinds_a_swallowed_cancel() {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    struct Guard(Arc<AtomicBool>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let unwound = Arc::new(AtomicBool::new(false));
    let yields = Arc::new(AtomicUsize::new(0));
    let guard_unwound = unwound.clone();
    let yield_count = yields.clone();
    let mut g = Gn::<()>::new_scoped_opt(PANIC_TEST_STACK_SIZE, move |mut s: Scope<(), ()>| {
        let _guard = Guard(guard_unwound);
        // `drop` cancels this yield and the body swallows the panic.
        let _ = catch_unwind(AssertUnwindSafe(|| s.yield_with(())));
        // It then tries to suspend again. The forced unwind must re-raise
        // here instead of parking a body whose generator already reports done
        // (the stack is about to be released, so its locals would leak).
        yield_count.fetch_add(1, Ordering::SeqCst);
        let _ = catch_unwind(AssertUnwindSafe(|| s.yield_with(())));
    });

    assert_eq!(g.next(), Some(()));
    drop(g);

    assert!(
        unwound.load(Ordering::SeqCst),
        "drop leaked the suspended body"
    );
    assert_eq!(yields.load(Ordering::SeqCst), 1);
}

#[test]
fn test_drop_force_unwinds_while_thread_is_panicking() {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    struct Guard(Arc<AtomicBool>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let unwound = Arc::new(AtomicBool::new(false));
    let guard_unwound = unwound.clone();
    let result = catch_unwind(AssertUnwindSafe(|| {
        let mut g = Gn::<()>::new_scoped_opt(PANIC_TEST_STACK_SIZE, move |mut s: Scope<(), ()>| {
            let _guard = Guard(guard_unwound);
            s.yield_with(());
        });
        assert_eq!(g.next(), Some(()));
        panic!("panic on the host stack");
        // `g` is dropped here while this panic unwinds the thread
    }));

    assert!(
        result.is_err(),
        "the host panic must reach the catch_unwind"
    );
    assert!(
        unwound.load(Ordering::SeqCst),
        "drop during panic leaked the suspended body"
    );
}

#[test]
fn test_drop_force_unwinds_nested_generator() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    struct Guard(Arc<AtomicBool>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let inner_unwound = Arc::new(AtomicBool::new(false));
    let guard_unwound = inner_unwound.clone();
    let mut outer = Gn::<()>::new_scoped_opt(PANIC_TEST_STACK_SIZE, move |mut s| {
        let inner =
            Gn::<()>::new_scoped_opt(PANIC_TEST_STACK_SIZE, move |mut is: Scope<(), ()>| {
                let _guard = Guard(guard_unwound);
                is.yield_with(());
            });
        let _ = s.yield_from(inner);
    });

    assert_eq!(outer.next(), Some(()));
    // Dropping the outer generator force-unwinds its body; that unwinding
    // drops the suspended inner generator while the thread is already
    // panicking, and the inner drop must force-unwind it as well instead of
    // leaking its stack locals.
    drop(outer);
    assert!(
        inner_unwound.load(Ordering::SeqCst),
        "nested generator leaked its stack"
    );
}

#[test]
fn test_local_data() {
    static LOCAL: u8 = 0;
    let local = &LOCAL as *const u8 as *mut u8;

    let mut g = Gn::<()>::new_coroutine(0x800, || {
        let expected = &LOCAL as *const u8 as *mut u8;
        // the free function finds the running coroutine's local data
        assert_eq!(get_local_data(), expected);
        1u32
    });
    unsafe { g.set_local_data(local) };
    assert_eq!(g.get_local_data(), local);
    assert_eq!(g.next(), Some(1));
}

#[test]
fn test_coroutine_panic_data() {
    let mut g: StaticGenerator<(), u32> =
        Gn::<()>::new_coroutine(PANIC_TEST_STACK_SIZE, || panic!("boom"));
    assert_eq!(g.next(), None);
    assert!(g.is_done());

    let panic = g.get_panic_data().expect("coroutine panic data");
    // the payload of `panic!` is `&'static str` for a bare literal and a
    // `String` for a formatted message, so accept either representation
    let msg = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str));
    assert_eq!(msg, Some("boom"));

    // the error is consumed
    assert!(g.get_panic_data().is_none());
    assert_eq!(g.next(), None);
}

#[test]
#[should_panic]
fn test_yield_from_functor_context() {
    // this is not run from generator
    yield_::<(), _>(0);
}

#[test]
#[should_panic]
fn test_yield_with_from_functor_context() {
    // this is not run from generator
    yield_with(0);
}

#[test]
#[should_panic(expected = "co_yield_with called outside a coroutine context")]
fn test_co_yield_with_outside_coroutine() {
    co_yield_with(0u32);
}

#[test]
#[should_panic(expected = "co_get_yield called outside a coroutine context")]
fn test_co_get_yield_outside_coroutine() {
    let _ = co_get_yield::<u32>();
}

#[test]
#[should_panic(expected = "co_set_para called outside a coroutine context")]
fn test_co_set_para_outside_coroutine() {
    co_set_para(0u32);
}

#[test]
#[should_panic(expected = "co_get_yield called outside a coroutine context")]
fn test_co_helpers_reject_plain_generator() {
    // a normal generator is not a coroutine context; use the panic test stack
    // size so formatting the panic does not overflow a minimal generator stack
    let mut g: StaticGenerator<(), u32> = Gn::<()>::new_opt(PANIC_TEST_STACK_SIZE, || {
        let _ = co_get_yield::<u32>();
        1u32
    })
    .into();
    let _ = g.resume();
}

#[test]
fn test_yield_from_generator_context() {
    let mut g = Gn::<()>::new(|| {
        let mut g1 = Gn::<()>::new(|| {
            yield_with(5);
            10
        });

        let i = g1.send(());
        yield_with(i);
        0
    });

    let n = g.send(());
    assert!(n == 5);

    let n = g.send(());
    assert!(n == 0);
}

#[test]
fn test_yield_from() {
    let mut g = Gn::<()>::new(|| {
        let g1 = Gn::<()>::new(|| {
            yield_with(5);
            10
        });

        yield_from(g1);
        0
    });

    let n = g.send(());
    assert!(n == 5);
    let n = g.send(());
    assert!(n == 10);
    let n = g.send(());
    assert!(n == 0);
    assert!(g.is_done());
}

#[test]
fn test_yield_from_send() {
    let mut g = Gn::<u32>::new(|| {
        let g1 = Gn::<u32>::new(|| {
            let mut i: u32 = yield_(1u32).unwrap();
            i = yield_(i * 2).unwrap();
            i * 2
        });

        let i = yield_from(g1).unwrap();
        assert_eq!(i, 10);

        // here we need a unused return to indicate this function's return type
        0u32
    });

    // first start the generator
    let n = g.raw_send(None).unwrap();
    assert!(n == 1);

    let n = g.send(3);
    assert!(n == 6);
    let n = g.send(4);
    assert!(n == 8);
    let n = g.send(10);
    assert!(n == 0);
    assert!(g.is_done());
}

#[test]
#[should_panic]
fn test_yield_from_send_type_miss_match() {
    let mut g = Gn::<u32>::new(|| {
        let g1 = Gn::<u32>::new(|| {
            let mut i: u32 = yield_(1u32).unwrap();
            i = yield_(i * 2).unwrap();
            i * 2
        });

        yield_from(g1);
        // here the return type should be 0u32
        0
    });

    let n = g.send(3);
    assert!(n == 1);
    let n = g.send(4);
    assert!(n == 6);
    let n = g.send(10);
    assert!(n == 8);
    // the last send has no meaning for the return
    let n = g.send(0);
    assert!(n == 0);
    assert!(g.is_done());
}

#[test]
#[should_panic(expected = "allocation exceeds stack")]
fn test_stack_box_oversized_functor_panics() {
    // The closure captures 16 KiB while the stack is only one page. This used
    // to compute a pointer below the stack mapping (and crash with SIGSEGV,
    // or corrupt unrelated memory); it must fail cleanly instead.
    let big = [0u8; 1 << 14];
    let _g = Gn::<()>::new_opt(16, move || {
        std::hint::black_box(big[0]);
        0u32
    });
}

#[test]
fn test_stack_box_large_functor_fits() {
    // The same 16 KiB capture must still be accepted when the stack is big
    // enough, so the new bounds check does not reject valid generators.
    let big = [0u8; 1 << 14];
    let mut g = Gn::<()>::new_opt(0x20000, move || {
        std::hint::black_box(big[0]);
        42u32
    });
    assert_eq!(g.next(), Some(42));
    assert!(g.is_done());
}

#[cfg(not(target_os = "fuchsia"))]
#[test]
fn test_nested_stack_overflow() {
    use std::panic::catch_unwind;

    // The inner generator overflows its own stack while the outer generator is
    // running. The overflow handler must validate the fault against the inner
    // (currently executing) stack guard, not the outermost generator's.
    let result = catch_unwind(|| {
        let mut outer = Gn::new_scoped(|_s: Scope<(), ()>| {
            let mut inner = Gn::<()>::new_opt(16, || overflow_stack(0));
            inner.next();
        });
        outer.next();
    });

    assert!(matches!(
        result.map_err(|err| *err.downcast::<Error>().unwrap()),
        Err(Error::StackErr)
    ));
}

#[cfg(not(target_os = "fuchsia"))]
#[test]
fn test_repeated_stack_overflow_on_one_thread() {
    use std::panic::{catch_unwind, AssertUnwindSafe};

    // Each overflow is handled on the thread's alternate signal stack. The
    // handler must leave that stack in a way the kernel notices, or a later
    // overflow on this thread cannot be delivered: on macOS the process was
    // killed with SIGILL by the second one.
    for _ in 0..3 {
        let mut g = Gn::new_scoped(|_s: Scope<(), usize>| overflow_stack(0));

        let result = catch_unwind(AssertUnwindSafe(|| g.next()));
        assert!(matches!(
            result.map_err(|err| *err.downcast::<Error>().unwrap()),
            Err(Error::StackErr)
        ));
    }
}

#[cfg(not(target_os = "fuchsia"))]
#[test]
fn test_caught_stack_overflow_drops_cleanly() {
    use std::panic::{catch_unwind, AssertUnwindSafe};

    let mut g = Gn::new_scoped(|_s: Scope<(), usize>| overflow_stack(0));

    let result = catch_unwind(AssertUnwindSafe(|| g.next()));
    assert!(matches!(
        result.map_err(|err| *err.downcast::<Error>().unwrap()),
        Err(Error::StackErr)
    ));

    // The overflow was already reported by `next`; dropping the generator
    // must not panic a second time, even though the abandoned frames leave
    // the stack bookkeeping inconsistent.
    drop(g);
}

#[cfg(not(target_os = "fuchsia"))]
#[test]
fn test_reinit_after_stack_overflow() {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let mut g = Gn::new_scoped_opt(PANIC_TEST_STACK_SIZE, |_s: Scope<(), usize>| {
        overflow_stack(0)
    });

    let result = catch_unwind(AssertUnwindSafe(|| g.next()));
    assert!(matches!(
        result.map_err(|err| *err.downcast::<Error>().unwrap()),
        Err(Error::StackErr)
    ));
    assert!(g.is_overflowed());

    // Re-initializing an overflowed generator must clear the overflow state
    // and restore the stack bookkeeping (including the usage sentinel), so the
    // new body runs and unwinds like on a fresh generator.
    let dropped = Arc::new(AtomicBool::new(false));
    let dropped_in_body = dropped.clone();
    g.scoped_init(move |mut s: Scope<(), usize>| {
        struct SetOnDrop(Arc<AtomicBool>);
        impl Drop for SetOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let _guard = SetOnDrop(dropped_in_body);
        s.yield_with(1);
        2
    });
    assert!(!g.is_overflowed());
    assert_eq!(g.next(), Some(1));
    assert!(!dropped.load(Ordering::SeqCst));

    // Dropping the suspended re-initialized generator still force-unwinds the
    // new body (it must not take the "already overflowed" shortcut), and the
    // drop-time usage check must not report a stale overflow.
    drop(g);
    assert!(dropped.load(Ordering::SeqCst));

    // Reusing the stack must also re-arm the guard page (Windows clears its
    // protection when delivering the overflow exception): a later run that
    // overflows must be caught again.
    let mut g = Gn::new_scoped_opt(PANIC_TEST_STACK_SIZE, |_s: Scope<(), usize>| {
        overflow_stack(0)
    });
    let result = catch_unwind(AssertUnwindSafe(|| g.next()));
    assert!(matches!(
        result.map_err(|err| *err.downcast::<Error>().unwrap()),
        Err(Error::StackErr)
    ));
    g.scoped_init(|_s: Scope<(), usize>| overflow_stack(0));
    let result = catch_unwind(AssertUnwindSafe(|| g.next()));
    assert!(matches!(
        result.map_err(|err| *err.downcast::<Error>().unwrap()),
        Err(Error::StackErr)
    ));
    assert!(g.is_overflowed());
    drop(g);
}

#[test]
fn test_scope_gen() {
    // now we can even deduce the input para type
    let mut g = Gn::new_scoped(|mut s| {
        let i = s.yield_(0).unwrap();
        // below would have a compile error, nice!
        // s.yield_(Box::new(0));
        i * 2
    });

    assert_eq!(g.raw_send(None), Some(0));
    assert_eq!(g.raw_send(Some(3)), Some(6));
    assert_eq!(g.raw_send(None), None);
}

#[test]
fn test_scoped_opt_constructors() {
    // the size is in `usize` words, matching DEFAULT_STACK_SIZE
    let mut g = Gn::<()>::new_scoped_opt(0x800, |mut s: Scope<(), u32>| {
        s.yield_with(1);
        2
    });
    assert_eq!(g.next(), Some(1));
    assert_eq!(g.next(), Some(2));
    assert!(g.is_done());

    let mut l = Gn::<()>::new_scoped_opt_local(0x800, |mut s: Scope<(), u32>| {
        s.yield_with(3);
        4
    });
    assert_eq!(l.next(), Some(3));
    assert_eq!(l.next(), Some(4));
    assert!(l.is_done());
}

#[test]
fn test_scope_yield_from_send() {
    let mut g = Gn::new_scoped(|mut s| {
        let g1 = Gn::new_scoped(|mut s| {
            let mut i: u32 = s.yield_(1u32).unwrap();
            i = s.yield_(i * 2).unwrap();
            i * 2
        });

        let i = s.yield_from(g1).unwrap();
        // here the return type should be 0u32
        i * 2
    });

    let n = g.send(3);
    assert_eq!(n, 1);
    let n = g.send(4);
    assert_eq!(n, 8);
    let n = g.send(10);
    assert_eq!(n, 20);
    // the last send has no meaning for the return
    let n = g.send(7);
    assert!(n == 14);
    assert!(g.is_done());
}

#[test]
fn test_re_init() {
    let clo = || {
        |mut s: Scope<'_, 'static, (), _>| {
            s.yield_(0);
            s.yield_(3);
            5
        }
    };

    let mut g = Gn::new_opt(0x800, || 0);
    g.scoped_init(clo());

    assert_eq!(g.next(), Some(0));
    assert_eq!(g.next(), Some(3));
    assert_eq!(g.next(), Some(5));
    assert!(g.is_done());

    // re-init generator
    g.scoped_init(clo());

    assert_eq!(g.next(), Some(0));
    assert_eq!(g.next(), Some(3));
    assert_eq!(g.next(), Some(5));
    assert!(g.is_done());
}

#[test]
fn test_re_init_after_failed_allocation() {
    use std::panic::{catch_unwind, AssertUnwindSafe};

    // Re-initializing with a closure too large for the stack panics inside
    // `init_code`. If that panic is caught, the generator must be left done
    // (it has no function installed) instead of resumable with stale
    // registers.
    let mut g = Gn::<()>::new_opt(0x800, || 0u32);
    assert_eq!(g.next(), Some(0));
    assert!(g.is_done());

    // 32 KiB capture vs a 16 KiB stack: the allocation must fail. Keep the
    // array small enough not to overflow the test thread's own stack.
    let big = [0u8; 1 << 15];
    let result = catch_unwind(AssertUnwindSafe(|| {
        g.init_code(move || {
            std::hint::black_box(big[0]);
            1u32
        });
    }));
    assert!(result.is_err(), "the oversized functor must panic");

    // the generator has no function installed, so it must not be resumable
    assert!(g.is_done());
    assert_eq!(g.next(), None);

    // and it must still be re-initializable afterwards
    g.init_code(|| 2u32);
    assert_eq!(g.next(), Some(2));
    assert!(g.is_done());
}

#[test]
fn test_re_init_clears_stale_para() {
    // The first run never consumes the para that was set before it started.
    let mut g = Gn::new_scoped(|mut s: Scope<u32, u32>| {
        s.yield_with(0);
        1
    });
    g.set_para(7);
    assert_eq!(g.resume(), Some(0));
    assert_eq!(g.resume(), Some(1));
    assert!(g.is_done());

    // the new run must not receive the stale para
    g.scoped_init(|mut s: Scope<u32, u32>| {
        s.yield_with(0);
        assert_eq!(s.get_yield(), None, "stale para leaked into the new run");
        2
    });
    assert_eq!(g.resume(), Some(0));
    assert_eq!(g.resume(), Some(2));
    assert!(g.is_done());
}

#[test]
fn test_re_init_after_cancel_clears_stale_para() {
    // The first run yields without consuming the para queued before the
    // resume, and is then canceled while suspended.
    let mut g = Gn::new_scoped(|mut s: Scope<u32, u32>| {
        s.yield_with(0);
        1
    });
    g.set_para(7);
    assert_eq!(g.resume(), Some(0));
    assert!(!g.is_done());

    g.cancel();
    assert!(g.is_done());

    // the new run must not receive the para the canceled run never consumed
    g.scoped_init(|mut s: Scope<u32, u32>| {
        s.yield_with(0);
        assert_eq!(s.get_yield(), None, "stale para leaked into the new run");
        2
    });
    assert_eq!(g.resume(), Some(0));
    assert_eq!(g.resume(), Some(2));
    assert!(g.is_done());
}

#[test]
fn test_re_init_clears_panic_data() {
    let mut g: StaticGenerator<(), u32> =
        Gn::<()>::new_coroutine(PANIC_TEST_STACK_SIZE, || panic!("boom"));
    assert_eq!(g.next(), None);
    assert!(g.is_done());

    // Re-init without taking the panic data: the stale error must be cleared
    // while the generator is still a coroutine, rather than resurfacing via
    // `get_panic_data` or being re-raised by the next resume.
    g.init_code(|| 1u32);
    assert!(
        g.get_panic_data().is_none(),
        "re-init kept the old panic data for a coroutine"
    );
    assert_eq!(g.next(), Some(1));
    assert!(g.is_done());
}

#[test]
fn test_re_init_after_panic() {
    use std::panic::{catch_unwind, AssertUnwindSafe};

    let mut g: Generator<'_, (), u32> = Gn::<()>::new_opt(PANIC_TEST_STACK_SIZE, || panic!("boom"));
    let result = catch_unwind(AssertUnwindSafe(|| g.next()));
    assert!(result.is_err());
    assert!(g.is_done());
    // `resume` re-raised and consumed the panic, so nothing is left here
    assert!(g.get_panic_data().is_none());

    // a generator that panicked can be re-initialized like a finished one
    g.init_code(|| 1u32);
    assert_eq!(g.next(), Some(1));
    assert!(g.is_done());
}

#[test]
fn test_re_init_while_suspended() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    struct Guard(Arc<AtomicBool>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let unwound = Arc::new(AtomicBool::new(false));
    let guard_unwound = unwound.clone();
    let mut g = Gn::new_scoped(move |mut s: Scope<u32, u32>| {
        let _guard = Guard(guard_unwound);
        s.yield_with(1);
        s.yield_with(2);
        3
    });
    assert_eq!(g.resume(), Some(1));
    assert!(!g.is_done());
    assert!(!unwound.load(Ordering::SeqCst));

    // the old run is still suspended: re-initializing must cancel it first,
    // which unwinds the suspended body and runs its destructors
    g.scoped_init(|mut s: Scope<u32, u32>| {
        s.yield_with(10);
        11
    });
    assert!(
        unwound.load(Ordering::SeqCst),
        "suspended run was not cancelled"
    );
    assert_eq!(g.resume(), Some(10));
    assert_eq!(g.resume(), Some(11));
    assert!(g.is_done());
}

#[test]
#[should_panic]
fn done_in_normal() {
    done!();
}

#[test]
#[should_panic]
fn invalid_yield_in_scope() {
    let g = Gn::new_scoped(|_| {
        // invalid use raw yield API with scope
        yield_::<String, _>(());
    });

    for () in g {}
}

#[test]
fn test_yield_float() {
    let mut g = Gn::<f64>::new(|| {
        let r: f64 = yield_(10.0).unwrap();
        let x = r * 2.0; // 6
        let y = x * 9.0; // 54
        let z = y / 3.0; // 18
        let r: f64 = yield_(6.0).unwrap();
        x * r * y * z
    });

    // first start the generator
    let i = g.raw_send(None).unwrap();
    let x = i * 10.0;
    assert_eq!(i, 10.0);
    let i = g.send(3.0);
    assert_eq!(i, 6.0);
    let i = g.send(x / 25.0);
    assert_eq!(i, 23328.0);
    assert!(g.is_done());
}

#[test]
fn test_stack_usage_tracking() {
    // even size: only the bottom words are sampled, so the estimate is an
    // upper bound close to the total
    let g = Gn::<()>::new_opt(0x800, || 0u32);
    let (total, used) = g.stack_usage();
    assert!(used + 8 >= total, "used={used}, total={total}");

    // odd size: full tracking, so an almost unused stack reports a small usage
    let g = Gn::<()>::new_opt(0x801, || 0u32);
    let (total, used) = g.stack_usage();
    assert!(used < total / 2, "used={used}, total={total}");
}

#[test]
fn test_generator_moves_across_threads() {
    let mut g = Gn::<()>::new_scoped(|mut s| {
        s.yield_(1u32);
        s.yield_(2u32);
        3u32
    });
    assert_eq!(g.next(), Some(1));

    // Moving the suspended generator also moves access to every stack handle;
    // the owning thread no longer touches it.
    let handle = std::thread::spawn(move || {
        assert_eq!(g.next(), Some(2));
        assert_eq!(g.next(), Some(3));
        assert!(g.is_done());
    });
    handle.join().unwrap();
}

#[test]
fn test_tls_context_across_threads() {
    static LOCAL: u8 = 0;
    let local_addr = &LOCAL as *const u8 as usize;

    for _ in 0..8 {
        let mut g = Gn::<()>::new_coroutine(0x800, move || {
            assert!(is_generator());
            assert!(is_coroutine());
            assert_eq!(get_local_data(), local_addr as *mut u8);
            co_yield_with(1u32);

            // Resumed on a second thread: the TLS root must be resolved for
            // that thread, not the one the generator was created on.
            assert!(is_generator());
            assert_eq!(get_local_data(), local_addr as *mut u8);
            co_yield_with(2u32);

            assert!(is_generator());
            assert_eq!(get_local_data(), local_addr as *mut u8);
            3u32
        });
        unsafe { g.set_local_data(local_addr as *mut u8) };
        assert_eq!(g.next(), Some(1));

        let handle = std::thread::spawn(move || {
            assert_eq!(g.next(), Some(2));
            assert_eq!(g.next(), Some(3));
            assert!(g.is_done());
        });
        handle.join().unwrap();
    }
}

#[test]
fn test_static_generator() {
    let mut g: StaticGenerator<(), u32> = Gn::<()>::new_scoped(|mut s| {
        s.yield_with(1u32);
        s.yield_with(2u32);
        3u32
    })
    .into();
    assert_eq!(g.next(), Some(1));
    assert_eq!(g.next(), Some(2));
    assert_eq!(g.next(), Some(3));
    assert!(g.is_done());

    // re-init through the DerefMut to the underlying GeneratorObj
    g.scoped_init(|mut s| {
        s.yield_with(4u32);
        5u32
    });
    assert_eq!(g.next(), Some(4));
    assert_eq!(g.next(), Some(5));
    assert!(g.is_done());

    // sized scoped constructors convert the same way
    let mut g: StaticGenerator<(), u32> = Gn::<()>::new_scoped_opt(0x800, |mut s| {
        s.yield_with(14u32);
        15u32
    })
    .into();
    assert_eq!(g.next(), Some(14));
    assert_eq!(g.next(), Some(15));

    // Iterator
    let g: StaticGenerator<(), u32> = Gn::<()>::new_scoped(|mut s| {
        s.yield_with(10u32);
        11u32
    })
    .into();
    assert_eq!(g.collect::<Vec<_>>(), vec![10, 11]);

    // a local static generator accepts non-Send closures
    let x = std::rc::Rc::new(std::cell::Cell::new(0));
    let x1 = x.clone();
    let mut l: StaticLocalGenerator<(), u32> = Gn::<()>::new_scoped_local(move |mut s| {
        x1.set(1);
        s.yield_with(6u32);
        x1.set(2);
        7u32
    })
    .into();
    assert_eq!(l.next(), Some(6));
    assert_eq!(x.get(), 1);
    assert_eq!(l.next(), Some(7));
    assert_eq!(x.get(), 2);

    // sized local scoped constructor
    let mut l: StaticLocalGenerator<(), u32> = Gn::<()>::new_scoped_opt_local(0x800, |mut s| {
        s.yield_with(16u32);
        17u32
    })
    .into();
    assert_eq!(l.next(), Some(16));
    assert_eq!(l.next(), Some(17));

    // a `'static` generator converts to and from `StaticGenerator`
    let mut g: StaticGenerator<(), u32> = Gn::<()>::new_scoped(|mut s| {
        s.yield_with(8u32);
        9u32
    })
    .into();
    assert_eq!(g.next(), Some(8));
    assert_eq!(g.next(), Some(9));
    let g: Generator<'static, (), u32> = g.into();
    assert!(g.is_done());

    // leaking a StaticGenerator is safe
    let g: StaticGenerator<(), u32> = Gn::<()>::new_scoped(|mut s| {
        s.yield_with(12u32);
        13u32
    })
    .into();
    let raw = g.into_raw();
    let mut g = unsafe { StaticGenerator::<(), u32>::from_raw(raw) };
    assert_eq!(g.next(), Some(12));
    assert_eq!(g.next(), Some(13));
}

#[test]
fn test_static_coroutine_generator() {
    assert!(!is_coroutine());

    // `new_coroutine` marks the context as a coroutine and binds the context
    // slots for the coroutine helpers; no local data is needed.
    let mut g = Gn::<u32>::new_coroutine(0x800, || {
        assert!(is_coroutine());
        let x = co_get_yield::<u32>().unwrap();
        co_yield_with(x * 2);
        x
    });
    assert_eq!(g.send(5), 10);
    assert_eq!(g.resume(), Some(5));
    assert!(g.is_done());
    assert!(!is_coroutine());

    // re-initializing keeps the coroutine flag and the slots bound
    g.init_code(|| {
        assert!(is_coroutine());
        co_yield_with(6u32);
        7u32
    });
    assert_eq!(g.resume(), Some(6));
    assert_eq!(g.resume(), Some(7));
    assert!(g.is_done());

    // a panic inside a coroutine body is stored for get_panic_data instead of
    // being propagated out of resume
    let mut g: StaticGenerator<(), u32> = Gn::<()>::new_coroutine(PANIC_TEST_STACK_SIZE, || {
        assert!(is_coroutine());
        panic!("coroutine boom");
    });
    assert_eq!(g.resume(), None);
    assert!(g.is_done());
    let panic = g.get_panic_data().expect("coroutine panic data");
    let msg = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str));
    assert_eq!(msg, Some("coroutine boom"));
}

#[test]
fn test_local_data_is_coroutine_only() {
    // local data is only available in a coroutine context
    let mut g: StaticGenerator<(), u32> = Gn::<()>::new_opt(0x800, || {
        assert!(!is_coroutine());
        assert_eq!(get_local_data(), std::ptr::null_mut());
        1u32
    })
    .into();
    assert_eq!(g.resume(), Some(1));
    assert!(g.is_done());
}

#[test]
#[should_panic(expected = "set_local_data can only be used on a coroutine generator")]
fn test_set_local_data_requires_coroutine() {
    let mut g: StaticGenerator<(), u32> = Gn::<()>::new_opt(0x800, || 1u32).into();
    unsafe { g.set_local_data(std::ptr::dangling_mut::<u8>()) };
}

#[test]
#[should_panic(expected = "get_local_data can only be used on a coroutine generator")]
fn test_get_local_data_requires_coroutine() {
    let g: StaticGenerator<(), u32> = Gn::<()>::new_opt(0x800, || 1u32).into();
    let _ = g.get_local_data();
}

#[test]
fn test_into_raw_from_raw() {
    let g = Gn::<()>::new_scoped(|mut s| {
        s.yield_(1u32);
        s.yield_(2u32);
        3u32
    });

    // the raw pointer owns the generator (and its stack) until it is
    // reconstructed; under `nightly` leaking a `!Forget` generator is unsafe
    #[cfg(feature = "nightly")]
    let raw = unsafe { g.into_raw() };
    #[cfg(not(feature = "nightly"))]
    let raw = g.into_raw();
    let mut g = unsafe { Generator::<(), u32>::from_raw(raw) };

    assert_eq!(g.next(), Some(1));
    assert_eq!(g.next(), Some(2));
    assert_eq!(g.next(), Some(3));
    assert!(g.is_done());

    // the local generator round-trips through the same API
    let g: LocalGenerator<'_, (), u32> = Gn::<()>::new_scoped_local(|mut s: Scope<(), u32>| {
        s.yield_with(4);
        5
    });
    #[cfg(feature = "nightly")]
    let raw = unsafe { g.into_raw() };
    #[cfg(not(feature = "nightly"))]
    let raw = g.into_raw();
    let mut g = unsafe { LocalGenerator::<(), u32>::from_raw(raw) };
    assert_eq!(g.next(), Some(4));
    assert_eq!(g.next(), Some(5));
    assert!(g.is_done());
}
