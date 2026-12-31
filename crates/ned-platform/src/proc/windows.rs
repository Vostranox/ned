// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Assign the kill-on-close Job Object at creation so descendants cannot escape before
//! assignment. Keep only weak references in the PID registry so the last owner closes it.
//! Leave `PSEUDOCONSOLE_INHERIT_CURSOR` off. A compilation buffer cannot answer the
//! cursor position request it triggers.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Once, OnceLock, Weak};

use parking_lot::Mutex;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
    SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_PIPE,
    GetFileType, OPEN_EXISTING, ReadFile, WriteFile,
};
use windows_sys::Win32::System::Console::{
    AttachConsole, COORD, CTRL_BREAK_EVENT, CTRL_C_EVENT, ClosePseudoConsole, CreatePseudoConsole,
    FreeConsole, GenerateConsoleCtrlEvent, GetConsoleCP, GetConsoleOutputCP, GetConsoleProcessList,
    GetStdHandle, HPCON, ResizePseudoConsole, STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE, SetConsoleCP, SetConsoleCtrlHandler, SetConsoleOutputCP, SetStdHandle,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicAccountingInformation, JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Pipes::{CreatePipe, PeekNamedPipe};
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_CONSOLE, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DETACHED_PROCESS,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, GetExitCodeProcess,
    INFINITE, InitializeProcThreadAttributeList, OpenProcess, OpenThread, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_JOB_LIST, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_ACCESS_RIGHTS,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, THREAD_SUSPEND_RESUME,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EnumWindows, GetWindowThreadProcessId, MSG, PM_REMOVE, PeekMessageW, PostMessageW,
    RegisterWindowMessageW, WM_CLOSE,
};

use super::Pid;
use super::spawn::{JOB_KILLED_EXIT, PipeSetup, RESTART_WAITER_ENV, Resolved, SpawnCommand, is_batch};
use crate::env::shell::ShellKind;
use crate::pty::PtySize;

pub(crate) const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Console {
    /// A thin client hands the editor its console and waits for it across restarts.
    Launcher,
    Shared,
    Hidden,
    /// Git runs detached. Batch wrappers need a hidden console to pass pipes on.
    Detached,
    /// A Git commit, alone with its children on a private console for Ctrl-C.
    /// Git for Windows translates Ctrl-C to SIGINT so it can remove the index lock.
    Git,
    /// A supervised command stays in the job with all its descendants.
    Pseudo,
    /// A terminal or agent on a pseudoconsole. Its own children can leave the console.
    Terminal,
    /// A terminal whose program is a shell, which a hang-up ends first.
    Shell,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ConsoleAct {
    Interrupt,
    HangUp,
}

pub(crate) type ActorControl = Arc<dyn Fn(ConsoleAct) -> io::Result<()> + Send + Sync>;

pub(crate) struct Job {
    object: OwnedHandle,
    leader: OwnedHandle,
    pid: Pid,
    console: Console,
    /// A stopped Git job stays kill-on-close until the escalation ends.
    interrupted: AtomicBool,
    actor: Mutex<Option<ActorControl>>,
    _utf8: Option<SharedUtf8>,
}

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Job")
            .field("pid", &self.pid)
            .field("console", &self.console)
            .finish_non_exhaustive()
    }
}

static JOBS: LazyLock<Mutex<HashMap<Pid, Weak<Job>>>> = LazyLock::new(Mutex::default);

/// Held while ned is attached to another process's console (`Job::interrupt`).
pub(super) static ATTACHED: Mutex<()> = Mutex::new(());

pub(crate) fn job_of(pid: Pid) -> Option<Arc<Job>> {
    JOBS.lock().get(&pid).and_then(Weak::upgrade)
}

impl Job {
    pub(crate) fn pid(&self) -> Pid {
        self.pid
    }

    pub(crate) fn set_actor(&self, control: Option<ActorControl>) {
        *self.actor.lock() = control;
    }

    pub(crate) fn owns_pty_children(&self) -> bool {
        self.console == Console::Pseudo
    }

    pub(crate) fn leader(&self) -> RawHandle {
        self.leader.as_raw_handle()
    }

    pub(crate) fn leader_exited(&self) -> bool {
        // SAFETY: the handle is the leader's, open while `self` lives; a zero timeout never blocks.
        unsafe { WaitForSingleObject(self.leader.as_raw_handle(), 0) == WAIT_OBJECT_0 }
    }

    pub(crate) fn exit_code(&self) -> io::Result<Option<u32>> {
        if !self.leader_exited() {
            return Ok(None);
        }
        let mut code = 0;
        // SAFETY: the handle is open and has the query right; `code` is valid for writes.
        if unsafe { GetExitCodeProcess(self.leader.as_raw_handle(), &raw mut code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(code))
    }

    pub(crate) fn active(&self) -> io::Result<u32> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: `info` is valid for writes of its size, which the call is told.
        let ok = unsafe {
            QueryInformationJobObject(
                self.object.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size_of_u32::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>(),
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info.ActiveProcesses)
    }

    pub(crate) fn exists(&self) -> io::Result<()> {
        if self.active()? == 0 {
            return Err(io::Error::new(io::ErrorKind::NotFound, "the job is gone"));
        }
        Ok(())
    }

    /// Releases Git's background helpers after a normal exit. Explicit stops still target
    /// the whole job, including when a helper outlives the leader during the grace period.
    pub(crate) fn finish(&self) -> io::Result<()> {
        if matches!(self.console, Console::Detached | Console::Git) && self.leader_exited() {
            if !self.interrupted.load(Ordering::Acquire) {
                apply_job_limits(&self.object, 0)?;
            }
            return Ok(());
        }
        self.terminate()
    }

    pub(crate) fn terminate(&self) -> io::Result<()> {
        self.exists()?;
        // SAFETY: the handle is the job's, open while `self` lives.
        if unsafe { TerminateJobObject(self.object.as_raw_handle(), JOB_KILLED_EXIT.cast_unsigned()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(crate) fn members(&self) -> Vec<Pid> {
        let mut capacity = 64_usize;
        loop {
            // Two u32 counts, then the list; usize-aligned, as the structure is.
            let mut buf = vec![0_usize; 2 + capacity];
            let len = u32::try_from(buf.len() * size_of::<usize>()).unwrap_or(u32::MAX);
            // SAFETY: `buf` is valid for writes of `len` bytes, aligned for the structure.
            let ok = unsafe {
                QueryInformationJobObject(
                    self.object.as_raw_handle(),
                    JobObjectBasicProcessIdList,
                    buf.as_mut_ptr().cast(),
                    len,
                    std::ptr::null_mut(),
                )
            };
            // SAFETY: the buffer starts with the structure's two counts, written by the call or zero.
            let (assigned, listed) = unsafe {
                let counts = buf.as_ptr().cast::<u32>();
                (counts.read() as usize, counts.add(1).read() as usize)
            };
            if ok == 0 && assigned <= capacity {
                return Vec::new();
            }
            if assigned > capacity && capacity < 65_536 {
                capacity = assigned + 16;
                continue;
            }
            let offset = std::mem::offset_of!(
                windows_sys::Win32::System::JobObjects::JOBOBJECT_BASIC_PROCESS_ID_LIST,
                ProcessIdList
            ) / size_of::<usize>();
            let mut pids: Vec<Pid> = buf[offset..offset + listed.min(capacity)]
                .iter()
                .filter_map(|&pid| Pid::try_from(pid).ok())
                .collect();
            if let Some(at) = pids.iter().position(|&pid| pid == self.pid) {
                pids[..=at].rotate_right(1);
            }
            return pids;
        }
    }

    pub(crate) fn interrupt(&self) -> io::Result<()> {
        self.exists()?;
        match self.console {
            Console::Launcher => Err(io::ErrorKind::Unsupported.into()),
            Console::Pseudo | Console::Terminal | Console::Shell => self.ask_actor(ConsoleAct::Interrupt),
            Console::Shared => ctrl_break(self.pid),
            Console::Hidden => self.interrupt_attached(),
            Console::Git => {
                self.interrupted.store(true, Ordering::Release);
                let sent = if self.leader_exited() {
                    Ok(())
                } else {
                    send_ctrl_c(self.pid)
                };
                if let Err(err) = &sent {
                    tracing::warn!("could not interrupt Git: {err}");
                }
                close_windows(&self.members());
                let _ = self.hang_up();
                sent
            }
            Console::Detached => {
                self.interrupted.store(true, Ordering::Release);
                close_windows(&self.members());
                self.hang_up()
            }
        }
    }

    /// Windows closes console processes one by one. End the shell first so it cannot
    /// start another command when the current one exits.
    pub(crate) fn hang_up(&self) -> io::Result<()> {
        match self.console {
            Console::Pseudo => return self.terminate(),
            Console::Shell => self.end_shell()?,
            _ => self.exists()?,
        }
        match self.ask_actor(ConsoleAct::HangUp) {
            // A job without an actor has no input to close.
            Err(err) if err.kind() == io::ErrorKind::Unsupported => Ok(()),
            other => other,
        }
    }

    /// Git's launcher and the shell it started can be separate processes.
    fn end_shell(&self) -> io::Result<()> {
        let started = super::inspect_windows::foreground(self.pid)
            .filter(|found| found.shell != self.pid)
            .and_then(|found| Process::open(found.shell).ok());
        self.terminate()?;
        if let Some(shell) = started {
            // The shell may already have exited.
            let _ = shell.terminate();
        }
        Ok(())
    }

    fn ask_actor(&self, act: ConsoleAct) -> io::Result<()> {
        let actor = self.actor.lock().clone();
        match actor {
            Some(actor) => actor(act),
            None => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the job's I/O does not run",
            )),
        }
    }

    /// Attach only if ned has no console of its own, which it would have to leave.
    fn interrupt_attached(&self) -> io::Result<()> {
        let _attached = ATTACHED.lock();
        if has_console() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the job has a console of its own, and ned has one",
            ));
        }
        let std = StdHandles::current();
        for member in self.members() {
            // SAFETY: AttachConsole and FreeConsole take a pid or nothing; ned has no console here, and
            // `ATTACHED` keeps another thread from attaching meanwhile.
            let sent = unsafe {
                if AttachConsole(member) == 0 {
                    continue;
                }
                let sent = ctrl_break(self.pid);
                FreeConsole();
                sent
            };
            std.restore();
            return sent;
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no process of the job has a console",
        ))
    }
}

