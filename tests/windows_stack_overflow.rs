//! Windows stack-overflow stress tests modelled on the failing MAY test.
//!
//! The MAY crate's `tests/stack_overflow.rs` runs a coroutine whose body
//! recurses with a 6000-byte frame on a 64 KiB stack (0x2000 usize words) on a
//! worker thread. On GitHub's windows-latest runner that occasionally dies
//! with `0xC00000FD` and empty stderr, meaning the generator's vectored
//! exception handler never finished writing its message.
//!
//! These tests reproduce the same shape in-process and across child-process
//! invocations, and install a diagnostic VEH in front of the generator's
//! handler so that whichever handler is reached leaves a trace before the
//! process dies. The child's stderr is printed on failure.
//!
//! Environment knobs (all optional):
//!   GENERATOR_OVERFLOW_CHILDREN  number of child processes (default 5)
//!   GENERATOR_OVERFLOW_ITERS     overflows per may-style child (default 1)
//!   GENERATOR_OVERFLOW_POOL      pre-created coroutine stacks (default 1000)
//!   GENERATOR_OVERFLOW_WORKERS   worker threads (default available_parallelism)
//!   GENERATOR_OVERFLOW_SWEEP     number of stack sizes in the phase sweep (default 385)
//!   GENERATOR_OVERFLOW_PROBE     set to 0 to skip the diagnostic VEH (default on)
//!
//! Child processes are selected with the `child_*` test filter and
//! `GENERATOR_OVERFLOW_CHILD=1`.

#![cfg(all(target_os = "windows", target_arch = "x86_64"))]

use generator::{Error, Generator, Gn};
use std::any::Any;
use std::env;
use std::mem::MaybeUninit;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

const CHILD_ENV: &str = "GENERATOR_OVERFLOW_CHILD";
const CHILDREN_ENV: &str = "GENERATOR_OVERFLOW_CHILDREN";
const ITERS_ENV: &str = "GENERATOR_OVERFLOW_ITERS";
const POOL_ENV: &str = "GENERATOR_OVERFLOW_POOL";
const WORKERS_ENV: &str = "GENERATOR_OVERFLOW_WORKERS";
const SWEEP_ENV: &str = "GENERATOR_OVERFLOW_SWEEP";
const PROBE_ENV: &str = "GENERATOR_OVERFLOW_PROBE";

/// MAY's default stack size: 0x2000 usize words = 64 KiB on 64-bit Windows.
const MAY_STACK_WORDS: usize = 0x2000;
/// MAY's default coroutine pool capacity.
const MAY_POOL_SIZE: usize = 1000;
const OVERFLOW_MSG: &str = "coroutine has overflowed its stack";

static CURRENT_ITER: AtomicUsize = AtomicUsize::new(0);
static CURRENT_WORDS: AtomicUsize = AtomicUsize::new(0);
static PROBE_BUSY: AtomicBool = AtomicBool::new(false);
static PROBE_CALLS: AtomicUsize = AtomicUsize::new(0);
static PROBE_MAX_USED: AtomicUsize = AtomicUsize::new(0);
static PROBE_MIN_RSP_OFF: AtomicUsize = AtomicUsize::new(usize::MAX);
static PROBE_MIN_SP_OFF: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Recurse until the stack is exhausted. Each frame is larger than a page and
/// written once, so the compiler's stack probe reaches the guard page.
///
/// Kept identical to may/tests/stack_overflow.rs so the fault geometry matches.
#[inline(never)]
#[allow(unconditional_recursion)]
fn recurse(depth: u64) -> u64 {
    let mut frame = MaybeUninit::<[u8; 6000]>::uninit();
    let first = frame.as_mut_ptr().cast::<u8>();
    unsafe { first.write_volatile(depth as u8) };
    let below = std::hint::black_box(recurse(depth + 1));
    below + u64::from(unsafe { first.read_volatile() })
}

// ---------------------------------------------------------------------------
// Diagnostic vectored exception handler
// ---------------------------------------------------------------------------

