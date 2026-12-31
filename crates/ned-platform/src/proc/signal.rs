// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Signal whole jobs. The first termination request lets ned flush and hand off the clipboard.
//! A repeat ends ned immediately even if shutdown has stalled.

use std::io;

use super::Pid;

#[cfg(unix)]
pub fn signal_message(signal: i32) -> String {
    let name = match signal {
        libc::SIGHUP => "hangup",
        libc::SIGINT => "interrupt",
        libc::SIGQUIT => "quit",
        libc::SIGILL => "illegal instruction",
        libc::SIGTRAP => "trace/breakpoint trap",
        libc::SIGABRT => "aborted",
        libc::SIGBUS => "bus error",
        libc::SIGFPE => "floating point exception",
        libc::SIGKILL => "killed",
        libc::SIGUSR1 => "user defined signal 1",
        libc::SIGSEGV => "segmentation fault",
        libc::SIGUSR2 => "user defined signal 2",
        libc::SIGPIPE => "broken pipe",
        libc::SIGALRM => "alarm clock",
        libc::SIGTERM => "terminated",
        #[cfg(target_os = "linux")]
        libc::SIGSTKFLT => "stack fault",
        libc::SIGCHLD => "child exited",
        libc::SIGCONT => "continued",
        libc::SIGSTOP => "stopped (signal)",
        libc::SIGTSTP => "stopped",
        libc::SIGTTIN => "stopped (tty input)",
        libc::SIGTTOU => "stopped (tty output)",
        libc::SIGURG => "urgent I/O condition",
        libc::SIGXCPU => "CPU time limit exceeded",
        libc::SIGXFSZ => "file size limit exceeded",
        libc::SIGVTALRM => "virtual timer expired",
        libc::SIGPROF => "profiling timer expired",
        libc::SIGWINCH => "window changed",
        libc::SIGIO => "I/O possible",
        #[cfg(target_os = "linux")]
        libc::SIGPWR => "power failure",
        libc::SIGSYS => "bad system call",
        #[cfg(target_os = "macos")]
        libc::SIGEMT => "EMT trap",
        #[cfg(target_os = "macos")]
        libc::SIGINFO => "information request",
        #[cfg(target_os = "linux")]
        n if (libc::SIGRTMIN()..=libc::SIGRTMAX()).contains(&n) => {
            return format!("real-time signal {}", signal - libc::SIGRTMIN());
        }
        _ => return format!("unknown signal {signal}"),
    };
    name.to_owned()
}

