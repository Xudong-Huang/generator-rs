use crate::rt::{guard, ContextStack, FaultRegs};

use crate::yield_::yield_now;
use libc::{sigaction, sighandler_t, SA_ONSTACK, SA_SIGINFO, SIGBUS, SIGSEGV};
use std::cell::UnsafeCell;
use std::mem::{self, MaybeUninit};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Once;

struct SavedAction {
    ready: AtomicBool,
    action: UnsafeCell<MaybeUninit<sigaction>>,
}

// SAFETY: `action` is written at most once during `init()` before `ready` is
// stored with `Ordering::Release`, and only read after `ready.load(Ordering::Acquire)`
// observes `true`.
unsafe impl Sync for SavedAction {}

impl SavedAction {
    const fn new() -> Self {
        Self {
            ready: AtomicBool::new(false),
            action: UnsafeCell::new(MaybeUninit::uninit()),
        }
    }
}

static OLD_SIGSEGV: SavedAction = SavedAction::new();
static OLD_SIGBUS: SavedAction = SavedAction::new();

/// Whether [`fault_regs`] can read the faulting registers on this target.
#[cfg(test)]
pub(crate) const FAULT_REGS_SUPPORTED: bool = cfg_select! {
    all(
        target_arch = "x86_64",
        any(target_os = "linux", target_os = "android")
    ) => true,
    all(target_arch = "x86_64", target_os = "macos") => true,
    all(
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "android")
    ) => true,
    all(target_arch = "aarch64", target_os = "macos") => true,
    all(
        target_arch = "x86",
        any(target_os = "linux", target_os = "android"),
        not(target_env = "musl")
    ) => true,
    all(target_arch = "arm", any(target_os = "linux", target_os = "android")) => true,
    all(target_arch = "riscv64", target_os = "linux") => true,
    all(target_arch = "loongarch64", target_os = "linux") => true,
    _ => false,
};

/// Read the registers saved in the signal context at the faulting
/// instruction.
///
/// Runs inside the signal handler, so it must not allocate or take locks: it
/// only reads the context the kernel passed to the handler. Returns zeros on
/// targets whose context layout is not handled here.
unsafe fn fault_regs(ctx: *mut libc::c_void) -> FaultRegs {
    if ctx.is_null() {
        return FaultRegs::default();
    }

    cfg_select! {
        all(
            target_arch = "x86_64",
            any(target_os = "linux", target_os = "android")
        ) => {
            let uc = &*(ctx as *const libc::ucontext_t);
            let gregs = &uc.uc_mcontext.gregs;
            FaultRegs {
                pc: gregs[libc::REG_RIP as usize] as usize,
                sp: gregs[libc::REG_RSP as usize] as usize,
                fp: gregs[libc::REG_RBP as usize] as usize,
            }
        }
        all(target_arch = "x86_64", target_os = "macos") => {
            let uc = &*(ctx as *const libc::ucontext_t);
            let mc = uc.uc_mcontext;
            if mc.is_null() {
                FaultRegs::default()
            } else {
                let ss = &(*mc).__ss;
                FaultRegs {
                    pc: ss.__rip as usize,
                    sp: ss.__rsp as usize,
                    fp: ss.__rbp as usize,
                }
            }
        }
        all(
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ) => {
            let uc = &*(ctx as *const libc::ucontext_t);
            let mc = &uc.uc_mcontext;
            FaultRegs {
                pc: mc.pc as usize,
                sp: mc.sp as usize,
                fp: mc.regs[29] as usize,
            }
        }
        all(target_arch = "aarch64", target_os = "macos") => {
            let uc = &*(ctx as *const libc::ucontext_t);
            let mc = uc.uc_mcontext;
            if mc.is_null() {
                FaultRegs::default()
            } else {
                let ss = &(*mc).__ss;
                FaultRegs {
                    pc: ss.__pc as usize,
                    sp: ss.__sp as usize,
                    fp: ss.__fp as usize,
                }
            }
        }
        all(
            target_arch = "x86",
            any(target_os = "linux", target_os = "android"),
            not(target_env = "musl")
        ) => {
            let uc = &*(ctx as *const libc::ucontext_t);
            let gregs = &uc.uc_mcontext.gregs;
            FaultRegs {
                pc: gregs[libc::REG_EIP as usize] as u32 as usize,
                sp: gregs[libc::REG_ESP as usize] as u32 as usize,
                fp: gregs[libc::REG_EBP as usize] as u32 as usize,
            }
        }
        all(target_arch = "arm", any(target_os = "linux", target_os = "android")) => {
            let uc = &*(ctx as *const libc::ucontext_t);
            let mc = &uc.uc_mcontext;
            FaultRegs {
                // Thumb return addresses carry bit 0 as the instruction-set
                // selector; clear it so the address resolves.
                pc: (mc.arm_pc as usize) & !1,
                sp: mc.arm_sp as usize,
                fp: mc.arm_fp as usize,
            }
        }
        all(target_arch = "riscv64", target_os = "linux") => {
            let uc = &*(ctx as *const libc::ucontext_t);
            let gregs = &uc.uc_mcontext.__gregs;
            FaultRegs {
                pc: gregs[0] as usize,
                sp: gregs[2] as usize,
                fp: gregs[8] as usize,
            }
        }
        all(target_arch = "loongarch64", target_os = "linux") => {
            let uc = &*(ctx as *const libc::ucontext_t);
            let mc = &uc.uc_mcontext;
            FaultRegs {
                pc: mc.__pc as usize,
                sp: mc.__gregs[3] as usize,
                fp: mc.__gregs[22] as usize,
            }
        }
        _ => FaultRegs::default(),
    }
}

