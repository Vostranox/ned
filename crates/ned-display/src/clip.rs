// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The UI-owned `ned-clip` thread can block on a selection owner's pipe.
//! The client enforces read deadlines so queued reads can still time out.

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use ned_base::{ErrorKind, Kinded};
use parking_lot::Mutex;
use tokio::sync::oneshot;

pub const READ_TIMEOUT: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClipSelection {
    Clipboard,
    /// The primary selection (X11 and Wayland).
    Primary,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct WriteOpts {
    /// Ask managers to skip history and never persist masked input after exit.
    pub exclude_from_history: bool,
    pub persist: ClipPersist,
}

/// On Wayland the selection owner serves the data, so the selection dies with its process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ClipPersist {
    /// At exit a keeper process takes over until another client claims the selection.
    #[default]
    Exit,
    /// Every copy goes to a keeper at once, so it outlives even a crash or `kill -9`.
    Always,
    Never,
}

impl ClipPersist {
    pub const ALL: [ClipPersist; 3] = [ClipPersist::Exit, ClipPersist::Always, ClipPersist::Never];

    pub fn name(self) -> &'static str {
        match self {
            ClipPersist::Exit => "exit",
            ClipPersist::Always => "always",
            ClipPersist::Never => "never",
        }
    }

    pub fn from_name(name: &str) -> Option<ClipPersist> {
        Self::ALL.into_iter().find(|persist| persist.name() == name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ClipError {
    #[error("the clipboard is empty")]
    Empty,
    #[error("the clipboard did not answer in time")]
    Timeout,
    #[error("no clipboard is available")]
    Unavailable,
    #[error("clipboard error: {0}")]
    Platform(String),
}

impl Kinded for ClipError {
    fn kind(&self) -> ErrorKind {
        match self {
            ClipError::Empty => ErrorKind::NotFound,
            ClipError::Timeout => ErrorKind::Timeout,
            ClipError::Unavailable => ErrorKind::Unsupported,
            ClipError::Platform(_) => ErrorKind::Io,
        }
    }
}

/// Bound encoded image transfers independently of the text clipboard.
pub const MAX_IMAGE_BYTES: usize = 8 << 20;

pub type ClipReply<T = String> = oneshot::Sender<Result<T, ClipError>>;

/// Returns a store's result before the clipboard thread starts the next request.
pub struct WriteReply {
    generation: u64,
    done: Box<dyn FnOnce(u64, Result<(), ClipError>) + Send>,
}

impl fmt::Debug for WriteReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("WriteReply").field(&self.generation).finish()
    }
}

impl WriteReply {
    /// Report every write, even when the clipboard is unavailable.
    pub fn send(self, result: Result<(), ClipError>) {
        (self.done)(self.generation, result);
    }
}

#[derive(Debug)]
pub enum ClipRequest {
    Read {
        selection: ClipSelection,
        /// Whether the service must finish this read or reach its deadline before writing.
        before_write: bool,
        deadline: Instant,
        reply: ClipReply,
    },
    ReadImage {
        deadline: Instant,
        reply: ClipReply<Vec<u8>>,
    },
    Write {
        selection: ClipSelection,
        /// The text, shared with the kill ring: the clip thread converts it, never the core.
        text: Arc<str>,
        opts: WriteOpts,
        reply: WriteReply,
    },
}

impl ClipRequest {
    /// Skip abandoned reads to drain the backlog after a slow owner.
    pub fn is_abandoned(&self) -> bool {
        match self {
            ClipRequest::Read { deadline, reply, .. } => reply.is_closed() || Instant::now() >= *deadline,
            ClipRequest::ReadImage { deadline, reply } => reply.is_closed() || Instant::now() >= *deadline,
            ClipRequest::Write { .. } => false,
        }
    }
}

pub fn clipboard_channel() -> (ClipboardClient, ClipRequests) {
    let (tx, rx) = unbounded();
    (ClipboardClient(Backend::Thread(tx)), ClipRequests { rx })
}

#[derive(Debug)]
pub struct ClipRequests {
    rx: Receiver<ClipRequest>,
}

impl ClipRequests {
    /// Only the `ned-clip` thread may block here.
    pub fn recv_blocking(&self) -> Option<ClipRequest> {
        self.rx.recv().ok()
    }

    pub fn try_recv(&self) -> Option<ClipRequest> {
        self.rx.try_recv().ok()
    }
}

#[derive(Clone)]
pub struct ClipboardClient(Backend);

#[derive(Clone)]
enum Backend {
    Thread(Sender<ClipRequest>),
    Memory(Arc<Mutex<[Option<Arc<str>>; 2]>>),
}

impl fmt::Debug for ClipboardClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.0 {
            Backend::Thread(_) => "thread",
            Backend::Memory(_) => "memory",
        };
        f.debug_tuple("ClipboardClient").field(&kind).finish()
    }
}

impl ClipboardClient {
    pub fn in_memory() -> Self {
        Self(Backend::Memory(Arc::new(Mutex::new([None, None]))))
    }