#[repr(C)]
struct ExceptionRecordRaw {
    exception_code: u32,
    exception_flags: u32,
    exception_record: *mut ExceptionRecordRaw,
    exception_address: *mut u8,
    number_parameters: u32,
    _unused_alignment: u32,
    information: [usize; 15],
}

#[repr(C)]
struct ExceptionPointersRaw {
    exception_record: *mut ExceptionRecordRaw,
    context_record: *mut u8,
}

type VectoredHandler = extern "system" fn(*mut ExceptionPointersRaw) -> i32;

#[link(name = "kernel32")]
extern "system" {
    fn AddVectoredExceptionHandler(first: u32, handler: Option<VectoredHandler>) -> *mut u8;
    fn GetStdHandle(nstdhandle: u32) -> *mut u8;
    fn GetCurrentThreadId() -> u32;
    fn GetEnabledXStateFeatures() -> u64;
    fn WriteFile(
        hfile: *mut u8,
        lpbuffer: *const u8,
        nnumberofbytestowrite: u32,
        lpnumberofbyteswritten: *mut u32,
        lpoverlapped: *mut u8,
    ) -> i32;
}

const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
const PROBE_BUF_LEN: usize = 256;

#[inline(always)]
fn push_hex(buf: &mut [u8; PROBE_BUF_LEN], pos: &mut usize, value: usize, digits: usize) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for i in (0..digits).rev() {
        if *pos < buf.len() {
            buf[*pos] = HEX[(value >> (i * 4)) & 0xf];
            *pos += 1;
        }
    }
}

#[inline(always)]
fn push_field(
    buf: &mut [u8; PROBE_BUF_LEN],
    pos: &mut usize,
    name: &[u8],
    value: usize,
    digits: usize,
) {
    if *pos < buf.len() {
        buf[*pos] = b' ';
        *pos += 1;
    }
    for &b in name {
        if *pos < buf.len() {
            buf[*pos] = b;
            *pos += 1;
        }
    }
    push_hex(buf, pos, value, digits);
}

/// Log one exception with allocation-free raw Windows calls.
///
/// Registered with `First=1` after the generator's handler has been installed,
/// so it runs *before* the generator's vectored handler. It returns
/// CONTINUE_SEARCH so the generator's handler still processes the overflow.
#[inline(never)]
extern "system" fn probe_handler(info: *mut ExceptionPointersRaw) -> i32 {
    if PROBE_BUSY.swap(true, Ordering::AcqRel) {
        return 0; // EXCEPTION_CONTINUE_SEARCH; avoid recursive re-entry
    }

    unsafe {
        let probe_sp: usize;
        std::arch::asm!("mov {}, rsp", out(reg) probe_sp);
        let ep = &*info;
        let rec = &*ep.exception_record;
        // x86_64 CONTEXT offsets.
        let fault_sp = *(ep.context_record.add(0x98) as *const usize);
        let fault_ip = *(ep.context_record.add(0xf8) as *const usize);
        let fault_addr = if rec.number_parameters >= 2 {
            rec.information[1]
        } else {
            0
        };

        let (stack_limit, stack_base, dealloc, guarantee): (usize, usize, usize, usize);
        std::arch::asm!("mov {0}, gs:[0x10]", out(reg) stack_limit);
        std::arch::asm!("mov {0}, gs:[0x08]", out(reg) stack_base);
        std::arch::asm!("mov {0}, gs:[0x1478]", out(reg) dealloc);
        std::arch::asm!("mov {0}, gs:[0x1748]", out(reg) guarantee);

        // Aggregate stack usage across all probe invocations: the amount the
        // exception dispatcher and this handler consumed below the faulting
        // stack pointer, and how close the handler came to the mapping base.
        PROBE_CALLS.fetch_add(1, Ordering::Relaxed);
        PROBE_MAX_USED.fetch_max(fault_sp.saturating_sub(probe_sp), Ordering::Relaxed);
        PROBE_MIN_RSP_OFF.fetch_min(probe_sp.saturating_sub(dealloc), Ordering::Relaxed);
        PROBE_MIN_SP_OFF.fetch_min(fault_sp.saturating_sub(dealloc), Ordering::Relaxed);

        let mut buf = [0u8; PROBE_BUF_LEN];
        let buf_addr = buf.as_ptr() as usize;
        let mut pos = 0usize;
        buf[pos] = b'P';
        pos += 1;
        push_field(
            &mut buf,
            &mut pos,
            b"i=",
            CURRENT_ITER.load(Ordering::Relaxed),
            8,
        );
        push_field(&mut buf, &mut pos, b"c=", rec.exception_code as usize, 8);
        push_field(
            &mut buf,
            &mut pos,
            b"w=",
            CURRENT_WORDS.load(Ordering::Relaxed),
            8,
        );
        push_field(&mut buf, &mut pos, b"sp=", fault_sp, 16);
        push_field(&mut buf, &mut pos, b"ip=", fault_ip, 16);
        push_field(&mut buf, &mut pos, b"fa=", fault_addr, 16);
        push_field(&mut buf, &mut pos, b"lim=", stack_limit, 16);
        push_field(&mut buf, &mut pos, b"sb=", stack_base, 16);
        push_field(&mut buf, &mut pos, b"de=", dealloc, 16);
        push_field(&mut buf, &mut pos, b"g=", guarantee, 16);
        push_field(
            &mut buf,
            &mut pos,
            b"tid=",
            GetCurrentThreadId() as usize,
            8,
        );
        push_field(&mut buf, &mut pos, b"rsp=", probe_sp, 16);
        push_field(&mut buf, &mut pos, b"bk=", buf_addr, 16);
        if pos < buf.len() {
            buf[pos] = b'\n';
            pos += 1;
        }

        let mut written = 0u32;
        let _ = WriteFile(
            GetStdHandle(STD_ERROR_HANDLE),
            buf.as_ptr(),
            pos as u32,
            &mut written,
            std::ptr::null_mut(),
        );
    }

    PROBE_BUSY.store(false, Ordering::Release);
    0 // EXCEPTION_CONTINUE_SEARCH
}

