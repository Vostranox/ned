// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The seccomp supervisor must never allocate or take a lock a suspended thread could hold.
//! Even a thread queued behind the current notification may hold the allocator or backtrace lock.

#![allow(
    unsafe_code,
    reason = "the notification ioctls, poll(2), tgkill(2), process_vm_readv(2) and write(2)"
)]

use std::ffi::c_int;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::mem;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use super::seccomp::{AUDIT_ARCH, Call, load_filter};
use super::stack::{self, Slot, Stack, current_tid};
use super::symbols::Symbols;
use super::{Attribution, AuditError, Tid, Violation};

const PATH_KEPT: usize = 512;
const THREAD_NAME: usize = 32;
const KEPT: usize = 128;
const PENDING: usize = 16;
const STACK_WAIT: Duration = Duration::from_secs(1);
const POLL_MS: c_int = 20;
/// In `/proc`'s `SigBlk` mask, bit zero represents signal 1.
const SIGSYS_BIT: u64 = 1 << (libc::SIGSYS - 1);
/// glibc's `free` reads this once per process. Whichever thread frees enough first
/// triggers the read, regardless of the work being audited.
const ALLOCATOR_SETTING: &[u8] = b"/proc/sys/vm/overcommit_memory";
/// Use the smallest page size so reads never cross a page boundary.
const PAGE: usize = 4096;

#[derive(Clone, Copy)]
pub(super) struct Bytes<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> Bytes<N> {
    const fn new() -> Self {
        Self { buf: [0; N], len: 0 }
    }

    fn as_slice(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    fn is_full(&self) -> bool {
        self.len == N
    }
}

impl<const N: usize> Write for Bytes<N> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = data.len().min(N - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&data[..n]);
        self.len += n;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy)]
#[allow(
    clippy::large_enum_variant,
    reason = "a fixed size is the point: the supervisor never allocates"
)]
pub(super) enum Detail {
    Nothing,
    /// `cut` means the copy stopped before the terminating NUL.
    Path {
        path: Bytes<PATH_KEPT>,
        cut: bool,
    },
    BadAddress,
    Flags(u64),
}

impl Detail {
    pub(super) fn is_empty_path(&self) -> bool {
        matches!(self, Detail::Path { path, .. } if path.len == 0)
    }

    fn is_path(&self, path: &[u8]) -> bool {
        matches!(self, Detail::Path { path: found, cut: false } if found.as_slice() == path)
    }

    fn write_raw(&self, out: &mut impl Write) -> io::Result<()> {
        match self {
            Detail::Nothing => Ok(()),
            Detail::Path { path, cut } => {
                out.write_all(path.as_slice())?;
                if *cut {
                    out.write_all("…".as_bytes())?;
                }
                Ok(())
            }
            Detail::BadAddress => out.write_all(b"<bad address>"),
            Detail::Flags(flags) => write!(out, "flags {flags:#x}"),
        }
    }
}

impl fmt::Display for Detail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Detail::Nothing => Ok(()),
            Detail::Path { path, cut } => {
                f.write_str(&String::from_utf8_lossy(path.as_slice()))?;
                if *cut {
                    f.write_str("…")?;
                }
                Ok(())
            }
            Detail::BadAddress => f.write_str("<bad address>"),
            Detail::Flags(flags) => write!(f, "flags {flags:#x}"),
        }
    }
}

#[derive(Clone, Copy)]
struct Record {
    call: &'static Call,
    tid: Tid,
    thread: Bytes<THREAD_NAME>,
    detail: Detail,
    stack: Stack,
}

impl Record {
    /// A suspended thread may hold the `std::io::stderr()` lock. Use one write(2).
    fn report_now(&self) {
        let mut line = Bytes::<{ PATH_KEPT + 128 }>::new();
        // Only a full buffer can stop these writes. Keep the truncated line.
        let _ = write!(line, "[ned][audit] {}(", self.call.name);
        let _ = self.detail.write_raw(&mut line);
        let _ = line.write_all(b") on thread ");
        let _ = line.write_all(self.thread.as_slice());
        let _ = line.write_all(b"\n");
        // SAFETY: write(2) of `line.len` initialized bytes to the process's standard error.
        unsafe { libc::write(libc::STDERR_FILENO, line.buf.as_ptr().cast(), line.len) };
    }

    fn violation(&self, symbols: &mut Symbols) -> Violation {
        Violation {
            syscall: self.call.name,
            detail: self.detail.to_string(),
            thread: String::from_utf8_lossy(self.thread.as_slice()).into_owned(),
            tid: self.tid,
            backtrace: symbols.describe(self.stack.frames()),
        }
    }
}

