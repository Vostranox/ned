// SPDX-License-Identifier: Apache-2.0
// Copyright (c) the herdr contributors (https://github.com/herdrdev/herdr), commit dec3156a6f795450d1b1b634f0a0d5cefd056ee3.
// Modifications Copyright (C) 2026 Vostranox: one actor for PTY and pipe jobs, reads of up to 64 KiB handed on in 16 KiB slices, replies ahead of input and bounded, a drain once the process ended; no live handoff, no input submissions.

//! Unix job I/O. The wake pipe lets an idle actor poll indefinitely. Output can trail
//! process exit, but a grandchild can keep a pipe open forever, so drain only until
//! the outputs go quiet or the time limit expires.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, TryRecvError};
use ned_base::{Role, spawn_named, thread, trace};
use parking_lot::Mutex;
use tokio_util::bytes::Bytes;

use super::{
    InputChunk, InputFailure, InputQueue, OutputHandler, PtySize, READ_SIZE, REPLY_LIMIT, SLICE_SIZE, Stream,
    WriteError,
};
use crate::proc::spawn::imp::Io;
use crate::proc::{ChildIo, Group, GroupSignal, Pid};

const DRAIN_QUIET: Duration = Duration::from_millis(50);

const DRAIN_LIMIT: Duration = Duration::from_secs(1);

/// ASCII EOT when the terminal's EOF setting is unavailable or zero.
const DEFAULT_EOF: u8 = 0x04;

/// The most descriptors one poll watches: two outputs, the input, the wake pipe.
const MAX_POLLED: usize = 4;

const MAX_OUTPUTS: usize = 2;

#[derive(Default)]
struct Controls {
    replies: Vec<Bytes>,
    resize: Option<PtySize>,
    exited: bool,
}

#[derive(Default)]
struct Shared {
    input: InputQueue,
    controls: Mutex<Controls>,
    wake: OnceLock<PipeWriter>,
    /// The actor's thread: what it asks itself needs no wake-up.
    actor: OnceLock<ThreadId>,
    stopped: AtomicBool,
    reply_bytes: AtomicUsize,
    master: Mutex<Option<Arc<File>>>,
    quiet: Mutex<Option<Quiet>>,
}

impl Shared {
    fn update(&self, change: impl FnOnce(&mut Controls)) {
        change(&mut self.controls.lock());
        self.wake();
    }

    fn wake(&self) {
        if self.on_actor_thread() {
            return;
        }
        if let Some(wake) = self.wake.get() {
            // A full pipe already wakes the actor; it drains the pipe each time it wakes.
            let _ = (&*wake).write(&[1]);
        }
    }

    fn on_actor_thread(&self) -> bool {
        self.actor
            .get()
            .is_some_and(|actor| *actor == std::thread::current().id())
    }

    fn replies_taken(&self, len: usize) {
        self.reply_bytes.fetch_sub(len, Ordering::AcqRel);
    }
}

pub(crate) struct Handle {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for Handle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Handle")
            .field("input_open", &self.shared.input.sender.lock().is_some())
            .field("started", &self.shared.wake.get().is_some())
            .finish_non_exhaustive()
    }
}

impl Handle {
    pub(super) fn new(takes_input: bool) -> Handle {
        Handle {
            shared: Arc::new(Shared {
                input: InputQueue::new(takes_input),
                ..Shared::default()
            }),
        }
    }

    pub(super) fn start(
        &self,
        name: String,
        pid: Pid,
        io: ChildIo,
        handler: Box<dyn OutputHandler>,
    ) -> io::Result<()> {
        let already = || io::Error::other("the job's I/O runs already");
        if self.shared.wake.get().is_some() {
            return Err(already());
        }
        let fds = Fds::of(io)?;
        let (wake_reader, wake_writer) = std::io::pipe()?;
        set_nonblocking(wake_reader.as_raw_fd())?;
        set_nonblocking(wake_writer.as_raw_fd())?;
        // The wake pipe is in place before the thread exists: a write either finds it, or lands in the queue
        // before the thread's first look at it.
        self.shared.wake.set(wake_writer).map_err(|_| already())?;
        let queue = self.shared.input.start(fds.input.is_some());
        *self.shared.master.lock() = fds.pty.clone();
        let actor = Actor {
            pid,
            outputs: fds.outputs,
            input: fds.input,
            pty: fds.pty,
            queue,
            replies: VecDeque::new(),
            current: None,
            held: None,
            wrote_input: false,
            echo: Echo::default(),
            drain: None,
            shared: Arc::clone(&self.shared),
            wake: wake_reader,
            handler,
            buf: vec![0; READ_SIZE].into_boxed_slice(),
        };
        spawn_named(name, Role::Pty, move || actor.serve())
            .map(drop)
            .inspect_err(|_| {
                self.shared.stopped.store(true, Ordering::Release);
                self.shared.master.lock().take();
            })
    }

    pub(super) fn abandon(&self) {
        self.shared.input.abandon();
    }

    pub(super) fn write(&self, chunk: InputChunk) -> Result<(), WriteError> {
        self.shared.input.write(chunk)?;
        self.shared.wake();
        Ok(())
    }

    pub(super) fn reply(&self, bytes: Bytes) {
        let shared = &self.shared;
        if bytes.is_empty() || shared.wake.get().is_none() || shared.stopped.load(Ordering::Acquire) {
            return;
        }
        let len = bytes.len();
        if shared.reply_bytes.fetch_add(len, Ordering::AcqRel) + len > REPLY_LIMIT {
            shared.replies_taken(len);
            return;
        }
        shared.update(|c| c.replies.push(bytes));
    }