/// Minimal probe used to measure the exception dispatcher's stack depth
/// without changing the outcome: it records the faulting and current stack
/// pointers and returns CONTINUE_SEARCH without formatting or writing.
#[inline(never)]
extern "system" fn light_probe_handler(info: *mut ExceptionPointersRaw) -> i32 {
    unsafe {
        let probe_sp: usize;
        std::arch::asm!("mov {}, rsp", out(reg) probe_sp);
        let ep = &*info;
        let fault_sp = *(ep.context_record.add(0x98) as *const usize);
        let dealloc: usize;
        std::arch::asm!("mov {0}, gs:[0x1478]", out(reg) dealloc);
        PROBE_CALLS.fetch_add(1, Ordering::Relaxed);
        PROBE_MAX_USED.fetch_max(fault_sp.saturating_sub(probe_sp), Ordering::Relaxed);
        PROBE_MIN_RSP_OFF.fetch_min(probe_sp.saturating_sub(dealloc), Ordering::Relaxed);
        PROBE_MIN_SP_OFF.fetch_min(fault_sp.saturating_sub(dealloc), Ordering::Relaxed);
    }
    0 // EXCEPTION_CONTINUE_SEARCH
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProbeMode {
    Off,
    Light,
    Verbose,
}

fn probe_mode() -> ProbeMode {
    match env::var(PROBE_ENV).ok().as_deref() {
        Some("0") => ProbeMode::Off,
        Some("light") => ProbeMode::Light,
        _ => ProbeMode::Verbose,
    }
}

/// Ensure the generator's VEH exists, then put the probe in front of it.
fn install_probe() {
    // Constructing a generator calls overflow::init_once(), which adds the
    // generator's handler with First=1. Adding ours afterwards also with
    // First=1 places it at the head, ahead of the generator's handler.
    {
        let _warm: Generator<'static, (), u64> = Gn::<()>::new_opt(16, || 0u64);
    }
    let handler = match probe_mode() {
        ProbeMode::Off => return,
        ProbeMode::Light => light_probe_handler as VectoredHandler,
        ProbeMode::Verbose => probe_handler as VectoredHandler,
    };
    unsafe {
        AddVectoredExceptionHandler(1, Some(handler));
    }
}

fn reset_probe_stats() {
    PROBE_CALLS.store(0, Ordering::Relaxed);
    PROBE_MAX_USED.store(0, Ordering::Relaxed);
    PROBE_MIN_RSP_OFF.store(usize::MAX, Ordering::Relaxed);
    PROBE_MIN_SP_OFF.store(usize::MAX, Ordering::Relaxed);
}

fn print_probe_stats(mode: &str) {
    let xstate = unsafe { GetEnabledXStateFeatures() };
    println!(
        "PROBE_STATS mode={mode} calls={} max_used={:#x} min_rsp_off={:#x} min_sp_off={:#x} xstate={xstate:#x}",
        PROBE_CALLS.load(Ordering::Relaxed),
        PROBE_MAX_USED.load(Ordering::Relaxed),
        PROBE_MIN_RSP_OFF.load(Ordering::Relaxed),
        PROBE_MIN_SP_OFF.load(Ordering::Relaxed),
    );
}

// ---------------------------------------------------------------------------
// Worker pool mimicking MAY's scheduler worker threads
// ---------------------------------------------------------------------------

type Job = (Generator<'static, (), u64>, Sender<Result<(), String>>);

fn run_coroutine_overflow(mut g: Generator<'static, (), u64>) -> Result<(), String> {
    // MAY marks its generators as coroutines with a non-null local_data
    // pointer. resume_gen then records Error::StackErr instead of unwinding a
    // panic through the worker thread.
    let ret = g.resume();
    if ret.is_some() {
        return Err(format!(
            "overflow generator returned {ret:?} instead of failing"
        ));
    }
    if !g.is_overflowed() {
        return Err("resume returned None without setting overflowed".to_string());
    }
    let data = g
        .get_panic_data()
        .ok_or_else(|| "overflow did not set panic data".to_string())?;
    match data.downcast::<Error>() {
        Ok(err) if *err == Error::StackErr => Ok(()),
        Ok(err) => Err(format!("unexpected panic payload {err:?}")),
        Err(_) => Err("panic payload was not Error".to_string()),
    }
}

fn panic_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic>".to_string()
    }
}

