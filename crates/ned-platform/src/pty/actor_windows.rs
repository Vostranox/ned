// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Windows pipes lack poll readiness. Use blocking readers and a writer so input can
//! continue while the handler stalls. The bounded output channel applies backpressure.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TryRecvError};
use ned_base::{Role, spawn_named, thread, trace};
use parking_lot::Mutex;
use tokio_util::bytes::Bytes;

use super::{
    InputChunk, InputQueue, OutputHandler, PtySize, READ_SIZE, REPLY_LIMIT, SLICE_SIZE, Stream, WriteError,
};
use crate::proc::ProcessInspector as _;
use crate::proc::inspect_windows::WindowsInspector;
use crate::proc::spawn::imp::Io;
use crate::proc::windows::{self as win, ConsoleAct, Job, PseudoConsole};
use crate::proc::{ChildIo, Group, Pid};

const DRAIN_QUIET: Duration = Duration::from_millis(50);

const DRAIN_LIMIT: Duration = Duration::from_secs(1);

/// The console's end of input for a Windows program, `0x1a` alone on a line, as cmd and PowerShell read it.
const CONSOLE_EOF: &[u8] = b"\x1a\r";

/// The end of input for a Cygwin or MSYS program (Git for Windows' tools): its runtime's terminal takes
/// `0x04`, as on Unix, and suspends the program on `0x1a`.
const POSIX_EOF: &[u8] = b"\x04";

/// Typing Ctrl-C into ConPTY delivers `CTRL_C_EVENT` to console processes.
const CONSOLE_INTERRUPT: u8 = 0x03;

const READS_IN_FLIGHT: usize = 2;

enum Control {
    Resize(PtySize),
    Exited,
    HangUp,
}

enum Urgent {
    /// A terminal's reply, counted in `Shared::reply_bytes`.
    Reply(Bytes),
    Typed(Bytes),
    Close,
}

enum Chunk {
    Data(Stream, Bytes),
    Ended(Stream),
}

#[derive(Default)]
struct Shared {
    input: InputQueue,
    started: AtomicBool,
    writer_gone: AtomicBool,
    reply_bytes: AtomicUsize,
    urgent: OnceLock<Sender<Urgent>>,
    /// The live actor owns the job. A retained transcript must not keep the job or process handle open.
    job: OnceLock<Weak<Job>>,
}

impl Shared {
    fn replies_taken(&self, len: usize) {
        self.reply_bytes.fetch_sub(len, Ordering::AcqRel);
    }
}

pub(crate) struct Handle {
    controls: Sender<Control>,
    control_queue: Mutex<Option<Receiver<Control>>>,
    shared: Arc<Shared>,
}

