//! # generator
//!
//! Rust generator library
//!

#![deny(warnings, missing_docs)]
#![allow(deprecated)]
// The `nightly` feature enables the libtest benchmarks and marks generators as
// `!Forget` with the unstable `Forget` auto trait, so safe code cannot leak a
// suspended generator and the borrows its body holds (issue #59). The feature
// gates below require a nightly compiler.
#![cfg_attr(
    feature = "nightly",
    feature(forget_trait, negative_impls, min_specialization)
)]
#![cfg_attr(feature = "nightly", allow(incomplete_features))]

#[macro_use]
extern crate log;

mod backtrace;
mod detail;
mod gen_impl;
mod reg_context;
mod rt;
mod scope;
mod stack;
mod yield_;

pub use crate::gen_impl::{
    Generator, Gn, LocalGenerator, StaticGenerator, StaticLocalGenerator, DEFAULT_STACK_SIZE,
};
pub use crate::rt::{get_local_data, is_coroutine, is_generator, Error};
pub use crate::scope::Scope;
pub use crate::yield_::{
    co_get_yield, co_set_para, co_yield_with, done, get_yield, yield_, yield_from, yield_with,
};