struct Workers {
    senders: Vec<Sender<Job>>,
    handles: Vec<thread::JoinHandle<()>>,
    next: usize,
}

impl Workers {
    fn spawn(count: usize) -> Self {
        let mut senders = Vec::with_capacity(count);
        let mut handles = Vec::with_capacity(count);
        for id in 0..count {
            let (tx, rx): (Sender<Job>, Receiver<Job>) = mpsc::channel();
            let handle = thread::Builder::new()
                .name(format!("overflow-worker-{id}"))
                .spawn(move || {
                    while let Ok((g, resp)) = rx.recv() {
                        let outcome = catch_unwind(AssertUnwindSafe(|| run_coroutine_overflow(g)))
                            .unwrap_or_else(|p| Err(format!("worker panic: {}", panic_message(p))));
                        let _ = resp.send(outcome);
                    }
                })
                .expect("spawn overflow worker");
            senders.push(tx);
            handles.push(handle);
        }
        Workers {
            senders,
            handles,
            next: 0,
        }
    }

    fn run(&mut self, mut g: Generator<'static, (), u64>) -> Result<(), String> {
        let idx = self.next % self.senders.len();
        self.next = self.next.wrapping_add(1);
        g.set_local_data(std::ptr::dangling_mut::<u8>());
        let (resp_tx, resp_rx) = mpsc::channel();
        self.senders[idx]
            .send((g, resp_tx))
            .map_err(|_| "worker channel closed".to_string())?;
        resp_rx
            .recv()
            .map_err(|_| "worker exited without replying".to_string())?
    }

    fn shutdown(self) {
        drop(self.senders);
        for handle in self.handles {
            let _ = handle.join();
        }
    }
}