impl std::fmt::Debug for Handle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Handle")
            .field("input_open", &self.shared.input.sender.lock().is_some())
            .field("started", &self.shared.started.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl Handle {
    pub(super) fn new(takes_input: bool) -> Handle {
        let (controls, control_queue) = crossbeam_channel::unbounded();
        Handle {
            controls,
            control_queue: Mutex::new(Some(control_queue)),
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
        let controls = self
            .control_queue
            .lock()
            .take()
            .ok_or_else(|| io::Error::other("the job's I/O runs already"))?;
        self.shared.started.store(true, Ordering::Release);
        // Taken now, while the job's owner holds its leader: later the pid may be another process's.
        let job = win::job_of(pid);
        if let Some(job) = &job {
            let _ = self.shared.job.set(Arc::downgrade(job));
        }
        let (outputs, input, console) = match io.0 {
            Io::Pty {
                console,
                input,
                output,
            } => (vec![(Stream::Pty, output)], Some(input), Some(console)),
            Io::Pipes {
                stdin,
                stdout,
                stderr,
            } => {
                let outputs = [(Stream::Stdout, stdout), (Stream::Stderr, stderr)]
                    .into_iter()
                    .filter_map(|(stream, handle)| handle.map(|handle| (stream, handle)))
                    .collect();
                (outputs, stdin, None)
            }
        };
        let pty = console.is_some();
        let queue = self.shared.input.start(input.is_some());
        let (chunks, chunk_queue) = crossbeam_channel::bounded(READS_IN_FLIGHT);
        let discard = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::with_capacity(outputs.len());
        let mut open = Vec::with_capacity(outputs.len());
        for (stream, handle) in outputs {
            let chunks = chunks.clone();
            let reader_discard = Arc::clone(&discard);
            let reader = spawn_named(format!("{name}-read"), Role::Pty, move || {
                read_until_end(stream, File::from(handle), &chunks, &reader_discard);
            });
            match reader {
                Ok(reader) => readers.push(reader),
                Err(err) => {
                    discard.store(true, Ordering::Release);
                    self.shared.writer_gone.store(true, Ordering::Release);
                    return Err(err);
                }
            }
            open.push(stream);
        }
        drop(chunks);
        let writer = match input {
            Some(input) => {
                let (urgent, urgent_queue) = crossbeam_channel::unbounded();
                let _ = self.shared.urgent.set(urgent);
                let writer = Writer {
                    input: Some(File::from(input)),
                    queue,
                    urgent: urgent_queue,
                    pty,
                    shared: Arc::clone(&self.shared),
                };
                Some(spawn_named(format!("{name}-write"), Role::Pty, move || {
                    writer.serve();
                })?)
            }
            None => {
                self.shared.writer_gone.store(true, Ordering::Release);
                None
            }
        };
        let typed_to = self.shared.urgent.get().cloned();
        let hang_up_to = self.controls.clone();
        let control: win::ActorControl = Arc::new(move |act| match act {
            ConsoleAct::Interrupt if pty => typed_to
                .as_ref()
                .and_then(|urgent| {
                    urgent
                        .send(Urgent::Typed(Bytes::from_static(&[CONSOLE_INTERRUPT])))
                        .ok()
                })
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the console takes no input")),
            ConsoleAct::Interrupt => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "a pipe job has no pseudoconsole",
            )),
            ConsoleAct::HangUp => hang_up_to
                .send(Control::HangUp)
                .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "the job's I/O ended")),
        });
        if let Some(job) = &job {
            job.set_actor(Some(control));
        }
        let actor = Actor {
            job,
            open,
            chunks: chunk_queue,
            controls,
            console,
            discard,
            readers,
            writer,
            drain: None,
            handler,
            shared: Arc::clone(&self.shared),
        };
        spawn_named(name, Role::Pty, move || actor.serve()).map(drop)
    }

    pub(super) fn abandon(&self) {
        self.shared.input.abandon();
    }

    pub(super) fn write(&self, chunk: InputChunk) -> Result<(), WriteError> {
        self.shared.input.write(chunk)
    }

    pub(super) fn reply(&self, bytes: Bytes) {
        let shared = &self.shared;
        if bytes.is_empty()
            || !shared.started.load(Ordering::Acquire)
            || shared.writer_gone.load(Ordering::Acquire)
        {
            return;
        }
        let Some(urgent) = shared.urgent.get() else {
            return;
        };
        let len = bytes.len();
        if shared.reply_bytes.fetch_add(len, Ordering::AcqRel) + len > REPLY_LIMIT {
            shared.replies_taken(len);
            return;
        }
        if urgent.send(Urgent::Reply(bytes)).is_err() {
            shared.replies_taken(len);
        }
    }

    pub(super) fn close_input(&self) {
        // The writer sees the queue disconnect once it has written every chunk before it.
        self.shared.input.close();
    }

    pub(super) fn resize(&self, size: PtySize) {
        let _ = self.controls.send(Control::Resize(size));
    }

    pub(super) fn hidden_input(&self) -> bool {
        // ConPTY does not expose the program's console input mode.
        false
    }

    pub(super) fn line_limit(&self) -> Option<usize> {
        None
    }

    /// Only a supervised PTY owns its descendants. A terminal's newest descendant might be
    /// a detached application. Closing ConPTY already hangs up the connected commands.
    pub(super) fn foreground_group(&self) -> Option<Group> {
        let job = self.shared.job.get()?.upgrade()?;
        if !job.owns_pty_children() || (job.leader_exited() && job.active().unwrap_or(0) == 0) {
            return None;
        }
        let foreground = crate::proc::inspect_windows::newest_descendant(job.pid())?;
        Group::led_by(foreground).ok()
    }

    pub(super) fn process_exited(&self) {
        let _ = self.controls.send(Control::Exited);
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.shared.input.close();
        let _ = self.controls.send(Control::Exited);
    }
}

