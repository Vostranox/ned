// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The server must complete the handshake and its token, `Origin` and `Host` checks before [`split`].
//! tungstenite answers pings and close frames itself while it reads, and checks that text is UTF-8.

use std::pin::Pin;
use std::task::{Context, Poll, ready};

use futures_util::SinkExt;
use futures_util::stream::{SplitSink, SplitStream, Stream, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::error::CapacityError;
use tokio_tungstenite::tungstenite::protocol::frame::Frame as WsFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_util::bytes::Bytes;

use super::{Frame, FrameError, FrameWrite};
use crate::limits::Limits;

/// Fragment larger messages to avoid copying the parts on the services thread.
const JOIN_LIMIT: usize = 64 * 1024;

pub fn split<S>(socket: WebSocketStream<S>, limits: &Limits) -> (WsReader<S>, WsWriter<S>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (sink, messages) = socket.split();
    let reader = WsReader {
        messages,
        max_message: limits.max_message,
        done: false,
    };
    (reader, WsWriter { sink })
}

/// Binary messages are accepted too. The peer validates their JSON later.
pub struct WsReader<S> {
    messages: SplitStream<WebSocketStream<S>>,
    max_message: usize,
    done: bool,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Stream for WsReader<S> {
    type Item = Result<Bytes, FrameError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if this.done {
                return Poll::Ready(None);
            }
            let payload = match ready!(this.messages.poll_next_unpin(cx)) {
                Some(Ok(Message::Text(text))) => Bytes::from(text),
                Some(Ok(Message::Binary(bytes))) => bytes,
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => continue,
                None | Some(Ok(Message::Close(_))) => {
                    this.done = true;
                    return Poll::Ready(None);
                }
                Some(Err(error)) => {
                    this.done = true;
                    return Poll::Ready(Some(Err(frame_error(error))));
                }
            };
            if payload.len() > this.max_message {
                this.done = true;
                return Poll::Ready(Some(Err(FrameError::TooLarge {
                    limit: this.max_message,
                })));
            }
            return Poll::Ready(Some(Ok(payload)));
        }
    }
}

/// Skip tungstenite's UTF-8 check on the services thread. The peer builds frames only from
/// serde output and previously validated JSON.
pub struct WsWriter<S> {
    sink: SplitSink<WebSocketStream<S>, Message>,
}

impl<S: AsyncRead + AsyncWrite + Send + Unpin> WsWriter<S> {
    async fn feed(&mut self, payload: Bytes, opcode: Data, last: bool) -> Result<(), FrameError> {
        let frame = WsFrame::message(payload, OpCode::Data(opcode), last);
        self.sink.feed(Message::Frame(frame)).await.map_err(frame_error)
    }
}

impl<S: AsyncRead + AsyncWrite + Send + Unpin> FrameWrite for WsWriter<S> {
    async fn write_frame(&mut self, frame: &Frame) -> Result<(), FrameError> {
        if frame.len() <= JOIN_LIMIT {
            return self.feed(frame.to_bytes(), Data::Text, true).await;
        }
        let mut parts = frame.parts().peekable();
        let mut opcode = Data::Text;
        while let Some(part) = parts.next() {
            self.feed(part.clone(), opcode, parts.peek().is_none()).await?;
            opcode = Data::Continue;
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), FrameError> {
        self.sink.flush().await.map_err(frame_error)
    }

    async fn shutdown(&mut self) -> Result<(), FrameError> {
        self.sink.close().await.map_err(frame_error)
    }
}

fn frame_error(error: WsError) -> FrameError {
    match error {
        WsError::Io(error) => FrameError::Io(error),
        WsError::Capacity(CapacityError::MessageTooLong { max_size, .. }) => {
            FrameError::TooLarge { limit: max_size }
        }
        other => FrameError::Malformed(other.to_string()),
    }
}
