// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! PTY and pipe job I/O. Input, resizes and EOF can queue before the job starts.
//! Replies take priority but never interrupt a partially written chunk.

#[cfg(unix)]
pub mod actor_unix;
#[cfg(windows)]
pub mod actor_windows;
pub mod open;
pub mod size;

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use crossbeam_channel::{Receiver, Sender, TrySendError};
use parking_lot::Mutex;
use tokio::sync::oneshot;
use tokio_util::bytes::Bytes;

pub use size::PtySize;

#[cfg(unix)]
use actor_unix as imp;
#[cfg(windows)]
use actor_windows as imp;

use crate::proc::{ChildIo, Group, Pid};

pub const READ_SIZE: usize = 64 * 1024;

/// Limit how long the terminal engine holds its lock.
pub const SLICE_SIZE: usize = 16 * 1024;

pub const INPUT_QUEUE: usize = 1024;

/// A job can keep requesting replies without reading them.
pub const REPLY_LIMIT: usize = 64 * 1024;

/// ConPTY sends screen updates with wrapping and redraws. Use pipes when the original
/// bytes matter, such as when parsing compiler messages.
pub const PTY_KEEPS_OUTPUT: bool = cfg!(unix);

/// Reserve one byte of the canonical input buffer for the line delimiter.
pub const CANONICAL_LINE_LIMIT: Option<usize> = if cfg!(target_os = "linux") {
    Some(4095)
} else if cfg!(target_os = "macos") {
    Some(1023)
} else {
    None
};

/// ConPTY paints a new console from the top, clearing any text left on the terminal's active screen.
pub const PTY_CLEARS_SCREEN: bool = cfg!(windows);

/// Darwin and the BSDs can keep accepting and echoing unread input until the session
/// ends, even after every process closes the terminal. Linux hangs up immediately.
/// On Windows conhost reads input for the life of the console.
pub const SESSION_HOLDS_TERMINAL: bool = cfg!(all(unix, not(target_os = "linux")));

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Stream {
    Stdout,
    Stderr,
    Pty,
}

/// Where a job's output goes, called on the job's actor thread.
pub trait OutputHandler: Send + 'static {
    /// Slices from one read share storage. Each holds at most `SLICE_SIZE` bytes.
    /// Blocking here eventually blocks the job's writes. Handler time is excluded from the
    /// drain deadline after exit.
    fn output(&mut self, stream: Stream, bytes: Bytes);

    /// The actor saw the end of this stream, after its last bytes. The process can still be running.
    fn ended(&mut self, _stream: Stream) {}

    /// Called once after draining, with no further output.
    fn finished(&mut self);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InputFailure {
    #[error("the input is no longer current")]
    Stale,
    #[error("input closed before the whole answer was written")]
    Incomplete,
    #[error("could not control terminal echo")]
    Echo,
    #[error("the program reads at most {0} bytes in one line")]
    LineTooLong(usize),
}

/// A write is complete only when the last byte leaves the actor. Dropping an
/// unfinished chunk also resolves its receipt, including on startup failure.
pub struct WriteReceipt(oneshot::Receiver<Result<(), InputFailure>>);

impl Future for WriteReceipt {
    type Output = Result<(), InputFailure>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0)
            .poll(cx)
            .map(|result| result.unwrap_or(Err(InputFailure::Incomplete)))
    }
}

/// Evaluated on the writer up to the first successful write.
pub type InputCheck = Box<dyn Fn() -> bool + Send>;

pub(super) struct InputChunk {
    bytes: Bytes,
    current: Option<InputCheck>,
    #[cfg(unix)]
    secret: bool,
    #[cfg(unix)]
    raw_only: bool,
    receipt: Option<oneshot::Sender<Result<(), InputFailure>>>,
}

impl From<Bytes> for InputChunk {
    fn from(bytes: Bytes) -> Self {
        Self {
            bytes,
            current: None,
            #[cfg(unix)]
            secret: false,
            #[cfg(unix)]
            raw_only: false,
            receipt: None,
        }
    }
}

impl InputChunk {
    fn complete(&mut self) {
        if let Some(receipt) = self.receipt.take() {
            let _ = receipt.send(Ok(()));
        }
    }

    fn stale(&mut self) -> bool {
        if self.current.as_ref().is_some_and(|check| !check()) {
            self.reject(InputFailure::Stale);
            return true;
        }
        false
    }

