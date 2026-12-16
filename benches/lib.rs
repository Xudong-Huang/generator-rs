// Run these benchmarks pinned to a P-core with a single libtest thread:
//
//     taskset -c 4 cargo bench --features nightly yield -- --test-threads=1
//
// On hybrid CPUs an unpinned run migrates between P-cores and E-cores.
// Without `--test-threads=1`, libtest's microbenchmark calibration can land in
// a noisy low-iteration regime (inflated ns/iter with large +/- and long runs).
// Setting `RUST_TEST_THREADS=1` is equivalent.
#![feature(test)]
#![allow(deprecated)]
extern crate generator;
extern crate test;

use std::panic;

use generator::*;
use test::Bencher;

// #[bench]
// fn yield_bench(b: &mut Bencher) {
//     // don't print any panic info
//     // when cancel the generator
//     panic::set_hook(Box::new(|_| {}));

//     b.iter(|| {
//         let mut g = Gn::new(|| {
//             for i in 0.. {
//                 yield_with(i);
//             }
//             20
//         });

//         for i in 0..1_000_000 {
//             let data = g.send(());
//             assert_eq!(data, i);
//         }
//     });
// }

#[bench]
fn single_yield_with_bench(b: &mut Bencher) {
    // don't print any panic info
    panic::set_hook(Box::new(|_| {}));

    let mut g = Gn::new(|| {
        for i in 0.. {
            yield_with(i);
        }
        20
    });

    let mut i = 0;
    b.iter(|| {
        let data = g.send(());
        assert_eq!(data, i);
        i += 1;
    });
}

#[bench]
fn single_yield_bench(b: &mut Bencher) {
    let mut g = Gn::new(|| {
        let mut i = 0;
        loop {
            let v: Option<usize> = yield_(i);
            i += 1;
            match v {
                Some(x) => assert_eq!(x, i),
                // for elegant exit
                None => break,
            }
        }
        20usize
    });

    // start g
    g.raw_send(None);

    let mut i: usize = 1;
    b.iter(|| {
        let data: usize = g.send(i);
        assert_eq!(data, i);
        i += 1;
    });

    // quit g
    g.raw_send(None);
}

#[bench]
fn scoped_yield_bench(b: &mut Bencher) {
    let mut g = Gn::new_scoped(|mut s| {
        let mut i = 0;
        loop {
            let v = s.yield_(i);
            i += 1;
            match v {
                Some(x) => {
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

    let mut i: usize = 1;
    b.iter(|| {
        let data: usize = g.send(i);
        assert_eq!(data, i);
        i += 1;
    });

    // quit g
    g.raw_send(None);
}

#[bench]
fn create_gen(b: &mut Bencher) {
    b.iter(|| {
        let g = Gn::<()>::new_scoped(|mut s| {
            let mut i = 0;
            while s.yield_(i).is_some() {
                i += 1;
            }
            i
        });
        test::black_box(g)
    });
}

#[bench]
fn init_gen(b: &mut Bencher) {
    let clo_gen = || {
        |mut s: Scope<'_, 'static, (), _>| {
            let mut i = 0;
            loop {
                match s.yield_(i) {
                    Some(..) => {
                        i += 1;
                    }
                    None => {
                        i += 1;
                        break;
                    }
                }
            }
            i
        }
    };

    let mut g = Gn::<()>::new_scoped(clo_gen());
    assert_eq!(g.raw_send(None), Some(0)); // start
    assert_eq!(g.raw_send(None), Some(1)); // cancel
    assert!(g.is_done());

    b.iter(|| {
        let clo = clo_gen();
        // this cost about 20ns on unix and 60ns on windows
        // because windows Box::new take more time
        g.scoped_init(clo);
        // this cost about 70ns
        // assert_eq!(g.next(), Some(0));
    });
}

#[bench]
fn fnbox_bench(b: &mut Bencher) {
    b.iter(|| {
        let a: [usize; 100] = [0; 100];
        let f: Box<dyn FnOnce()> = Box::new(|| {
            test::black_box(a);
        });
        let _ = test::black_box(f);
    });
}