/// Write `msg` to stderr without allocating or taking any lock.
///
/// This runs inside the signal handler, where the fault may have been raised
/// inside malloc or the dynamic loader with their locks still held, so only
/// async-signal-safe calls are allowed: `write` is safe, `eprintln!` is not
/// (it crashes inside the handler on android x86_64).
unsafe fn write_stderr(msg: &[u8]) {
    libc::write(
        libc::STDERR_FILENO,
        msg.as_ptr() as *const libc::c_void,
        msg.len(),
    );
}

// Signal handler for the SIGSEGV and SIGBUS handlers. We've got guard pages
// (unmapped pages) at the end of every thread's stack, so if a thread ends
// up running into the guard page it'll trigger this handler. We want to
// detect these cases and print out a helpful error saying that the stack
// has overflowed. All other signals, however, should go back to what they
// were originally supposed to do.
//
// If this is not a stack overflow, the handler un-registers itself and
// then returns (to allow the original signal to be delivered again).
// Returning from this kind of signal handler is technically not defined
// to work when reading the POSIX spec strictly, but in practice it turns
// out many large systems and all implementations allow returning from a
// signal handler to work. For a more detailed explanation see the
// comments on https://github.com/rust-lang/rust/issues/26458.
//
// A pointer to the exception context is passed as the third argument. This
// context is usually compatible with libc::ucontext_t, which `fault_regs`
// reads on architectures whose layout is handled. Some architectures (like
// powerpc64) do not expose a usable ucontext_t in libc, so the parameter
// itself is a generic pointer.
// see: https://github.com/rust-lang/libc/pull/3986 / https://github.com/rust-lang/libc/issues/3964
unsafe extern "C" fn signal_handler(
    signum: libc::c_int,
    info: *mut libc::siginfo_t,
    ctx: *mut libc::c_void,
) {
    let addr = (*info).si_addr() as usize;
    let stack_guard = guard::current();

    if !stack_guard.contains(&addr) {
        // Restore the prior disposition recorded before this handler was
        // installed. Do this before anything else: if the report below blocks,
        // the fault must still be re-delivered to the saved handler rather
        // than back into this one.
        let (saved, msg): (Option<&SavedAction>, &[u8]) = match signum {
            SIGSEGV => (
                Some(&OLD_SIGSEGV),
                b"\nSIGSEGV outside the coroutine stack\n",
            ),
            SIGBUS => (Some(&OLD_SIGBUS), b"\nSIGBUS outside the coroutine stack\n"),
            _ => (None, b"\nsignal outside the coroutine stack\n"),
        };
        if let Some(saved) = saved {
            if saved.ready.load(Ordering::Acquire) {
                sigaction(signum, (*saved.action.get()).as_ptr(), null_mut());
            }
        }

        // The signal is re-delivered when the handler returns and then follows
        // the restored disposition: with the default action the process
        // terminates and can dump a core.
        write_stderr(msg);

        // we are unable to handle this
        return;
    }

    write_stderr(b"\ncoroutine has overflowed its stack\n");

    let context = ContextStack::current().top();
    // An overflow that was already reported for this stack can only come from
    // the trampoline below: do not send it there a second time.
    #[cfg(target_os = "macos")]
    let first_overflow = !context.overflowed;
    // Only record the overflow here: this is a signal handler running on the
    // faulting thread, which may hold the allocator lock, so it must not
    // allocate. `resume_gen` builds `Error::StackErr` and prints the backtrace
    // after switching back to the parent stack.
    //
    // Read the faulting registers before the macOS trampoline path below
    // rewrites the context. A second signal for an already overflowed stack
    // comes from the trampoline itself, so keep the original faulting context.
    if !context.overflowed {
        context.overflow_regs = fault_regs(ctx);
        context.overflowed = true;
    }

    #[cfg(target_os = "macos")]
    if first_overflow && return_to_trampoline(ctx, &stack_guard) {
        return;
    }

    let mut sigset: libc::sigset_t = mem::zeroed();
    libc::sigemptyset(&mut sigset);
    libc::sigaddset(&mut sigset, signum);
    libc::sigprocmask(libc::SIG_UNBLOCK, &sigset, null_mut());

    yield_now();

    std::process::abort();
}