    pub(super) fn close_input(&self) {
        // The actor sees the queue disconnect once it has written every chunk before it.
        self.shared.input.close();
        self.shared.wake();
    }

    pub(super) fn resize(&self, size: PtySize) {
        self.shared.update(|c| c.resize = Some(size));
    }

    pub(super) fn hidden_input(&self) -> bool {
        // A program can turn echo off after printing its prompt. Read the flags at the key,
        // without waiting for the actor to see more output.
        let quiet = self.shared.quiet.lock();
        self.settings().is_some_and(|s| {
            s.c_lflag & (libc::ICANON | libc::ECHO) == libc::ICANON
                && !quiet.as_ref().is_some_and(|q| q.matches(&s))
        })
    }

    fn settings(&self) -> Option<libc::termios> {
        let master = self.shared.master.lock().clone()?;
        terminal_settings(master.as_raw_fd())
    }

    pub(super) fn line_limit(&self) -> Option<usize> {
        if self.settings()?.c_lflag & libc::ICANON == 0 {
            return None;
        }
        super::CANONICAL_LINE_LIMIT
    }

    pub(super) fn foreground_group(&self) -> Option<Group> {
        let master = self.shared.master.lock().clone()?;
        foreground_group(master.as_raw_fd())
    }

    pub(super) fn process_exited(&self) {
        self.shared.update(|c| c.exited = true);
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.shared.input.close();
        self.shared.update(|c| c.exited = true);
    }
}

struct Fds {
    outputs: Vec<Output>,
    input: Option<Arc<File>>,
    pty: Option<Arc<File>>,
}

impl Fds {
    fn of(io: ChildIo) -> io::Result<Fds> {
        let file = |fd: OwnedFd| -> io::Result<Arc<File>> {
            set_nonblocking(fd.as_raw_fd())?;
            Ok(Arc::new(File::from(fd)))
        };
        Ok(match io.0 {
            Io::Pty { master } => {
                let master = file(master)?;
                Fds {
                    outputs: vec![Output::new(Stream::Pty, Arc::clone(&master))],
                    input: Some(Arc::clone(&master)),
                    pty: Some(master),
                }
            }
            Io::Pipes {
                stdin,
                stdout,
                stderr,
            } => {
                let mut outputs = Vec::with_capacity(MAX_OUTPUTS);
                if let Some(fd) = stdout {
                    outputs.push(Output::new(Stream::Stdout, file(fd)?));
                }
                if let Some(fd) = stderr {
                    outputs.push(Output::new(Stream::Stderr, file(fd)?));
                }
                Fds {
                    outputs,
                    input: stdin.map(file).transpose()?,
                    pty: None,
                }
            }
        })
    }
}

struct Output {
    stream: Stream,
    file: Arc<File>,
    open: bool,
}

impl Output {
    fn new(stream: Stream, file: Arc<File>) -> Output {
        Output {
            stream,
            file,
            open: true,
        }
    }
}

struct Drain {
    since: Instant,
    last_output: Instant,
    /// Exclude handler time from the drain limit so a slow consumer cannot cut output short.
    in_handler: Duration,
}

impl Drain {
    fn new() -> Drain {
        let now = Instant::now();
        Drain {
            since: now,
            last_output: now,
            in_handler: Duration::ZERO,
        }
    }

    fn deadline(&self) -> Instant {
        (self.last_output + DRAIN_QUIET).min(self.since + DRAIN_LIMIT + self.in_handler)
    }
}

struct Actor {
    pid: Pid,
    outputs: Vec<Output>,
    input: Option<Arc<File>>,
    pty: Option<Arc<File>>,
    queue: Option<Receiver<InputChunk>>,
    replies: VecDeque<Bytes>,
    current: Option<Chunk>,
    /// An input chunk set aside, before any of it went out, for replies that came meanwhile.
    held: Option<Chunk>,
    /// The terminal may still hold part of a line.
    wrote_input: bool,
    echo: Echo,
    drain: Option<Drain>,
    shared: Arc<Shared>,
    wake: PipeReader,
    handler: Box<dyn OutputHandler>,
    /// Copy only the bytes read so a retained slice cannot pin the entire buffer.
    buf: Box<[u8]>,
}

impl Actor {
    fn serve(mut self) {
        let _ = self.shared.actor.set(std::thread::current().id());
        if let Err(panic) = trace::catch(|| self.run()) {
            thread::report_contained(Role::Pty, &panic);
            // A panicking PTY thread kills its group because nobody would read the job any more.
            let _ = Group::led_by(self.pid).and_then(|group| group.signal(GroupSignal::Kill));
        }
        self.finish();
    }

    fn run(&mut self) {
        loop {
            self.apply_controls();
            self.flush();
            #[cfg(target_os = "macos")]
            let delivered = self.deliver_buffered();
            if self.done() {
                return;
            }
            // Replies queued by the output handler do not wake this thread.
            #[cfg(target_os = "macos")]
            if delivered {
                continue;
            }
            let Ok(ready) = self.poll() else {
                return;
            };
            if ready.wake {
                self.drain_wake();
            }
            if ready.input_gone {
                self.break_input();
            }
            for index in 0..self.outputs.len() {
                if ready.readable & (1 << index) != 0 {
                    self.read(index);
                }
            }
        }
    }

    /// Close the master before notifying the handler so the PTY session gets its hang-up.
    fn finish(mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        self.shared.master.lock().take();
        self.outputs.clear();
        self.break_input();
        self.pty = None;
        if let Err(panic) = trace::catch(|| self.handler.finished()) {
            thread::report_contained(Role::Pty, &panic);
        }
    }

