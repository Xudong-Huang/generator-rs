# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `StaticGenerator` and `StaticLocalGenerator` wrap a `'static` generator, so
  they can be created from `'static` closures and leaked safely. A `'static`
  `Generator`/`LocalGenerator` (including scoped ones) converts into them with
  `From`/`Into`, and they implement `Forget` with the `nightly` feature.
- `Gn::new_coroutine` creates a coroutine: it marks the generator's context
  with a coroutine flag, binds the context slots, and returns a
  `StaticGenerator`. `is_coroutine()` checks the flag on the running context
  and returns immediately; a normal generator nested in a coroutine falls back
  to walking the context stack. A non-null `local_data` no longer marks a
  generator as a coroutine.
- Stack overflow detection now prints a best-effort backtrace of the
  generator stack before delivering `Error::StackErr`. The signal/exception
  handler records the faulting instruction pointer, stack pointer and frame
  pointer without allocating, and the abandoned frames are walked and printed
  after switching back to the parent stack. On Unix the addresses are
  resolved with `dladdr` (module path and exported symbol names); caller
  chains need frame pointers (`-C force-frame-pointers=yes`, kept by default
  on macOS and aarch64). When no call stack or symbol names are available, a
  note points to `addr2line`, a debugger or rebuilding with frame pointers
  instead. On Windows x64 the frames are walked with `RtlVirtualUnwind`, and
  the note emits an `llvm-symbolizer --relative-address` command for MSVC
  builds so relocated executables still resolve to PDB source lines (or an
  `addr2line` command for GNU builds).

### Changed

- `set_local_data` and `get_local_data` moved from `GeneratorObj` to
  `StaticGenerator` (the type coroutines are created as). `set_local_data` is
  `unsafe` and both are coroutine-only: the generator does not own the pointer,
  so the caller must keep it valid while it can be observed through
  `get_local_data` (and reclaim owned data exactly once). Both methods panic on
  a non-coroutine generator; the free `get_local_data` function still returns
  null outside a coroutine context.
- `co_yield_with`, `co_get_yield` and `co_set_para` now panic when called
  outside a coroutine context instead of returning `None` or doing nothing, and
  their documentation states the panic.