// Attaching in the editor would require leaving its own console and losing its control handlers.
// The sender starts detached, joins only the commit's private console and ignores its own Ctrl-C.
const INTERRUPT_PID: &str = "NED_GIT_INTERRUPT_PID";
static SENDER_ARGS: OnceLock<Vec<OsString>> = OnceLock::new();

pub(crate) fn interrupt_sender(args: &[&str]) {
    if std::env::args_os().skip(1).eq(args.iter().map(OsString::from))
        && let Some(pid) = std::env::var(INTERRUPT_PID)
            .ok()
            .and_then(|s| s.parse::<Pid>().ok())
    {
        // SAFETY: The sender has no console. These calls take a PID and a null handler.
        let sent = unsafe {
            pid > 0
                && pid != u32::MAX
                && AttachConsole(pid) != 0
                && SetConsoleCtrlHandler(None, 1) != 0
                && GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) != 0
        };
        std::process::exit(i32::from(!sent));
    }
    let _ = SENDER_ARGS.set(args.iter().map(OsString::from).collect());
}

fn send_ctrl_c(pid: Pid) -> io::Result<()> {
    use std::os::windows::process::CommandExt as _;
    let args = SENDER_ARGS
        .get()
        .ok_or_else(|| io::Error::other("no console sender installed"))?;
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.args(args)
        .env(INTERRUPT_PID, pid.to_string())
        .creation_flags(DETACHED_PROCESS);
    let mut sender = ned_base::spawn_lock::spawn(&mut cmd)?;
    // SAFETY: the child handle stays open throughout this bounded wait.
    if unsafe { WaitForSingleObject(sender.as_raw_handle(), 1000) } != WAIT_OBJECT_0 {
        let _ = sender.kill();
        return Err(io::ErrorKind::TimedOut.into());
    }
    if sender.wait()?.success() {
        Ok(())
    } else {
        Err(io::Error::other("Ctrl-C delivery failed"))
    }
}

/// `CREATE_NEW_PROCESS_GROUP` makes the leader's PID the target for Ctrl-Break.
fn ctrl_break(group: Pid) -> io::Result<()> {
    // SAFETY: GenerateConsoleCtrlEvent takes plain numbers; `group` is above 0, so it never names every
    // process of the console.
    if group == 0 || unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, group) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Children inherit the process-wide Ctrl-C ignore flag set by `CREATE_NEW_PROCESS_GROUP`.
/// Reset it once at startup so pseudoconsole jobs can receive Ctrl-C.
pub(crate) fn stop_ignoring_ctrl_c() {
    // SAFETY: SetConsoleCtrlHandler without a handler only sets the process's flag.
    unsafe { SetConsoleCtrlHandler(None, 0) };
}

pub(crate) struct Replacement {
    pub(crate) child: std::process::Child,
    pub(crate) job: OwnedHandle,
    /// Without a successor pipe, each restarting editor must wait for its replacement.
    successors: Option<OwnedHandle>,
}

/// Tie the replacement to the waiter's lifetime before resuming it. Silent breakaway
/// lets the replacement's own children survive its exit.
pub(crate) fn start_replacement(cmd: std::process::Command) -> io::Result<Replacement> {
    start_with_pipe(cmd, successor_pipe().ok())
}

fn start_with_pipe(
    mut cmd: std::process::Command,
    pipe: Option<(OwnedHandle, OwnedHandle)>,
) -> io::Result<Replacement> {
    use std::os::windows::process::CommandExt as _;
    let job = new_job_object(JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK)?;
    // A successor that cannot decode this pipe must wait for its own replacement.
    cmd.env(super::CLIENT_WAITS_ENV, "1");
    if let Some((_, write)) = &pipe {
        cmd.env(RESTART_WAITER_ENV, handle_value(write));
    }
    // This editor stays alive as the waiter. Its own job contains the suspended
    // process from creation, including the interval before the replacement tie is installed.
    cmd.creation_flags(CREATE_SUSPENDED);
    no_stale_standard_handles(&mut cmd);
    // The write end closes here once the program has its own: only the program and its successors hold it.
    let mut child = {
        let _inherit = ned_base::spawn_lock::inherit_lock();
        spawn_handing(&mut cmd, pipe.as_ref().map(|(_, write)| write))?
    };
    // SAFETY: both handles are live and the child has yet to run.
    let assigned = unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) };
    let started = if assigned == 0 {
        Err(io::Error::last_os_error())
    } else {
        resume_main_thread(child.id())
    };
    if let Err(err) = started {
        let _ = child.kill();
        let _ = child.wait();
        return Err(err);
    }
    Ok(Replacement {
        child,
        job,
        successors: pipe.map(|(read, _)| read),
    })
}

/// The editor publishes its successor before exiting, so the waiter can take the last
/// handle in the pipe without blocking.
pub(crate) fn wait_for_replacements(replacement: Replacement) -> i32 {
    let Replacement {
        child,
        job,
        successors,
    } = replacement;
    let mut current = OwnedHandle::from(child);
    loop {
        let mut code = 1_u32;
        // SAFETY: the handle is open with the synchronize and query rights; `code` is valid for writes.
        let ended = unsafe {
            WaitForSingleObject(current.as_raw_handle(), INFINITE) == WAIT_OBJECT_0
                && GetExitCodeProcess(current.as_raw_handle(), &raw mut code) != 0
        };
        let Some(successor) = successors.as_ref().and_then(named_successor) else {
            return if ended { code.cast_signed() } else { 1 };
        };
        current = successor;
        // The production waiter's editor job also contains every successor from birth.
        // A standalone replacement waiter needs its explicit tie.
        if EDITOR_JOB.get().is_none()
            // SAFETY: both handles are open with the rights a job needs.
            && unsafe { AssignProcessToJobObject(job.as_raw_handle(), current.as_raw_handle()) } == 0
        {
            // A short-lived successor can exit before assignment. Its handle retains its status.
            // SAFETY: the duplicate has synchronize and terminate access.
            if unsafe { WaitForSingleObject(current.as_raw_handle(), 0) } == WAIT_OBJECT_0 {
                continue;
            }
            // SAFETY: the handle belongs to this successor.
            unsafe { TerminateProcess(current.as_raw_handle(), 1) };
            return 1;
        }
    }
}