fn env_usize(name: &str, default: usize) -> usize {
    env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn default_workers() -> usize {
    thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

fn make_dummy() -> Generator<'static, (), u64> {
    Gn::<()>::new_opt(MAY_STACK_WORDS, || -> u64 {
        unreachable!("dummy coroutine should never be called")
    })
}

fn write_progress(args: std::fmt::Arguments) {
    // eprintln! is unbuffered enough for progress lines, and keeping it
    // outside the VEH avoids any allocator/lock use while handling a fault.
    std::io::Write::write_fmt(&mut std::io::stderr(), args)
        .and_then(|_| std::io::Write::flush(&mut std::io::stderr()))
        .ok();
}

/// Print CPU feature state so job logs can be correlated with stack usage.
#[test]
fn print_cpu_info() {
    let xstate = unsafe { GetEnabledXStateFeatures() };
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use std::arch::x86_64::{__cpuid, __cpuid_count, _xgetbv};
        let leaf0 = __cpuid(0);
        let leaf1 = __cpuid(1);
        let leaf7 = if leaf0.eax >= 7 {
            __cpuid_count(7, 0)
        } else {
            std::arch::x86_64::CpuidResult {
                eax: 0,
                ebx: 0,
                ecx: 0,
                edx: 0,
            }
        };
        let xsave = __cpuid_count(0xd, 0);
        let xcr0 = _xgetbv(0);
        println!(
            "CPU_INFO vendor={:08x}{:08x}{:08x} leaf1_ecx={:#x} leaf1_edx={:#x} leaf7_ebx={:#x} leaf7_ecx={:#x} leaf7_edx={:#x} xsave_ebx={:#x} xcr0={:#x} xstate={xstate:#x}",
            leaf0.ebx, leaf0.edx, leaf0.ecx, leaf1.ecx, leaf1.edx, leaf7.ebx, leaf7.ecx,
            leaf7.edx, xsave.ebx, xcr0
        );
    }
    #[cfg(not(target_arch = "x86_64"))]
    println!("CPU_INFO xstate={xstate:#x}");
}

// ---------------------------------------------------------------------------
// Child modes
// ---------------------------------------------------------------------------

#[test]
fn child_may_style() {
    if env::var_os(CHILD_ENV).is_none() {
        return;
    }
    reset_probe_stats();
    install_probe();

    let iters = env_usize(ITERS_ENV, 1);
    let pool_size = env_usize(POOL_ENV, MAY_POOL_SIZE);
    let worker_count = match env_usize(WORKERS_ENV, 0) {
        0 => default_workers(),
        n => n,
    };

    let mut pool: Vec<Generator<'static, (), u64>> = Vec::with_capacity(pool_size);
    for _ in 0..pool_size {
        pool.push(make_dummy());
    }

    let mut workers = Workers::spawn(worker_count);
    for iter in 0..iters {
        let mut g = pool.pop().unwrap_or_else(make_dummy);
        g.init_code(|| recurse(0));
        CURRENT_ITER.store(iter, Ordering::Relaxed);
        CURRENT_WORDS.store(MAY_STACK_WORDS, Ordering::Relaxed);
        write_progress(format_args!(
            "START iter={iter} words={MAY_STACK_WORDS:#x}\n"
        ));
        if let Err(err) = workers.run(g) {
            panic!("iteration {iter} failed: {err}");
        }
    }
    workers.shutdown();
    drop(pool);
    print_probe_stats("may_style");
    println!("OVERFLOW_OK mode=may_style iters={iters} pool={pool_size}");
}

