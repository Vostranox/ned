// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The output sink runs on the job's I/O thread. Blocking it when the reader falls behind
//! keeps the adapter's stdout from filling memory.

use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::{self, Stream, StreamExt};
use ned_proc::{ExitInfo, ExitStatus, JobError, JobHandle, OutputBatch, OutputSink, OutputStream};
use ned_rpc::framing::decode_chunks;
use ned_rpc::framing::ndjson::NdjsonDecoder;
use ned_rpc::{Frame, FrameError, FrameWrite, Limits};
use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio_util::bytes::{Bytes, BytesMut};

use crate::log::{Direction, ENTRY_LIMIT, TrafficLog};

/// Each queued chunk holds at most 16 KiB.
const STDOUT_CHUNKS: usize = 32;

pub const STDERR_TAIL: usize = 50;

/// Send large frame parts directly to avoid copying them into the write buffer.
const DIRECT: usize = 64 * 1024;

const FULL_RETRY: Duration = Duration::from_millis(50);

#[derive(Debug, Default)]
pub struct StderrTail(Mutex<VecDeque<String>>);

impl StderrTail {
    fn push(&self, line: String) {
        let mut lines = self.0.lock();
        if lines.len() == STDERR_TAIL {
            lines.pop_front();
        }
        lines.push_back(line);
    }

    pub fn lines(&self) -> Vec<String> {
        self.0.lock().iter().cloned().collect()
    }
}

/// The sink reports exit only after closing stdout and collecting the last stderr line.
#[derive(Debug)]
pub struct AdapterExit {
    pub info: ExitInfo,
    /// Holds the job in the job service's table until it is dropped.
    pub listed: oneshot::Sender<()>,
}

pub fn output(
    log: Arc<TrafficLog>,
    tail: Arc<StderrTail>,
) -> (
    AdapterOutput,
    impl Stream<Item = Bytes> + Send + Unpin,
    oneshot::Receiver<AdapterExit>,
) {
    let (stdout, mut chunks) = mpsc::channel(STDOUT_CHUNKS);
    let (exit, exited) = oneshot::channel();
    let sink = AdapterOutput {
        stdout: Some(stdout),
        log,
        tail,
        line: Vec::new(),
        exit: Some(exit),
    };
    (sink, stream::poll_fn(move |cx| chunks.poll_recv(cx)), exited)
}

pub fn frames<S>(chunks: S, limits: &Limits) -> impl Stream<Item = Result<Bytes, FrameError>> + Send
where
    S: Stream<Item = Bytes> + Send + Unpin,
{
    decode_chunks(chunks, NdjsonDecoder::new(limits.max_message))
}

pub fn logged<S>(frames: S, log: Arc<TrafficLog>) -> impl Stream<Item = Result<Bytes, FrameError>> + Send
where
    S: Stream<Item = Result<Bytes, FrameError>> + Send,
{
    frames.inspect(move |frame| {
        if let Ok(frame) = frame {
            log.push(Direction::In, frame);
        }
    })
}

pub struct AdapterOutput {
    stdout: Option<mpsc::Sender<Bytes>>,
    log: Arc<TrafficLog>,
    tail: Arc<StderrTail>,
    line: Vec<u8>,
    exit: Option<oneshot::Sender<AdapterExit>>,
}

impl OutputSink for AdapterOutput {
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

    fn ended(&mut self, stream: OutputStream) {
        if matches!(stream, OutputStream::Stdout | OutputStream::Pty) {
            // Let the reader drain its queue and see EOF even if the adapter stays alive.
            self.stdout = None;
        }
    }

    fn exited(&mut self, info: &ExitInfo) {
        self.stdout = None;
        if !self.line.is_empty() {
            self.end_line();
        }
        // A failed start can run this callback on a runtime thread where blocking would panic.
        if info.status == ExitStatus::NotStarted {
            return;
        }
        let (listed, unlisted) = oneshot::channel();
        let exit = AdapterExit { info: *info, listed };
        if self.exit.take().is_some_and(|told| told.send(exit).is_ok()) {
            // Keep the job listed until its remaining workers have exited.
            let _ = unlisted.blocking_recv();
        }
    }
}

impl AdapterOutput {
    /// An adapter may write to stderr indefinitely without a newline.
    fn stderr(&mut self, mut bytes: &[u8]) {
        while let Some(end) = memchr::memchr(b'\n', bytes) {
            self.line.extend_from_slice(&bytes[..end]);
            self.end_line();
            bytes = &bytes[end + 1..];
        }
        self.line.extend_from_slice(bytes);
        if self.line.len() >= ENTRY_LIMIT {
            self.end_line();
        }
    }