pub(super) struct Found {
    /// Neither reader nor supervisor may allocate under this lock.
    records: Mutex<Vec<Record>>,
    omitted: AtomicUsize,
    pending: AtomicUsize,
    ended: AtomicBool,
}

impl Found {
    fn new() -> Found {
        Found {
            records: Mutex::new(Vec::with_capacity(KEPT)),
            omitted: AtomicUsize::new(0),
            pending: AtomicUsize::new(0),
            ended: AtomicBool::new(false),
        }
    }

    pub(super) fn violations(&self) -> Vec<Violation> {
        self.ended.store(true, Ordering::SeqCst);
        // A thread blocking `SIGSYS` can only supply its stack after the syscall returns.
        // Wait past the supervisor's deadline so it can record violations without a stack.
        let deadline = Instant::now() + 2 * STACK_WAIT;
        while self.pending.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut kept = Vec::with_capacity(KEPT);
        kept.extend_from_slice(&self.records.lock().unwrap_or_else(PoisonError::into_inner));
        let mut symbols = Symbols::of_this_process();
        kept.iter().map(|record| record.violation(&mut symbols)).collect()
    }

    pub(super) fn omitted(&self) -> usize {
        self.omitted.load(Ordering::SeqCst)
    }

    /// A reader may run as soon as a blocked syscall resumes, before the stack arrives.
    fn await_stack(&self, blocked: bool, resume: impl FnOnce()) {
        self.pending.fetch_add(1, Ordering::SeqCst);
        if blocked {
            resume();
        }
    }

    fn record(&self, record: &Record) {
        record.report_now();
        let mut records = self.records.lock().unwrap_or_else(PoisonError::into_inner);
        if records.len() < KEPT {
            records.push(*record);
        } else {
            self.omitted.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }
}

pub(super) fn install(counts: Attribution) -> Result<Arc<Found>, AuditError> {
    let Some(arch) = AUDIT_ARCH else {
        return Err(AuditError::Unsupported);
    };
    stack::prepare()?;
    let found = Arc::new(Found::new());
    let supervisor = Supervisor {
        counts,
        found: Arc::clone(&found),
        pending: Vec::with_capacity(PENDING),
    };
    // The supervisor starts before the filter exists, so it is never filtered itself.
    let (listener_tx, listener_rx) = mpsc::channel::<OwnedFd>();
    let (serving_tx, serving_rx) = mpsc::channel::<()>();
    ned_base::thread::builder()
        .name("ned-audit".to_owned())
        .spawn(move || {
            let Ok(listener) = listener_rx.recv() else {
                return;
            };
            // Warm up `/proc` reads before an audited thread can hold the allocator's locks.
            let me = current_tid();
            let _ = (thread_name(me), blocks_sigsys(me));
            if serving_tx.send(()).is_ok() {
                supervisor.serve(&listener);
            }
        })?;
    let listener = load_filter(arch)?;
    let ended = || io::Error::other("the audit's supervisor ended");
    listener_tx.send(listener).map_err(|_| ended())?;
    serving_rx.recv().map_err(|_| ended())?;
    Ok(found)
}

struct Pending {
    record: Record,
    slot: &'static Slot,
    /// The original notification ID, or `None` if the thread blocked `SIGSYS` and resumed.
    held: Option<u64>,
    since: Instant,
}

impl Pending {
    /// Even after the timeout, the slot belongs to the handler while it writes.
    fn settle(&mut self, listener: &OwnedFd) -> bool {
        let overdue = self.since.elapsed() >= STACK_WAIT;
        // A held thread's stack comes with its restarted syscall, which `Supervisor::decide` sees.
        let stack = if self.held.is_none() || overdue {
            self.slot.take()
        } else {
            None
        };
        if let Some(stack) = stack {
            self.record.stack = stack;
        } else if !overdue || !self.slot.abandon() {
            return false;
        }
        if let Some(id) = self.held {
            answer(listener, id);
        }
        true
    }
}

struct Supervisor {
    counts: Attribution,
    found: Arc<Found>,
    pending: Vec<Pending>,
}

enum Wake {
    Notification,
    Quiet,
    Orphaned,
}

impl Supervisor {
    fn serve(mut self, listener: &OwnedFd) {
        loop {
            self.settle_pending(listener);
            let timeout = if self.pending.is_empty() { -1 } else { POLL_MS };
            match wait(listener, timeout) {
                Wake::Notification => {}
                Wake::Quiet => continue,
                Wake::Orphaned => return self.finish_all(),
            }
            match receive(listener) {
                Ok(Some(request)) => self.decide(listener, &request),
                Ok(None) => {}
                Err(_) => return self.finish_all(),
            }
        }
    }