#[test]
fn child_phase_sweep() {
    if env::var_os(CHILD_ENV).is_none() {
        return;
    }
    reset_probe_stats();
    install_probe();

    let phases = env_usize(SWEEP_ENV, 385);
    let worker_count = match env_usize(WORKERS_ENV, 0) {
        0 => default_workers(),
        n => n,
    };
    let mut workers = Workers::spawn(worker_count);

    // Each step adds one page of usable stack. The recursive call consumes
    // 0x1810 bytes (the 0x1808 frame plus the return address); with a
    // 4096-byte step, gcd(4096, 0x1810) = 16, so 385 steps visit every
    // 16-byte fault phase cycle.
    for k in 0..phases {
        let words = MAY_STACK_WORDS + k * (4096 / std::mem::size_of::<usize>());
        let mut g = Gn::<()>::new_opt(words, || recurse(0));
        g.set_local_data(std::ptr::dangling_mut::<u8>());
        CURRENT_ITER.store(k, Ordering::Relaxed);
        CURRENT_WORDS.store(words, Ordering::Relaxed);
        write_progress(format_args!("SWEEP k={k} words={words:#x}\n"));
        if let Err(err) = workers.run(g) {
            panic!("phase {k} failed: {err}");
        }
    }
    workers.shutdown();
    print_probe_stats("phase_sweep");
    println!("OVERFLOW_OK mode=phase_sweep phases={phases}");
}

// ---------------------------------------------------------------------------
// Parent tests
// ---------------------------------------------------------------------------

fn tail(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        s.to_string()
    } else {
        let skip = chars.len() - max_chars;
        format!(
            "... ({} chars omitted) ...\n{}",
            skip,
            chars[skip..].iter().collect::<String>()
        )
    }
}

fn status_description(code: Option<i32>) -> String {
    match code {
        Some(c) => format!("{c} ({:#x})", c as u32),
        None => "terminated by signal".to_string(),
    }
}

fn run_child(
    index: usize,
    child_test: &str,
    extra_env: &[(&str, &str)],
    expected_overflows: usize,
) {
    let exe = env::current_exe().expect("current test executable");
    let mut cmd = Command::new(&exe);
    cmd.args([child_test, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for &(key, value) in extra_env {
        cmd.env(key, value);
    }
    let output = cmd.output().expect("spawn child test process");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let message_count = stderr.matches(OVERFLOW_MSG).count();

    if !output.status.success() || message_count != expected_overflows {
        panic!(
            "child #{index} ({child_test}) failed\n\
             status: {} (success={})\n\
             overflow messages: {message_count} (expected {expected_overflows})\n\
             stdout:\n{}\n\
             stderr ({} bytes):\n{}",
            status_description(output.status.code()),
            output.status.success(),
            tail(&stdout, 4000),
            stderr.len(),
            tail(&stderr, 16000),
        );
    }
    for line in stdout.lines() {
        // The libtest harness prints "test <name> ... " without a newline
        // before running the test, so the marker may not be at line start.
        for marker in ["PROBE_STATS", "OVERFLOW_OK"] {
            if let Some(pos) = line.find(marker) {
                println!("child #{index} ({child_test}): {}", &line[pos..]);
            }
        }
    }
}

#[test]
fn may_style_overflow_children() {
    if env::var_os(CHILD_ENV).is_some() {
        return;
    }
    let children = env_usize(CHILDREN_ENV, 5);
    let iters = env_usize(ITERS_ENV, 1);
    let iters_s = iters.to_string();
    let pool = env_usize(POOL_ENV, MAY_POOL_SIZE);
    let pool_s = pool.to_string();
    let workers = env_usize(WORKERS_ENV, 0);
    let workers_s = workers.to_string();

    for i in 0..children {
        run_child(
            i,
            "child_may_style",
            &[
                (ITERS_ENV, &iters_s),
                (POOL_ENV, &pool_s),
                (WORKERS_ENV, &workers_s),
            ],
            iters,
        );
    }
}

#[test]
fn phase_sweep_overflow_child() {
    if env::var_os(CHILD_ENV).is_some() {
        return;
    }
    let phases = env_usize(SWEEP_ENV, 385);
    let phases_s = phases.to_string();
    let workers = env_usize(WORKERS_ENV, 0);
    let workers_s = workers.to_string();
    let children = env_usize(CHILDREN_ENV, 1);
    for i in 0..children {
        run_child(
            i,
            "child_phase_sweep",
            &[(SWEEP_ENV, &phases_s), (WORKERS_ENV, &workers_s)],
            phases,
        );
    }
}