/// Keep draining discarded ConPTY output so the console can finish closing.
fn read_until_end(stream: Stream, mut file: File, chunks: &Sender<Chunk>, discard: &AtomicBool) {
    let mut buf = vec![0_u8; READ_SIZE].into_boxed_slice();
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if discard.load(Ordering::Acquire) {
                    if stream == Stream::Pty {
                        continue;
                    }
                    return;
                }
                let data = Bytes::copy_from_slice(&buf[..n]);
                if chunks.send(Chunk::Data(stream, data)).is_err() {
                    if stream != Stream::Pty {
                        return;
                    }
                    discard.store(true, Ordering::Release);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted && !discard.load(Ordering::Acquire) => {}
            Err(_) => break,
        }
    }
    let _ = chunks.send(Chunk::Ended(stream));
}

struct Writer {
    input: Option<File>,
    queue: Option<Receiver<InputChunk>>,
    urgent: Receiver<Urgent>,
    pty: bool,
    shared: Arc<Shared>,
}

impl Writer {
    fn serve(mut self) {
        while let Some(mut chunk) = self.next() {
            let Some(input) = &mut self.input else {
                break;
            };
            if chunk.stale() {
                continue;
            }
            if input.write_all(&chunk.bytes).is_err() {
                break;
            }
            chunk.complete();
        }
        self.stop();
    }

    fn next(&mut self) -> Option<InputChunk> {
        self.input.as_ref()?;
        match self.urgent.try_recv() {
            Ok(urgent) => return self.take(urgent),
            Err(TryRecvError::Disconnected) => return None,
            Err(TryRecvError::Empty) => {}
        }
        let never = crossbeam_channel::never();
        let queue = self.queue.as_ref().unwrap_or(&never);
        crossbeam_channel::select! {
            recv(self.urgent) -> urgent => urgent.ok().and_then(|urgent| self.take(urgent)),
            recv(queue) -> chunk => match chunk {
                Ok(chunk) => Some(chunk),
                Err(_) => {
                    self.queue = None;
                    self.pty.then(|| self.end_of_input().into())
                }
            },
        }
    }

    /// The foreground command can use a different EOF character from its shell.
    /// Prefer the loaded runtime. Check neighbouring libraries only if inspection fails.
    fn end_of_input(&self) -> Bytes {
        let posix = self.shared.job.get().and_then(Weak::upgrade).is_some_and(|job| {
            let reader = crate::proc::inspect_windows::foreground(job.pid())
                .map_or(job.pid(), |fg| fg.branch.last().copied().unwrap_or(fg.shell));
            if let Some(posix) = crate::proc::inspect_windows::posix_runtime(reader) {
                return posix;
            }
            WindowsInspector.exe(reader).is_some_and(|exe| {
                exe.parent().is_some_and(|dir| {
                    dir.join("msys-2.0.dll").is_file() || dir.join("cygwin1.dll").is_file()
                })
            })
        });
        Bytes::from_static(if posix { POSIX_EOF } else { CONSOLE_EOF })
    }

    fn take(&mut self, urgent: Urgent) -> Option<InputChunk> {
        match urgent {
            Urgent::Reply(bytes) => {
                self.shared.replies_taken(bytes.len());
                Some(bytes.into())
            }
            Urgent::Typed(bytes) => Some(bytes.into()),
            Urgent::Close => None,
        }
    }

