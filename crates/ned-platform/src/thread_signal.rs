// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Interrupt the core to arm Lua. `lua_sethook` walks call frames, so only the core itself
//! or a thread that has fully suspended it may call the routine.
//! The routine must be async-signal-safe. Use only atomics and `lua_sethook`.

use std::fmt;

/// Runs on the target or on the raising thread while the target is suspended. Must be async-signal-safe.
pub type Routine = fn(usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mechanism {
    Signal(i32),
    /// Mach suspension on macOS when neither `SIGUSR2` nor `SIGUSR1` is available.
    /// Windows uses suspension for cross-thread interrupts.
    Suspend,
}

impl fmt::Display for Mechanism {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Mechanism::Signal(signal) => imp::signal_name(signal, f),
            Mechanism::Suspend => f.write_str(imp::SUSPEND_NAME),
        }
    }
}

pub fn armed() -> Option<Mechanism> {
    imp::armed()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
#[error(
    "no thread signal is available on this platform; Lua cannot be interrupted, Rust operations still stop"
)]
pub struct Unavailable;

#[derive(Clone, Copy)]
pub struct ThreadSignal {
    target: &'static imp::Target,
}

impl fmt::Debug for ThreadSignal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThreadSignal")
            .field("mechanism", &self.mechanism())
            .finish_non_exhaustive()
    }
}

impl ThreadSignal {
    /// The first Unix registration selects a process-wide mechanism. Repeating the same
    /// registration on a thread reuses its target.
    pub fn current(routine: Routine, context: usize) -> Result<ThreadSignal, Unavailable> {
        imp::current(routine, context).map(|target| ThreadSignal { target })
    }

    pub fn mechanism(&self) -> Mechanism {
        self.target.mechanism()
    }

    /// The target must still be alive. Self-interrupts run immediately. Cross-thread signals
    /// are asynchronous. Suspension serializes raisers and can fail if reading the state fails.
    pub fn raise(&self) {
        self.target.raise();
    }
}

