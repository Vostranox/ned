// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The job's I/O thread blocks on the bounded stdout channel so a slow reader
//! applies backpressure to the server.

use std::io;
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures_util::stream::{self, Stream};
use ned_proc::{ExitInfo, JobError, JobHandle, OutputBatch, OutputSink, OutputStream};
use ned_rpc::framing::content_length::Header;
use ned_rpc::{Frame, FrameError, FrameWrite, Limits};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_util::bytes::{Bytes, BytesMut};

use super::Server;
use crate::log::{ENTRY_LIMIT, LogKind};

/// Each stdout chunk holds at most 16 KiB.
const STDOUT_CHUNKS: usize = 32;

/// Send large frame parts directly to avoid copying them into the write buffer.
const DIRECT: usize = 64 * 1024;

/// Cap each retry delay while the input queue is full. The write itself can wait longer.
const FULL_RETRY: Duration = Duration::from_millis(50);

pub(crate) fn output(server: Weak<Server>) -> (ServerOutput, impl Stream<Item = Bytes> + Send + Unpin) {
    let (stdout, mut chunks) = mpsc::channel(STDOUT_CHUNKS);
    let sink = ServerOutput {
        stdout: Some(stdout),
        server,
        line: Vec::new(),
    };
    (sink, stream::poll_fn(move |cx| chunks.poll_recv(cx)))
}

pub(crate) struct ServerOutput {
    /// Dropping the sender on process exit signals EOF to the reader.
    stdout: Option<mpsc::Sender<Bytes>>,
    server: Weak<Server>,
    line: Vec<u8>,
}

impl OutputSink for ServerOutput {
    fn batch(&mut self, batch: OutputBatch) {
        match batch.stream {
            OutputStream::Stdout | OutputStream::Pty => {
                if let Some(stdout) = &self.stdout
                    && stdout.blocking_send(batch.bytes).is_err()
                {
                    self.stdout = None;
                }
            }
            OutputStream::Stderr => self.stderr(&batch.bytes),
        }
    }

    fn exited(&mut self, _info: &ExitInfo) {
        self.stdout = None;
        if !self.line.is_empty() {
            self.log_line();
        }
    }
}

impl ServerOutput {
    /// Flush partial lines at the log limit to bound memory when stderr has no newlines.
    fn stderr(&mut self, mut bytes: &[u8]) {
        while let Some(end) = memchr::memchr(b'\n', bytes) {
            self.line.extend_from_slice(&bytes[..end]);
            self.log_line();
            bytes = &bytes[end + 1..];
        }
        self.line.extend_from_slice(bytes);
        if self.line.len() >= ENTRY_LIMIT {
            self.log_line();
        }
    }

    fn log_line(&mut self) {
        if let Some(server) = self.server.upgrade() {
            let line = String::from_utf8_lossy(&self.line);
            server
                .log
                .lock()
                .push(LogKind::Stderr, line.trim_end_matches('\r'));
        }
        self.line.clear();
    }
}

pub(crate) struct JobWriter {
    server: Weak<Server>,
    job: JobHandle,
    buffer: BytesMut,
    input: Arc<Semaphore>,
}

/// The job queue is bounded by chunks. The allocation holds the byte permits
/// until the writer releases its last slice, including partial writes.
struct InputChunk {
    bytes: Bytes,
    _room: OwnedSemaphorePermit,
}

impl InputChunk {
    async fn reserve(input: &Arc<Semaphore>, bytes: Bytes, server: &Weak<Server>) -> io::Result<Bytes> {
        let charge = bytes.len().min(Limits::LSP.queue_bytes);
        if input.available_permits() < charge
            && let Some(server) = server.upgrade()
        {
            server.log_event("server input queue full");
        }
        let room = Arc::clone(input)
            .acquire_many_owned(charge as u32)
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        Ok(Bytes::from_owner(Self { bytes, _room: room }))
    }
}

impl AsRef<[u8]> for InputChunk {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl JobWriter {
    pub(crate) fn new(job: JobHandle, server: Weak<Server>) -> Self {
        Self {
            server,
            job,
            buffer: BytesMut::new(),
            input: Arc::new(Semaphore::new(Limits::LSP.queue_bytes)),
        }
    }

    async fn send(&self, chunk: Bytes) -> Result<(), FrameError> {
        const FIRST_RETRY: Duration = Duration::from_millis(1);
        let chunk = InputChunk::reserve(&self.input, chunk, &self.server).await?;
        let mut wait = FIRST_RETRY;
        loop {
            match self.job.write(chunk.clone()) {
                Ok(()) => return Ok(()),
                Err(JobError::Busy) => {
                    if wait == FIRST_RETRY
                        && let Some(server) = self.server.upgrade()
                    {
                        server.log_event("server input queue full");
                    }
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(FULL_RETRY);
                }
                Err(error) => return Err(io::Error::new(io::ErrorKind::BrokenPipe, error).into()),
            }
        }
    }

    async fn send_buffer(&mut self) -> Result<(), FrameError> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let chunk = self.buffer.split().freeze();
        self.send(chunk).await
    }
}

impl FrameWrite for JobWriter {
    async fn write_frame(&mut self, frame: &Frame) -> Result<(), FrameError> {
        self.buffer.extend_from_slice(Header::new(frame.len()).as_bytes());
        for part in frame.parts() {
            if part.len() >= DIRECT {
                self.send_buffer().await?;
                self.send(part.clone()).await?;
            } else {
                self.buffer.extend_from_slice(part);
                if self.buffer.len() >= DIRECT {
                    self.send_buffer().await?;
                }
            }
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), FrameError> {
        self.send_buffer().await
    }

    async fn shutdown(&mut self) -> Result<(), FrameError> {
        self.send_buffer().await?;
        self.job.close_stdin();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn job_bytes_remain_charged_through_partial_writes() {
        let limit = Limits::LSP.queue_bytes;
        let input = Arc::new(Semaphore::new(limit));
        let mut held = Vec::new();
        let mut peak = 0;
        let server = Weak::new();
        for n in 0..16 {
            let len = limit / 4;
            let bytes = Bytes::from(vec![n; len]);
            let next = InputChunk::reserve(&input, bytes, &server);
            if let std::task::Poll::Ready(result) = futures_util::poll!(std::pin::pin!(next)) {
                held.push(result.unwrap().slice(len - 1..));
            }
            peak = peak.max(limit - input.available_permits());
        }
        eprintln!("peak job input held: {peak} bytes");
        assert_eq!(held.len(), 4);
        assert_eq!(peak, limit);
        drop(held);
        assert_eq!(input.available_permits(), limit);
    }
}