    fn stop(&mut self) {
        self.shared.writer_gone.store(true, Ordering::Release);
        self.shared.input.close();
        self.input = None;
        self.queue = None;
        let mut dropped = 0;
        while let Ok(urgent) = self.urgent.try_recv() {
            if let Urgent::Reply(bytes) = urgent {
                dropped += bytes.len();
            }
        }
        self.shared.replies_taken(dropped);
    }
}

struct Drain {
    since: Instant,
    last_output: Instant,
    /// The time the handler took since the end, which never counts against [`DRAIN_LIMIT`].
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
    job: Option<Arc<Job>>,
    open: Vec<Stream>,
    chunks: Receiver<Chunk>,
    controls: Receiver<Control>,
    console: Option<PseudoConsole>,
    discard: Arc<AtomicBool>,
    readers: Vec<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
    drain: Option<Drain>,
    handler: Box<dyn OutputHandler>,
    shared: Arc<Shared>,
}

impl Actor {
    fn serve(mut self) {
        if let Err(panic) = trace::catch(|| self.run()) {
            thread::report_contained(Role::Pty, &panic);
            // A panicking PTY thread kills its group because nobody would read the job any more.
            if let Some(job) = &self.job {
                let _ = job.terminate();
            }
        }
        self.finish();
    }

    fn run(&mut self) {
        while !self.done() {
            let timeout = self.drain.as_ref().map_or(Duration::MAX, |drain| {
                drain.deadline().saturating_duration_since(Instant::now())
            });
            crossbeam_channel::select! {
                recv(self.chunks) -> chunk => match chunk {
                    Ok(Chunk::Data(stream, bytes)) => self.hand_on(stream, &bytes),
                    Ok(Chunk::Ended(stream)) => {
                        self.open.retain(|open| *open != stream);
                        self.handler.ended(stream);
                    }
                    Err(_) => {
                        self.open.clear();
                        self.chunks = crossbeam_channel::never();
                    },
                },
                recv(self.controls) -> control => {
                    let first = control.unwrap_or(Control::Exited);
                    let mut more = Vec::new();
                    while let Ok(control) = self.controls.try_recv() {
                        more.push(control);
                    }
                    self.apply_controls(std::iter::once(first).chain(more));
                }
                default(timeout) => {}
            }
        }
    }

    fn apply_controls(&mut self, controls: impl Iterator<Item = Control>) {
        let mut resize = None;
        for control in controls {
            match control {
                Control::Resize(size) => resize = Some(size),
                Control::Exited => {
                    if self.drain.is_none() {
                        self.drain = Some(Drain::new());
                    }
                }
                Control::HangUp => {
                    if let Some(urgent) = self.shared.urgent.get() {
                        let _ = urgent.send(Urgent::Close);
                    }
                    if let Some(console) = self.console.take() {
                        close_aside(console);
                    }
                }
            }
        }
        if let (Some(size), Some(console)) = (resize, &self.console) {
            let _ = console.resize(size);
        }
    }