    /// The timeout starts at the call, before the first poll.
    /// Polling a pending read requires a Tokio runtime with time enabled.
    pub fn read(&self, s: ClipSelection) -> impl Future<Output = Result<String, ClipError>> + Send + 'static {
        self.read_within(s, Instant::now() + READ_TIMEOUT)
    }

    /// A write can overtake a slow read. Use [`Self::read_before_write`] for Undo.
    pub fn read_within(
        &self,
        s: ClipSelection,
        deadline: Instant,
    ) -> impl Future<Output = Result<String, ClipError>> + Send + 'static + use<> {
        self.queue_read(s, deadline, false)
    }

    /// Queues a snapshot now, before a following write can replace the selection. A stopped owner
    /// holds up the write only until `deadline`.
    pub fn read_before_write(
        &self,
        s: ClipSelection,
        deadline: Instant,
    ) -> impl Future<Output = Result<String, ClipError>> + Send + 'static + use<> {
        self.queue_read(s, deadline, true)
    }

    fn queue_read(
        &self,
        s: ClipSelection,
        deadline: Instant,
        before_write: bool,
    ) -> impl Future<Output = Result<String, ClipError>> + Send + 'static + use<> {
        let pending = match &self.0 {
            Backend::Thread(tx) => {
                let (reply, answer) = oneshot::channel();
                match tx.send(ClipRequest::Read {
                    selection: s,
                    before_write,
                    deadline,
                    reply,
                }) {
                    Ok(()) => Pending::Answer { answer, deadline },
                    Err(_) => Pending::Ready(Err(ClipError::Unavailable)),
                }
            }
            Backend::Memory(slots) => Pending::Ready(
                slots.lock()[slot(s)]
                    .as_deref()
                    .map(str::to_owned)
                    .ok_or(ClipError::Empty),
            ),
        };
        async move {
            match pending {
                Pending::Ready(result) => result,
                Pending::Answer { answer, deadline } => {
                    match tokio::time::timeout_at(deadline.into(), answer).await {
                        Ok(answered) => answered.unwrap_or(Err(ClipError::Unavailable)),
                        Err(_) => Err(ClipError::Timeout),
                    }
                }
            }
        }
    }

    /// Only an explicit paste into a buffer that accepts pictures requests one.
    pub async fn read_image(&self) -> Result<Vec<u8>, ClipError> {
        let Backend::Thread(tx) = &self.0 else {
            return Err(ClipError::Empty);
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        let (reply, answer) = oneshot::channel();
        tx.send(ClipRequest::ReadImage { deadline, reply })
            .map_err(|_| ClipError::Unavailable)?;
        tokio::time::timeout_at(deadline.into(), answer)
            .await
            .map_err(|_| ClipError::Timeout)?
            .unwrap_or(Err(ClipError::Unavailable))
    }

    pub fn write(&self, s: ClipSelection, text: Arc<str>, o: WriteOpts) {
        self.write_with_reply(s, text, o, 0, |_, _| {});
    }

    /// The callback runs on the writer, or here for an in-memory or disconnected clipboard.
    pub fn write_with_reply(
        &self,
        selection: ClipSelection,
        text: Arc<str>,
        opts: WriteOpts,
        generation: u64,
        done: impl FnOnce(u64, Result<(), ClipError>) + Send + 'static,
    ) {
        let reply = WriteReply {
            generation,
            done: Box::new(done),
        };
        match &self.0 {
            Backend::Thread(tx) => {
                let request = ClipRequest::Write {
                    selection,
                    text,
                    opts,
                    reply,
                };
                if let Err(crossbeam_channel::SendError(ClipRequest::Write { reply, .. })) = tx.send(request)
                {
                    reply.send(Err(ClipError::Unavailable));
                }
            }
            Backend::Memory(slots) => {
                slots.lock()[slot(selection)] = Some(text);
                reply.send(Ok(()));
            }
        }
    }
}

enum Pending {
    Ready(Result<String, ClipError>),
    Answer {
        answer: oneshot::Receiver<Result<String, ClipError>>,
        deadline: Instant,
    },
}

fn slot(s: ClipSelection) -> usize {
    match s {
        ClipSelection::Clipboard => 0,
        ClipSelection::Primary => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block_on<F: Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a runtime")
            .block_on(f)
    }

    #[test]
    fn a_disconnected_writer_reports_the_failed_generation() {
        let (client, requests) = clipboard_channel();
        drop(requests);
        let (send, recv) = crossbeam_channel::bounded(1);
        client.write_with_reply(
            ClipSelection::Clipboard,
            "new".into(),
            WriteOpts::default(),
            7,
            move |generation, result| send.send((generation, result)).unwrap(),
        );
        assert_eq!(recv.try_recv().unwrap(), (7, Err(ClipError::Unavailable)));
    }

    #[test]
    fn reads_give_up_while_the_clip_thread_is_stuck() {
        let (client, requests) = clipboard_channel();
        let asked = Instant::now();
        assert_eq!(
            block_on(client.read(ClipSelection::Clipboard)),
            Err(ClipError::Timeout)
        );
        assert!(asked.elapsed() >= READ_TIMEOUT);
        client.write(ClipSelection::Clipboard, "x".into(), WriteOpts::default());
        let read = requests.try_recv().expect("the read was queued");
        assert!(read.is_abandoned(), "the clip thread skips it once it gets there");
        let write = requests.try_recv().expect("the write was queued");
        assert!(!write.is_abandoned());
    }
}
