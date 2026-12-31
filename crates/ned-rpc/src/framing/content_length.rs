// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Some servers use bare `\n` or send extra empty lines between messages.

use std::io::Write as _;

use memchr::memchr;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::bytes::{Buf, Bytes, BytesMut};
use tokio_util::codec::{Decoder, FramedRead};

use super::{ByteWriter, Delimiter, FrameError};
use crate::limits::Limits;

const MAX_HEADER: usize = 8 * 1024;
const EXCERPT: usize = 60;

pub fn reader<R: AsyncRead>(input: R, limits: &Limits) -> FramedRead<R, ContentLengthDecoder> {
    FramedRead::new(input, ContentLengthDecoder::new(limits.max_message))
}

pub fn writer<W: AsyncWrite>(output: W) -> ByteWriter<W> {
    ByteWriter::new(output, Delimiter::Header)
}

#[derive(Clone, Debug)]
pub struct ContentLengthDecoder {
    max_message: usize,
    body: Option<usize>,
}

impl ContentLengthDecoder {
    pub fn new(max_message: usize) -> Self {
        Self {
            max_message,
            body: None,
        }
    }

    fn header(&self, src: &mut BytesMut) -> Result<Option<usize>, FrameError> {
        let mut start = 0;
        let mut length = None;
        let mut seen_header = false;
        loop {
            // The terminating empty line may occupy two bytes beyond the header budget.
            let window = &src[start..src.len().min(MAX_HEADER + 2)];
            let Some(newline) = memchr(b'\n', window) else {
                if src.len() > MAX_HEADER && window != b"\r" {
                    return Err(header_too_long());
                }
                return Ok(None);
            };
            let end = start + newline;
            let line = trim_cr(&src[start..end]);
            start = end + 1;
            if !line.is_empty() {
                if start > MAX_HEADER {
                    return Err(header_too_long());
                }
                seen_header = true;
                length = self.header_line(line, length)?;
                continue;
            }
            src.advance(start);
            if seen_header {
                return length
                    .map(Some)
                    .ok_or_else(|| malformed("a message header without Content-Length".to_owned()));
            }
            // A stray empty line between two messages: skip it.
            start = 0;
        }
    }

    fn header_line(&self, line: &[u8], length: Option<usize>) -> Result<Option<usize>, FrameError> {
        let text = std::str::from_utf8(line)
            .map_err(|_| malformed(format!("a header line is not UTF-8: {}", excerpt(line))))?;
        let Some((name, value)) = text.split_once(':') else {
            return Err(malformed(format!("not a header line: {}", excerpt(line))));
        };
        if !name.trim().eq_ignore_ascii_case("content-length") {
            return Ok(length);
        }
        let value: usize = value
            .trim()
            .parse()
            .map_err(|_| malformed(format!("not a content length: {}", excerpt(line))))?;
        if length.is_some_and(|known| known != value) {
            return Err(malformed("two different Content-Length headers".to_owned()));
        }
        if value > self.max_message {
            return Err(FrameError::TooLarge {
                limit: self.max_message,
            });
        }
        Ok(Some(value))
    }
}

impl Decoder for ContentLengthDecoder {
    type Item = Bytes;
    type Error = FrameError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Bytes>, FrameError> {
        let length = match self.body {
            Some(length) => length,
            None => match self.header(src)? {
                Some(length) => {
                    self.body = Some(length);
                    length
                }
                None => return Ok(None),
            },
        };
        if src.len() < length {
            // Avoid repeatedly doubling the buffer and copying a large body.
            src.reserve(length - src.len());
            return Ok(None);
        }
        self.body = None;
        Ok(Some(src.split_to(length).freeze()))
    }

    fn decode_eof(&mut self, src: &mut BytesMut) -> Result<Option<Bytes>, FrameError> {
        if let Some(frame) = self.decode(src)? {
            return Ok(Some(frame));
        }
        if self.body.is_none() && src.iter().all(u8::is_ascii_whitespace) {
            src.clear();
            return Ok(None);
        }
        Err(malformed("the stream ended inside a message".to_owned()))
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Header {
    bytes: [u8; Header::CAPACITY],
    len: usize,
}

impl Header {
    /// `Content-Length: ` (16 bytes), at most 20 digits, `\r\n\r\n`.
    const CAPACITY: usize = 40;

    pub fn new(content_length: usize) -> Self {
        let mut bytes = [0; Self::CAPACITY];
        let mut rest = &mut bytes[..];
        let _ = write!(rest, "Content-Length: {content_length}\r\n\r\n");
        let len = Self::CAPACITY - rest.len();
        Self { bytes, len }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

fn trim_cr(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn malformed(why: String) -> FrameError {
    FrameError::Malformed(why)
}

fn header_too_long() -> FrameError {
    malformed(format!("no end of the message header in {MAX_HEADER} bytes"))
}

fn excerpt(line: &[u8]) -> String {
    let shown = String::from_utf8_lossy(&line[..line.len().min(EXCERPT)]);
    if line.len() > EXCERPT {
        format!("{shown:?}…")
    } else {
        format!("{shown:?}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_all(input: &[u8], max: usize) -> Result<Vec<Bytes>, FrameError> {
        let mut decoder = ContentLengthDecoder::new(max);
        let mut buffer = BytesMut::from(input);
        let mut frames = Vec::new();
        while let Some(frame) = decoder.decode(&mut buffer)? {
            frames.push(frame);
        }
        if let Some(frame) = decoder.decode_eof(&mut buffer)? {
            frames.push(frame);
        }
        Ok(frames)
    }

    #[test]
    fn broken_headers_end_the_stream() {
        let fails = |input: &[u8]| decode_all(input, 1024).unwrap_err();
        assert!(matches!(
            fails(b"Content-Type: x\r\n\r\n{}"),
            FrameError::Malformed(_)
        ));
        assert!(matches!(
            fails(b"Content-Length: two\r\n\r\n{}"),
            FrameError::Malformed(_)
        ));
        assert!(matches!(fails(b"garbage\r\n\r\n"), FrameError::Malformed(_)));
        assert!(matches!(
            fails(b"Content-Length: 2\r\nContent-Length: 3\r\n\r\n{}"),
            FrameError::Malformed(_)
        ));
        assert!(matches!(
            fails(b"Content-Length: 9\r\n\r\n{}"),
            FrameError::Malformed(_)
        ));
        let endless = vec![b'x'; MAX_HEADER + 1];
        assert!(matches!(fails(&endless), FrameError::Malformed(_)));
    }

    #[test]
    fn the_empty_line_may_follow_a_full_header_even_when_split() {
        let mut header = BytesMut::from(&b"Content-Length: 2\nX:"[..]);
        header.resize(MAX_HEADER - 2, b' ');
        header.extend_from_slice(b"\r\n\r");
        let mut decoder = ContentLengthDecoder::new(10);
        assert_eq!(decoder.decode(&mut header).unwrap(), None);
        header.extend_from_slice(b"\n{}");
        assert_eq!(decoder.decode(&mut header).unwrap().unwrap(), &b"{}"[..]);
    }
}
