// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::io;

use memchr::{memchr, memchr2};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio_util::bytes::{Bytes, BytesMut};
use tokio_util::codec::{Decoder, FramedRead};

use super::{ByteWriter, Delimiter, FrameError};
use crate::limits::Limits;

pub fn reader<R: AsyncRead>(input: R, limits: &Limits) -> FramedRead<R, NdjsonDecoder> {
    FramedRead::new(input, NdjsonDecoder::new(limits.max_message))
}

pub fn writer<W: AsyncWrite>(output: W) -> ByteWriter<W> {
    ByteWriter::new(output, Delimiter::Newline)
}

#[derive(Clone, Debug)]
pub struct NdjsonDecoder {
    max_message: usize,
    /// How much of the buffer is known to hold no newline, so a long line is scanned once.
    scanned: usize,
}

impl NdjsonDecoder {
    pub fn new(max_message: usize) -> Self {
        Self {
            max_message,
            scanned: 0,
        }
    }

    fn too_large(&self) -> FrameError {
        FrameError::TooLarge {
            limit: self.max_message,
        }
    }

    fn frame(&self, mut line: BytesMut) -> Result<Option<Bytes>, FrameError> {
        if line.last() == Some(&b'\r') {
            line.truncate(line.len() - 1);
        }
        if line.len() > self.max_message {
            return Err(self.too_large());
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(None);
        }
        Ok(Some(line.freeze()))
    }
}

impl Decoder for NdjsonDecoder {
    type Item = Bytes;
    type Error = FrameError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Bytes>, FrameError> {
        loop {
            let Some(offset) = memchr(b'\n', &src[self.scanned..]) else {
                // One byte of slack for a `\r` before the newline that has not arrived yet.
                if src.len() > self.max_message.saturating_add(1) {
                    return Err(self.too_large());
                }
                self.scanned = src.len();
                return Ok(None);
            };
            let end = self.scanned + offset;
            self.scanned = 0;
            let mut line = src.split_to(end + 1);
            line.truncate(end);
            if let Some(frame) = self.frame(line)? {
                return Ok(Some(frame));
            }
        }
    }

    fn decode_eof(&mut self, src: &mut BytesMut) -> Result<Option<Bytes>, FrameError> {
        if let Some(frame) = self.decode(src)? {
            return Ok(Some(frame));
        }
        // The last line may lack its newline.
        self.scanned = 0;
        self.frame(src.split())
    }
}

/// Raw line breaks can only occur between JSON tokens, so spaces preserve the value.
pub(super) async fn write_part<W: AsyncWrite + Unpin>(out: &mut W, part: &[u8]) -> io::Result<()> {
    if memchr2(b'\n', b'\r', part).is_none() {
        return out.write_all(part).await;
    }
    let flat: Vec<u8> = part
        .iter()
        .map(|&byte| if matches!(byte, b'\n' | b'\r') { b' ' } else { byte })
        .collect();
    out.write_all(&flat).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_all(input: &[u8], max: usize) -> Result<Vec<Bytes>, FrameError> {
        let mut decoder = NdjsonDecoder::new(max);
        let mut buffer = BytesMut::from(input);
        let mut frames = Vec::new();
        while let Some(frame) = decoder.decode(&mut buffer)? {
            frames.push(frame);
        }
        while let Some(frame) = decoder.decode_eof(&mut buffer)? {
            frames.push(frame);
        }
        Ok(frames)
    }

    #[test]
    fn a_long_line_fails_before_its_end_arrives() {
        let mut decoder = NdjsonDecoder::new(8);
        let mut buffer = BytesMut::from(&b"{\"x\":12345"[..]);
        assert!(matches!(
            decoder.decode(&mut buffer),
            Err(FrameError::TooLarge { limit: 8 })
        ));
        assert_eq!(
            decode_all(b"12345678\r\n", 8).unwrap().len(),
            1,
            "the limit holds the line itself"
        );
        assert!(decode_all(b"123456789\n", 8).is_err());
        assert!(
            decode_all(b"123456789", 8).is_err(),
            "also for a last line without newline"
        );
    }
}
