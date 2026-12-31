// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Batches merge up to the stream's weight limit. A slow consumer can block the job's writes.
//! The last batch carries the exit status.

use std::sync::Arc;

use ned_base::{BatchSink, Merge};
use smallvec::{SmallVec, smallvec};

use super::cr::CarriageReturns;
use super::sgr::Style;
use super::utf8::Utf8Decoder;
use super::{OutputBatch, OutputSink};
use crate::jobs::ExitInfo;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mark {
    /// A lone carriage return starts a redraw at column zero.
    ClearLine,
    Backspace,
    EraseEnd,
    EraseLine,
    Style(Style),
    /// A hyperlink to this URI starts here (OSC 8); `None` ends it.
    Link(Option<Arc<str>>),
    /// The job's directory is now this `file://` URI (OSC 7).
    Directory(Arc<str>),
    Progress(Progress),
}

/// OSC 9;4 progress as defined by ConEmu and Windows Terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Progress {
    Hidden,
    Percent(u8),
    Error(Option<u8>),
    Indeterminate,
    Paused(Option<u8>),
}

impl Progress {
    pub fn parse(state: &[u8], value: Option<&[u8]>) -> Option<Progress> {
        let percent = value
            .and_then(|v| std::str::from_utf8(v).ok()?.parse::<u8>().ok())
            .map(|p| p.min(100));
        Some(match state {
            b"0" => Progress::Hidden,
            b"1" => Progress::Percent(percent.unwrap_or(0)),
            b"2" => Progress::Error(percent),
            b"3" => Progress::Indeterminate,
            b"4" => Progress::Paused(percent),
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextBatch {
    pub text: String,
    /// Marks at byte offsets of `text`, in order.
    pub marks: Vec<(usize, Mark)>,
    pub exit: Option<ExitInfo>,
}

impl TextBatch {
    pub fn push_str(&mut self, text: &str) {
        self.text.push_str(text);
    }

    pub fn push(&mut self, c: char) {
        self.text.push(c);
    }

    pub fn mark(&mut self, mark: Mark) {
        self.marks.push((self.text.len(), mark));
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty() && self.marks.is_empty() && self.exit.is_none()
    }
}

impl Merge for TextBatch {
    fn merge(&mut self, later: Self) {
        let shift = self.text.len();
        self.text.push_str(&later.text);
        self.marks
            .extend(later.marks.into_iter().map(|(at, mark)| (at + shift, mark)));
        self.exit = later.exit.or(self.exit);
    }

    fn weight(&self) -> usize {
        self.text.len() + self.marks.len()
    }
}

/// Cache the byte count so weighing a merged batch takes constant time.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ByteBatch {
    chunks: SmallVec<[OutputBatch; 1]>,
    len: usize,
    exit: Option<ExitInfo>,
}

impl ByteBatch {
    pub fn chunk(chunk: OutputBatch) -> Self {
        Self {
            len: chunk.bytes.len(),
            chunks: smallvec![chunk],
            exit: None,
        }
    }

    pub fn end(exit: ExitInfo) -> Self {
        Self {
            exit: Some(exit),
            ..Self::default()
        }
    }

    pub fn chunks(&self) -> &[OutputBatch] {
        &self.chunks
    }

    pub fn exit(&self) -> Option<ExitInfo> {
        self.exit
    }

    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the batch holds no output (it may still carry the end).
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn into_parts(self) -> (Vec<OutputBatch>, Option<ExitInfo>) {
        (self.chunks.into_vec(), self.exit)
    }
}

impl Merge for ByteBatch {
    fn merge(&mut self, later: Self) {
        self.chunks.extend(later.chunks);
        self.len += later.len;
        self.exit = later.exit.or(self.exit);
    }

    fn weight(&self) -> usize {
        self.len
    }
}

pub trait Decoder: Send + 'static {
    fn decode(&mut self, bytes: &[u8], out: &mut TextBatch);

    /// Flush any partial character or pending carriage return.
    fn finish(&mut self, out: &mut TextBatch);
}

#[derive(Debug, Default)]
pub struct PlainDecoder {
    utf8: Utf8Decoder,
    cr: CarriageReturns,
    text: String,
}

impl Decoder for PlainDecoder {
    fn decode(&mut self, bytes: &[u8], out: &mut TextBatch) {
        self.text.clear();
        self.utf8.decode(bytes, &mut self.text);
        self.cr.push_str(&self.text, out);
    }

    fn finish(&mut self, out: &mut TextBatch) {
        self.text.clear();
        self.utf8.finish(&mut self.text);
        self.cr.push_str(&self.text, out);
        self.cr.finish();
    }
}

/// Use one decoder per stream, or merge stderr into stdout.
#[derive(Debug)]
pub struct DecodingSink<D: Decoder> {
    decoder: D,
    sink: BatchSink<TextBatch>,
}

impl<D: Decoder> DecodingSink<D> {
    pub fn new(decoder: D, sink: BatchSink<TextBatch>) -> Self {
        Self { decoder, sink }
    }
}

impl<D: Decoder> OutputSink for DecodingSink<D> {
    fn batch(&mut self, batch: OutputBatch) {
        let mut out = TextBatch::default();
        self.decoder.decode(&batch.bytes, &mut out);
        if !out.is_empty() {
            let _ = self.sink.push_blocking(out);
        }
    }

    fn exited(&mut self, info: &ExitInfo) {
        let mut out = TextBatch::default();
        self.decoder.finish(&mut out);
        out.exit = Some(*info);
        let _ = self.sink.push_blocking(out);
        self.sink.close();
    }
}

#[derive(Debug)]
pub struct BatchingSink {
    sink: BatchSink<ByteBatch>,
}

impl BatchingSink {
    pub fn new(sink: BatchSink<ByteBatch>) -> Self {
        Self { sink }
    }
}

impl OutputSink for BatchingSink {
    fn batch(&mut self, batch: OutputBatch) {
        let _ = self.sink.push_blocking(ByteBatch::chunk(batch));
    }

    fn exited(&mut self, info: &ExitInfo) {
        let _ = self.sink.push_blocking(ByteBatch::end(*info));
        self.sink.close();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ned_base::{BatchLimits, batch_channel};
    use tokio_util::bytes::Bytes;

    use super::*;
    use crate::jobs::ExitStatus;
    use crate::output::OutputStream;

    const EXIT: ExitInfo = ExitInfo {
        status: ExitStatus::Code(0),
        duration: Duration::from_millis(5),
        core_dumped: false,
    };

    fn chunk(bytes: &[u8]) -> OutputBatch {
        OutputBatch {
            stream: OutputStream::Pty,
            bytes: Bytes::copy_from_slice(bytes),
        }
    }

    #[test]
    fn a_decoding_sink_merges_reads_and_ends_with_the_exit() {
        let (sink, source) = batch_channel::<TextBatch>(BatchLimits::BYTES, Arc::new(|| {}));
        let mut decoding = DecodingSink::new(PlainDecoder::default(), sink);
        decoding.batch(chunk(b"one\r\n10%\r"));
        decoding.batch(chunk(b"20%\n\xc3"));
        decoding.exited(&EXIT);
        let batch = source.take().expect("one merged batch");
        assert_eq!(batch.text, "one\n10%20%\n\u{fffd}");
        assert_eq!(batch.marks, [(7, Mark::ClearLine)]);
        assert_eq!(batch.exit, Some(EXIT));
        drop(batch);
        assert!(source.is_finished());
    }
}