/// How much of the overflowed stack the trampoline may use, at most.
#[cfg(target_os = "macos")]
const TRAMPOLINE_STACK_SIZE: usize = 16 * 1024;

/// Make the signal handler return into [`overflow_trampoline`] instead of
/// yielding out of the generator from inside the handler.
///
/// The handler runs on the thread's alternate signal stack (`SA_ONSTACK`).
/// macOS records that in a per-thread flag which is only cleared when the
/// handler returns. Leaving the handler by switching context keeps the flag
/// set, and the next signal on that thread is then delivered on whatever
/// stack is current. For a second stack overflow that is the exhausted
/// generator stack: the signal frame cannot be written and the process is
/// killed with `SIGILL`.
///
/// So the handler returns normally, with the interrupted context rewritten
/// to continue in the trampoline. The trampoline runs on the lower part of
/// the overflowed stack, whose frames are abandoned anyway; the generator's
/// own state sits at the top of the stack and is not touched.
///
/// Returns `false`, changing nothing, if the context cannot be rewritten.
#[cfg(target_os = "macos")]
unsafe fn return_to_trampoline(ctx: *mut libc::c_void, stack_guard: &guard::Guard) -> bool {
    let ucontext = ctx as *mut libc::ucontext_t;
    if ucontext.is_null() || (*ucontext).uc_mcontext.is_null() {
        return false;
    }

    // `stack_guard` is the guard page followed by the usable stack
    let bottom = stack_guard.start + crate::stack::sys::page_size();
    let size = stack_guard.end.saturating_sub(bottom);
    let top = (bottom + (size / 2).min(TRAMPOLINE_STACK_SIZE)) & !0xf;

    let state = &mut (*(*ucontext).uc_mcontext).__ss;

    #[cfg(target_arch = "aarch64")]
    {
        state.__sp = top as u64;
        state.__pc = overflow_trampoline as *const () as usize as u64;
        state.__fp = 0;
        state.__lr = 0;
    }

    #[cfg(target_arch = "x86_64")]
    {
        // Like a freshly called function, enter the trampoline with rsp at
        // 8 mod 16 so its prologue restores the SysV ABI alignment. Leave a
        // zero word where a return address would be so stack walks stop there.
        let word = std::mem::size_of::<usize>();
        if top < bottom + 2 * word {
            return false;
        }
        let sp = top - word;
        std::ptr::write(sp as *mut usize, 0);
        state.__rsp = sp as u64;
        state.__rip = overflow_trampoline as *const () as usize as u64;
        state.__rbp = 0;
    }

    true
}