    fn end_line(&mut self) {
        let line = self.line.strip_suffix(b"\r").unwrap_or(&self.line);
        self.log.push(Direction::Stderr, line);
        self.tail.push(String::from_utf8_lossy(line).into_owned());
        self.line.clear();
    }
}

pub struct LoggedWriter<W> {
    inner: W,
    log: Arc<TrafficLog>,
}

impl<W> LoggedWriter<W> {
    pub fn new(inner: W, log: Arc<TrafficLog>) -> Self {
        Self { inner, log }
    }
}

impl<W: FrameWrite> FrameWrite for LoggedWriter<W> {
    async fn write_frame(&mut self, frame: &Frame) -> Result<(), FrameError> {
        if frame.len() > ENTRY_LIMIT {
            self.log.large_message(Direction::Out, frame.len());
        } else {
            self.log.push(Direction::Out, &frame.to_bytes());
        }
        self.inner.write_frame(frame).await
    }

    async fn flush(&mut self) -> Result<(), FrameError> {
        self.inner.flush().await
    }

    async fn shutdown(&mut self) -> Result<(), FrameError> {
        self.inner.shutdown().await
    }
}

pub struct JobWriter {
    job: JobHandle,
    buffer: BytesMut,
    input: Arc<Semaphore>,
    log: Arc<TrafficLog>,
}