    fn apply_controls(&mut self) {
        let controls = std::mem::take(&mut *self.shared.controls.lock());
        if let Some(size) = controls.resize {
            self.resize(size);
        }
        if self.input.is_some() {
            self.replies.extend(controls.replies);
        } else {
            let dropped = controls.replies.iter().map(Bytes::len).sum();
            self.shared.replies_taken(dropped);
        }
        if controls.exited && self.drain.is_none() {
            self.drain = Some(Drain::new());
        }
    }

    fn done(&self) -> bool {
        let Some(drain) = &self.drain else {
            return false;
        };
        self.outputs.iter().all(|o| !o.open) || Instant::now() >= drain.deadline()
    }

    fn poll_timeout(&self) -> i32 {
        self.drain.as_ref().map_or(-1, |drain| {
            let left = drain.deadline().saturating_duration_since(Instant::now());
            i32::try_from(left.as_millis()).unwrap_or(i32::MAX).max(1)
        })
    }

    /// After `flush`, only a pending chunk needs `POLLOUT`. New input wakes the actor.
    fn wants_to_write(&self) -> bool {
        self.input.is_some() && self.current.is_some()
    }

    fn flush(&mut self) {
        while let Some(input) = self.input.clone() {
            self.yield_to_replies();
            if self.current.is_none() && !self.next_chunk() {
                return;
            }
            let Some(chunk) = &mut self.current else {
                return;
            };
            // Bound output during a long paste, but finish a line whose only
            // remaining byte is its delimiter before calling the handler.
            #[cfg(target_os = "macos")]
            if !self.echo.output.is_empty()
                && (chunk.written == 0 || self.echo.output.len() >= READ_SIZE && chunk.remaining() != b"\n")
            {
                return;
            }
            if chunk.written == 0
                && chunk.input.raw_only
                && self.pty.is_some()
                && let Some(limit) = super::CANONICAL_LINE_LIMIT
                && terminal_settings(input.as_raw_fd()).is_none_or(|s| s.c_lflag & libc::ICANON != 0)
            {
                chunk.input.reject(InputFailure::LineTooLong(limit));
                self.current = None;
                continue;
            }
            // A full canonical line fits Darwin's input queue, but echoing
            // its newline as CRLF needs one more byte in the output queue.
            #[cfg(target_os = "macos")]
            let full_line = self.pty.is_some()
                && matches!(chunk.kind, Kind::Input)
                && !chunk.input.secret
                && super::CANONICAL_LINE_LIMIT.is_some_and(|limit| chunk.remaining().len() > limit)
                && chunk.remaining().ends_with(b"\n");
            // Keep earlier prompts and line breaks ahead of the local echo.
            // The handler can block, so defer it until after the writes.
            #[cfg(target_os = "macos")]
            if (self.echo.pending != Secret::None || self.echo.managed || full_line)
                && self.echo.output.len() < READ_SIZE
            {
                let (filled, ended) = fill(&input, &mut self.buf);
                self.echo.output.extend_from_slice(&self.buf[..filled]);
                if ended {
                    self.break_input();
                    self.deliver_buffered();
                    self.notify_ended(0);
                    return;
                }
            }
            if chunk.written == 0 && chunk.input.stale() {
                self.current = None;
                continue;
            }
            #[cfg(target_os = "macos")]
            if full_line {
                self.echo.managed = true;
            }
            let Some((written, echo)) = self.echo.write(&self.shared, &input, chunk, self.pty.is_some())
            else {
                chunk.input.reject(InputFailure::Echo);
                self.break_input();
                return;
            };
            match written {
                Ok(n) if n > 0 => {
                    chunk.written += n;
                    if chunk.written == chunk.input.bytes.len() {
                        self.wrote_input = true;
                        chunk.input.complete();
                        self.current = None;
                    }
                    if let Some(bytes) = echo {
                        self.hand_on(Stream::Pty, &bytes);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Ok(_) | Err(_) => self.break_input(),
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn deliver_buffered(&mut self) -> bool {
        if self.echo.output.is_empty() {
            return false;
        }
        let bytes = Bytes::from(std::mem::take(&mut self.echo.output));
        self.hand_on(Stream::Pty, &bytes);
        true
    }

    /// Replies may overtake untouched input or EOF, never a partial write.
    fn yield_to_replies(&mut self) {
        if self.replies.is_empty() {
            return;
        }
        if let Some(Chunk {
            written: 0,
            kind: Kind::Input | Kind::End,
            ..
        }) = &self.current
        {
            self.held = self.current.take();
        }
    }

    fn next_chunk(&mut self) -> bool {
        if let Some(reply) = self.replies.pop_front() {
            self.shared.replies_taken(reply.len());
            self.current = Some(Chunk::new(Kind::Reply, reply.into()));
            return true;
        }
        if let Some(held) = self.held.take() {
            self.current = Some(held);
            return true;
        }
        let Some(queue) = &self.queue else {
            return false;
        };
        match queue.try_recv() {
            Ok(chunk) => {
                self.current = Some(Chunk::new(Kind::Input, chunk));
                true
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => {
                self.queue = None;
                match &self.pty {
                    Some(master) => {
                        let end = end_of_input(master.as_raw_fd(), self.wrote_input);
                        self.current = Some(Chunk::new(Kind::End, end.into()));
                        true
                    }
                    None => {
                        self.input = None;
                        false
                    }
                }
            }
        }
    }

    fn break_input(&mut self) {
        self.shared.input.close();
        self.input = None;
        self.current = None;
        self.held = None;
        self.queue = None;
        let dropped = self.replies.drain(..).map(|reply| reply.len()).sum();
        self.shared.replies_taken(dropped);
    }

    fn poll(&self) -> io::Result<Ready> {
        let write = self.input.as_ref().filter(|_| self.wants_to_write());
        let mut fds = [pollfd(-1, 0); MAX_POLLED];
        let mut count = 0;
        let mut slots = [None; MAX_OUTPUTS];
        let mut input_slot = None;
        for (index, output) in self.outputs.iter().enumerate().filter(|(_, o)| o.open) {
            // A PTY's master is both an output and the input: one entry asks for both.
            let mut events = libc::POLLIN;
            if write.is_some_and(|w| Arc::ptr_eq(w, &output.file)) {
                events |= libc::POLLOUT;
            }
            slots[index] = Some(count);
            fds[count] = pollfd(output.file.as_raw_fd(), events);
            count += 1;
        }
        if let Some(input) = write.filter(|w| !self.outputs.iter().any(|o| o.open && Arc::ptr_eq(w, &o.file)))
        {
            input_slot = Some(count);
            fds[count] = pollfd(input.as_raw_fd(), libc::POLLOUT);
            count += 1;
        }
        let wake_slot = count;
        fds[count] = pollfd(self.wake.as_raw_fd(), libc::POLLIN);
        count += 1;
        let polled = &mut fds[..count];
        poll_fds(polled, self.poll_timeout())?;
        // A hang-up or an error shows as readable: the read then finds the end.
        let readable_bits = libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;
        let mut readable = 0;
        for (index, slot) in slots.iter().enumerate() {
            if slot.is_some_and(|slot| polled[slot].revents & readable_bits != 0) {
                readable |= 1 << index;
            }
        }
        let gone_bits = libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;
        let input_gone = input_slot.is_some_and(|slot| {
            polled[slot].revents & gone_bits != 0 && polled[slot].revents & libc::POLLOUT == 0
        });
        Ok(Ready {
            readable,
            wake: polled[wake_slot].revents != 0,
            input_gone,
        })
    }

    fn drain_wake(&mut self) {
        let mut sink = [0_u8; 64];
        while matches!((&self.wake).read(&mut sink), Ok(n) if n > 0) {}
    }

    fn read(&mut self, index: usize) {
        let (filled, ended) = fill(&self.outputs[index].file, &mut self.buf);
        if filled > 0 {
            let data = Bytes::copy_from_slice(&self.buf[..filled]);
            self.hand_on(self.outputs[index].stream, &data);
        }
        if ended {
            self.notify_ended(index);
            if self.outputs[index].stream == Stream::Pty {
                self.break_input();
            }
        }
    }

    fn notify_ended(&mut self, index: usize) {
        self.outputs[index].open = false;
        self.handler.ended(self.outputs[index].stream);
    }

    fn hand_on(&mut self, stream: Stream, data: &Bytes) {
        let draining = self.drain.is_some().then(Instant::now);
        let mut at = 0;
        while at < data.len() {
            let end = (at + SLICE_SIZE).min(data.len());
            self.handler.output(stream, data.slice(at..end));
            at = end;
        }
        if let (Some(drain), Some(began)) = (&mut self.drain, draining) {
            let now = Instant::now();
            drain.in_handler += now - began;
            drain.last_output = now;
        }
    }

    fn resize(&self, size: PtySize) {
        if let Some(master) = &self.pty {
            set_size(master.as_raw_fd(), size);
        }
    }
}

struct Chunk {
    input: InputChunk,
    written: usize,
    kind: Kind,
}

#[derive(Clone, Copy)]
enum Kind {
    Input,
    Reply,
    End,
}

impl Chunk {
    fn new(kind: Kind, input: InputChunk) -> Chunk {
        Chunk {
            input,
            written: 0,
            kind,
        }
    }

    fn remaining(&self) -> &[u8] {
        &self.input.bytes[self.written..]
    }
}

/// No writable flag is needed because every turn attempts a write.
struct Ready {
    readable: u8,
    wake: bool,
    input_gone: bool,
}

/// A terminal delivers output in roughly 4 KiB pieces, so one read can leave more ready.
fn fill(mut file: &File, buf: &mut [u8]) -> (usize, bool) {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => return (filled, true),
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => return (filled, false),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            // EIO: every process closed the terminal's other side.
            Err(_) => return (filled, true),
        }
    }
    (filled, false)
}

fn pollfd(fd: RawFd, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        fd,
        events,
        revents: 0,
    }
}

#[allow(unsafe_code, reason = "poll(2)")]
fn poll_fds(fds: &mut [libc::pollfd], timeout: i32) -> io::Result<()> {
    let count = libc::nfds_t::try_from(fds.len()).map_err(io::Error::other)?;
    // SAFETY: `fds` is a valid, writable array of `count` pollfd structures for the duration of the call.
    if unsafe { libc::poll(fds.as_mut_ptr(), count, timeout) } < 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
        // After EINTR, let the actor recheck controls and the deadline before polling again.
        for fd in fds.iter_mut() {
            fd.revents = 0;
        }
    }
    Ok(())
}

#[allow(unsafe_code, reason = "fcntl(2)")]
fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl(2) with F_GETFL/F_SETFL on a descriptor we own touches no memory of ours.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[allow(unsafe_code, reason = "ioctl(2) TIOCSWINSZ")]
fn set_size(master: RawFd, size: PtySize) {
    let winsize = libc::winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: size.pixel_width,
        ws_ypixel: size.pixel_height,
    };
    // SAFETY: TIOCSWINSZ reads one `winsize`, which lives until the call returns. A failure (the terminal
    // is gone) leaves nothing to resize.
    unsafe { libc::ioctl(master, libc::TIOCSWINSZ, &raw const winsize) };
}

#[allow(unsafe_code, reason = "tcgetpgrp(3)")]
fn foreground_group(master: RawFd) -> Option<Group> {
    // SAFETY: tcgetpgrp(3) takes a descriptor and returns a process group id or -1.
    let group = unsafe { libc::tcgetpgrp(master) };
    Group::led_by(Pid::try_from(group).ok()?).ok()
}

#[allow(unsafe_code, reason = "tcgetattr(3)")]
fn terminal_settings(master: RawFd) -> Option<libc::termios> {
    let mut settings = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: tcgetattr(3) fills the whole `termios` when it returns 0, the only case in which it is read.
    unsafe {
        if libc::tcgetattr(master, settings.as_mut_ptr()) != 0 {
            return None;
        }
        Some(settings.assume_init())
    }
}

/// Darwin's ptyioctl discards the entire output queue on a master TIOCSETA,
/// even for TCSANOW. Open the slave just for the change so it cannot delay EOF.
#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "ioctl(2) TIOCPTYGNAME")]
fn open_slave(master: RawFd) -> Option<File> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    let mut name = [0u8; 128];
    // SAFETY: TIOCPTYGNAME writes a path into a caller-owned 128-byte buffer.
    if unsafe { libc::ioctl(master, libc::TIOCPTYGNAME.into(), name.as_mut_ptr()) } != 0 {
        return None;
    }
    let name = CStr::from_bytes_until_nul(&name).ok()?;
    File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(OsStr::from_bytes(name.to_bytes()))
        .ok()
}