/// These are conventional Unix signal numbers for Windows job reports.
#[cfg(windows)]
pub fn signal_message(signal: i32) -> String {
    match signal {
        1 => "hangup",
        2 => "interrupt",
        9 => "killed",
        11 => "segmentation fault",
        15 => "terminated",
        _ => return format!("unknown signal {signal}"),
    }
    .to_owned()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GroupSignal {
    Interrupt,
    /// On Windows end the terminal shell first so it cannot start another command during hang-up.
    HangUp,
    /// On Windows this kills the job immediately, just like `Kill`.
    Terminate,
    Kill,
}

impl GroupSignal {
    /// Skip the escalation delay when both signals have the same effect.
    pub fn same_act(self, then: GroupSignal) -> bool {
        imp::TERMINATE_IS_KILL
            && matches!(
                (self, then),
                (GroupSignal::Terminate, GroupSignal::Kill) | (GroupSignal::Kill, GroupSignal::Terminate)
            )
    }
}

/// A Windows Job Object may hold just the leader. An unregistered process is its own group.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Group(imp::Group);

fn possibly_alive(probe: io::Result<()>) -> bool {
    !matches!(probe, Err(err) if err.kind() == io::ErrorKind::NotFound)
}

impl Group {
    pub fn led_by(leader: Pid) -> io::Result<Group> {
        imp::Group::led_by(leader).map(Group)
    }

    pub(crate) fn of_child(pid: Pid) -> Group {
        Group(imp::Group::of_child(pid))
    }

    pub fn id(&self) -> Pid {
        self.0.id()
    }

    /// `NotFound` means the group is gone. Windows may not support interrupts or hang-ups.
    pub fn signal(&self, signal: GroupSignal) -> io::Result<()> {
        self.0.signal(Some(signal))
    }

    /// Only confirmed absence stops escalation. Permission errors are inconclusive and Linux
    /// counts zombies until reaped.
    pub fn exists(&self) -> bool {
        possibly_alive(self.0.signal(None))
    }

    /// May block. An empty list can mean the platform cannot report membership.
    pub fn members(&self) -> Vec<Pid> {
        self.0.members()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TerminationSignal {
    Terminate,
    HangUp,
    Interrupt,
}

#[derive(Debug)]
pub struct Termination(imp::Listener);

impl Termination {
    /// On Unix, register inside the Tokio runtime that will poll `recv`.
    pub fn listen() -> io::Result<Termination> {
        imp::Listener::new().map(Termination)
    }

    pub async fn recv(&mut self) -> TerminationSignal {
        self.0.recv().await
    }
}

#[cfg(windows)]
pub(crate) fn close_console() -> bool {
    imp::close_console()
}

/// On Unix re-raise with the default action so the waiter sees death by signal.
pub fn die_of(signal: TerminationSignal) -> ! {
    imp::die_of(signal)
}

#[cfg(unix)]
#[allow(unsafe_code, reason = "killpg(2), signal(2) and raise(3)")]
mod imp {
    use std::io;

    use tokio::signal::unix::{SignalKind, signal};

    use super::{GroupSignal, Pid, TerminationSignal};

    pub(super) const TERMINATE_IS_KILL: bool = false;

    pub(super) fn die_of(signal: TerminationSignal) -> ! {
        let number = match signal {
            TerminationSignal::Terminate => libc::SIGTERM,
            TerminationSignal::HangUp => libc::SIGHUP,
            TerminationSignal::Interrupt => libc::SIGINT,
        };
        // SAFETY: signal(2) and raise(3) take plain numbers and have no memory-safety preconditions; with
        // the default action back, the raised signal ends the process.
        unsafe {
            libc::signal(number, libc::SIG_DFL);
            libc::raise(number);
        }
        // Reached only when the calling thread blocks the signal: end as a shell reports a killed process.
        std::process::exit(128 + number)
    }

    fn number(signal: GroupSignal) -> i32 {
        match signal {
            GroupSignal::Interrupt => libc::SIGINT,
            GroupSignal::HangUp => libc::SIGHUP,
            GroupSignal::Terminate => libc::SIGTERM,
            GroupSignal::Kill => libc::SIGKILL,
        }
    }

    /// A process group by id. Values above 1 exclude init and `killpg(0)`'s special meaning.
    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    pub(super) struct Group {
        pgid: i32,
    }

    impl Group {
        pub(super) fn led_by(leader: Pid) -> io::Result<Group> {
            i32::try_from(leader)
                .ok()
                .filter(|pgid| *pgid > 1)
                .map(|pgid| Group { pgid })
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{leader} is no job's process group"),
                    )
                })
        }

        /// A spawned child's own group (pgid = pid, a `pid_t` to begin with and never 0 or 1).
        pub(super) fn of_child(pid: Pid) -> Group {
            Group {
                pgid: pid.cast_signed(),
            }
        }

        pub(super) fn id(&self) -> Pid {
            self.pgid.cast_unsigned()
        }

        /// `killpg(pgid, signal)`; `None` sends no signal and only checks that the group exists.
        pub(super) fn signal(&self, signal: Option<GroupSignal>) -> io::Result<()> {
            // SAFETY: killpg(2) takes plain integers and has no memory-safety preconditions; `pgid` is
            // above 1, so it names an explicit process group.
            if unsafe { libc::killpg(self.pgid, signal.map_or(0, number)) } == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            Err(match err.raw_os_error() {
                Some(libc::ESRCH) => io::Error::new(io::ErrorKind::NotFound, "the process group is gone"),
                _ => err,
            })
        }

        pub(super) fn members(&self) -> Vec<Pid> {
            #[cfg(target_os = "linux")]
            {
                super::super::inspect_linux::group_members(self.id())
            }
            #[cfg(target_os = "macos")]
            {
                super::super::inspect_macos::group_members(self.id())
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                Vec::new()
            }
        }
    }

    #[derive(Debug)]
    pub(super) struct Listener {
        term: tokio::signal::unix::Signal,
        hup: tokio::signal::unix::Signal,
        int: tokio::signal::unix::Signal,
    }

    impl Listener {
        pub(super) fn new() -> io::Result<Listener> {
            Ok(Listener {
                term: signal(SignalKind::terminate())?,
                hup: signal(SignalKind::hangup())?,
                int: signal(SignalKind::interrupt())?,
            })
        }

        pub(super) async fn recv(&mut self) -> TerminationSignal {
            // A stream ends only with its runtime, which then never polls this future again.
            tokio::select! {
                Some(()) = self.term.recv() => TerminationSignal::Terminate,
                Some(()) = self.hup.recv() => TerminationSignal::HangUp,
                Some(()) = self.int.recv() => TerminationSignal::Interrupt,
                else => std::future::pending().await,
            }
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code, reason = "SetConsoleCtrlHandler with a handler of ned's")]
mod imp {
    use std::hash::{Hash, Hasher};
    use std::io;
    use std::sync::Arc;
    use std::time::Duration;

    use parking_lot::Mutex;
    use tokio::sync::mpsc;
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
        SetConsoleCtrlHandler,
    };
    use windows_sys::core::BOOL;

    use super::super::spawn::CONTROL_C_EXIT;
    use super::super::windows::{Job, Process, job_of};
    use super::{GroupSignal, Pid, TerminationSignal};

    /// Terminate and Kill are both `TerminateJobObject`.
    pub(super) const TERMINATE_IS_KILL: bool = true;

    pub(super) fn die_of(_signal: TerminationSignal) -> ! {
        std::process::exit(CONTROL_C_EXIT)
    }

    #[derive(Clone, Debug)]
    pub(super) struct Group {
        leader: Pid,
        job: Option<Arc<Job>>,
    }

    impl PartialEq for Group {
        fn eq(&self, other: &Group) -> bool {
            self.leader == other.leader
        }
    }

    impl Eq for Group {}

    impl Hash for Group {
        fn hash<H: Hasher>(&self, state: &mut H) {
            self.leader.hash(state);
        }
    }

    impl Group {
        /// Refuses 0 (the idle process, and every process of a console to `GenerateConsoleCtrlEvent`), 4
        /// (the system) and ned itself.
        pub(super) fn led_by(leader: Pid) -> io::Result<Group> {
            if leader == 0 || leader == 4 || leader == std::process::id() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{leader} is no job's leader"),
                ));
            }
            Ok(Group::of_child(leader))
        }

        pub(super) fn of_child(pid: Pid) -> Group {
            Group {
                leader: pid,
                job: job_of(pid),
            }
        }

        pub(super) fn id(&self) -> Pid {
            self.leader
        }

        pub(super) fn signal(&self, signal: Option<GroupSignal>) -> io::Result<()> {
            if let Some(job) = &self.job {
                return match signal {
                    None => job.exists(),
                    Some(GroupSignal::Interrupt) => job.interrupt(),
                    Some(GroupSignal::HangUp) => job.hang_up(),
                    Some(GroupSignal::Terminate | GroupSignal::Kill) => job.terminate(),
                };
            }
            let process = Process::open(self.leader)?;
            match signal {
                None if process.runs() => Ok(()),
                None => Err(io::Error::new(io::ErrorKind::NotFound, "the process is gone")),
                Some(GroupSignal::Terminate | GroupSignal::Kill) => process.terminate(),
                Some(GroupSignal::Interrupt | GroupSignal::HangUp) => Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "only ned's own jobs take an interrupt or a hang-up",
                )),
            }
        }

        pub(super) fn members(&self) -> Vec<Pid> {
            match &self.job {
                Some(job) => job.members(),
                None => match Process::open(self.leader) {
                    Ok(process) if process.runs() => vec![self.leader],
                    _ => Vec::new(),
                },
            }
        }
    }

    static LISTENERS: Mutex<Vec<mpsc::UnboundedSender<TerminationSignal>>> = Mutex::new(Vec::new());

    /// Windows ends the process when this handler returns on close, logoff or shutdown.
    /// Hold the thread to give cleanup time before the system timeout.
    /// For a console close, Windows allows only five seconds.
    unsafe extern "system" fn on_control(event: u32) -> BOOL {
        let Some(signal) = hand_over(event) else {
            return 0;
        };
        if signal == TerminationSignal::Terminate {
            std::thread::sleep(Duration::from_secs(60));
        }
        1
    }

    pub(crate) fn hand_over(event: u32) -> Option<TerminationSignal> {
        let signal = match event {
            CTRL_C_EVENT | CTRL_BREAK_EVENT => TerminationSignal::Interrupt,
            CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => TerminationSignal::Terminate,
            _ => return None,
        };
        let mut listeners = LISTENERS.lock();
        listeners.retain(|listener| listener.send(signal).is_ok());
        (!listeners.is_empty()).then_some(signal)
    }

    /// `GenerateConsoleCtrlEvent` cannot send a close event.
    pub(crate) fn close_console() -> bool {
        hand_over(CTRL_CLOSE_EVENT).is_some()
    }

    #[derive(Debug)]
    pub(super) struct Listener(mpsc::UnboundedReceiver<TerminationSignal>);

    impl Listener {
        pub(super) fn new() -> io::Result<Listener> {
            static INSTALLED: Mutex<bool> = Mutex::new(false);
            let mut installed = INSTALLED.lock();
            if !*installed {
                // SAFETY: the handler is a plain function that lives as long as the process.
                if unsafe { SetConsoleCtrlHandler(Some(on_control), 1) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                *installed = true;
            }
            let (sender, receiver) = mpsc::unbounded_channel();
            let mut listeners = LISTENERS.lock();
            listeners.retain(|listener| !listener.is_closed());
            listeners.push(sender);
            Ok(Listener(receiver))
        }

        pub(super) async fn recv(&mut self) -> TerminationSignal {
            match self.0.recv().await {
                Some(signal) => signal,
                None => std::future::pending().await,
            }
        }
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Stdio};

    use super::*;

    const DYING: &str = "NED_TEST_DIE_OF";

    #[test]
    fn groups_that_name_ned_or_init_are_refused() {
        for pgid in [0, 1, u32::MAX] {
            let err = Group::led_by(pgid).expect_err("refused");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{pgid}");
        }
    }

    #[test]
    fn a_second_signal_ends_the_process_as_the_signal_does() {
        if std::env::var_os(DYING).is_some() {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime");
            let _termination = rt
                .block_on(async { Termination::listen() })
                .expect("termination listener");
            die_of(TerminationSignal::Interrupt);
        }
        let status = Command::new(std::env::current_exe().expect("the test binary"))
            .args([
                "proc::signal::tests::a_second_signal_ends_the_process_as_the_signal_does",
                "--exact",
                "--test-threads=1",
            ])
            .env(DYING, "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("the copy runs");
        assert_eq!(status.signal(), Some(libc::SIGINT), "{status}");
    }
}

#[cfg(test)]
#[cfg(windows)]
#[allow(unsafe_code, reason = "GenerateConsoleCtrlEvent to a copy of the test binary")]
mod windows_tests {
    use std::io::{BufRead, BufReader};
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
    use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;

    use super::*;
    use crate::proc::CONTROL_C_EXIT;

    const LISTENING: &str = "NED_TEST_TERMINATION";

    #[test]
    fn groups_that_name_ned_or_the_system_are_refused() {
        for pid in [0, 4, std::process::id()] {
            let err = Group::led_by(pid).expect_err("refused");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{pid}");
        }
    }

    #[test]
    fn a_ctrl_break_arrives_as_an_interrupt_request_and_a_second_ends_the_process() {
        if std::env::var_os(LISTENING).is_some() {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime");
            rt.block_on(async {
                let mut termination = Termination::listen().expect("the handler is set");
                println!("listening");
                let signal = termination.recv().await;
                println!("got {signal:?}");
                die_of(signal);
            });
            return;
        }
        let mut child = Command::new(std::env::current_exe().expect("the test binary"))
            .args([
                "proc::signal::windows_tests::a_ctrl_break_arrives_as_an_interrupt_request_and_a_second_ends_the_process",
                "--exact",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(LISTENING, "1")
            .creation_flags(CREATE_NEW_PROCESS_GROUP)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the copy runs");
        let (lines, read) = std::sync::mpsc::channel();
        let stdout = child.stdout.take().expect("its output");
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = lines.send(line);
            }
        });
        let mut seen = Vec::new();
        let mut wait_for = |wanted: &str| {
            while let Ok(line) = read.recv_timeout(std::time::Duration::from_secs(20)) {
                // The harness writes `test NAME ... ` ahead of the test's own first line.
                let found = line.ends_with(wanted);
                seen.push(line);
                if found {
                    return true;
                }
            }
            false
        };
        let listening = wait_for("listening");
        if !listening {
            let _ = child.kill();
        }
        assert!(listening, "the copy listens");
        // SAFETY: CTRL_BREAK_EVENT to the copy's own console process group (it leads one), never ours.
        let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) };
        assert_ne!(sent, 0, "{}", io::Error::last_os_error());
        let got = wait_for("got Interrupt");
        if !got {
            let _ = child.kill();
        }
        assert!(got, "the copy took the event as a request: {seen:?}");
        let status = child.wait().expect("the copy ends");
        assert_eq!(status.code(), Some(CONTROL_C_EXIT), "{status}");
    }
}