    fn reject(&mut self, reason: InputFailure) {
        if let Some(receipt) = self.receipt.take() {
            let _ = receipt.send(Err(reason));
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum WriteError {
    #[error("the job is not reading its input")]
    Full(Bytes),
    #[error("the job takes no more input")]
    Closed(Bytes),
}

impl ned_base::Kinded for WriteError {
    fn kind(&self) -> ned_base::ErrorKind {
        match self {
            WriteError::Full(_) => ned_base::ErrorKind::Busy,
            WriteError::Closed(_) => ned_base::ErrorKind::NotFound,
        }
    }
}

/// Either the handle or the writer can stop submissions. A bounded channel
/// can retain its queued receipts until both ends have gone away.
#[derive(Default)]
struct InputQueue {
    sender: Mutex<Option<Sender<InputChunk>>>,
    receiver: Mutex<Option<Receiver<InputChunk>>>,
}

impl InputQueue {
    fn new(takes_input: bool) -> Self {
        if !takes_input {
            return Self::default();
        }
        let (sender, receiver) = crossbeam_channel::bounded(INPUT_QUEUE);
        Self {
            sender: Mutex::new(Some(sender)),
            receiver: Mutex::new(Some(receiver)),
        }
    }

    fn start(&self, writable: bool) -> Option<Receiver<InputChunk>> {
        if !writable {
            self.abandon();
            return None;
        }
        self.receiver.lock().take()
    }

    fn write(&self, mut chunk: InputChunk) -> Result<(), WriteError> {
        if chunk.bytes.is_empty() {
            chunk.complete();
            return Ok(());
        }
        let input = self.sender.lock();
        let Some(sender) = input.as_ref() else {
            return Err(WriteError::Closed(chunk.bytes));
        };
        sender.try_send(chunk).map_err(|err| match err {
            TrySendError::Full(chunk) => WriteError::Full(chunk.bytes),
            TrySendError::Disconnected(chunk) => WriteError::Closed(chunk.bytes),
        })
    }

    fn close(&self) {
        self.sender.lock().take();
    }

    fn abandon(&self) {
        self.close();
        self.receiver.lock().take();
    }
}

/// Dropping the last clone starts the same drain as process exit.
#[derive(Clone, Debug)]
pub struct PtyIo(std::sync::Arc<imp::Handle>);

impl PtyIo {
    pub fn new(takes_input: bool) -> PtyIo {
        PtyIo(std::sync::Arc::new(imp::Handle::new(takes_input)))
    }

    /// If startup fails, call `abandon` to reject further input. A panicking actor tries
    /// to kill the job's group before finishing the handler.
    pub fn start(
        &self,
        name: String,
        pid: Pid,
        io: ChildIo,
        handler: Box<dyn OutputHandler>,
    ) -> io::Result<()> {
        self.0.start(name, pid, io, handler)
    }

    pub fn abandon(&self) {
        self.0.abandon();
    }

    /// Queues `bytes` of input; never blocks.
    pub fn write(&self, bytes: Bytes) -> Result<(), WriteError> {
        self.0.write(bytes.into())
    }

    /// Suppress local echo for an answer on a Unix PTY. Pipes do not echo.
    pub fn write_secret(&self, bytes: Bytes) -> Result<WriteReceipt, WriteError> {
        self.queue_confirmed(InputChunk {
            #[cfg(unix)]
            secret: true,
            ..InputChunk::from(bytes)
        })
    }

    /// A line that only fits in noncanonical mode. Check on the actor, including
    /// for input queued before startup. The receipt gives the limit on refusal.
    pub fn write_if_raw(&self, bytes: Bytes, secret: bool) -> Result<WriteReceipt, WriteError> {
        #[cfg(windows)]
        let _ = secret;
        self.queue_confirmed(InputChunk {
            #[cfg(unix)]
            secret,
            #[cfg(unix)]
            raw_only: true,
            ..InputChunk::from(bytes)
        })
    }

    pub fn write_confirmed(&self, bytes: Bytes) -> Result<WriteReceipt, WriteError> {
        self.queue_confirmed(bytes.into())
    }

    /// Check on the writer before the first byte, including after backpressure.
    pub fn write_if(&self, bytes: Bytes, current: InputCheck) -> Result<WriteReceipt, WriteError> {
        self.queue_confirmed(InputChunk {
            current: Some(current),
            ..InputChunk::from(bytes)
        })
    }

    fn queue_confirmed(&self, mut chunk: InputChunk) -> Result<WriteReceipt, WriteError> {
        let (sent, receipt) = oneshot::channel();
        chunk.receipt = Some(sent);
        self.0.write(chunk)?;
        Ok(WriteReceipt(receipt))
    }

    /// Replies are dropped before startup, after shutdown or beyond `REPLY_LIMIT` queued bytes.
    pub fn reply(&self, bytes: Bytes) {
        self.0.reply(bytes);
    }

    /// Drain queued input before closing the pipe or typing the terminal's EOF character.
    pub fn close_input(&self) {
        self.0.close_input();
    }

    /// Only the latest pending resize applies. Windows uses cell counts only.
    pub fn resize(&self, size: PtySize) {
        self.0.resize(size);
    }

    /// Whether the local PTY reads whole lines with echo off. Shell line editors turn off
    /// line input as well. Returns false for pipes, on Windows and without a readable mode.
    pub fn hidden_input(&self) -> bool {
        self.0.hidden_input()
    }

    pub fn line_limit(&self) -> Option<usize> {
        self.0.line_limit()
    }

    /// A shell's command can have its own group. Windows reports the newest descendant for
    /// supervised PTYs and leaves interactive hang-up to ConPTY.
    pub fn foreground_group(&self) -> Option<Group> {
        self.0.foreground_group()
    }

    /// Drain until EOF or 50 ms of quiet, up to one second excluding handler time.
    pub fn process_exited(&self) {
        self.0.process_exited();
    }
}