/// Partial writes keep slices of the chunk alive, so its byte budget lasts through the final write.
struct InputChunk {
    bytes: Bytes,
    _room: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for InputChunk {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl InputChunk {
    async fn reserve(input: &Arc<Semaphore>, bytes: Bytes) -> io::Result<Bytes> {
        let budget = Limits::API.queue_bytes;
        let charge = u32::try_from(bytes.len().min(budget)).unwrap_or(u32::MAX);
        let room = Arc::clone(input)
            .acquire_many_owned(charge)
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        Ok(Bytes::from_owner(Self { bytes, _room: room }))
    }
}

impl JobWriter {
    pub fn new(job: JobHandle, log: Arc<TrafficLog>) -> Self {
        Self {
            job,
            buffer: BytesMut::new(),
            input: Arc::new(Semaphore::new(Limits::API.queue_bytes)),
            log,
        }
    }

    async fn send(&self, chunk: Bytes) -> Result<(), FrameError> {
        const FIRST_RETRY: Duration = Duration::from_millis(1);
        let chunk = InputChunk::reserve(&self.input, chunk).await?;
        let mut wait = FIRST_RETRY;
        loop {
            match self.job.write(chunk.clone()) {
                Ok(()) => return Ok(()),
                Err(JobError::Busy) => {
                    if wait == FIRST_RETRY {
                        self.log.event("the agent is not reading its input");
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
        for part in frame.parts() {
            let part = one_line(part);
            if part.len() >= DIRECT {
                self.send_buffer().await?;
                self.send(part).await?;
            } else {
                self.buffer.extend_from_slice(&part);
                if self.buffer.len() >= DIRECT {
                    self.send_buffer().await?;
                }
            }
        }
        self.buffer.extend_from_slice(b"\n");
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

/// NDJSON splits at line breaks. In valid JSON a raw line break can only separate tokens.
fn one_line(part: &Bytes) -> Bytes {
    if memchr::memchr2(b'\n', b'\r', part).is_none() {
        return part.clone();
    }
    part.iter()
        .map(|&byte| if matches!(byte, b'\n' | b'\r') { b' ' } else { byte })
        .collect::<Vec<u8>>()
        .into()
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt;

    use super::*;

    fn stderr(bytes: &[u8]) -> OutputBatch {
        OutputBatch {
            stream: OutputStream::Stderr,
            bytes: Bytes::copy_from_slice(bytes),
        }
    }

    #[test]
    fn stderr_lines_reach_the_tail_but_only_their_sizes_reach_the_log() {
        let log = Arc::new(TrafficLog::new());
        let tail = Arc::new(StderrTail::default());
        let (mut sink, _stdout, _exit) = output(Arc::clone(&log), Arc::clone(&tail));
        sink.batch(stderr(b"first li"));
        sink.batch(stderr(b"ne\r\nsecond\nunfinish"));
        assert_eq!(tail.lines(), ["first line", "second"]);
        sink.exited(&ExitInfo::NOT_STARTED);
        assert_eq!(
            tail.lines(),
            ["first line", "second", "unfinish"],
            "the end flushes the rest"
        );
        let logged: Vec<_> = log
            .after(0)
            .into_iter()
            .map(|entry| (entry.direction, entry.text))
            .collect();
        assert_eq!(logged[0], (Direction::Stderr, "stderr (10 bytes)".to_owned()));
        assert_eq!(logged.len(), 3);
    }

    #[test]
    fn the_tail_keeps_the_last_lines() {
        let log = Arc::new(TrafficLog::new());
        let tail = Arc::new(StderrTail::default());
        let (mut sink, _stdout, _exit) = output(log, Arc::clone(&tail));
        let burst: String = (0..STDERR_TAIL + 20).map(|n| format!("line {n}\n")).collect();
        sink.batch(stderr(burst.as_bytes()));
        let lines = tail.lines();
        assert_eq!(lines.len(), STDERR_TAIL);
        assert_eq!(lines[0], "line 20");
        assert_eq!(lines.last().map(String::as_str), Some("line 69"));
    }

    #[test]
    fn an_endless_stderr_line_is_logged_in_pieces() {
        let log = Arc::new(TrafficLog::new());
        let tail = Arc::new(StderrTail::default());
        let (mut sink, _stdout, _exit) = output(Arc::clone(&log), tail);
        sink.batch(stderr(&vec![b'e'; ENTRY_LIMIT * 2]));
        assert_eq!(log.after(0).len(), 1, "one piece of the line is logged at once");
    }

    #[tokio::test]
    async fn stdout_chunks_become_frames_whatever_their_split() {
        let log = Arc::new(TrafficLog::new());
        let tail = Arc::new(StderrTail::default());
        let (mut sink, stdout, _exit) = output(Arc::clone(&log), tail);
        // The sink blocks on the channel, as on the job's I/O thread.
        let writer = std::thread::spawn(move || {
            for chunk in [&b"{\"a\":1}\n{\"b\""[..], b":2}\r\n\n", b"{\"c\":3}"] {
                sink.batch(OutputBatch {
                    stream: OutputStream::Stdout,
                    bytes: Bytes::copy_from_slice(chunk),
                });
            }
            sink.exited(&ExitInfo::NOT_STARTED);
        });
        let frames: Vec<_> = logged(frames(stdout, &crate::limits::ACP_LIMITS), Arc::clone(&log))
            .collect()
            .await;
        writer.join().unwrap();
        let frames: Vec<_> = frames.into_iter().map(Result::unwrap).collect();
        assert_eq!(frames, [&b"{\"a\":1}"[..], b"{\"b\":2}", b"{\"c\":3}"]);
        assert_eq!(log.after(0).len(), 3, "each frame read is logged");
        assert!(log.after(0).iter().all(|entry| entry.direction == Direction::In));
    }

    #[tokio::test]
    async fn a_line_over_the_limit_ends_the_frames() {
        let limits = Limits {
            max_message: 8,
            ..Limits::API
        };
        let chunks = stream::iter([Bytes::from_static(b"{\"x\":\"123456789\"}\n")]);
        let frames: Vec<_> = frames(chunks, &limits).collect().await;
        assert!(
            matches!(frames.as_slice(), [Err(FrameError::TooLarge { limit: 8 })]),
            "{frames:?}"
        );
    }

    #[test]
    fn raw_line_breaks_in_a_part_become_spaces() {
        let part = Bytes::from_static(b"{\r\n \"a\": 1\n}");
        assert_eq!(&one_line(&part)[..], b"{   \"a\": 1 }");
        let plain = Bytes::from_static(b"{\"a\":1}");
        assert_eq!(
            one_line(&plain).as_ptr(),
            plain.as_ptr(),
            "a part without one is not copied"
        );
    }

    #[derive(Default)]
    struct Kept(Vec<Bytes>);

    impl FrameWrite for Kept {
        async fn write_frame(&mut self, frame: &Frame) -> Result<(), FrameError> {
            self.0.push(frame.to_bytes());
            Ok(())
        }
        async fn flush(&mut self) -> Result<(), FrameError> {
            Ok(())
        }
        async fn shutdown(&mut self) -> Result<(), FrameError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn large_frames_are_sent_whole_and_logged_by_size() {
        let log = Arc::new(TrafficLog::new());
        let mut writer = LoggedWriter::new(Kept::default(), Arc::clone(&log));
        let request = br#"{"id":1,"method":"initialize"}"#;
        writer.write_frame(&Frame::new(&request[..])).await.unwrap();
        let large = vec![b'x'; ENTRY_LIMIT + 100];
        writer
            .write_frame(&Frame::from_parts(
                Bytes::from_static(b"["),
                Bytes::from(large),
                Bytes::from_static(b"]"),
            ))
            .await
            .unwrap();
        let entries = log.after(0);
        assert_eq!(
            (entries[0].direction, entries[0].text.as_str()),
            (Direction::Out, "1 initialize")
        );
        assert_eq!(entries[1].text, format!("message ({} bytes)", ENTRY_LIMIT + 102));
        assert_eq!(writer.inner.0.len(), 2, "every frame still goes out whole");
        assert_eq!(writer.inner.0[1].len(), ENTRY_LIMIT + 102);
    }
}