fn named_successor(read: &OwnedHandle) -> Option<OwnedHandle> {
    let mut named = None;
    loop {
        let mut available = 0_u32;
        // SAFETY: the pipe's read end is open; only the count of waiting bytes is written.
        let peeked = unsafe {
            PeekNamedPipe(
                read.as_raw_handle(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &raw mut available,
                std::ptr::null_mut(),
            )
        };
        if peeked == 0 || available < 8 {
            return named;
        }
        let mut bytes = [0_u8; 8];
        let mut read_bytes = 0_u32;
        // SAFETY: eight bytes are available and the buffer holds eight bytes.
        let done = unsafe {
            ReadFile(
                read.as_raw_handle(),
                bytes.as_mut_ptr(),
                8,
                &raw mut read_bytes,
                std::ptr::null_mut(),
            )
        };
        if done == 0 || read_bytes != 8 {
            return named;
        }
        let value = usize::try_from(u64::from_le_bytes(bytes)).ok()?;
        // SAFETY: relay sends a fresh DuplicateHandle in this process for each complete record.
        named = Some(unsafe { OwnedHandle::from_raw_handle(std::ptr::without_provenance_mut(value)) });
    }
}

fn successor_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let mut read: HANDLE = std::ptr::null_mut();
    let mut write: HANDLE = std::ptr::null_mut();
    // SAFETY: both are valid for writes; without attributes neither end is inheritable.
    if unsafe { CreatePipe(&raw mut read, &raw mut write, std::ptr::null(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreatePipe just returned both handles, and nothing else owns them.
    Ok(unsafe {
        (
            OwnedHandle::from_raw_handle(read),
            OwnedHandle::from_raw_handle(write),
        )
    })
}

/// An inherited handle has the same numeric value in the child.
fn handle_value(handle: &OwnedHandle) -> String {
    // A PID waiter accepts only bare decimal. Neither side may write the other's format.
    format!("h:{}", handle.as_raw_handle() as usize)
}

/// Spawns `cmd` with `handed` inheritable only for the spawn. The caller holds the inheritance lock.
fn spawn_handing(
    cmd: &mut std::process::Command,
    handed: Option<&OwnedHandle>,
) -> io::Result<std::process::Child> {
    let Some(handed) = handed else {
        return cmd.spawn();
    };
    set_inheritable(handed.as_raw_handle(), true)?;
    let child = cmd.spawn();
    let _ = set_inheritable(handed.as_raw_handle(), false);
    child
}

/// Read the inherited pipe once and prevent inheritance by ordinary children.
pub(crate) fn restart_waiter() -> Option<&'static OwnedHandle> {
    static WAITER: LazyLock<Option<OwnedHandle>> = LazyLock::new(|| {
        let value: usize = std::env::var(RESTART_WAITER_ENV)
            .ok()?
            .strip_prefix("h:")?
            .parse()
            .ok()?;
        let handle: HANDLE = std::ptr::without_provenance_mut(value);
        // SAFETY: GetFileType only reads the type of a handle; a value that is no handle gives "unknown".
        if value == 0 || unsafe { GetFileType(handle) } != FILE_TYPE_PIPE {
            return None;
        }
        set_inheritable(handle, false).ok()?;
        // SAFETY: an inherited handle of this process, which nothing else here owns.
        Some(unsafe { OwnedHandle::from_raw_handle(handle) })
    });
    WAITER.as_ref()
}

/// Tell the original waiter about the successor so restarts do not form a chain of waiters.
pub(crate) fn relay(mut cmd: std::process::Command, waiter: &OwnedHandle) -> io::Result<u32> {
    use std::os::windows::process::CommandExt as _;
    cmd.env(RESTART_WAITER_ENV, handle_value(waiter))
        .env(super::CLIENT_WAITS_ENV, "1");
    no_stale_standard_handles(&mut cmd);
    // Publish in restart order, even if the successor immediately restarts again.
    cmd.creation_flags(CREATE_SUSPENDED);
    // Explicit breakaway would also escape the original waiter's job. Only the departing
    // editor lets its successor go silently, keeping the waiter's lifetime tie intact.
    let mut child = outside_editor_job(|| spawn_handing(&mut cmd, Some(waiter)))?;
    let pid = child.id();
    if let Err(err) = send_successor(waiter, &child).and_then(|()| resume_main_thread(pid)) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(err);
    }
    Ok(pid)
}

fn send_successor(pipe: &OwnedHandle, child: &std::process::Child) -> io::Result<()> {
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows_sys::Win32::System::Threading::PROCESS_DUP_HANDLE;
    let mut pid = 0;
    // SAFETY: the inherited write end identifies the waiter which created the read end.
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &raw mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let waiter = open_process(pid, PROCESS_DUP_HANDLE)?;
    transfer_successor(&waiter, child, |remote| {
        let bytes = (remote as usize as u64).to_le_bytes();
        let mut written = 0;
        // SAFETY: the pipe is open and bytes contains exactly one eight-byte handle value.
        if unsafe {
            WriteFile(
                pipe.as_raw_handle(),
                bytes.as_ptr(),
                8,
                &raw mut written,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if written != 8 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        Ok(())
    })
}

fn transfer_successor(
    waiter: &OwnedHandle,
    child: &std::process::Child,
    send: impl FnOnce(HANDLE) -> io::Result<()>,
) -> io::Result<()> {
    use windows_sys::Win32::Foundation::{DUPLICATE_CLOSE_SOURCE, DUPLICATE_SAME_ACCESS, DuplicateHandle};
    let mut remote = std::ptr::null_mut();
    // SAFETY: both processes and the child handle are live. The duplicate belongs to the waiter.
    if unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            child.as_raw_handle(),
            waiter.as_raw_handle(),
            &raw mut remote,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    send(remote).inspect_err(|_| {
        // SAFETY: the waiter received no complete record. Close its unclaimed duplicate
        // without creating a handle in this process. The waiter handle is still live.
        unsafe {
            DuplicateHandle(
                waiter.as_raw_handle(),
                remote,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
                0,
                DUPLICATE_CLOSE_SOURCE,
            );
        }
    })
}

/// `CREATE_NEW_CONSOLE` gives console applications their own window. GUI applications ignore it.
pub(crate) fn start_application(cmd: &SpawnCommand) -> io::Result<()> {
    start_outside(cmd, CREATE_NEW_CONSOLE)
}

/// Hide the launcher console so a GUI program opens without a console beside it.
pub(crate) fn start_hidden(cmd: &SpawnCommand) -> io::Result<()> {
    start_outside(cmd, CREATE_NO_WINDOW)
}

fn start_outside(cmd: &SpawnCommand, console: u32) -> io::Result<()> {
    let resolved = super::spawn::resolve(cmd)?;
    let mut info = STARTUPINFOEXW::default();
    info.StartupInfo.cb = size_of_u32::<STARTUPINFOW>();
    create_process(cmd, &resolved, console | independent_flags(), &info, &[]).map(drop)
}

pub(crate) fn hand_over(mut cmd: std::process::Command) -> io::Result<u32> {
    no_stale_standard_handles(&mut cmd);
    spawn_independent(&mut cmd, 0).map(|child| child.id())
}

pub(super) fn spawn_independent(
    cmd: &mut std::process::Command,
    flags: u32,
) -> io::Result<std::process::Child> {
    use std::os::windows::process::CommandExt as _;
    with_breakaway_fallback(flags | independent_flags(), |flags| {
        ned_base::spawn_lock::spawn(cmd.creation_flags(flags))
    })
}

/// Detaching can leave invalid standard handles that prevent startup. Redirecting a stale
/// handle also replaces any stream the caller set for it.
fn no_stale_standard_handles(cmd: &mut std::process::Command) {
    if is_stale_standard_handle(STD_INPUT_HANDLE) {
        cmd.stdin(std::process::Stdio::null());
    }
    if is_stale_standard_handle(STD_OUTPUT_HANDLE) {
        cmd.stdout(std::process::Stdio::null());
    }
    if is_stale_standard_handle(STD_ERROR_HANDLE) {
        cmd.stderr(std::process::Stdio::null());
    }
}

/// An unset handle (null or `INVALID_HANDLE_VALUE`) is valid at startup.
fn is_stale_standard_handle(which: STD_HANDLE) -> bool {
    // SAFETY: GetStdHandle takes a plain number.
    let handle = unsafe { GetStdHandle(which) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return false;
    }
    let mut flags = 0;
    // SAFETY: GetHandleInformation only looks the value up in ned's handle table; `flags` is valid for
    // writes.
    unsafe { GetHandleInformation(handle, &raw mut flags) == 0 }
}

/// Resumes the one thread of the process `pid`, which started suspended (`std::process::Child` does not
/// give its main thread's handle).
fn resume_main_thread(pid: Pid) -> io::Result<()> {
    // SAFETY: a snapshot of every thread; the handle is checked before use.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the snapshot's handle was just created, and nothing else owns it.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry = THREADENTRY32 {
        dwSize: size_of_u32::<THREADENTRY32>(),
        ..THREADENTRY32::default()
    };
    // SAFETY: the snapshot is open and `entry` valid for writes, its size set.
    let mut more = unsafe { Thread32First(snapshot.as_raw_handle(), &raw mut entry) } != 0;
    while more {
        if entry.th32OwnerProcessID == pid {
            // SAFETY: OpenThread returns a new handle or null.
            let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if thread.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the handle was just opened, and nothing else owns it.
            let thread = unsafe { OwnedHandle::from_raw_handle(thread) };
            // SAFETY: the handle has the suspend-resume right.
            if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }
        // SAFETY: as for Thread32First.
        more = unsafe { Thread32Next(snapshot.as_raw_handle(), &raw mut entry) } != 0;
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("process {pid} has no thread to resume"),
    ))
}

/// winit 0.30 posts a destroy message on drop. After the UI loop exits, dispatch only
/// those messages before waiting, or frozen windows remain beside the new editor.
/// Repaints and other messages may need the loop that ended.
pub(crate) fn destroy_closed_windows() {
    let name: Vec<u16> = "Winit::DestroyMsg\0".encode_utf16().collect();
    // SAFETY: a NUL-terminated name; the number is the one winit registered under it, or 0.
    let destroy = unsafe { RegisterWindowMessageW(name.as_ptr()) };
    if destroy == 0 {
        return;
    }
    let mut msg = MSG::default();
    // SAFETY: `msg` is valid for writes; only `destroy` messages for this thread's windows are taken, each
    // handled by its window's procedure, which destroys the window.
    while unsafe { PeekMessageW(&raw mut msg, std::ptr::null_mut(), destroy, destroy, PM_REMOVE) } != 0 {
        // SAFETY: `msg` is the message PeekMessageW just filled in.
        unsafe { DispatchMessageW(&raw const msg) };
    }
}

/// Use a handler because the replacement would inherit the Ctrl-C ignore flag.
pub(crate) fn leave_interrupts_to_replacement() {
    unsafe extern "system" fn ignore_interrupts(event: u32) -> i32 {
        i32::from(event == CTRL_C_EVENT || event == CTRL_BREAK_EVENT)
    }
    // SAFETY: the handler is a function that lives as long as the process.
    unsafe { SetConsoleCtrlHandler(Some(ignore_interrupts), 1) };
}

pub(crate) fn has_console() -> bool {
    let mut pid = 0_u32;
    // SAFETY: `pid` is valid for writes of one entry, the count the call is told; it returns 0 without a
    // console.
    unsafe { GetConsoleProcessList(&raw mut pid, 1) != 0 }
}

pub(crate) fn open_process(pid: Pid, access: PROCESS_ACCESS_RIGHTS) -> io::Result<OwnedHandle> {
    // SAFETY: OpenProcess takes plain values and returns a new handle or null.
    let handle = unsafe { OpenProcess(access, 0, pid) };
    if handle.is_null() {
        let err = io::Error::last_os_error();
        return Err(match err.kind() {
            io::ErrorKind::InvalidInput => io::Error::new(io::ErrorKind::NotFound, "no such process"),
            _ => err,
        });
    }
    // SAFETY: the handle was just opened, and nothing else owns it.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

#[derive(Debug)]
pub(crate) struct Process(OwnedHandle);

impl Process {
    pub(crate) fn open(pid: Pid) -> io::Result<Process> {
        open_process(
            pid,
            PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
        )
        .map(Process)
    }

    pub(crate) fn runs(&self) -> bool {
        // SAFETY: the handle is open and may be waited on; a zero timeout never blocks.
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) != WAIT_OBJECT_0 }
    }

    #[cfg(test)]
    pub(super) fn wait_for_exit(&self) {
        // SAFETY: the handle stays open and has the synchronize right.
        let result = unsafe { WaitForSingleObject(self.0.as_raw_handle(), 10_000) };
        assert_eq!(result, WAIT_OBJECT_0, "the process did not exit in time");
    }

    pub(crate) fn terminate(&self) -> io::Result<()> {
        if !self.runs() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "the process is gone"));
        }
        // SAFETY: the handle is open with the terminate right.
        if unsafe { TerminateProcess(self.0.as_raw_handle(), JOB_KILLED_EXIT.cast_unsigned()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct PseudoConsole(HPCON);

impl PseudoConsole {
    pub(crate) fn new(
        size: PtySize,
        input: RawHandle,
        output: RawHandle,
        interactive: bool,
    ) -> io::Result<PseudoConsole> {
        let create = || Self::create(size, input, output);
        if interactive {
            // The terminal job owns only the shell. Its console host must live
            // long enough to hang up attached programs when the editor's pipes close.
            outside_editor_job(create)
        } else {
            create()
        }
    }

    fn create(size: PtySize, input: RawHandle, output: RawHandle) -> io::Result<PseudoConsole> {
        let mut console: HPCON = 0;
        // SAFETY: both handles are open pipe ends the console duplicates; `console` is valid for writes.
        let result = unsafe { CreatePseudoConsole(coord(size), input, output, 0, &raw mut console) };
        if result < 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
        Ok(PseudoConsole(console))
    }

    pub(crate) fn raw(&self) -> HPCON {
        self.0
    }

    pub(crate) fn resize(&self, size: PtySize) -> io::Result<()> {
        // SAFETY: the console is open while `self` lives.
        let result = unsafe { ResizePseudoConsole(self.0, coord(size)) };
        if result < 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
        Ok(())
    }
}

impl Drop for PseudoConsole {
    fn drop(&mut self) {
        // SAFETY: the console was created by `new` and is closed only here.
        unsafe { ClosePseudoConsole(self.0) };
    }
}

fn coord(size: PtySize) -> COORD {
    let cells = |n: u16| i16::try_from(n.max(1)).unwrap_or(i16::MAX);
    COORD {
        X: cells(size.cols),
        Y: cells(size.rows),
    }
}

pub(crate) enum Stdio {
    /// Input, output and error in that order.
    Handles([RawHandle; 3]),
    Pseudo(HPCON),
}

pub(crate) fn open_null() -> io::Result<OwnedHandle> {
    let name: Vec<u16> = "NUL\0".encode_utf16().collect();
    // SAFETY: `name` is NUL-terminated; no security attributes: the handle is not inheritable.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle was just opened, and nothing else owns it.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` requires inheritable handles. Clearing the flag
/// after spawn leaves the child's copies alone.
fn set_inheritable(handle: HANDLE, inheritable: bool) -> io::Result<()> {
    let flags = if inheritable { HANDLE_FLAG_INHERIT } else { 0 };
    // SAFETY: the caller's handle is open for the call.
    if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, flags) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn start_client_editor(program: &Path, args: &[OsString]) -> io::Result<Arc<Job>> {
    let mut env: Vec<_> = std::env::vars_os()
        .filter(|(name, _)| !name.eq_ignore_ascii_case(super::CLIENT_WAITS_ENV))
        .collect();
    env.push((super::CLIENT_WAITS_ENV.into(), "1".into()));
    let cmd = SpawnCommand {
        program: program.as_os_str().to_owned(),
        args: args.to_vec(),
        cwd: crate::dirs::launch_dir()?,
        env,
        session: super::Session::Group,
        raw_args: false,
    };
    let null = open_null()?;
    let handles = StdHandles::current().0.map(|(which, handle)| {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE || is_stale_standard_handle(which) {
            null.as_raw_handle()
        } else {
            handle
        }
    });
    start(
        &cmd,
        &super::spawn::resolve(&cmd)?,
        &Stdio::Handles(handles),
        Console::Launcher,
        PipeSetup::default(),
    )
}

/// Hold the same lock as std spawns while making handles temporarily inheritable.
/// A hidden console keeps its code pages if ned already has a console or `Holder` fails.
pub(crate) fn start(
    cmd: &SpawnCommand,
    resolved: &Resolved,
    stdio: &Stdio,
    console: Console,
    setup: PipeSetup,
) -> io::Result<Arc<Job>> {
    // Silent breakaway frees children from this job alone. A shell, agent or server
    // must also leave the editor job or that job still owns its descendants.
    let independent = matches!(console, Console::Terminal | Console::Shell) || setup.independent_children;
    let limits = if console == Console::Launcher || independent {
        JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK
    } else {
        0
    };
    let object = new_job_object(limits)?;
    let job_handle = object.as_raw_handle();
    let mut attributes = AttributeList::new()?;
    attributes.set(
        PROC_THREAD_ATTRIBUTE_JOB_LIST,
        (&raw const job_handle).cast(),
        size_of::<HANDLE>(),
    )?;
    let mut info = STARTUPINFOEXW::default();
    info.StartupInfo.cb = size_of_u32::<STARTUPINFOEXW>();
    info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    let mut handles: Vec<HANDLE> = Vec::with_capacity(3);
    match stdio {
        Stdio::Handles([input, output, error]) => {
            info.StartupInfo.hStdInput = *input;
            info.StartupInfo.hStdOutput = *output;
            info.StartupInfo.hStdError = *error;
            for handle in [*input, *output, *error] {
                if !handles.contains(&handle) {
                    handles.push(handle);
                }
            }
            // Restrict inheritance to the streams even if other handles are inheritable.
            attributes.set(
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                handles.as_ptr().cast(),
                handles.len() * size_of::<HANDLE>(),
            )?;
        }
        Stdio::Pseudo(console) => {
            // Null standard handles with STARTF_USESTDHANDLES: the child takes the pseudoconsole's, never
            // ned's own.
            attributes.set(
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
                *console as *const c_void,
                size_of::<HPCON>(),
            )?;
        }
    }
    info.lpAttributeList = attributes.as_ptr();
    let mut flags = EXTENDED_STARTUPINFO_PRESENT;
    if independent {
        flags |= independent_flags();
    }
    let utf8 = setup.utf8_console;
    let shared_utf8 = (utf8 && console == Console::Shared).then(SharedUtf8::begin);
    let holder = (utf8 && console == Console::Hidden)
        .then(|| {
            Holder::attach()
                .inspect_err(|err| tracing::warn!("no UTF-8 console for the job: {err}"))
                .ok()
        })
        .flatten();
    match console {
        Console::Shared => flags |= CREATE_NEW_PROCESS_GROUP,
        // Created while ned is attached to the holder's console, the job inherits it.
        Console::Hidden if holder.is_some() => flags |= CREATE_NEW_PROCESS_GROUP,
        Console::Hidden => flags |= CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW,
        Console::Detached => {
            // A detached cmd has no console to pass on. Windows then gives a console program it
            // starts a new console with its own standard handles, losing our redirected streams.
            let program = &resolved.program;
            let console_flag = if is_batch(program) || ShellKind::of(program.as_os_str()) == ShellKind::Cmd {
                CREATE_NO_WINDOW
            } else {
                DETACHED_PROCESS
            };
            flags |= console_flag | independent_flags();
        }
        // CREATE_NEW_PROCESS_GROUP disables Ctrl-C in the entire subtree.
        Console::Git => flags |= CREATE_NO_WINDOW | independent_flags(),
        Console::Pseudo | Console::Terminal | Console::Shell | Console::Launcher => {}
    }
    let (leader, pid) = create_process(cmd, resolved, flags, &info, &handles)?;
    // The child now keeps the console alive, so ned can detach and stop the holder.
    drop(holder);
    let job = Arc::new(Job {
        object,
        leader,
        pid,
        console,
        interrupted: AtomicBool::new(false),
        actor: Mutex::new(None),
        _utf8: shared_utf8,
    });
    let mut jobs = JOBS.lock();
    jobs.retain(|_, job| job.strong_count() != 0);
    jobs.insert(job.pid, Arc::downgrade(&job));
    Ok(job)
}

/// `CreateProcessW` can modify the command line. Each attempt needs a fresh writable copy.
fn create_process(
    cmd: &SpawnCommand,
    resolved: &Resolved,
    flags: u32,
    info: &STARTUPINFOEXW,
    handles: &[HANDLE],
) -> io::Result<(OwnedHandle, Pid)> {
    let environment = child_environment(cmd, &resolved.program);
    let cwd = checked_wide(resolved.cwd.as_os_str())?;
    with_breakaway_fallback(flags, |flags| {
        let (application, mut line) = command_line(cmd, &resolved.program)?;
        let mut process = PROCESS_INFORMATION::default();
        let inherit = !handles.is_empty();
        // Even a child inheriting no handles must wait out the editor job's temporary silent breakaway.
        let _lock = ned_base::spawn_lock::inherit_lock();
        let made_inheritable = handles
            .iter()
            .try_for_each(|handle| set_inheritable(*handle, true));
        let created = made_inheritable.and_then(|()| {
            // SAFETY: all strings are NUL-terminated, the line is writable and the environment
            // ends in two NULs. The caller keeps the attribute list and its values live.
            let ok = unsafe {
                CreateProcessW(
                    application.as_ptr(),
                    line.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    i32::from(inherit),
                    flags | CREATE_UNICODE_ENVIRONMENT,
                    environment.as_ptr().cast(),
                    cwd.as_ptr(),
                    std::ptr::from_ref(info).cast(),
                    &raw mut process,
                )
            };
            if ok == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
        for handle in handles {
            let _ = set_inheritable(*handle, false);
        }
        created?;
        // SAFETY: CreateProcessW just returned both handles, and nothing else owns them.
        unsafe {
            drop(OwnedHandle::from_raw_handle(process.hThread));
            Ok((
                OwnedHandle::from_raw_handle(process.hProcess),
                process.dwProcessId,
            ))
        }
    })
}

const CP_UTF8: u32 = 65001;

/// The jobs that keep ned's console in UTF-8, and the code pages it had before the first (input, output).
static SHARED_UTF8: Mutex<(usize, u32, u32)> = Mutex::new((0, 0, 0));

#[derive(Debug)]
struct SharedUtf8;

impl SharedUtf8 {
    fn begin() -> SharedUtf8 {
        let mut shared = SHARED_UTF8.lock();
        if shared.0 == 0 {
            // SAFETY: plain calls on ned's console; they return 0, and change nothing, without one.
            unsafe {
                *shared = (0, GetConsoleCP(), GetConsoleOutputCP());
                SetConsoleCP(CP_UTF8);
                SetConsoleOutputCP(CP_UTF8);
            }
        }
        shared.0 += 1;
        SharedUtf8
    }
}

impl Drop for SharedUtf8 {
    fn drop(&mut self) {
        let mut shared = SHARED_UTF8.lock();
        shared.0 = shared.0.saturating_sub(1);
        if shared.0 == 0 && shared.1 != 0 && shared.2 != 0 {
            // SAFETY: plain calls on ned's console, with the code pages it had.
            unsafe {
                SetConsoleCP(shared.1);
                SetConsoleOutputCP(shared.2);
            }
        }
    }
}

/// Attaching fills unset standard handles. Restore them because the new handles become
/// invalid on detach and can break `server.restart`.
#[derive(Clone, Copy)]
struct StdHandles([(STD_HANDLE, HANDLE); 3]);

impl StdHandles {
    fn current() -> StdHandles {
        StdHandles(
            [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE]
                // SAFETY: GetStdHandle takes a plain number.
                .map(|which| (which, unsafe { GetStdHandle(which) })),
        )
    }

    fn restore(self) {
        for (which, handle) in self.0 {
            // SAFETY: SetStdHandle only sets the process's standard handle to a value it had.
            unsafe { SetStdHandle(which, handle) };
        }
    }
}

/// A suspended job has no console yet. By the time it gets one, cmd or Python may have
/// read the code page. Keep a hidden console alive with an idle cmd so the job inherits
/// UTF-8 from the start.
struct Holder {
    process: std::process::Child,
    std: StdHandles,
}

impl Holder {
    /// Starts the holder and attaches ned to its console in UTF-8. The caller holds ATTACHED.
    fn attach() -> io::Result<Holder> {
        use std::os::windows::process::CommandExt as _;

        if has_console() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "ned has a console, which attaching would take from it",
            ));
        }
        let mut command = std::process::Command::new(system_cmd());
        command
            .args(["/d", "/q", "/k"])
            .current_dir(crate::dirs::system_drive_root()?)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
        let process = ned_base::spawn_lock::spawn(&mut command)?;
        let std = StdHandles::current();
        let mut holder = Holder { process, std };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        // The loader creates the console after the holder starts, so the first attach can fail.
        // SAFETY: AttachConsole takes a pid; ned has no console, and `ATTACHED` is held.
        while unsafe { AttachConsole(holder.process.id()) } == 0 {
            if holder.process.try_wait()?.is_some() || std::time::Instant::now() > deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the console holder has no console",
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // SAFETY: plain calls on the console ned is attached to.
        if unsafe { SetConsoleCP(CP_UTF8) == 0 || SetConsoleOutputCP(CP_UTF8) == 0 } {
            return Err(io::Error::last_os_error());
        }
        Ok(holder)
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        // SAFETY: FreeConsole leaves the console ned may be attached to (nothing without one).
        unsafe { FreeConsole() };
        self.std.restore();
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// The editor keeps the only handle until process exit, including forced termination. Library
/// children inherit membership even when they bypass the command spawner.
static EDITOR_JOB: OnceLock<OwnedHandle> = OnceLock::new();

/// Let one child leave just the editor job, including when an API starts it
/// without exposing creation flags. Serialize the change with other spawns.
fn outside_editor_job<T>(spawn: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let _inherit = ned_base::spawn_lock::inherit_lock();
    let Some(job) = EDITOR_JOB.get() else {
        return spawn();
    };
    with_silent_breakaway(|flags| set_job_limits(job, flags), spawn)
}

fn with_silent_breakaway<T>(
    set_limits: impl Fn(u32) -> io::Result<()>,
    spawn: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    set_limits(JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK)?;
    let child = spawn();
    // A successful spawn already left a running child for the caller to manage.
    if let Err(err) = set_limits(JOB_OBJECT_LIMIT_BREAKAWAY_OK) {
        tracing::warn!(%err, "could not restore the editor job's breakaway limit");
    }
    child
}

pub(super) fn contain_editor() -> io::Result<()> {
    let job = new_job_object(JOB_OBJECT_LIMIT_BREAKAWAY_OK)?;
    // SAFETY: the job is open and the pseudo handle always denotes this process.
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // Called once at entry, before threads or children start.
    EDITOR_JOB
        .set(job)
        .map_err(|_| io::Error::other("editor job already installed"))?;
    Ok(())
}

fn independent_flags() -> u32 {
    if EDITOR_JOB.get().is_some() {
        CREATE_BREAKAWAY_FROM_JOB
    } else {
        0
    }
}

/// An enclosing job can forbid breakaway. Retry only that creation error, preserving
/// console flags and any per-command job. Other errors (including elevation) reach the caller.
fn with_breakaway_fallback<T>(flags: u32, mut spawn: impl FnMut(u32) -> io::Result<T>) -> io::Result<T> {
    static WARNED: Once = Once::new();
    match spawn(flags) {
        Err(err)
            if flags & CREATE_BREAKAWAY_FROM_JOB != 0
                && err.raw_os_error() == Some(ERROR_ACCESS_DENIED.cast_signed()) =>
        {
            let child = spawn(flags & !CREATE_BREAKAWAY_FROM_JOB)?;
            WARNED.call_once(|| {
                tracing::warn!(
                    "Windows denied job breakaway. Applications in {}'s job will close with the editor.",
                    crate::PRODUCT_NAME
                );
            });
            Ok(child)
        }
        result => result,
    }
}

fn close_windows(members: &[Pid]) {
    unsafe extern "system" fn visit(hwnd: windows_sys::Win32::Foundation::HWND, data: isize) -> i32 {
        // SAFETY: EnumWindows invokes this callback synchronously while the slice is live.
        let members = unsafe { &*(data as *const &[Pid]) };
        let mut pid = 0;
        // SAFETY: the enumerated window is supplied by the system and pid is writable.
        unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
        if members.contains(&pid) {
            // SAFETY: WM_CLOSE has no parameters and is posted asynchronously.
            unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
        }
        1
    }
    // SAFETY: the callback does not retain the borrowed slice.
    unsafe { EnumWindows(Some(visit), (&raw const members) as isize) };
}

fn new_job_object(extra_limits: u32) -> io::Result<OwnedHandle> {
    // SAFETY: CreateJobObjectW without attributes or a name returns a new handle or null.
    let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle was just created, and nothing else owns it.
    let job = unsafe { OwnedHandle::from_raw_handle(handle) };
    set_job_limits(&job, extra_limits)?;
    Ok(job)
}

pub(crate) fn set_job_limits(job: &OwnedHandle, extra_limits: u32) -> io::Result<()> {
    apply_job_limits(job, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | extra_limits)
}

fn apply_job_limits(job: &OwnedHandle, flags: u32) -> io::Result<()> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = flags;
    // SAFETY: the handle is live and the buffer is the information class's structure.
    if unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_u32::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

struct AttributeList(Vec<usize>);

impl AttributeList {
    fn new() -> io::Result<AttributeList> {
        let mut size = 0;
        // SAFETY: the first call only reports the size the list needs (it fails with that size set).
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 2, 0, &raw mut size) };
        let mut list = AttributeList(vec![0; size.div_ceil(size_of::<usize>())]);
        // SAFETY: the buffer is at least `size` bytes, aligned for the list.
        if unsafe { InitializeProcThreadAttributeList(list.as_ptr(), 2, 0, &raw mut size) } == 0 {
            // Nothing to delete: the list was not initialised.
            list.0 = Vec::new();
            return Err(io::Error::last_os_error());
        }
        Ok(list)
    }

    fn as_ptr(&mut self) -> *mut c_void {
        self.0.as_mut_ptr().cast()
    }

    /// Sets `attribute` to the `len` bytes at `value`, which must outlive the list's use.
    fn set(&mut self, attribute: u32, value: *const c_void, len: usize) -> io::Result<()> {
        // SAFETY: the list has space for both attributes; the caller keeps `value` alive.
        let ok = unsafe {
            UpdateProcThreadAttribute(
                self.as_ptr(),
                0,
                attribute as usize,
                value,
                len,
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            // SAFETY: the list was initialised and is deleted once.
            unsafe { DeleteProcThreadAttributeList(self.as_ptr()) };
        }
    }
}

fn checked_wide(s: &OsStr) -> io::Result<Vec<u16>> {
    let mut units: Vec<u16> = s.encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a NUL in a string"));
    }
    units.push(0);
    Ok(units)
}

fn system_cmd() -> std::path::PathBuf {
    std::env::var_os("SystemRoot")
        .map_or_else(|| Path::new(r"C:\Windows").to_path_buf(), Into::into)
        .join(r"System32\cmd.exe")
}

/// Batch files need cmd quoting to protect `%` and `&`. Other programs use C runtime
/// quoting unless the caller supplies a raw command line.
pub(crate) fn command_line(cmd: &SpawnCommand, program: &Path) -> io::Result<(Vec<u16>, Vec<u16>)> {
    let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidInput, what.to_owned());
    if is_batch(program) {
        let cmd_exe = system_cmd();
        let text = |s: &OsStr| {
            s.to_str()
                .map(str::to_owned)
                .ok_or_else(|| invalid("a batch file takes Unicode text"))
        };
        let mut line = String::from(r#"cmd.exe /e:ON /v:OFF /d /s /c ""#);
        line.push_str(&ShellKind::Cmd.quote(&text(program.as_os_str())?));
        for arg in &cmd.args {
            let arg = text(arg)?;
            if arg.contains(['\r', '\n']) {
                return Err(invalid("a line break cannot reach a batch file"));
            }
            line.push(' ');
            if cmd.raw_args {
                line.push_str(&arg);
            } else {
                line.push_str(&ShellKind::Cmd.quote(&arg));
            }
        }
        line.push('"');
        return Ok((
            checked_wide(cmd_exe.as_os_str())?,
            checked_wide(OsStr::new(&line))?,
        ));
    }
    let mut line: Vec<u16> = Vec::new();
    let program_name: Vec<u16> = cmd.program.encode_wide().collect();
    if program_name.contains(&u16::from(b'"')) {
        return Err(invalid("a program's name cannot hold a quote"));
    }
    // The program as the first word, always in quotes: the C runtime takes it to the next quote.
    line.push(u16::from(b'"'));
    line.extend(&program_name);
    line.push(u16::from(b'"'));
    for arg in &cmd.args {
        line.push(u16::from(b' '));
        if cmd.raw_args {
            line.extend(arg.encode_wide());
        } else {
            quote_arg(&mut line, arg);
        }
    }
    if line.contains(&0) {
        return Err(invalid("a NUL in an argument"));
    }
    line.push(0);
    Ok((checked_wide(program.as_os_str())?, line))
}

/// Cygwin and MSYS also split on line breaks. Double backslashes before quotes and add
/// one more for a literal quote.
pub(crate) fn quote_arg(line: &mut Vec<u16>, arg: &OsStr) {
    let units: Vec<u16> = arg.encode_wide().collect();
    let quote = units.is_empty()
        || units
            .iter()
            .any(|&c| matches!(u8::try_from(c), Ok(b' ' | b'\t' | b'\n' | b'\r' | 0x0b)));
    if quote {
        line.push(u16::from(b'"'));
    }
    let mut backslashes = 0;
    for &c in &units {
        if c == u16::from(b'\\') {
            backslashes += 1;
        } else {
            if c == u16::from(b'"') {
                line.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes + 1));
            }
            backslashes = 0;
        }
        line.push(c);
    }
    if quote {
        line.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes));
        line.push(u16::from(b'"'));
    }
}

