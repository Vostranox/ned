// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

pub mod content_length;
pub mod ndjson;
#[cfg(feature = "ws")]
pub mod ws_text;

use std::future::Future;
use std::io;

use futures_util::stream::{self, Stream, StreamExt};
use ned_base::{ErrorKind, Kinded};
use tokio::io::{AsyncWrite, AsyncWriteExt, BufWriter};
use tokio_util::bytes::{Bytes, BytesMut};
use tokio_util::codec::Decoder;

const WRITE_BUFFER: usize = 64 * 1024;

/// The parts together must form a single UTF-8 JSON message.
/// Keeping the envelope separate avoids copying a large pre-encoded value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Frame {
    parts: [Bytes; 3],
    /// No part holds a raw newline, so the NDJSON writer can skip its scan.
    one_line: bool,
}

impl Frame {
    pub fn new(message: impl Into<Bytes>) -> Self {
        Self {
            parts: [message.into(), Bytes::new(), Bytes::new()],
            one_line: false,
        }
    }

    pub fn from_parts(head: Bytes, body: Bytes, tail: Bytes) -> Self {
        Self {
            parts: [head, body, tail],
            one_line: false,
        }
    }

    pub(crate) fn known_one_line(mut self, one_line: bool) -> Self {
        self.one_line = one_line;
        self
    }

    pub(crate) fn is_one_line(&self) -> bool {
        self.one_line
    }

    pub fn len(&self) -> usize {
        self.parts.iter().map(Bytes::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.parts.iter().all(Bytes::is_empty)
    }

    pub fn parts(&self) -> impl Iterator<Item = &Bytes> {
        self.parts.iter().filter(|part| !part.is_empty())
    }

    pub fn to_bytes(&self) -> Bytes {
        let mut parts = self.parts();
        match (parts.next(), parts.next()) {
            (None, _) => Bytes::new(),
            (Some(only), None) => only.clone(),
            (Some(_), Some(_)) => {
                let mut joined = BytesMut::with_capacity(self.len());
                for part in self.parts() {
                    joined.extend_from_slice(part);
                }
                joined.freeze()
            }
        }
    }
}

/// All framing errors end the connection because the next message boundary is unreliable.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("a message exceeds the limit of {limit} bytes")]
    TooLarge { limit: usize },
    #[error("malformed frame: {0}")]
    Malformed(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl Kinded for FrameError {
    fn kind(&self) -> ErrorKind {
        match self {
            FrameError::TooLarge { .. } => ErrorKind::TooLarge,
            FrameError::Malformed(_) => ErrorKind::Protocol,
            FrameError::Io(error) => ErrorKind::of_io(error),
        }
    }
}

/// The peer flushes once per batch of queued frames.
pub trait FrameWrite: Send {
    fn write_frame(&mut self, frame: &Frame) -> impl Future<Output = Result<(), FrameError>> + Send;

    fn flush(&mut self) -> impl Future<Output = Result<(), FrameError>> + Send;

    /// Flush pending frames before closing the write side or sending a WebSocket close.
    fn shutdown(&mut self) -> impl Future<Output = Result<(), FrameError>> + Send;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Delimiter {
    Header,
    Newline,
}

/// Large parts bypass the buffer to avoid copying pre-encoded values.
#[derive(Debug)]
pub struct ByteWriter<W> {
    out: BufWriter<W>,
    delimiter: Delimiter,
}

impl<W: AsyncWrite> ByteWriter<W> {
    fn new(out: W, delimiter: Delimiter) -> Self {
        Self {
            out: BufWriter::with_capacity(WRITE_BUFFER, out),
            delimiter,
        }
    }

    /// The stream written to; what was written but not flushed is lost.
    pub fn into_inner(self) -> W {
        self.out.into_inner()
    }
}

impl<W: AsyncWrite + Send + Unpin> FrameWrite for ByteWriter<W> {
    async fn write_frame(&mut self, frame: &Frame) -> Result<(), FrameError> {
        match self.delimiter {
            Delimiter::Header => {
                let header = content_length::Header::new(frame.len());
                self.out.write_all(header.as_bytes()).await?;
                for part in frame.parts() {
                    self.out.write_all(part).await?;
                }
            }
            Delimiter::Newline => {
                for part in frame.parts() {
                    if frame.is_one_line() {
                        self.out.write_all(part).await?;
                    } else {
                        ndjson::write_part(&mut self.out, part).await?;
                    }
                }
                self.out.write_all(b"\n").await?;
            }
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), FrameError> {
        Ok(self.out.flush().await?)
    }

    async fn shutdown(&mut self) -> Result<(), FrameError> {
        Ok(self.out.shutdown().await?)
    }
}

/// For transports that deliver chunks instead of `AsyncRead`. The first error ends the stream.
pub fn decode_chunks<S, D>(chunks: S, decoder: D) -> impl Stream<Item = Result<Bytes, FrameError>> + Send
where
    S: Stream<Item = Bytes> + Send + Unpin,
    D: Decoder<Item = Bytes, Error = FrameError> + Send,
{
    let state = Chunks {
        chunks,
        decoder,
        buffer: BytesMut::new(),
        ended: false,
        failed: false,
    };
    stream::unfold(state, |mut state| async move {
        let next = state.next().await?;
        state.failed = next.is_err();
        Some((next, state))
    })
}

struct Chunks<S, D> {
    chunks: S,
    decoder: D,
    buffer: BytesMut,
    /// Input EOF still lets the decoder yield buffered frames or report a truncated one.
    ended: bool,
    failed: bool,
}

impl<S, D> Chunks<S, D>
where
    S: Stream<Item = Bytes> + Unpin,
    D: Decoder<Item = Bytes, Error = FrameError>,
{
    async fn next(&mut self) -> Option<Result<Bytes, FrameError>> {
        if self.failed {
            return None;
        }
        loop {
            let decoded = if self.ended {
                self.decoder.decode_eof(&mut self.buffer)
            } else {
                self.decoder.decode(&mut self.buffer)
            };
            match decoded {
                Ok(Some(frame)) => return Some(Ok(frame)),
                Err(error) => return Some(Err(error)),
                Ok(None) if self.ended => return None,
                Ok(None) => {}
            }
            match self.chunks.next().await {
                Some(chunk) => self.buffer.extend_from_slice(&chunk),
                None => self.ended = true,
            }
        }
    }
}