/// Where a generator that overflowed its stack continues after the signal
/// handler has returned: yield to the parent and never come back.
#[cfg(target_os = "macos")]
extern "C" fn overflow_trampoline() -> ! {
    yield_now();

    std::process::abort();
}

#[cold]
unsafe fn install_signal_handler(saved: &SavedAction, signal: libc::c_int, action: &sigaction) {
    // Query and publish the previous disposition before installing our handler,
    // keeping `sigaction` in `MaybeUninit` so partially initialized C fields
    // (such as unused words in `sigset_t`) are never materialized as a Rust value.
    // Only install our handler if querying succeeded so `signal_handler` always
    // has a saved disposition to restore. Callers modifying process-wide signal
    // dispositions must serialize those changes with generator initialization.
    if sigaction(signal, null(), (*saved.action.get()).as_mut_ptr()) == 0 {
        saved.ready.store(true, Ordering::Release);
        let _ = sigaction(signal, action, null_mut());
    }
}

#[cold]
unsafe fn init() {
    let mut action: sigaction = mem::zeroed();

    action.sa_flags = SA_SIGINFO | SA_ONSTACK;
    action.sa_sigaction = signal_handler as *const () as sighandler_t;

    for (saved, signal) in [(&OLD_SIGSEGV, SIGSEGV), (&OLD_SIGBUS, SIGBUS)] {
        install_signal_handler(saved, signal, &action);
    }
}

pub fn init_once() {
    static INIT_ONCE: Once = Once::new();

    INIT_ONCE.call_once(|| unsafe {
        init();
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RestoreSignal {
        signal: libc::c_int,
        prev: MaybeUninit<sigaction>,
    }

    impl RestoreSignal {
        unsafe fn capture(signal: libc::c_int) -> Self {
            let mut prev = MaybeUninit::uninit();
            assert_eq!(sigaction(signal, null(), prev.as_mut_ptr()), 0);
            Self { signal, prev }
        }
    }

    impl Drop for RestoreSignal {
        fn drop(&mut self) {
            unsafe {
                let _ = sigaction(self.signal, self.prev.as_ptr(), null_mut());
            }
        }
    }

    #[test]
    fn preserves_distinct_saved_dispositions() {
        assert_ne!(libc::SIG_DFL, libc::SIG_IGN);
        unsafe {
            let _restore_usr1 = RestoreSignal::capture(libc::SIGUSR1);
            let _restore_usr2 = RestoreSignal::capture(libc::SIGUSR2);

            let mut dfl_act: sigaction = mem::zeroed();
            dfl_act.sa_sigaction = libc::SIG_DFL;
            assert_eq!(sigaction(libc::SIGUSR1, &dfl_act, null_mut()), 0);

            let mut ign_act: sigaction = mem::zeroed();
            ign_act.sa_sigaction = libc::SIG_IGN;
            assert_eq!(sigaction(libc::SIGUSR2, &ign_act, null_mut()), 0);

            let mut replacement: sigaction = mem::zeroed();
            replacement.sa_flags = SA_SIGINFO | SA_ONSTACK;
            replacement.sa_sigaction = signal_handler as *const () as sighandler_t;

            let saved_first = SavedAction::new();
            let saved_second = SavedAction::new();
            let saved_invalid = SavedAction::new();

            install_signal_handler(&saved_first, libc::SIGUSR1, &replacement);
            install_signal_handler(&saved_second, libc::SIGUSR2, &replacement);
            install_signal_handler(&saved_invalid, -1, &replacement);

            assert!(saved_first.ready.load(Ordering::Acquire));
            assert!(saved_second.ready.load(Ordering::Acquire));
            assert!(!saved_invalid.ready.load(Ordering::Acquire));
            assert_eq!(
                (*(*saved_first.action.get()).as_ptr()).sa_sigaction,
                libc::SIG_DFL
            );
            assert_eq!(
                (*(*saved_second.action.get()).as_ptr()).sa_sigaction,
                libc::SIG_IGN
            );
        }
    }

    #[test]
    fn init_once_saves_sigsegv_and_sigbus_dispositions() {
        init_once();
        assert!(OLD_SIGSEGV.ready.load(Ordering::Acquire));
        assert!(OLD_SIGBUS.ready.load(Ordering::Acquire));
    }
}