#[allow(unsafe_code, reason = "tcsetattr(3)")]
fn set_terminal_settings(fd: RawFd, settings: &libc::termios) -> bool {
    // SAFETY: tcsetattr reads one valid termios for the duration of the call.
    unsafe { libc::tcsetattr(fd, libc::TCSANOW, settings) == 0 }
}

struct Quiet {
    before: libc::tcflag_t,
    set: libc::termios,
}

impl Quiet {
    fn matches(&self, s: &libc::termios) -> bool {
        self.set.c_lflag == s.c_lflag
            && self.set.c_iflag == s.c_iflag
            && self.set.c_oflag == s.c_oflag
            && self.set.c_cflag == s.c_cflag
            && self.set.c_cc == s.c_cc
    }

    /// Linux can still be processing earlier writes with echo off.
    #[cfg(not(target_os = "macos"))]
    fn echo(&self, bytes: Bytes) -> Bytes {
        if self.set.c_lflag & libc::ICANON == 0 || self.set.c_iflag & libc::INLCR != 0 {
            return bytes;
        }
        bytes.iter().copied().filter(|&b| b != b'\n').collect()
    }
}

#[derive(Default)]
struct Echo {
    /// On Linux the line discipline may still be processing muted input.
    /// On Darwin keep local echo through the rest of the ordinary chunk.
    managed: bool,
    /// An unfinished line is invisible to poll, even after restoring ECHO.
    pending: Secret,
    /// Earlier PTY output and accepted local echo, in stream order.
    #[cfg(target_os = "macos")]
    output: Vec<u8>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Secret {
    #[default]
    None,
    Partial,
    Quoted,
    Complete,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EchoMode {
    Normal,
    Answer,
    Redraw,
    End,
    #[cfg(target_os = "macos")]
    Local,
}

fn stripped(s: &libc::termios, byte: u8) -> u8 {
    if s.c_iflag & libc::ISTRIP != 0 {
        byte & 0x7f
    } else {
        byte
    }
}

impl Secret {
    /// Track only bytes the master accepted, including across short writes.
    fn written(&mut self, s: &libc::termios, bytes: &[u8], secret: bool) {
        if !secret && matches!(self, Self::None | Self::Complete) {
            return;
        }
        let next = s.c_cc[libc::VLNEXT];
        let quoting = s.c_lflag & libc::IEXTEN != 0 && next != libc::_POSIX_VDISABLE;
        for &byte in bytes {
            let byte = stripped(s, byte);
            *self = if *self == Self::Quoted {
                Self::Partial
            } else if quoting && byte == next {
                Self::Quoted
            } else if byte == b'\n'
                && s.c_lflag & libc::ICANON != 0
                && s.c_iflag & libc::INLCR == 0
                && !s.c_cc.contains(&byte)
            {
                Self::Complete
            } else {
                Self::Partial
            };
        }
    }

    /// Split at changes of echo mode. Release the final delimiter with the
    /// reader's own settings so it can start the next prompt immediately.
    fn prefix<'a>(self, s: &libc::termios, chunk: &'a Chunk) -> (&'a [u8], EchoMode) {
        let bytes = chunk.remaining();
        if chunk.input.secret && bytes != b"\n" {
            return (bytes.strip_suffix(b"\n").unwrap_or(bytes), EchoMode::Answer);
        }
        // Darwin can accept input but drop its echo when program output fills
        // the terminal queue. Take over only runs of verbatim text. Controls
        // and delimiters still go through the normal redraw checks below.
        #[cfg(target_os = "macos")]
        let bytes = if !chunk.input.secret
            && matches!(chunk.kind, Kind::Input)
            && s.c_lflag & (libc::ECHO | libc::ICANON | libc::EXTPROC) == libc::ECHO | libc::ICANON
        {
            let plain = |b: u8| !b.is_ascii_control() && stripped(s, b) == b && !s.c_cc.contains(&b);
            let local = plain(bytes[0]);
            let n = bytes
                .iter()
                .take(READ_SIZE)
                .take_while(|&&b| plain(b) == local)
                .count();
            if local {
                return (&bytes[..n], EchoMode::Local);
            }
            &bytes[..n]
        } else {
            bytes
        };
        if self != Self::None
            && let Some(at) = bytes.iter().position(|&b| can_retype(s, b))
        {
            return if at == 0 {
                (&bytes[..1], EchoMode::Redraw)
            } else {
                (&bytes[..at], EchoMode::Normal)
            };
        }
        if matches!(chunk.kind, Kind::End) && cfg!(target_os = "macos") {
            return (bytes, EchoMode::End);
        }
        (bytes, EchoMode::Normal)
    }
}

/// Editing can retype buffered characters too, e.g. erasing after program output.
fn can_retype(s: &libc::termios, byte: u8) -> bool {
    let byte = stripped(s, byte);
    let control = |byte, index: usize| byte != libc::_POSIX_VDISABLE && byte == s.c_cc[index];
    let extended = s.c_lflag & libc::IEXTEN != 0;
    if extended && control(byte, libc::VDISCARD) {
        return true;
    }
    let byte = match byte {
        b'\r' if s.c_iflag & libc::ICRNL != 0 => b'\n',
        b'\n' if s.c_iflag & libc::INLCR != 0 => b'\r',
        _ => byte,
    };
    s.c_lflag & libc::ICANON != 0
        && (control(byte, libc::VERASE)
            || control(byte, libc::VKILL)
            || extended && (control(byte, libc::VWERASE) || control(byte, libc::VREPRINT)))
}

impl Echo {
    /// Use one slave for the readiness check and both settings changes. The
    /// child may have changed modes by the time the open and poll return.
    #[cfg(target_os = "macos")]
    fn prepare_slave(&mut self, master: RawFd, chunk: &Chunk) -> Option<File> {
        let slave = open_slave(master);
        if !chunk.input.secret && self.pending != Secret::None {
            // Output can still be backed up after the child reads its last line.
            if matches!(chunk.kind, Kind::Input) {
                self.managed = true;
            }
            // Darwin reprints unread complete lines too. Never read the child's queue.
            if self.pending == Secret::Complete
                && slave
                    .as_ref()
                    .is_some_and(|file| no_readable_input(file.as_raw_fd()))
            {
                self.pending = Secret::None;
            }
        }
        slave
    }