#[cfg(unix)]
#[allow(unsafe_code, reason = "signals and thread suspension")]
mod imp {
    use std::os::raw::c_int;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicPtr, Ordering};

    use super::{Mechanism, Routine, Unavailable};

    /// Leak targets because signal handlers and suspending threads may still read them.
    /// Changing the routine or context creates another target.
    pub(super) struct Target {
        thread: libc::pthread_t,
        #[cfg(target_os = "macos")]
        port: libc::mach_port_t,
        mechanism: Mechanism,
        routine: Routine,
        context: usize,
    }

    // SAFETY: the fields are plain values (a thread id, a port name, a function pointer and an integer);
    // `raise` only passes them to the kernel or calls the routine, which is written to run from any thread
    // while the target is stopped.
    unsafe impl Send for Target {}
    // SAFETY: as above; nothing is mutated after construction.
    unsafe impl Sync for Target {}

    thread_local! {
        /// The calling thread's target, read by the signal handler on this thread. Const-initialized and
        /// without a destructor, so reading it from a handler is a plain thread-local load.
        static TARGET: AtomicPtr<Target> = const { AtomicPtr::new(std::ptr::null_mut()) };
    }

    impl Target {
        pub(super) fn mechanism(&self) -> Mechanism {
            self.mechanism
        }

        pub(super) fn raise(&self) {
            // SAFETY: `pthread_self` has no preconditions; `pthread_equal` only compares two thread ids.
            if unsafe { libc::pthread_equal(libc::pthread_self(), self.thread) } != 0 {
                // Suspending the calling thread would stop it for good.
                (self.routine)(self.context);
                return;
            }
            match self.mechanism {
                Mechanism::Signal(signal) => {
                    // SAFETY: `thread` is a live thread of this process: the target thread registered
                    // itself and only raises while it runs (the core is busy). A failure (the thread is
                    // gone) only means there is nothing left to interrupt.
                    unsafe { libc::pthread_kill(self.thread, signal) };
                }
                Mechanism::Suspend => self.while_suspended(),
            }
        }

        #[cfg(target_os = "macos")]
        fn while_suspended(&self) {
            mach::while_suspended(self.port, || (self.routine)(self.context));
        }

        #[cfg(not(target_os = "macos"))]
        fn while_suspended(&self) {
            // Suspension is chosen only on macOS.
        }
    }

    static MECHANISM: OnceLock<Option<Mechanism>> = OnceLock::new();

    pub(super) fn armed() -> Option<Mechanism> {
        MECHANISM.get().copied().flatten()
    }

    pub(super) const SUSPEND_NAME: &str = "Mach thread suspension";

    pub(super) fn signal_name(signal: c_int, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        #[cfg(target_os = "linux")]
        if (libc::SIGRTMIN()..=libc::SIGRTMAX()).contains(&signal) {
            return write!(f, "SIGRTMIN+{}", signal - libc::SIGRTMIN());
        }
        match signal {
            libc::SIGUSR1 => f.write_str("SIGUSR1"),
            libc::SIGUSR2 => f.write_str("SIGUSR2"),
            other => write!(f, "signal {other}"),
        }
    }

    pub(super) fn current(routine: Routine, context: usize) -> Result<&'static Target, Unavailable> {
        let mechanism = (*MECHANISM.get_or_init(choose)).ok_or(Unavailable)?;
        let existing = TARGET.with(|t| t.load(Ordering::Acquire));
        // SAFETY: a non-null pointer in `TARGET` is a leaked `Target` (below), valid forever.
        if let Some(target) = unsafe { existing.as_ref() }
            && std::ptr::fn_addr_eq(target.routine, routine)
            && target.context == context
        {
            return Ok(target);
        }
        let target: &'static Target = Box::leak(Box::new(Target {
            // SAFETY: `pthread_self` has no preconditions.
            thread: unsafe { libc::pthread_self() },
            #[cfg(target_os = "macos")]
            // SAFETY: the calling thread is alive; the port name stays valid as long as it is.
            port: unsafe { libc::pthread_mach_thread_np(libc::pthread_self()) },
            mechanism,
            routine,
            context,
        }));
        TARGET.with(|t| t.store(std::ptr::from_ref(target).cast_mut(), Ordering::Release));
        Ok(target)
    }

    extern "C" fn on_signal(_signal: c_int) {
        let saved = errno::get();
        let target = TARGET.with(|t| t.load(Ordering::Acquire));
        // SAFETY: a non-null pointer in `TARGET` is a leaked `Target`.
        if let Some(target) = unsafe { target.as_ref() } {
            (target.routine)(target.context);
        }
        errno::set(saved);
    }

    /// Preserve installed handlers and signals the parent left ignored.
    fn is_default(signal: c_int) -> bool {
        // SAFETY: an all-zero `sigaction` is a valid output buffer; a null `act` only queries.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            libc::sigaction(signal, std::ptr::null(), &raw mut old) == 0 && old.sa_sigaction == libc::SIG_DFL
        }
    }

    /// `SA_RESTART` lets the core resume restartable system calls after the handler runs.
    fn install(signal: c_int) -> bool {
        // SAFETY: `act` is fully initialized: zeroed, an empty mask, the handler and the flags.
        unsafe {
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = on_signal as extern "C" fn(c_int) as libc::sighandler_t;
            act.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&raw mut act.sa_mask);
            libc::sigaction(signal, &raw const act, std::ptr::null_mut()) == 0
        }
    }

    #[cfg(target_os = "linux")]
    fn choose() -> Option<Mechanism> {
        (libc::SIGRTMIN()..=libc::SIGRTMAX())
            .find(|&signal| is_default(signal) && install(signal))
            .map(Mechanism::Signal)
    }

    #[cfg(target_os = "macos")]
    fn choose() -> Option<Mechanism> {
        let signal = [libc::SIGUSR2, libc::SIGUSR1]
            .into_iter()
            .find(|&signal| is_default(signal) && install(signal));
        Some(signal.map_or(Mechanism::Suspend, Mechanism::Signal))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn choose() -> Option<Mechanism> {
        [libc::SIGUSR2, libc::SIGUSR1]
            .into_iter()
            .find(|&signal| is_default(signal) && install(signal))
            .map(Mechanism::Signal)
    }

    /// `errno`, which a handler must leave as it found it.
    mod errno {
        use std::os::raw::c_int;

        #[cfg(any(target_os = "linux", target_os = "android"))]
        fn location() -> *mut c_int {
            // SAFETY: no preconditions; returns the calling thread's `errno`.
            unsafe { libc::__errno_location() }
        }

        #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
        fn location() -> *mut c_int {
            // SAFETY: no preconditions; returns the calling thread's `errno`.
            unsafe { libc::__error() }
        }

        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd"
        )))]
        fn location() -> *mut c_int {
            std::ptr::null_mut()
        }

        pub(super) fn get() -> c_int {
            let at = location();
            // SAFETY: a non-null location is the calling thread's `errno`.
            if at.is_null() { 0 } else { unsafe { *at } }
        }

        pub(super) fn set(value: c_int) {
            let at = location();
            if !at.is_null() {
                // SAFETY: as in `get`.
                unsafe { *at = value };
            }
        }
    }

    #[cfg(target_os = "macos")]
    mod mach {
        use std::os::raw::c_int;
        use std::sync::{Mutex, PoisonError};

        const KERN_SUCCESS: libc::kern_return_t = 0;

        /// Any valid state flavor makes `thread_get_state` wait for suspension to complete.
        #[cfg(target_arch = "aarch64")]
        const STATE_FLAVOR: c_int = 6; // ARM_THREAD_STATE64
        #[cfg(target_arch = "x86_64")]
        const STATE_FLAVOR: c_int = 4; // x86_THREAD_STATE64
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        const STATE_FLAVOR: c_int = 1; // THREAD_STATE_FLAVOR_LIST

        /// Words of thread state: more than any flavor above needs.
        const STATE_WORDS: usize = 256;

        unsafe extern "C" {
            fn thread_suspend(target: libc::mach_port_t) -> libc::kern_return_t;
            fn thread_resume(target: libc::mach_port_t) -> libc::kern_return_t;
            fn thread_get_state(
                target: libc::mach_port_t,
                flavor: c_int,
                state: *mut libc::natural_t,
                count: *mut libc::mach_msg_type_number_t,
            ) -> libc::kern_return_t;
        }

        /// The UI and watchdog must never arm the same interpreter concurrently.
        static RAISING: Mutex<()> = Mutex::new(());

        pub(super) fn while_suspended(port: libc::mach_port_t, f: impl FnOnce()) {
            let _one = RAISING.lock().unwrap_or_else(PoisonError::into_inner);
            // SAFETY: `port` names a thread of this process (the target registered itself).
            if unsafe { thread_suspend(port) } != KERN_SUCCESS {
                return;
            }
            let mut state = [0 as libc::natural_t; STATE_WORDS];
            let mut count = STATE_WORDS as libc::mach_msg_type_number_t;
            // SAFETY: `state` holds `count` words; the call only writes the thread's registers there.
            let stopped = unsafe { thread_get_state(port, STATE_FLAVOR, state.as_mut_ptr(), &raw mut count) };
            if stopped == KERN_SUCCESS {
                f();
            }
            // SAFETY: resumes the suspension taken above.
            unsafe { thread_resume(port) };
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code, reason = "thread suspension")]
mod imp {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
    use std::sync::{Mutex, PoisonError};

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, GetThreadContext};
    use windows_sys::Win32::System::Threading::{
        GetCurrentThreadId, OpenThread, ResumeThread, SuspendThread, THREAD_GET_CONTEXT,
        THREAD_SUSPEND_RESUME,
    };

    use super::{Mechanism, Routine, Unavailable};

    /// The registers `GetThreadContext` reads: the control ones, the fewest that make it wait.
    #[cfg(target_arch = "x86_64")]
    const CONTEXT_FLAGS: u32 = windows_sys::Win32::System::Diagnostics::Debug::CONTEXT_CONTROL_AMD64;
    #[cfg(target_arch = "aarch64")]
    const CONTEXT_FLAGS: u32 = windows_sys::Win32::System::Diagnostics::Debug::CONTEXT_CONTROL_ARM64;
    #[cfg(target_arch = "x86")]
    const CONTEXT_FLAGS: u32 = windows_sys::Win32::System::Diagnostics::Debug::CONTEXT_CONTROL_X86;

    static ARMED: AtomicBool = AtomicBool::new(false);

    pub(super) const SUSPEND_NAME: &str = "Windows thread suspension";

    pub(super) fn armed() -> Option<Mechanism> {
        ARMED.load(Ordering::Acquire).then_some(Mechanism::Suspend)
    }

    pub(super) fn signal_name(signal: i32, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "signal {signal}")
    }

    /// `CONTEXT` as GetThreadContext wants it: 16-byte aligned.
    #[repr(C, align(16))]
    struct Aligned(CONTEXT);

    /// Leak targets because a raiser may still read them. Changing the routine or context creates another.
    pub(super) struct Target {
        thread: OwnedHandle,
        id: u32,
        routine: Routine,
        context: usize,
    }

    thread_local! {
        static TARGET: AtomicPtr<Target> = const { AtomicPtr::new(std::ptr::null_mut()) };
    }

    /// The UI and watchdog must never arm the same interpreter concurrently.
    static RAISING: Mutex<()> = Mutex::new(());

    impl Target {
        pub(super) fn mechanism(&self) -> Mechanism {
            Mechanism::Suspend
        }

        pub(super) fn raise(&self) {
            // SAFETY: GetCurrentThreadId has no preconditions.
            if unsafe { GetCurrentThreadId() } == self.id {
                // Between two of its own instructions already; suspending itself would stop it for good.
                (self.routine)(self.context);
                return;
            }
            let _one = RAISING.lock().unwrap_or_else(PoisonError::into_inner);
            let thread: HANDLE = self.thread.as_raw_handle();
            // SAFETY: `thread` is this target's handle, opened with THREAD_SUSPEND_RESUME; a failure (the
            // thread is gone) only means there is nothing left to interrupt.
            if unsafe { SuspendThread(thread) } == u32::MAX {
                return;
            }
            // SAFETY: an all-zero CONTEXT is a valid output buffer once its flags are set.
            let mut registers: Aligned = unsafe { std::mem::zeroed() };
            registers.0.ContextFlags = CONTEXT_FLAGS;
            // `SuspendThread` only requests suspension. `GetThreadContext` waits for it to complete.
            // SAFETY: the handle has THREAD_GET_CONTEXT; `registers` is aligned and its flags are set.
            if unsafe { GetThreadContext(thread, &raw mut registers.0) } != 0 {
                (self.routine)(self.context);
            }
            // SAFETY: resumes the suspension taken above.
            unsafe { ResumeThread(thread) };
        }
    }

    pub(super) fn current(routine: Routine, context: usize) -> Result<&'static Target, Unavailable> {
        let existing = TARGET.with(|t| t.load(Ordering::Acquire));
        // SAFETY: a non-null pointer in `TARGET` is a leaked `Target` (below), valid forever.
        if let Some(target) = unsafe { existing.as_ref() }
            && std::ptr::fn_addr_eq(target.routine, routine)
            && target.context == context
        {
            return Ok(target);
        }
        // SAFETY: GetCurrentThreadId has no preconditions.
        let id = unsafe { GetCurrentThreadId() };
        // SAFETY: OpenThread has no preconditions; a null handle is an error.
        let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT, 0, id) };
        if thread.is_null() {
            return Err(Unavailable);
        }
        let target: &'static Target = Box::leak(Box::new(Target {
            // SAFETY: a non-null handle from OpenThread is ours.
            thread: unsafe { OwnedHandle::from_raw_handle(thread) },
            id,
            routine,
            context,
        }));
        TARGET.with(|t| t.store(std::ptr::from_ref(target).cast_mut(), Ordering::Release));
        ARMED.store(true, Ordering::Release);
        Ok(target)
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use super::{Mechanism, Routine, Unavailable};

    pub(super) enum Target {}

    impl Target {
        pub(super) fn mechanism(&self) -> Mechanism {
            match *self {}
        }

        pub(super) fn raise(&self) {
            match *self {}
        }
    }

    pub(super) fn current(_routine: Routine, _context: usize) -> Result<&'static Target, Unavailable> {
        Err(Unavailable)
    }

    pub(super) fn armed() -> Option<Mechanism> {
        None
    }

    pub(super) const SUSPEND_NAME: &str = "thread suspension";

    pub(super) fn signal_name(signal: i32, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "signal {signal}")
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use super::*;

    const CHILD: &str = "NED_THREAD_SIGNAL_CHILD";

    const RAISES: usize = 200;

    #[cfg(target_os = "linux")]
    fn cases() -> Vec<(Vec<libc::c_int>, &'static str)> {
        vec![(vec![], "SIGRTMIN+0"), (vec![libc::SIGRTMIN()], "SIGRTMIN+1")]
    }

    #[cfg(target_os = "macos")]
    fn cases() -> Vec<(Vec<libc::c_int>, &'static str)> {
        vec![
            (vec![], "SIGUSR2"),
            (vec![libc::SIGUSR2], "SIGUSR1"),
            (vec![libc::SIGUSR2, libc::SIGUSR1], "Mach thread suspension"),
        ]
    }

    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    fn cases() -> Vec<(Vec<libc::c_int>, &'static str)> {
        vec![(vec![], "SIGUSR2"), (vec![libc::SIGUSR2], "SIGUSR1")]
    }

    #[cfg(windows)]
    fn cases() -> Vec<(Vec<i32>, &'static str)> {
        vec![(vec![], "Windows thread suspension")]
    }

    /// Each case needs a fresh process so the ignored signals precede mechanism selection.
    #[test]
    #[allow(
        unsafe_code,
        reason = "signal(2) in the child before it runs the test program"
    )]
    fn the_mechanism_armed_follows_the_signals_taken_and_reaches_a_busy_thread() {
        #[cfg(unix)]
        use std::os::unix::process::CommandExt;

        let program = std::env::current_exe().expect("the test program's path");
        for (taken, expected) in cases() {
            let mut child = std::process::Command::new(&program);
            child
                .args([
                    "--exact",
                    "thread_signal::tests::a_child_arms_and_reports_its_mechanism",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, "1");
            #[cfg(unix)]
            let ignored = taken.clone();
            // SAFETY: signal(2) is async-signal-safe and touches no memory of the parent's.
            #[cfg(unix)]
            unsafe {
                child.pre_exec(move || {
                    for &signal in &ignored {
                        libc::signal(signal, libc::SIG_IGN);
                    }
                    Ok(())
                });
            }
            let output = child.output().expect("the child runs");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success(),
                "{taken:?} taken: {stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                stdout.contains(&format!("armed: {expected}\n")),
                "{taken:?} taken, {expected} expected: {stdout}"
            );
        }
    }

    #[test]
    fn a_child_arms_and_reports_its_mechanism() {
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        fn count(_context: usize) {
            RUNS.fetch_add(1, Ordering::SeqCst);
        }
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let cores = std::thread::available_parallelism().map_or(2, usize::from);
        let load: Vec<_> = (0..cores)
            .map(|_| {
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        std::hint::spin_loop();
                    }
                })
            })
            .collect();
        let (tx, rx) = std::sync::mpsc::channel();
        let spinning = Arc::clone(&stop);
        let target = std::thread::spawn(move || {
            tx.send(ThreadSignal::current(count, 0).expect("unix and windows have a mechanism"))
                .expect("the test waits");
            let mut turns = 0_u64;
            while !spinning.load(Ordering::Relaxed) {
                turns = std::hint::black_box(turns.wrapping_add(1));
            }
        });
        let signal = rx.recv().expect("the target registered");
        assert_eq!(armed(), Some(signal.mechanism()));
        for round in 1..=RAISES {
            signal.raise();
            let started = Instant::now();
            while RUNS.load(Ordering::SeqCst) < round {
                assert!(
                    started.elapsed() < Duration::from_secs(5),
                    "raise {round} never ran ({})",
                    signal.mechanism()
                );
                std::thread::yield_now();
            }
        }
        stop.store(true, Ordering::SeqCst);
        for thread in load {
            thread.join().expect("ends");
        }
        target.join().expect("ends");
        assert_eq!(RUNS.load(Ordering::SeqCst), RAISES, "one routine per raise");
        println!("armed: {}", signal.mechanism());
    }
}