    fn decide(&mut self, listener: &OwnedFd, request: &libc::seccomp_notif) {
        let Ok(tid) = Tid::try_from(request.pid) else {
            return answer(listener, request.id);
        };
        let pending = self.pending.iter().position(|p| p.record.tid == tid);
        if let Some(at) = pending
            && self.pending[at].held.is_some()
        {
            // The held syscall, restarted once the handler ran.
            answer(listener, request.id);
            if let Some(stack) = self.pending[at].slot.take() {
                let mut done = self.pending.swap_remove(at);
                done.record.stack = stack;
                self.keep(&done);
            }
            return;
        }
        match self.violation(listener, request, tid) {
            // A thread whose stack is still on its way (it blocks `SIGSYS`) cannot be asked again.
            Some(record) if pending.is_some() => {
                self.found.record(&record);
                answer(listener, request.id);
            }
            Some(record) => self.ask_for_stack(listener, request.id, record),
            None => answer(listener, request.id),
        }
    }

    fn violation(&self, listener: &OwnedFd, request: &libc::seccomp_notif, tid: Tid) -> Option<Record> {
        let call = Call::of(request.data.nr)?;
        // Children inherit the filter. Check attribution before reading any memory.
        if self.found.ended() || !(self.counts)(tid) {
            return None;
        }
        let detail = call.shape.describe(&request.data.args)?;
        if detail.is_path(ALLOCATOR_SETTING) {
            return None;
        }
        // The path was copied from a thread the kernel still holds; otherwise the copy means nothing.
        valid(listener, request.id).then(|| Record {
            call,
            tid,
            thread: thread_name(tid),
            detail,
            stack: Stack::EMPTY,
        })
    }

    /// `SIGSYS` interrupts the syscall. `SA_RESTART` lets us answer the restarted notification.
    /// A thread blocking the signal must resume first so it can run the handler.
    fn ask_for_stack(&mut self, listener: &OwnedFd, id: u64, record: Record) {
        let slot = if self.pending.len() < PENDING {
            Slot::claim(record.tid)
        } else {
            None
        };
        let Some(slot) = slot else {
            self.found.record(&record);
            return answer(listener, id);
        };
        let blocked = blocks_sigsys(record.tid);
        // SAFETY: tgkill(2) to a thread of this process, which the kernel holds in the syscall.
        if unsafe { libc::tgkill(libc::getpid(), record.tid, libc::SIGSYS) } != 0 {
            slot.release();
            self.found.record(&record);
            return answer(listener, id);
        }
        // Queue the signal before resuming so it arrives inside the call that made the syscall.
        self.found.await_stack(blocked, || answer(listener, id));
        self.pending.push(Pending {
            record,
            slot,
            held: (!blocked).then_some(id),
            since: Instant::now(),
        });
    }

    fn settle_pending(&mut self, listener: &OwnedFd) {
        let mut at = 0;
        while at < self.pending.len() {
            if self.pending[at].settle(listener) {
                let done = self.pending.swap_remove(at);
                self.keep(&done);
            } else {
                at += 1;
            }
        }
    }

    fn finish_all(&mut self) {
        while let Some(mut done) = self.pending.pop() {
            if let Some(stack) = done.slot.release() {
                done.record.stack = stack;
            }
            self.keep(&done);
        }
    }

    fn keep(&self, done: &Pending) {
        self.found.record(&done.record);
        self.found.pending.fetch_sub(1, Ordering::SeqCst);
    }
}

fn wait(listener: &OwnedFd, timeout_ms: c_int) -> Wake {
    let mut poll = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd.
    if unsafe { libc::poll(&raw mut poll, 1, timeout_ms) } <= 0 {
        Wake::Quiet
    } else if poll.revents & libc::POLLIN != 0 {
        Wake::Notification
    } else {
        // POLLHUP: the filter has no thread left.
        Wake::Orphaned
    }
}

/// A signal or thread exit can cancel a notification between poll and receive (`ENOENT`).
fn receive(listener: &OwnedFd) -> io::Result<Option<libc::seccomp_notif>> {
    // SAFETY: a zeroed `seccomp_notif` is what SECCOMP_IOCTL_NOTIF_RECV expects.
    let mut request: libc::seccomp_notif = unsafe { mem::zeroed() };
    // SAFETY: the ioctl fills `request`, which is valid for writes.
    let received = unsafe {
        libc::ioctl(
            listener.as_raw_fd(),
            libc::SECCOMP_IOCTL_NOTIF_RECV,
            &raw mut request,
        )
    };
    if received == 0 {
        return Ok(Some(request));
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EINTR | libc::ENOENT) => Ok(None),
        _ => Err(err),
    }
}