    fn done(&self) -> bool {
        let Some(drain) = &self.drain else {
            return false;
        };
        self.open.is_empty() || Instant::now() >= drain.deadline()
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

    fn finish(mut self) {
        if let Some(job) = &self.job {
            job.set_actor(None);
            // The leader exited and its output has drained. Background children can still
            // hold the directory even if the UI keeps the finished terminal's transcript.
            let _ = job.finish();
        }
        self.discard.store(true, Ordering::Release);
        if let Err(panic) = trace::catch(|| self.handler.finished()) {
            thread::report_contained(Role::Pty, &panic);
        }
        if let Some(urgent) = self.shared.urgent.get() {
            let _ = urgent.send(Urgent::Close);
        }
        if let Some(writer) = self.writer.take() {
            cancel_io(&writer);
        }
        match self.console.take() {
            Some(console) => close_aside(console),
            None => {
                for reader in &self.readers {
                    cancel_io(reader);
                }
            }
        }
    }
}

/// Older consoles block close until the reader drains the output.
fn close_aside(console: PseudoConsole) {
    // If spawning fails, dropping the closure closes the console here as the reader drains.
    let _ = spawn_named("ned-pty-close".to_owned(), Role::Pty, move || drop(console));
}

/// Cancels the blocking read or write of `worker` until it ended, for at most 100 ms: a grandchild may hold
/// a pipe open forever, and a read cancelled before it began would block again.
fn cancel_io(worker: &JoinHandle<()>) {
    let until = Instant::now() + Duration::from_millis(100);
    while !worker.is_finished() && Instant::now() < until {
        cancel_synchronous_io(worker.as_raw_handle());
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[allow(unsafe_code, reason = "CancelSynchronousIo of a thread of ned's")]
fn cancel_synchronous_io(thread: RawHandle) {
    // SAFETY: the handle is a live thread's of ned's, its JoinHandle borrowed meanwhile; cancelling the
    // I/O of a thread that has none fails harmlessly.
    unsafe { windows_sys::Win32::System::IO::CancelSynchronousIo(thread) };
}

#[cfg(test)]
mod tests {
    use std::os::windows::io::OwnedHandle;
    use std::sync::mpsc;

    use super::*;
    use crate::pty::PtyIo;

    /// A pid no process has: a panicking actor's kill reaches nobody.
    const NOBODY: Pid = 0xFFFF_FFF0;

    struct Finished(mpsc::Sender<()>);

    impl OutputHandler for Finished {
        fn output(&mut self, _: Stream, _: Bytes) {}

        fn finished(&mut self) {
            let _ = self.0.send(());
        }
    }

    fn pipe_actor(pid: Pid, handler: impl OutputHandler) -> (PtyIo, std::io::PipeWriter) {
        let (read, write) = std::io::pipe().expect("a pipe");
        let io = PtyIo::new(false);
        let child = ChildIo(Io::Pipes {
            stdin: None,
            stdout: Some(OwnedHandle::from(read)),
            stderr: None,
        });
        io.start("ned-pty-test".to_owned(), pid, child, Box::new(handler))
            .expect("the actor starts");
        (io, write)
    }

    #[test]
    fn a_panicking_actor_terminates_only_its_original_job() {
        struct Failing(Finished);

        impl OutputHandler for Failing {
            fn output(&mut self, _: Stream, _: Bytes) {
                panic!("output handler failed");
            }
            fn finished(&mut self) {
                self.0.finished();
            }
        }

        let first = win::idle_job();
        let (events, received) = mpsc::channel();
        let (io, mut out_write) = pipe_actor(first.pid(), Failing(Finished(events)));
        let second = win::idle_job();
        let asked = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&asked);
        second.set_actor(Some(Arc::new(move |_| {
            counted.fetch_add(1, Ordering::AcqRel);
            Ok(())
        })));
        // Simulate PID reuse before the first actor handles the panic.
        win::register_under(first.pid(), Arc::clone(&second));
        out_write.write_all(b"panic").expect("written");
        drop(out_write);
        io.process_exited();
        received
            .recv_timeout(Duration::from_secs(10))
            .expect("the actor finishes");
        win::register_under(first.pid(), Arc::clone(&first));
        assert!(!second.leader_exited(), "the replacement job is still running");
        second.hang_up().expect("the second job's I/O answers");
        assert_eq!(
            asked.load(Ordering::Acquire),
            1,
            "the second job keeps its controls"
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !first.leader_exited() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            first.exit_code().expect("queried"),
            Some(crate::proc::JOB_KILLED_EXIT.cast_unsigned()),
            "the actor ended its original job"
        );
        let _ = second.terminate();
    }

    #[test]
    fn an_output_a_grandchild_holds_open_does_not_keep_the_actor_after_the_exit() {
        let (events, received) = mpsc::channel();
        let (io, _out_write) = pipe_actor(NOBODY, Finished(events));
        io.process_exited();
        received
            .recv_timeout(Duration::from_secs(2))
            .expect("the actor finishes");
    }
}