- With the `nightly` feature, borrowing generators are `!Forget` using the
  unstable `Forget` auto trait, so safe code cannot leak a suspended generator
  and the borrows its body holds (issue #59). APIs requiring `T: Forget` now
  reject generators; once the compiler enforces implicit `Forget` bounds, so
  will `std::mem::forget` and other leaking APIs.
- With the `nightly` feature, `into_raw` is `unsafe`, because leaking a
  `!Forget` generator bypasses the destructor guarantee. It uses an internal
  forget helper that does not require `T: Forget` instead of `std::mem::forget`.

## [0.8.17] - 2026-12-18

### Fixed

- Windows generator stacks now size their stack guarantee region from the
  CPU's XSAVE area, which the exception dispatcher saves on the overflowed
  stack. Baseline CPUs keep the original one guarantee page below the guard
  page; CPUs with AVX-512 reserve two guarantee pages, and CPUs with AMX
  (XSAVE area 0x2b00 bytes) reserve four. The former fixed 8 KiB guard region
  was too small on AVX-512/AMX hosts, so a stack overflow could terminate the
  process with `STATUS_STACK_OVERFLOW` before the vectored handler ran.

## [0.8.16] - 2026-12-18

### Added

- `GeneratorObj::is_overflowed` reports whether the generator's stack has
  overflowed.

### Changed

- The x86 Windows register context stores its registers in named fields
  (`ebx`, `sp`, `ebp`, `esi`, `edi`, `seh_chain` and the TEB stack
  bookkeeping fields) instead of a nine-word array, with offset and size
  assertions matching the hand-written switch and the inline asm. Internal
  refactoring with no behavior change.
- The guarded-stack lookup and the stderr write used by the signal handlers now
  each live in one shared helper. The macOS/Windows thread-local workaround was
  simplified to keeping `current` and `try_current` out of line, so the TLS
  read is not folded into the caller across a context switch; the compiler
  fences, `black_box`, and conditional non-inline hints on the other accessors
  are gone.
- `Context`'s input and output slots are now `Option<NonNull<dyn Any>>` behind
  a private `Slot` helper instead of `MaybeUninit<*mut dyn Any>`. An unbound
  slot is `None` rather than a zeroed fat pointer, and binding plus the
  type-erased `Option<A>`/`Option<T>` downcast live in one place. Internal
  refactoring with no behavior change.
- `Context` fields are ordered for the hot yield/resume paths: `parent`,
  `para`, `ret`, `_ref` and `local_data` follow `regs`, keeping the coroutine
  path (used by MAY) in the cache line after the register context on x86_64
  Unix. `err` and the overflow bookkeeping follow; on x86_64 no field straddles
  a cache line.

### Fixed

- Re-initializing an overflowed generator with `init_code` or `scoped_init`
  now clears the overflow state and resets the stack bookkeeping (restoring
  the usage sentinel, reclaiming the functor block left reserved by the
  abandoned frames, and re-arming the guard page), so the new body behaves
  like one on a fresh generator.
- The stack-overflow signal and exception handlers no longer allocate
  `Error::StackErr` while running on the faulting thread; they only record
  the overflow, and `resume_gen` creates the error after switching back to
  the parent stack.
- Repeated stack overflows on one thread are now caught on macOS x86_64 as
  well. The overflow handler returns into a trampoline on the lower part of
  the abandoned stack that yields to the parent, so macOS clears its
  per-thread alternate-signal-stack flag just as on macOS aarch64.
- Windows stack overflows from recursive code (not only direct guard-page
  accesses) are now caught and reported as `Error::StackErr`. Each Windows
  generator stack reserves a one-page stack guarantee region below the guard
  page, so the kernel can deliver `EXCEPTION_STACK_OVERFLOW` and run the
  vectored handler instead of terminating the process before the handler is
  reached. The guard page uses `PAGE_READWRITE | PAGE_GUARD` like a Windows
  thread stack, while the guarantee page below it stays `PAGE_READWRITE` so
  the handler can use the overflowed stack without hitting another guard
  page. The Windows overflow tests (nested, repeated and caught overflows)
  are now enabled.
- The Unix stack-overflow signal handler is now async-signal-safe in its
  non-overflow branch. It previously called `println!` and
  `Backtrace::force_capture`, which allocate and take std and loader locks that
  the faulting thread may still hold, risking a deadlock. It now restores the
  saved signal disposition and writes a fixed message with `write(2)` before
  returning, so a fault outside the coroutine stack is re-delivered to the
  previously installed action (a backtrace is no longer printed from this
  path). The guard lookup used by the signal and exception handlers also reads
  the thread-local root context without creating it, so a fault on a thread
  that never created a generator no longer allocates inside the handler.

## [0.8.15] - 2026-12-15

### Added

- `clobber_abi` Cargo feature, enabled by default: aarch64, armv7,
  loongarch64, powerpc, powerpc64, riscv64, s390x and x86/x86_64 Unix and
  aarch64, x86/x86_64 Windows context switches now use inline assembly that
  saves only `x19`/`x29` (aarch64), `r6`/`r7`/`r11` (armv7), `fp`/`s8`
  (loongarch64), `r29`--`r31` (powerpc), `r2`/`r30`/`r31` (powerpc64),
  `fp`/`s1` (riscv64), `r11` (s390x), `rbx`/`rbp` (x86_64) or `esi`/`ebp`
  (x86), the resume address, and the stack pointer in the context (the
  Windows switch also swaps the TEB stack bookkeeping fields, as the
  hand-written backend does) and declares the remaining callee-saved registers
  clobbered, so the compiler spills only the values live at each switch
  instead of saving the whole register set. On
  armv7 the C caller-saved registers are declared explicitly, because
  `clobber_abi("C")` also lists d16--d31, which the vfp3d16 armv7 Linux and
  Android targets do not have. The inline-asm switch benchmarks faster than
  the hand-written full-register swap, which remains available with
  `--no-default-features` (or `default-features = false` when depending on
  the crate).

### Changed

- The aarch64, x86 and x86_64 Unix switch backends, and the aarch64, x86 and
  x86_64 Windows switch backends, now each share a single register-context
  layout, and register contexts derive `Default` on every architecture. This
  is internal refactoring with no behavior or API changes.

### Fixed

- A second stack overflow on one thread no longer kills the process with
  `SIGILL` on macOS (aarch64). The overflow handler left the alternate signal
  stack by switching context, so macOS still considered the thread to be on
  it and could not deliver the next overflow. The handler now returns into a
  trampoline that yields out of the generator.

## [0.8.14] - 2026-12-14

### Added

- Big-endian PowerPC support (issue #95): 32-bit `powerpc-unknown-linux-gnu`
  and 64-bit `powerpc64-unknown-linux-gnu` (ELFv1) Linux targets, both covered
  in CI alongside the existing little-endian `powerpc64le` support.
- 32-bit Windows (`i686-pc-windows-msvc`) support, including CI coverage.
- Dropping a suspended generator or coroutine now force-unwinds its body,
  running the destructors of all stack-local values before the stack is
  released. This also happens while the dropping thread is unwinding another
  panic (for example a nested generator dropped by a cancelled outer body), so
  stack-local resources no longer leak.

### Changed

- Updated `windows-core`/`windows-sys` to 0.101 and `windows-bindgen` to 0.103,
  regenerating the Windows bindings with the flat raw-pointer signatures; the
  aarch64 `CONTEXT` alias removed by the new bindings is now defined in the
  overflow handler.
- Cancellation re-raises `Cancel` at every yield attempt until the body has
  left its stack, so a body that catches the panic can no longer suspend
  itself and be released without its destructors running.
- The supported-platform list in the README is now a per-architecture table.

### Fixed

- Undefined behaviour in the context stack (issue #71): the thread-root
  context and each generator `Context` now store their stack links with
  valid provenance, and link operations no longer create overlapping
  `&mut` references when the stack is empty. Each generator's `Context`
  is placed in its own block of the generator's existing stack allocation
  (not embedded in `GeneratorImpl`, and no extra heap allocation), so the
  stack-link pointers do not alias `&mut GeneratorImpl`. The context-stack
  operations are checked with Miri under both Stacked Borrows and Tree
  Borrows.

## [0.8.13] - 2026-11-30

### Added

- Added GNU/Hurd support (uses `mmap` without `MAP_STACK`).

### Changed

- The PowerPC64 assembly is now included with `global_asm!` instead of being
  compiled by the `cc` build dependency, which has been removed.

### Fixed

- Detected stack overflows triggered by writes to the Windows guard page and
  reported `Error::StackErr` instead of crashing the process.
- Avoided `MaybeUninit::assume_init` undefined behavior in the Unix `sigaction`
  and `getrlimit` paths.
- The Unix `sigaction` test no longer re-executes the test binary as a
  subprocess.

### Removed

- Removed an unused Travis CI script.
- Removed `build.rs` and the `rustversion` build dependency; the nightly-only
  benchmarks are now gated behind the `nightly` Cargo feature and run with
  `cargo bench --features nightly`.

## [0.8.12] - 2026-11-05

### Added

- Expanded tests for cancellation, panic unwinding, stack overflow, allocation
  failure, and generator re-initialization.

### Changed

- Raised the minimum supported Rust version from 1.73 to 1.95.
- Updated the generated Windows bindings for `windows-bindgen` 0.100; signal
  and exception handlers no longer write to stderr.
- CI now tests macOS aarch64 and Android x86_64 and performs build-only checks
  for the Fuchsia targets.
- Replaced `cfg_if` with `cfg_select` and used a typestate for uninitialized
  stack boxes.
- Clarified documentation for `Send`, `Scope`, cancellation, stack usage,
  `from_raw` safety, and `yield_` error handling.

### Fixed

- Stack handling now uses the running context's stack guard for overflow
  checks, releases the stack mapping when guard setup fails, tracks stack-box
  offsets to enforce LIFO drop order, and no longer re-raises `StackErr` when
  dropping an overflowed generator.
- Reserved headroom for the generator bootstrap frame and the ELFv2 linkage area
  on ppc64le.
- Cleared input/output state and stored panic data when re-initializing a
  generator or coroutine, reset I/O state before the scope borrows it, and kept
  the generator marked done if `init_code` allocation fails.
- Cancelled coroutines at the yield point like generators; a swallowed cancel
  no longer leaves the coroutine parked.
- Made the generator input type invariant and made `Drop` panic-safe.

## [0.8.11] - 2026-10-14

### Added

- 32-bit x86 (i686 Linux) support, including CI coverage.

### Changed

- `DEFAULT_STACK_SIZE` and stack sizes are documented in `usize` words instead
  of bytes; the actual default stack size is unchanged.

## [0.8.10] - 2026-09-17

### Added

- s390x Linux support.

### Changed

- Removed `compiler_fence`.

### Fixed

- Fixed fat-LTO link failures on `x86_64-pc-windows-msvc`.
- Fixed an optimization issue with recent nightly compilers.

## [0.8.9] - 2026-06-01

### Added

- Windows on aarch64 (`aarch64-pc-windows-msvc`).
- watchOS and tvOS targets.

### Changed

- Documented Windows support in the README and added Windows aarch64 to CI.

## [0.8.8] - 2025-12-17

### Changed

- Replaced the `windows` crate dependency with checked-in bindings generated by
  `windows-bindgen`.
- Upgraded `windows-bindgen` and adopted the `windows` crate's `GetLastError()`
  behavior and `windows-result` error handling.

### Fixed

- Made thread-local access robust on macOS and Windows with Rust 1.90+.
- Fixed warnings introduced by Rust 1.91 nightly.

## [0.8.7] - 2025-08-21

### Changed

- Re-release of the yanked 0.8.6. Fixed the debug/release condition guarding the
  macOS/Windows workaround added in 0.8.6.

## [0.8.6] - 2025-08-21

**Yanked. Use 0.8.7 instead.**

### Changed

- Set the `windows` dependency range to 0.58–0.61 after reverting an update.
- Refined the per-thread context and added a workaround for a thread-local bug
  on macOS and Windows with Rust 1.89+.

### Fixed

- Attempted fixes for macOS test failures.

## [0.8.5] - 2025-05-13

### Added

- powerpc64le Linux support.

### Changed

- Updated the `windows` dependency.
- Marked root context initialization as cold.
- Temporarily disabled Android x86_64 CI.

## [0.8.4] - 2024-12-05

### Added

- aarch64 iOS support.
- loongarch64 Linux CI coverage.

### Changed

- Relaxed the minimum supported Rust version from 1.77 to 1.73.

### Fixed

- Fixed build errors on the MSRV.
- Fixed a Unix `sigaction` clippy warning.

## [0.8.3] - 2024-09-01

### Added

- Minimum supported Rust version: 1.77.
- `InitFn` definition for loongarch64.

### Changed

- Refined root context thread-local storage.
- Temporarily removed Android x86_64 from the supported platforms list and CI.
- Enabled stable-compiler tests in CI.

## [0.8.2] - 2024-07-25

### Changed

- Updated the `windows` dependency to 0.56.
- Internal refactoring and lint cleanups; no user-facing API changes.

## [0.8.1] - 2024-03-06

### Changed

- Raised the minimum `libc` version from 0.2 to 0.2.100.
- Updated the README for the 0.8 series.

## [0.8.0] - 2024-03-04

### Changed

- Dependency update only (`windows` 0.54); no source or API changes.

## [0.7.6] - 2024-02-27

### Added

- Stack-overflow detection that reports `Error::StackErr` instead of aborting
  the process.
- LoongArch64, armv7, and riscv64 support.
- More targets in CI.

### Changed

- Switched to `global_asm!` and the C ABI for `InitFn`.
- Added the `'scope` lifetime to `Scope`; `yield_` is now only available when
  the generator's captured data is `'static`, with `yield_unsafe` for other
  cases.
- Updated `windows-sys` to 0.53.

### Fixed

- Fixed `yield_from_unsafe` documentation.

## [0.7.5] - 2023-06-24

### Added

- Fuchsia support.
- macOS aarch64 support.
- `DEFAULT_STACK_SIZE` is now publicly exported.

## [0.7.4] - 2023-04-21

### Changed

- Improved aarch64 context-switching performance.
- Used `std::any::type_name` for clearer type errors.

### Fixed

- Fixed a Windows compile issue.

## [0.7.3] - 2023-02-23

### Changed

- Used `jump` instead of `ret` when switching contexts on x86.
- Updated Windows dependencies.

### Fixed

- Fixed Windows assembly.

## [0.7.2] - 2022-12-07

### Changed

- Unified and tuned CPU prefetching across platforms.
- Updated the `windows` dependency to 0.39.

## [0.7.1] - 2022-07-17

### Added

- GitHub Actions CI.

### Changed

- Migrated from `winapi` to the `windows` crate.
- Used `panic_any`.
- Preserved floating-point registers on aarch64.

### Fixed

- Fixed an incorrect `assume_init` in `done` (#34).
- Panic filtering now excludes `Done` and `Cancel`.
- Fixed a release-mode bug in the `cd` example.

## [0.7.0] - 2021-03-30

### Added

- Public `LocalGenerator` type for generators that are not `Send`.

### Changed

- `Generator::cancel` is now safe to call.
- Static generators are `Send` only when both the message type and output type
  are `Send`; generator closures are required to be `Send`.

### Fixed

- Fixed code reordering in release builds.

## [0.6.25] - 2021-03-23

### Fixed

- Fixed aarch64 release optimization, stack initialization, and stack-unwinding
  issues.

## [0.6.24] - 2021-02-21

### Added

- aarch64 support on Linux and macOS.

### Changed

- Replaced `rustc_version` with `rustversion`.
- Fixed 2021-edition panic warnings.
- Removed the AppVeyor build.

## [0.6.23] - 2020-10-21

### Changed

- Downgraded the "generator not fully consumed" warning to a trace message.
- Removed the `cold` attribute.

## [0.6.22] - 2020-09-07

### Fixed

- Removed the naked-function feature to fix nightly builds (#24).

## [0.6.21] - 2020-06-19

### Added

- `into_raw`/`from_raw` for generators and stack boxes.

### Changed

- Allocated generator functions and stack boxes in stack memory.
- Hid `GeneratorImpl`.
- Removed unnecessary register save/restore.
- Migrated to `llvm_asm!` (later replaced).

## [0.6.20] - 2020-02-04

### Added

- illumos/Solaris support.

### Changed

- Build now fails with a clear error when the target architecture is
  unsupported.
- Replaced deprecated `Error::description` and `Error::cause`.

## [0.6.19] - 2019-10-24

### Added

- `Generator::get_para` API.

### Removed

- Removed the stack tracking flag.

## [0.6.18] - 2019-09-05

### Changed

- Deprecated non-scoped generator APIs (#14); `Gn::new_opt` remains available.
- Added a context check for `done` (#13).

### Fixed

- Removed undefined behavior in the generator implementation.

## [0.6.17] - 2019-07-31

### Changed

- Allowed warnings for the latest nightly compiler.

## [0.6.16] - 2019-07-08

### Fixed

- Replaced deprecated `mem::uninitialized()`.

## [0.6.15] - 2019-07-08

### Changed

- Optimized coroutine parameter get/set and added more cold-path
  optimizations.
- Renamed the `sys` module file.

## [0.6.14] - 2019-06-12

### Changed

- Used guarded stacks (#12).
- Updated to Rust 2018 edition.

## [0.6.13] - 2019-04-13

### Fixed

- Call `mem::forget` on the `Done` dummy value (#11).

## [0.6.12] - 2019-02-20

### Changed

- Removed the `get_scope` API (#9).

### Fixed

- Fixed the assembly bootstrap stack issue (#8).
- Fixed macOS release-mode assembly.

## [0.6.11] - 2019-02-15

### Added

- `co_set_para` API.
- Windows release-build support.
- Release-mode tests.

## [0.6.10] - 2018-07-09

### Changed

- Used `Vec<T>` as the default raw-buffer allocator.

## [0.6.9] - 2018-05-17

### Changed

- No user-facing changes.

## [0.6.8] - 2018-05-17

### Fixed

- Fixed nightly register swapping on Unix.
- Worked around naked-function problems in rustc 1.27 (#6).
- Fixed rustc 1.27.0-nightly debug builds (#6).

## [0.6.6] - 2018-03-02

### Changed

- Sped up thread-local storage access.
- Restricted `#[thread_local]` to nightly builds.
- Removed the unused `get_ref_ptr`.

## [0.6.5] - 2018-01-03

### Fixed

- Saved all XMM registers on Windows x86_64.

## [0.6.4] - 2018-01-03

### Fixed

- Saved additional XMM registers on Windows.

## [0.6.3] - 2017-12-24

### Changed

- Relicensed from LGPL-2.1 to MIT/Apache-2.0.
- Updated the crate description.

## [0.6.1] - 2017-10-11

### Changed

- Removed the nightly-only requirement from the README.
- Replaced the `gcc` build dependency with `cc`.
- Updated the README license section.

## [0.6.0] - 2017-09-17

### Added

- Hand-written assembly supporting stable and nightly Rust on x86_64 Linux,
  macOS, and Windows (GNU and MSVC).
- Scoped generators, coroutine support, cancellation, panic propagation,
  per-context local data, and the `Error` type (carried over from the 0.2–0.5
  line).

### Changed

- Removed nightly-only features such as `fnbox`.
- Used `Vec<T>` as the raw-buffer allocator on stable.

## [0.5.1] - 2017-08-05

### Added

- Scoped generators (`Scope`) and the `done` helper.
- Generator cancellation and panic propagation.
- `yield_with`, `yield_from`, and coroutine (`co_*`) helpers.
- Per-context local data and the `Error` type.
- Windows support.

### Changed

- Nightly Rust required.

## [0.2.0] - 2015-11-08

### Added

- Initial release: stackful generators with `Gn`, `yield_with`, `get_yield`, and
  `yield_from`.
- x86_64 Unix support (nightly Rust).

[Unreleased]: https://github.com/Xudong-Huang/generator-rs/compare/0.8.17...HEAD
[0.8.17]: https://github.com/Xudong-Huang/generator-rs/compare/0.8.16...0.8.17
[0.8.16]: https://github.com/Xudong-Huang/generator-rs/compare/0.8.15...0.8.16
[0.8.15]: https://github.com/Xudong-Huang/generator-rs/compare/0.8.14...0.8.15
[0.8.14]: https://github.com/Xudong-Huang/generator-rs/compare/0.8.13...0.8.14
[0.8.13]: https://github.com/Xudong-Huang/generator-rs/compare/0.8.12...0.8.13
[0.8.12]: https://github.com/Xudong-Huang/generator-rs/compare/0.8.11...0.8.12
[0.8.11]: https://github.com/Xudong-Huang/generator-rs/compare/0.8.10...0.8.11
[0.8.10]: https://github.com/Xudong-Huang/generator-rs/compare/0.8.9...0.8.10
[0.8.9]: https://github.com/Xudong-Huang/generator-rs/compare/0.8.8...0.8.9
[0.8.8]: https://github.com/Xudong-Huang/generator-rs/compare/0.8.7...0.8.8
[0.8.7]: https://github.com/Xudong-Huang/generator-rs/compare/0.8.6...0.8.7
[0.8.6]: https://github.com/Xudong-Huang/generator-rs/compare/0.8.5...0.8.6
[0.8.5]: https://github.com/Xudong-Huang/generator-rs/compare/0.8.4...0.8.5
[0.8.4]: https://github.com/Xudong-Huang/generator-rs/compare/0.8.3...0.8.4
[0.8.3]: https://github.com/Xudong-Huang/generator-rs/compare/0.8.2...0.8.3
[0.8.2]: https://github.com/Xudong-Huang/generator-rs/compare/0.8.1...0.8.2
[0.8.1]: https://github.com/Xudong-Huang/generator-rs/compare/0.8.0...0.8.1
[0.8.0]: https://github.com/Xudong-Huang/generator-rs/compare/0.7.6...0.8.0
[0.7.6]: https://github.com/Xudong-Huang/generator-rs/compare/0.7.5...0.7.6
[0.7.5]: https://github.com/Xudong-Huang/generator-rs/compare/0.7.4...0.7.5
[0.7.4]: https://github.com/Xudong-Huang/generator-rs/compare/0.7.3...0.7.4
[0.7.3]: https://github.com/Xudong-Huang/generator-rs/compare/0.7.2...0.7.3
[0.7.2]: https://github.com/Xudong-Huang/generator-rs/compare/0.7.1...0.7.2
[0.7.1]: https://github.com/Xudong-Huang/generator-rs/compare/0.7.0...0.7.1
[0.7.0]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.25...0.7.0
[0.6.25]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.24...0.6.25
[0.6.24]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.23...0.6.24
[0.6.23]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.22...0.6.23
[0.6.22]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.21...0.6.22
[0.6.21]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.20...0.6.21
[0.6.20]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.19...0.6.20
[0.6.19]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.18...0.6.19
[0.6.18]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.17...0.6.18
[0.6.17]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.16...0.6.17
[0.6.16]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.15...0.6.16
[0.6.15]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.14...0.6.15
[0.6.14]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.13...0.6.14
[0.6.13]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.12...0.6.13
[0.6.12]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.11...0.6.12
[0.6.11]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.10...0.6.11
[0.6.10]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.9...0.6.10
[0.6.9]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.8...0.6.9
[0.6.8]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.6...0.6.8
[0.6.6]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.5...0.6.6
[0.6.5]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.4...0.6.5
[0.6.4]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.3...0.6.4
[0.6.3]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.1...0.6.3
[0.6.1]: https://github.com/Xudong-Huang/generator-rs/compare/0.6.0...0.6.1
[0.6.0]: https://github.com/Xudong-Huang/generator-rs/releases/tag/0.6.0
[0.5.1]: https://github.com/Xudong-Huang/generator-rs/releases/tag/0.5.1
[0.2.0]: https://github.com/Xudong-Huang/generator-rs/releases/tag/0.2.0