    /// A local echo covers only the bytes the master accepted.
    fn write(
        &mut self,
        shared: &Shared,
        mut input: &File,
        chunk: &Chunk,
        pty: bool,
    ) -> Option<(io::Result<usize>, Option<Bytes>)> {
        let fd = input.as_raw_fd();
        let secret = chunk.input.secret;
        let rest = chunk.remaining();
        #[cfg(not(target_os = "macos"))]
        if !secret && self.pending == Secret::Complete {
            self.pending = Secret::None;
        }
        let end = matches!(chunk.kind, Kind::End) && cfg!(target_os = "macos");
        if !pty || !secret && !end && !self.managed && self.pending == Secret::None {
            return Some((input.write(rest), None));
        }
        #[cfg(target_os = "macos")]
        let slave = self.prepare_slave(fd, chunk);
        // hidden_input must never observe our temporary settings.
        #[cfg(target_os = "macos")]
        let _guard = shared.quiet.lock();
        // On Linux polling can deliver earlier input and wake the reader.
        // Sample the program's settings after that work has finished.
        #[cfg(not(target_os = "macos"))]
        let synced = self.managed && (!secret || rest == b"\n") && input_processed(fd);
        let settings = terminal_settings(fd)?;
        let (rest, mode) = self.pending.prefix(&settings, chunk);
        #[cfg(target_os = "macos")]
        let (written, echo) = {
            let written = if mode != EchoMode::Normal && settings.c_lflag & libc::ECHO != 0 {
                write_muted(input, slave.as_ref(), settings, rest, mode, &mut self.output)?
            } else {
                input.write(rest)
            };
            (written, None)
        };
        #[cfg(not(target_os = "macos"))]
        let (written, echo) = {
            // N_TTY treats reprint as data with ECHO off. Suppress the
            // local redraw without inserting a new byte into the answer.
            #[cfg(target_os = "linux")]
            if mode == EchoMode::Redraw
                && self.pending != Secret::Quoted
                && settings.c_lflag & (libc::ECHO | libc::ICANON | libc::IEXTEN | libc::EXTPROC)
                    == libc::ECHO | libc::ICANON | libc::IEXTEN
                && stripped(&settings, rest[0]) == settings.c_cc[libc::VREPRINT]
            {
                return Some((Ok(1), None));
            }
            self.managed = shared.prepare_echo(fd, settings, mode, synced)?;
            let written = input.write(rest);
            let echo = if self.managed
                && mode == EchoMode::Normal
                && !secret
                && matches!(chunk.kind, Kind::Input)
                && let Ok(n) = written
            {
                let bytes = chunk.input.bytes.slice(chunk.written..chunk.written + n);
                shared.quiet.lock().as_ref().map(|q| q.echo(bytes))
            } else {
                None
            };
            (written, echo)
        };
        if let Ok(n) = written {
            self.pending.written(&settings, &rest[..n], secret);
            #[cfg(target_os = "macos")]
            if matches!(chunk.kind, Kind::Input) && chunk.written + n == chunk.input.bytes.len() {
                self.managed = false;
            }
        }
        Some((written, echo))
    }
}

#[cfg(not(target_os = "macos"))]
impl Shared {
    /// Stop managing echo as soon as the program changes the settings.
    fn prepare_echo(
        &self,
        fd: RawFd,
        mut settings: libc::termios,
        mode: EchoMode,
        synced: bool,
    ) -> Option<bool> {
        let mute = mode != EchoMode::Normal;
        let mut quiet = self.quiet.lock();
        if let Some(q) = quiet.as_ref() {
            if q.matches(&settings) {
                if mute || !synced {
                    return Some(true);
                }
                settings.c_lflag = q.before;
                if !set_terminal_settings(fd, &settings) {
                    return None;
                }
            }
            *quiet = None;
        }
        let before = settings.c_lflag;
        if mute && before & libc::ECHO != 0 {
            // A previous line's delimiter may still be in flight when answers are queued.
            settings.c_lflag = (before & !libc::ECHO) | libc::ECHONL;
            if !set_terminal_settings(fd, &settings) {
                return None;
            }
            *quiet = Some(Quiet {
                before,
                set: settings,
            });
        }
        Some(quiet.is_some())
    }
}

/// Linux delivers master writes on a worker. N_TTY's poll on the slave flushes
/// that work only when there is no readable input. Readiness may be a previous
/// answer, so only an empty poll permits restoring echo. Never read the peer
/// or keep it open across actor turns, which would delay hang-up.
#[cfg(target_os = "linux")]
#[allow(unsafe_code, reason = "ioctl(2) TIOCGPTPEER")]
fn input_processed(master: RawFd) -> bool {
    use std::os::fd::FromRawFd;

    let flags = libc::O_RDONLY | libc::O_NOCTTY | libc::O_CLOEXEC | libc::O_NONBLOCK;
    // SAFETY: TIOCGPTPEER takes flags by value and returns a fresh descriptor or -1.
    let fd = unsafe { libc::ioctl(master, libc::TIOCGPTPEER, flags) };
    if fd < 0 {
        return false;
    }
    // SAFETY: the descriptor just returned is owned solely by this function.
    let peer = unsafe { OwnedFd::from_raw_fd(fd) };
    no_readable_input(peer.as_raw_fd())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn input_processed(_master: RawFd) -> bool {
    true
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(unsafe_code, reason = "poll(2)")]
fn no_readable_input(slave: RawFd) -> bool {
    let mut read = pollfd(slave, libc::POLLIN);
    // SAFETY: one initialized, writable pollfd lives through this call.
    unsafe { libc::poll(&raw mut read, 1, 0) == 0 }
}

/// Even a newline can be quoted. In line mode the first EOF delivers any pending text
/// and the second ends the next read.
fn end_of_input(master: RawFd, wrote_input: bool) -> Bytes {
    let Some(settings) = terminal_settings(master) else {
        return Bytes::from_static(&[DEFAULT_EOF]);
    };
    let eof = settings.c_cc[libc::VEOF];
    if wrote_input && settings.c_lflag & libc::ICANON != 0 && eof != libc::_POSIX_VDISABLE {
        Bytes::copy_from_slice(&[eof, eof])
    } else if eof == 0 {
        Bytes::from_static(&[DEFAULT_EOF])
    } else {
        Bytes::copy_from_slice(&[eof])
    }
}

/// Darwin processes the write synchronously. Use the same short-lived slave
/// for both changes, including for EOF, which Darwin otherwise echoes.
#[cfg(target_os = "macos")]
fn write_muted(
    mut master: &File,
    slave: Option<&File>,
    settings: libc::termios,
    bytes: &[u8],
    mode: EchoMode,
    output: &mut Vec<u8>,
) -> Option<io::Result<usize>> {
    // If we cannot take over ordinary echo or hide the EOF mark, let the
    // terminal handle them. Never fall back for a secret or a redraw.
    let unmuted =
        |mut master: &File| matches!(mode, EchoMode::Local | EchoMode::End).then(|| master.write(bytes));
    let Some(slave) = slave else {
        return unmuted(master);
    };
    let fd = slave.as_raw_fd();
    let mut quiet = Quiet {
        before: settings.c_lflag,
        set: settings,
    };
    quiet.set.c_lflag &= !(libc::ECHO | libc::ECHONL);
    if mode == EchoMode::Answer {
        quiet.set.c_lflag |= libc::ECHONL;
    }
    if !set_terminal_settings(fd, &quiet.set) {
        return unmuted(master);
    }
    let written = master.write(bytes);
    let mut now = terminal_settings(fd)?;
    if quiet.matches(&now) {
        now.c_lflag = quiet.before;
        if !set_terminal_settings(fd, &now) {
            return None;
        }
        if mode == EchoMode::Local
            && let Ok(n) = written
        {
            output.extend_from_slice(&bytes[..n]);
        }
    }
    Some(written)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    use super::*;
    use crate::pty::PtyIo;

    /// A pid no process has (above the kernel's limit): a panicking actor's kill reaches nobody.
    const NOBODY: Pid = 1 << 30;

    struct SlowOutput {
        bytes: usize,
        slow: usize,
        finished: mpsc::Sender<usize>,
    }

    impl OutputHandler for SlowOutput {
        fn output(&mut self, _: Stream, bytes: Bytes) {
            if self.slow > 0 {
                self.slow -= 1;
                std::thread::sleep(Duration::from_millis(300));
            }
            self.bytes += bytes.len();
        }

        fn finished(&mut self) {
            let _ = self.finished.send(self.bytes);
        }
    }

    fn start_writer(actor: &PtyIo, child: ChildIo) {
        struct Ignore;
        impl OutputHandler for Ignore {
            fn output(&mut self, _: Stream, _: Bytes) {}
            fn finished(&mut self) {}
        }
        actor
            .start("ned-test-pty".into(), NOBODY, child, Box::new(Ignore))
            .expect("the actor starts");
    }

    fn writer(child: ChildIo) -> PtyIo {
        let actor = PtyIo::new(true);
        start_writer(&actor, child);
        actor
    }

    /// Darwin's 8 KiB socket buffers would limit the actor's reads. Allow room for the
    /// full 192 KiB of output queued before draining.
    fn pair() -> (UnixStream, UnixStream) {
        let (a, b) = UnixStream::pair().expect("a socket pair");
        #[cfg(target_os = "macos")]
        for end in [&a, &b] {
            grow_buffers(end);
        }
        (a, b)
    }

    #[cfg(target_os = "macos")]
    #[allow(unsafe_code, reason = "setsockopt(2)")]
    fn grow_buffers(end: &UnixStream) {
        let size: libc::c_int = 256 * 1024;
        for option in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
            // SAFETY: setsockopt(2) reads one `c_int` of the given length, which lives until it returns.
            let set = unsafe {
                libc::setsockopt(
                    end.as_raw_fd(),
                    libc::SOL_SOCKET,
                    option,
                    (&raw const size).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
            assert_eq!(set, 0, "{}", io::Error::last_os_error());
        }
    }

    fn fill(ours: &UnixStream) {
        ours.set_nonblocking(true).expect("non-blocking");
        let block = [0xaa_u8; 4096];
        loop {
            match (&*ours).write(&block) {
                Ok(written) => assert_ne!(written, 0),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return,
                Err(err) => panic!("filling the socket: {err}"),
            }
        }
    }

    #[test]
    fn replies_to_a_job_that_reads_no_input_stop_at_the_limit() {
        let (ours, _peer) = pair();
        fill(&ours);
        let actor = writer(ChildIo(Io::Pty {
            master: OwnedFd::from(ours),
        }));
        let reply = Bytes::from(vec![b'r'; 1024]);
        for _ in 0..4 * REPLY_LIMIT / reply.len() {
            actor.reply(reply.clone());
        }
        let queued = actor.0.shared.reply_bytes.load(Ordering::Acquire);
        assert!(queued <= REPLY_LIMIT, "{queued} bytes of replies wait");
        assert!(queued >= REPLY_LIMIT - reply.len(), "{queued}");
    }

    #[test]
    fn a_slow_handler_loses_nothing_of_what_the_job_left() {
        let (ours, mut peer) = pair();
        let left = 3 * READ_SIZE;
        peer.set_nonblocking(true).expect("non-blocking");
        let mut written = 0;
        while written < left {
            match peer.write(&vec![b'z'; left - written]) {
                Ok(n) => written += n,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => panic!("writing: {err}"),
            }
        }
        assert!(
            written > READ_SIZE,
            "the socket holds more than one read: {written}"
        );
        let (finished, received) = mpsc::channel();
        let slow = SlowOutput {
            bytes: 0,
            // Four 300 ms pauses make the first read alone exceed the one-second drain limit.
            slow: 4,
            finished,
        };
        let io = PtyIo::new(true);
        io.process_exited();
        let child = ChildIo(Io::Pty {
            master: OwnedFd::from(ours),
        });
        io.start("ned-test-pty".into(), NOBODY, child, Box::new(slow))
            .expect("the actor starts");
        assert_eq!(
            received
                .recv_timeout(Duration::from_secs(10))
                .expect("the actor finishes"),
            written,
            "every byte arrived"
        );
    }

    #[test]
    fn a_pipe_jobs_input_closes_once_its_queued_input_went_out() {
        let (stdin, mut child_stdin) = pair();
        let (stdout, _child_stdout) = pair();
        // Set the timeout while the peer is still connected. The actor can close it immediately.
        child_stdin
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("a timeout");
        let actor = writer(ChildIo(Io::Pipes {
            stdin: Some(OwnedFd::from(stdin)),
            stdout: Some(OwnedFd::from(stdout)),
            stderr: None,
        }));
        actor.write(Bytes::from_static(b"last")).expect("queued");
        actor.close_input();
        assert!(matches!(
            actor.write(Bytes::from_static(b"x")),
            Err(WriteError::Closed(_))
        ));
        let mut all = Vec::new();
        child_stdin.read_to_end(&mut all).expect("the end of input");
        assert_eq!(all, b"last");
        assert_eq!(actor.foreground_group(), None, "pipes have no terminal");
    }

    #[tokio::test]
    async fn failed_echo_control_rejects_the_whole_queue_while_the_peer_is_alive() {
        // A live socket accepts writes but cannot suppress terminal echo.
        let (ours, mut peer) = pair();
        let actor = PtyIo::new(true);
        let first = actor.write_secret("hidden\n".into()).expect("first queued");
        let next = actor.write_confirmed("visible\n".into()).expect("next queued");
        let last = actor.write_secret("another\n".into()).expect("last queued");
        start_writer(&actor, ChildIo(Io::Pty { master: ours.into() }));
        tokio::time::timeout(Duration::from_secs(5), async {
            assert_eq!(first.await, Err(InputFailure::Echo));
            assert_eq!(next.await, Err(InputFailure::Incomplete));
            assert_eq!(last.await, Err(InputFailure::Incomplete));
        })
        .await
        .expect("all writes rejected while the peer waits");
        peer.set_nonblocking(true).expect("non-blocking");
        let err = peer.read(&mut [0]).expect_err("nothing sent");
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        actor.process_exited();
    }
}