/// cmd skips the working directory for bare names. Child processes inherit this setting.
const PATH_ONLY: &str = "NoDefaultCurrentDirectoryInExePath";

/// Batch wrappers often invoke tools like `node` by bare name. Prevent a local `node.exe`
/// in an untrusted working directory from taking precedence. Leave typed cmd lines alone.
fn child_environment(cmd: &SpawnCommand, program: &Path) -> Vec<u16> {
    if !is_batch(program) || crate::env::var(&cmd.env, PATH_ONLY).is_some() {
        return environment_block(&cmd.env);
    }
    let mut env = cmd.env.clone();
    env.push((PATH_ONLY.into(), "1".into()));
    environment_block(&env)
}

/// Windows expects case-insensitive name order and a final empty string. Keep the first
/// spelling and last value. One invalid entry would make `CreateProcessW` fail.
pub(crate) fn environment_block(env: &[(OsString, OsString)]) -> Vec<u16> {
    let mut entries = BTreeMap::new();
    for (name, value) in env {
        let key: Vec<u16> = crate::env::name_key(name).encode_wide().collect();
        let value: Vec<u16> = value.encode_wide().collect();
        if key.is_empty() || key[1..].contains(&u16::from(b'=')) || key.contains(&0) || value.contains(&0) {
            continue;
        }
        let entry = entries.entry(key).or_insert((name, Vec::new()));
        entry.1 = value;
    }
    let mut block: Vec<u16> = Vec::new();
    for (name, value) in entries.into_values() {
        block.extend(name.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value);
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

fn size_of_u32<T>() -> u32 {
    u32::try_from(size_of::<T>()).unwrap_or(u32::MAX)
}

#[cfg(test)]
pub(super) fn wait_for_marker(path: &Path) {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(20);
    while !path.exists() {
        assert!(Instant::now() < deadline, "waiting for {}", path.display());
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
pub(crate) fn idle_job() -> Arc<Job> {
    idle_job_with(PipeSetup::default())
}

#[cfg(test)]
fn idle_job_with(setup: PipeSetup) -> Arc<Job> {
    let cmd = SpawnCommand {
        program: OsString::from("ping.exe"),
        args: ["-n", "30", "127.0.0.1"].map(OsString::from).to_vec(),
        cwd: std::env::temp_dir(),
        env: std::env::vars_os().collect(),
        session: super::spawn::Session::Group,
        raw_args: false,
    };
    let resolved = super::spawn::resolve(&cmd).expect("ping is found");
    let null = open_null().expect("NUL opens");
    let raw = null.as_raw_handle();
    start(
        &cmd,
        &resolved,
        &Stdio::Handles([raw, raw, raw]),
        Console::Hidden,
        setup,
    )
    .expect("starts")
}

#[cfg(test)]
pub(crate) fn register_under(pid: Pid, job: Arc<Job>) -> Option<Arc<Job>> {
    JOBS.lock()
        .insert(pid, Arc::downgrade(&job))
        .and_then(|old| old.upgrade())
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::System::JobObjects::IsProcessInJob;

    use super::super::spawn::CLIENT_WAITS_ENV;
    use super::*;

    #[test]
    fn a_server_job_ends_when_the_last_job_handle_closes() {
        let job = idle_job_with(PipeSetup {
            independent_children: true,
            ..PipeSetup::default()
        });
        let leader = job.leader.try_clone().expect("process handle");
        assert!(!job.leader_exited());
        JOBS.lock().remove(&job.pid());
        drop(job);
        // SAFETY: the process handle stays open while we wait for the job's close to end it.
        let ended = unsafe { WaitForSingleObject(leader.as_raw_handle(), 10_000) };
        assert_eq!(ended, WAIT_OBJECT_0);
    }

    /// Force an actual breakaway denial in a private editor. An outer job alone can allow
    /// partial breakaway, so apply the restriction to the innermost job.
    #[test]
    fn denied_breakaway_still_starts_applications_helpers_and_handoffs() {
        use std::io::Write as _;
        use std::os::windows::process::CommandExt as _;
        use std::process::{Command, Stdio};

        const TEST: &str =
            "proc::windows::tests::denied_breakaway_still_starts_applications_helpers_and_handoffs";
        const EDITOR: &str = "NED_TEST_DENIED_BREAKAWAY";
        if std::env::var_os(EDITOR).is_none() {
            let dir = crate::test_tools::Scratch::new("denied-breakaway").unwrap();
            let mut editor = Command::new(std::env::current_exe().unwrap());
            editor.args(["--exact", TEST]).env(EDITOR, "1").current_dir(&*dir);
            assert!(
                ned_base::spawn_lock::spawn(&mut editor)
                    .unwrap()
                    .wait()
                    .unwrap()
                    .success()
            );
            return;
        }
        contain_editor().unwrap();
        let job = EDITOR_JOB.get().unwrap();
        set_job_limits(job, 0).unwrap();
        let mut helper = Command::new(system_cmd());
        helper
            .args(["/d", "/q", "/k"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB);
        let denied = ned_base::spawn_lock::spawn(&mut helper).unwrap_err();
        assert_eq!(denied.raw_os_error(), Some(ERROR_ACCESS_DENIED.cast_signed()));

        let mut child = spawn_independent(&mut helper, CREATE_NO_WINDOW).unwrap();
        let mut member = 0;
        // SAFETY: both handles are open and the result is writable.
        let ok = unsafe { IsProcessInJob(child.as_raw_handle(), job.as_raw_handle(), &raw mut member) };
        assert!(ok != 0 && member != 0, "the helper inherited the editor job");
        child.stdin.take().unwrap().write_all(b"exit 17\r\n").unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(17));

        let app = SpawnCommand {
            program: system_cmd().into_os_string(),
            args: ["/d", "/c", "echo opened>app.ready"].map(OsString::from).to_vec(),
            cwd: std::env::current_dir().unwrap(),
            env: std::env::vars_os().collect(),
            session: super::super::Session::New,
            raw_args: true,
        };
        start_hidden(&app).unwrap();
        wait_for_marker(Path::new("app.ready"));
        let mut next = Command::new(system_cmd());
        next.args(["/d", "/c"]).raw_arg("echo started>next.ready");
        hand_over(next).unwrap();
        wait_for_marker(Path::new("next.ready"));
    }

    #[test]
    fn a_failed_successor_notification_closes_the_waiters_copy() {
        use windows_sys::Win32::System::Threading::PROCESS_DUP_HANDLE;
        let waiter = open_process(std::process::id(), PROCESS_DUP_HANDLE).unwrap();
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "exit 7"])
            .spawn()
            .unwrap();
        let mut duplicate = std::ptr::null_mut();
        let result = transfer_successor(&waiter, &child, |remote| {
            duplicate = remote;
            Err(io::ErrorKind::BrokenPipe.into())
        });
        let mut code = 0;
        // SAFETY: a stale handle fails the query. The exit-code output is valid.
        let open = unsafe { GetExitCodeProcess(duplicate, &raw mut code) };
        child.wait().unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        assert!(!duplicate.is_null());
        assert_eq!(open, 0);
    }

    #[test]
    fn a_pid_waiter_and_a_handle_relay_never_exchange_records() {
        const STAGE: &str = "NED_TEST_PID_WAITER_STAGE";
        let mut next = std::process::Command::new(std::env::current_exe().unwrap());
        next.args([
            "--exact",
            "proc::windows::tests::a_pid_waiter_and_a_handle_relay_never_exchange_records",
            "--test-threads=1",
        ]);
        match std::env::var(STAGE).as_deref() {
            Ok("first") => {
                contain_editor().unwrap();
                assert!(restart_waiter().is_none());
                next.env(STAGE, "second");
                panic!("{}", crate::proc::replace_process(next, None));
            }
            Ok("second") => {
                contain_editor().unwrap();
                let value = std::env::var(RESTART_WAITER_ENV).unwrap();
                assert!(
                    value.parse::<usize>().is_err(),
                    "a PID relay must ignore this pipe"
                );
                assert!(std::env::var_os(CLIENT_WAITS_ENV).is_some());
                // A child that cannot decode the pipe must wait or its own waiter will kill the job.
                next.env(STAGE, "last").env_remove(RESTART_WAITER_ENV);
                std::process::exit(wait_for_replacements(start_with_pipe(next, None).unwrap()));
            }
            Ok("last") => std::process::exit(23),
            _ => {
                let (read, write) = successor_pipe().unwrap();
                next.env(STAGE, "first")
                    .env_remove(CLIENT_WAITS_ENV)
                    .env(RESTART_WAITER_ENV, (write.as_raw_handle() as usize).to_string());
                let mut child = {
                    let _inherit = ned_base::spawn_lock::inherit_lock();
                    spawn_handing(&mut next, Some(&write)).unwrap()
                };
                assert_eq!(child.wait().unwrap().code(), Some(23));
                let mut available = 0;
                // SAFETY: both ends are live and the count output is valid.
                let ok = unsafe {
                    PeekNamedPipe(
                        read.as_raw_handle(),
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        &raw mut available,
                        std::ptr::null_mut(),
                    )
                };
                assert_ne!(ok, 0);
                assert_eq!(available, 0);
            }
        }
    }

    const RESTART_STAGE: &str = "NED_TEST_RESTART_STAGE";
    const RESTART_DIR: &str = "NED_TEST_RESTART_DIR";

    fn restart_into_stage(stage: u32) -> ! {
        let mut next = std::process::Command::new(std::env::current_exe().expect("this test"));
        next.args([
            "--exact",
            "proc::windows::tests::restarts_the_client_waits_for_leave_one_waiter_and_one_editor",
            "--test-threads=1",
            "--nocapture",
        ])
        .env(RESTART_STAGE, stage.to_string());
        let err = crate::proc::replace_process(next, None);
        panic!("stage {stage} did not start: {err}");
    }

    #[test]
    fn restarts_the_client_waits_for_leave_one_waiter_and_one_editor() {
        use std::time::Duration;
        if let Some(stage) = std::env::var_os(RESTART_STAGE) {
            contain_editor().unwrap();
            let dir = std::path::PathBuf::from(std::env::var_os(RESTART_DIR).expect("the folder"));
            let own = std::process::id().to_string();
            match stage.to_str() {
                Some("0") => {
                    std::fs::write(dir.join("waiter"), own).unwrap();
                    restart_into_stage(1);
                }
                Some("1") => {
                    crate::proc::adopt_restart_role();
                    assert!(restart_waiter().is_some(), "the waiter's pipe was handed on");
                    std::fs::write(dir.join("first"), own).unwrap();
                    restart_into_stage(2);
                }
                _ => {
                    assert!(restart_waiter().is_some(), "handed on again");
                    let pid = |name: &str| -> Pid {
                        std::fs::read_to_string(dir.join(name)).unwrap().parse().unwrap()
                    };
                    let first = Process::open(pid("first"));
                    // The first editor exits once it named this one; it may still be on its way out.
                    let gone = first.map_or(true, |first| {
                        // SAFETY: the handle is open with the synchronize right.
                        unsafe { WaitForSingleObject(first.0.as_raw_handle(), 10_000) == WAIT_OBJECT_0 }
                    });
                    let waiter = Process::open(pid("waiter")).is_ok_and(|waiter| waiter.runs());
                    std::fs::write(dir.join("last"), format!("{gone} {waiter}")).unwrap();
                    std::process::exit(7);
                }
            }
        }
        let dir = crate::test_tools::Scratch::new("restart-chain").expect("a scratch folder");
        let mut client = std::process::Command::new(std::env::current_exe().expect("this test"));
        client
            .args([
                "--exact",
                "proc::windows::tests::restarts_the_client_waits_for_leave_one_waiter_and_one_editor",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(RESTART_STAGE, "0")
            .env(RESTART_DIR, &*dir)
            .env(CLIENT_WAITS_ENV, "1")
            .env_remove(RESTART_WAITER_ENV)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut waiter = ned_base::spawn_lock::spawn(&mut client).expect("the first ned starts");
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = waiter.try_wait().expect("waits") {
                break status;
            }
            assert!(std::time::Instant::now() < deadline, "the chain ended");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(
            std::fs::read_to_string(dir.join("last")).ok().as_deref(),
            Some("true true"),
            "the first editor had exited and the waiter ran while the last editor ran"
        );
        assert_eq!(
            status.code(),
            Some(7),
            "the waiter exits with the last editor's code"
        );
    }

    const STALE_STDOUT: &str = "NED_TEST_REPLACEMENT_WITH_STALE_STDOUT";

    #[test]
    fn a_replacement_starts_without_a_stale_standard_handle() {
        if std::env::var_os(STALE_STDOUT).is_some() {
            // SAFETY: GetStdHandle takes a plain number.
            let stdout = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
            // This unused handle value stands in for a closed handle. A real closed handle's value
            // could be reused before the test checks it.
            let closed: HANDLE = std::ptr::without_provenance_mut(0x0FFF_FFFC);
            // SAFETY: standard output set to a value that is no handle, put back below.
            unsafe { SetStdHandle(STD_OUTPUT_HANDLE, closed) };
            assert!(
                is_stale_standard_handle(STD_OUTPUT_HANDLE),
                "a stale standard output"
            );
            let inherited = std::process::Command::new("cmd.exe")
                .args(["/D", "/C", "exit 0"])
                .status();
            let mut quick = std::process::Command::new("cmd.exe");
            quick.args(["/D", "/C", "exit 0"]);
            let started = start_replacement(quick).map(|mut done| done.child.wait());
            // SAFETY: standard output back to the value it had.
            unsafe { SetStdHandle(STD_OUTPUT_HANDLE, stdout) };
            assert!(
                matches!(&inherited, Err(err) if err.raw_os_error() == Some(6)),
                "inheriting it fails as `server.restart` did: {inherited:?}"
            );
            assert!(
                matches!(&started, Ok(Ok(status)) if status.code() == Some(0)),
                "{started:?}"
            );
            return;
        }
        let ran = std::process::Command::new(std::env::current_exe().expect("this test"))
            .args([
                "--exact",
                "proc::windows::tests::a_replacement_starts_without_a_stale_standard_handle",
                "--test-threads=1",
            ])
            .env(STALE_STDOUT, "1")
            .output()
            .expect("the test runs");
        let shown = String::from_utf8_lossy(&ran.stdout);
        assert!(
            ran.status.success() && shown.contains("1 passed"),
            "{shown}{}",
            String::from_utf8_lossy(&ran.stderr)
        );
    }
}