fn answer(listener: &OwnedFd, id: u64) {
    let response = libc::seccomp_notif_resp {
        id,
        val: 0,
        error: 0,
        flags: libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32,
    };
    // SAFETY: the ioctl reads `response`; a notification that is gone (its thread interrupted or dead)
    // answers ENOENT, which needs nothing.
    unsafe {
        libc::ioctl(
            listener.as_raw_fd(),
            libc::SECCOMP_IOCTL_NOTIF_SEND,
            &raw const response,
        );
    }
}

fn valid(listener: &OwnedFd, id: u64) -> bool {
    // SAFETY: the ioctl reads the id.
    unsafe {
        libc::ioctl(
            listener.as_raw_fd(),
            libc::SECCOMP_IOCTL_NOTIF_ID_VALID,
            &raw const id,
        ) == 0
    }
}

/// Read a page at a time so an unmapped page after the NUL cannot invalidate the path.
pub(super) fn path_at(address: u64) -> Detail {
    let Ok(mut at) = usize::try_from(address) else {
        return Detail::BadAddress;
    };
    let mut path = Bytes::<PATH_KEPT>::new();
    while !path.is_full() {
        let chunk = (PAGE - at % PAGE).min(PATH_KEPT - path.len);
        let local = libc::iovec {
            iov_base: path.buf[path.len..].as_mut_ptr().cast(),
            iov_len: chunk,
        };
        let remote = libc::iovec {
            iov_base: std::ptr::without_provenance_mut(at),
            iov_len: chunk,
        };
        // SAFETY: the kernel writes at most `chunk` bytes to `local`, which lie inside `path.buf`, and
        // checks the remote range itself, failing with EFAULT where nothing is mapped.
        let read =
            unsafe { libc::process_vm_readv(libc::getpid(), &raw const local, 1, &raw const remote, 1, 0) };
        let read = match usize::try_from(read) {
            Ok(read) if read > 0 => read,
            _ if path.len == 0 => return Detail::BadAddress,
            _ => return Detail::Path { path, cut: true },
        };
        if let Some(end) = path.buf[path.len..path.len + read].iter().position(|b| *b == 0) {
            path.len += end;
            return Detail::Path { path, cut: false };
        }
        path.len += read;
        at += read;
    }
    Detail::Path { path, cut: true }
}

fn thread_name(tid: Tid) -> Bytes<THREAD_NAME> {
    match task_file::<THREAD_NAME>(tid, "comm") {
        Some(mut name) => {
            name.len = name.as_slice().strip_suffix(b"\n").map_or(name.len, <[u8]>::len);
            name
        }
        None => {
            let mut name = Bytes::new();
            let _ = write!(name, "tid {tid}");
            name
        }
    }
}

/// The held thread cannot change its signal mask. If the mask is unreadable,
/// hold the thread for at most [`STACK_WAIT`].
fn blocks_sigsys(tid: Tid) -> bool {
    const STATUS_BYTES: usize = 4096;
    task_file::<STATUS_BYTES>(tid, "status").is_some_and(|status| {
        status
            .as_slice()
            .split(|b| *b == b'\n')
            .find_map(|line| line.strip_prefix(b"SigBlk:"))
            .and_then(|mask| std::str::from_utf8(mask).ok())
            .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
            .is_some_and(|mask| mask & SIGSYS_BIT != 0)
    })
}

fn task_file<const N: usize>(tid: Tid, name: &str) -> Option<Bytes<N>> {
    let mut path = Bytes::<64>::new();
    write!(path, "/proc/self/task/{tid}/{name}").ok()?;
    let mut file = File::open(std::str::from_utf8(path.as_slice()).ok()?).ok()?;
    let mut contents = Bytes::new();
    while !contents.is_full() {
        match file.read(&mut contents.buf[contents.len..]).ok()? {
            0 => break,
            read => contents.len += read,
        }
    }
    Some(contents)
}
