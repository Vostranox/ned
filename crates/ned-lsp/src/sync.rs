// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compose edits between `didChange` messages using base ranges and replacement lengths.
//! The writer reads replacement text directly from the rope when serializing the batch.

use std::fmt;
use std::mem;
use std::ops::Range;

use lsp_types::{
    Position, ServerCapabilities, TextDocumentContentChangeEvent, TextDocumentSyncCapability,
    TextDocumentSyncKind,
};
use ned_base::Pos;
use ned_text::{ChangeSet, Text, TextSlice};
use serde::ser::{Error as _, SerializeSeq, SerializeStruct};
use serde::{Serialize, Serializer};

use crate::encoding::{PositionEncoding, PositionWalker};
use crate::uri::Uri;

pub type LspRange = lsp_types::Range;

/// Estimated JSON overhead per ranged change, excluding its text.
const CHANGE_BYTES: usize = 80;

/// The JSON bytes of a whole-text change besides the text: `[{"text":""}]`.
const FULL_BYTES: usize = 16;

/// The JSON bytes of `didOpen`'s and `didChange`'s parameters besides the URI and the changes.
const PARAMS_BYTES: usize = 96;

/// Bound position lookups on the core. At about 0.15 µs each, 2 048 cost roughly 0.3 ms.
const MAX_SPANS: usize = 2_048;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SyncKind {
    #[default]
    None,
    Full,
    Incremental,
}

impl SyncKind {
    pub fn of(capabilities: &ServerCapabilities) -> SyncKind {
        let kind = match &capabilities.text_document_sync {
            None => return SyncKind::None,
            Some(TextDocumentSyncCapability::Kind(kind)) => *kind,
            Some(TextDocumentSyncCapability::Options(options)) => {
                options.change.unwrap_or(TextDocumentSyncKind::NONE)
            }
        };
        match kind {
            TextDocumentSyncKind::FULL => SyncKind::Full,
            TextDocumentSyncKind::INCREMENTAL => SyncKind::Incremental,
            _ => SyncKind::None,
        }
    }
}

/// Record committed changes in order and flush before requests about this document.
#[derive(Clone, Debug, Default)]
pub struct DocSync {
    kind: SyncKind,
    pending: Pending,
}

#[derive(Clone, Debug, Default)]
enum Pending {
    #[default]
    Clean,
    Edits(Edits),
    Full,
}

#[derive(Clone, Debug)]
struct Edits {
    /// The text the server has.
    base: Text,
    encoding: PositionEncoding,
    /// The replaced ranges of `base`, ascending, neither overlapping nor touching.
    spans: Vec<Span>,
    /// The length of the current text.
    len: usize,
    inserted: usize,
    /// Where the last change set's region began, where the next one's walk starts.
    /// This avoids scanning from the start on each keystroke.
    hint: Hint,
}

/// Spans before `index` shift subsequent base positions by `added - removed` bytes.
/// The hint stays valid because composition leaves those earlier spans untouched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Hint {
    index: usize,
    added: usize,
    removed: usize,
}

/// `len` counts replacement bytes in the current text.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Span {
    base: Range<Pos>,
    len: usize,
}

impl DocSync {
    /// Before negotiation, record incremental changes. The connection can still send the whole text.
    pub fn new(kind: SyncKind) -> Self {
        Self {
            kind,
            pending: Pending::Clean,
        }
    }

    pub fn kind(&self) -> SyncKind {
        self.kind
    }

    pub fn is_clean(&self) -> bool {
        matches!(self.pending, Pending::Clean)
    }

    /// A gap in the recorded lengths or an encoding change forces a full batch.
    pub fn record(&mut self, before: &Text, changes: &ChangeSet, encoding: PositionEncoding) {
        if changes.is_empty() {
            return;
        }
        self.pending = match (self.kind, mem::take(&mut self.pending)) {
            (SyncKind::None, _) => Pending::Clean,
            (SyncKind::Full, _) | (SyncKind::Incremental, Pending::Full) => Pending::Full,
            (SyncKind::Incremental, Pending::Clean) => {
                Edits::start(before, changes, encoding).map_or(Pending::Full, Pending::Edits)
            }
            (SyncKind::Incremental, Pending::Edits(edits)) => edits
                .then(before, changes, encoding)
                .map_or(Pending::Full, Pending::Edits),
        };
    }

    /// `now` must be the text after the last recorded change. Send the whole text if a range
    /// would split a CRLF pair, since servers disagree about positions inside it.
    pub fn take(&mut self, now: &Text) -> Option<SyncBatch> {
        match mem::take(&mut self.pending) {
            Pending::Clean => None,
            Pending::Full => Some(SyncBatch::Full(now.clone())),
            Pending::Edits(edits) => Some(edits.batch(now)),
        }
    }
}

impl Edits {
    fn start(before: &Text, changes: &ChangeSet, encoding: PositionEncoding) -> Option<Edits> {
        if changes.len_before() != before.len() || changes.edits().len() > MAX_SPANS {
            return None;
        }
        let spans: Vec<Span> = changes
            .edits()
            .iter()
            .map(|edit| Span {
                base: edit.at.clone(),
                len: edit.text.len(),
            })
            .collect();
        Some(Edits {
            base: before.clone(),
            encoding,
            inserted: spans.iter().map(|span| span.len).sum(),
            spans,
            len: changes.len_after(),
            hint: Hint::default(),
        })
    }

    /// Only recompose the affected region. Edits to the current text leave other base ranges intact.
    fn then(mut self, before: &Text, changes: &ChangeSet, encoding: PositionEncoding) -> Option<Edits> {
        if encoding != self.encoding || before.len() != self.len || changes.len_before() != self.len {
            return None;
        }
        let edits = changes.edits();
        let (Some(first), Some(last)) = (edits.first(), edits.last()) else {
            return Some(self);
        };
        let region = Region::reached(&self.spans, self.hint, first.at.start, last.at.end);
        let reached = &self.spans[region.spans.clone()];
        let (base, current) = (region.base.start, region.current.start);
        let (composed, inserted) = compose(
            reached
                .iter()
                .map(|span| (span.base.start - base..span.base.end - base, span.len)),
            region.base.len(),
            edits
                .iter()
                .map(|edit| (edit.at.start - current..edit.at.end - current, edit.text.len())),
            region.current.len(),
        )?;
        if self.spans.len() - reached.len() + composed.len() > MAX_SPANS {
            return None;
        }
        let replaced: usize = reached.iter().map(|span| span.len).sum();
        self.inserted = self.inserted - replaced + inserted;
        let moved = composed.into_iter().map(|span| Span {
            base: span.base.start + base..span.base.end + base,
            len: span.len,
        });
        self.spans.splice(region.spans, moved);
        self.len = changes.len_after();
        self.hint = region.before;
        Some(self)
    }

    fn change_bytes(&self) -> usize {
        self.inserted + self.spans.len() * CHANGE_BYTES
    }

    fn batch(self, now: &Text) -> SyncBatch {
        if now.len() != self.len || self.change_bytes() >= now.len() + FULL_BYTES {
            return SyncBatch::Full(now.clone());
        }
        let mut walker = PositionWalker::new(&self.base, self.encoding);
        let mut ranges = Vec::with_capacity(self.spans.len());
        let (mut added, mut removed) = (0, 0);
        for span in &self.spans {
            let start = walker.position(span.base.start);
            let start_splits = walker.inside_crlf();
            let end = walker.position(span.base.end);
            if start_splits || walker.inside_crlf() {
                return SyncBatch::Full(now.clone());
            }
            let at = span.base.start - removed + added;
            ranges.push((LspRange::new(start, end), at..at + span.len));
            added += span.len;
            removed += span.base.len();
        }
        ranges.reverse();
        SyncBatch::Incremental {
            base: self.base,
            ranges,
            now: now.clone(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Region {
    spans: Range<usize>,
    before: Hint,
    base: Range<Pos>,
    current: Range<Pos>,
}

impl Region {
    /// Include spans touching either end of `from..to` in the current text so adjacent edits merge.
    fn reached(spans: &[Span], hint: Hint, from: Pos, to: Pos) -> Region {
        let Hint {
            mut index,
            mut added,
            mut removed,
        } = hint;
        while let Some(span) = index.checked_sub(1).and_then(|i| spans.get(i)) {
            let (added_before, removed_before) = (added - span.len, removed - span.base.len());
            if span.base.start + added_before - removed_before + span.len < from {
                break;
            }
            (index, added, removed) = (index - 1, added_before, removed_before);
        }
        while let Some(span) = spans.get(index) {
            if span.base.start + added - removed + span.len >= from {
                break;
            }
            added += span.len;
            removed += span.base.len();
            index += 1;
        }
        let before = Hint {
            index,
            added,
            removed,
        };
        let (mut start, mut end) = (from, to);
        while let Some(span) = spans.get(index) {
            let at = span.base.start + added - removed;
            if at > to {
                break;
            }
            start = start.min(at);
            end = end.max(at + span.len);
            added += span.len;
            removed += span.base.len();
            index += 1;
        }
        Region {
            spans: before.index..index,
            base: start + before.removed - before.added..end + removed - added,
            current: start..end,
            before,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Retain(usize),
    Delete(usize),
    Insert(usize),
}

struct Steps<I: Iterator<Item = (Range<Pos>, usize)>> {
    replacements: I,
    current: Option<(Range<Pos>, usize)>,
    /// The pre-image position reached.
    pos: Pos,
    /// Bytes consumed from this insertion.
    inserted: usize,
    len: usize,
}

impl<I: Iterator<Item = (Range<Pos>, usize)>> Steps<I> {
    fn new(mut replacements: I, len: usize) -> Self {
        let current = replacements.next();
        let mut steps = Self {
            replacements,
            current,
            pos: 0,
            inserted: 0,
            len,
        };
        steps.skip_done();
        steps
    }

    fn peek(&self) -> Option<Step> {
        match &self.current {
            Some((at, _)) if self.pos < at.start => Some(Step::Retain(at.start - self.pos)),
            Some((at, _)) if self.pos < at.end => Some(Step::Delete(at.end - self.pos)),
            Some((_, new)) => Some(Step::Insert(new - self.inserted)),
            None => (self.pos < self.len).then(|| Step::Retain(self.len - self.pos)),
        }
    }

    fn advance(&mut self, n: usize) {
        match self.peek() {
            Some(Step::Retain(_) | Step::Delete(_)) => self.pos += n,
            Some(Step::Insert(_)) => self.inserted += n,
            None => {}
        }
        self.skip_done();
    }

    fn skip_done(&mut self) {
        while let Some((at, new)) = &self.current
            && self.pos >= at.end
            && self.inserted >= *new
        {
            self.current = self.replacements.next();
            self.inserted = 0;
        }
    }
}

/// Collects composed steps into replacements of the first change's pre-image.
#[derive(Default)]
struct Composer {
    spans: Vec<Span>,
    pos: Pos,
    open: Option<Span>,
    /// Inserted bytes in closed spans.
    inserted: usize,
}

impl Composer {
    fn retain(&mut self, n: usize) {
        self.close();
        self.pos += n;
    }

    fn open_span(&mut self) -> &mut Span {
        let pos = self.pos;
        self.open.get_or_insert(Span {
            base: pos..pos,
            len: 0,
        })
    }

    fn delete(&mut self, n: usize) {
        self.open_span().base.end += n;
        self.pos += n;
    }

    fn insert(&mut self, n: usize) {
        self.open_span().len += n;
    }

    fn close(&mut self) {
        if let Some(span) = self.open.take() {
            self.inserted += span.len;
            self.spans.push(span);
        }
    }

    fn finish(mut self) -> (Vec<Span>, usize) {
        self.close();
        (self.spans, self.inserted)
    }
}

/// The first change produces the `second_len` bytes the second change edits.
/// Return replacements in the original text and their total inserted bytes, or `None`
/// if the lengths disagree.
fn compose(
    first: impl ExactSizeIterator<Item = (Range<Pos>, usize)>,
    first_len: usize,
    second: impl ExactSizeIterator<Item = (Range<Pos>, usize)>,
    second_len: usize,
) -> Option<(Vec<Span>, usize)> {
    let mut out = Composer {
        spans: Vec::with_capacity(first.len() + second.len()),
        ..Composer::default()
    };
    let mut first = Steps::new(first, first_len);
    let mut second = Steps::new(second, second_len);
    loop {
        match (first.peek(), second.peek()) {
            (None, None) => break,
            (Some(Step::Delete(n)), _) => {
                out.delete(n);
                first.advance(n);
            }
            (_, Some(Step::Insert(n))) => {
                out.insert(n);
                second.advance(n);
            }
            (Some(Step::Retain(n)), Some(Step::Retain(m))) => {
                let k = n.min(m);
                out.retain(k);
                first.advance(k);
                second.advance(k);
            }
            (Some(Step::Retain(n)), Some(Step::Delete(m))) => {
                let k = n.min(m);
                out.delete(k);
                first.advance(k);
                second.advance(k);
            }
            (Some(Step::Insert(n)), Some(Step::Retain(m))) => {
                let k = n.min(m);
                out.insert(k);
                first.advance(k);
                second.advance(k);
            }
            (Some(Step::Insert(n)), Some(Step::Delete(m))) => {
                // Bytes the first change inserts and the second deletes never reach the server.
                let k = n.min(m);
                first.advance(k);
                second.advance(k);
            }
            (None, Some(_)) | (Some(_), None) => return None,
        }
    }
    Some(out.finish())
}

#[derive(Clone)]
pub enum SyncBatch {
    /// Pair each LSP range in `base` with replacement bytes in `now`. Send the last range
    /// first so applying it leaves the remaining base positions valid.
    Incremental {
        base: Text,
        ranges: Vec<(LspRange, Range<Pos>)>,
        now: Text,
    },
    Full(Text),
}

impl SyncBatch {
    pub fn text(&self) -> &Text {
        match self {
            SyncBatch::Incremental { now, .. } => now,
            SyncBatch::Full(text) => text,
        }
    }

    pub fn is_full(&self) -> bool {
        matches!(self, SyncBatch::Full(_))
    }

    /// Estimated JSON size used to decide whether to encode on the CPU pool.
    pub fn message_bytes(&self) -> usize {
        PARAMS_BYTES
            + match self {
                SyncBatch::Incremental { ranges, .. } => ranges
                    .iter()
                    .map(|(_, replacement)| replacement.len() + CHANGE_BYTES)
                    .sum(),
                SyncBatch::Full(text) => text.len() + FULL_BYTES,
            }
    }
}

impl fmt::Debug for SyncBatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SyncBatch::Incremental { ranges, now, .. } => f
                .debug_struct("Incremental")
                .field("changes", &ranges.len())
                .field("len", &now.len())
                .finish_non_exhaustive(),
            SyncBatch::Full(text) => f.debug_struct("Full").field("len", &text.len()).finish(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct DidChange<'a> {
    pub uri: &'a Uri,
    /// Its version after the batch.
    pub version: i32,
    pub batch: &'a SyncBatch,
}

impl Serialize for DidChange<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut params = serializer.serialize_struct("DidChangeTextDocumentParams", 2)?;
        params.serialize_field(
            "textDocument",
            &VersionedDocument {
                uri: self.uri,
                version: self.version,
            },
        )?;
        params.serialize_field("contentChanges", &ContentChanges(self.batch))?;
        params.end()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct DidOpen<'a> {
    pub uri: &'a Uri,
    pub language_id: &'a str,
    pub version: i32,
    pub text: &'a Text,
}

impl DidOpen<'_> {
    pub fn message_bytes(&self) -> usize {
        PARAMS_BYTES + self.uri.as_str().len() + self.language_id.len() + self.text.len()
    }
}

impl Serialize for DidOpen<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Item<'a> {
            uri: &'a Uri,
            language_id: &'a str,
            version: i32,
            text: Chunked<'a>,
        }
        let mut params = serializer.serialize_struct("DidOpenTextDocumentParams", 1)?;
        params.serialize_field(
            "textDocument",
            &Item {
                uri: self.uri,
                language_id: self.language_id,
                version: self.version,
                text: Chunked(self.text, 0..self.text.len()),
            },
        )?;
        params.end()
    }
}

#[derive(Serialize)]
struct VersionedDocument<'a> {
    uri: &'a Uri,
    version: i32,
}

struct ContentChanges<'a>(&'a SyncBatch);

impl Serialize for ContentChanges<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Change<'a> {
            range: &'a LspRange,
            text: Chunked<'a>,
        }
        #[derive(Serialize)]
        struct Whole<'a> {
            text: Chunked<'a>,
        }
        match self.0 {
            SyncBatch::Incremental { ranges, now, .. } => {
                let mut changes = serializer.serialize_seq(Some(ranges.len()))?;
                for (range, replacement) in ranges {
                    let text = Chunked(now, replacement.clone());
                    changes.serialize_element(&Change { range, text })?;
                }
                changes.end()
            }
            SyncBatch::Full(text) => {
                let mut changes = serializer.serialize_seq(Some(1))?;
                let text = Chunked(text, 0..text.len());
                changes.serialize_element(&Whole { text })?;
                changes.end()
            }
        }
    }
}

pub(crate) struct WholeText<'a>(pub(crate) &'a Text);

impl Serialize for WholeText<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Chunked(self.0, 0..self.0.len()).serialize(serializer)
    }
}

/// `collect_str` lets serde_json escape rope chunks into one string without flattening the text.
/// A range from another snapshot can split a character. Fail the message instead of panicking.
struct Chunked<'a>(&'a Text, Range<Pos>);

impl Serialize for Chunked<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Chunked(text, range) = self;
        let slice: TextSlice<'_> = text.get_slice(range.clone()).ok_or_else(|| {
            S::Error::custom(format_args!(
                "{range:?} is not a range of the {}-byte text",
                text.len()
            ))
        })?;
        serializer.collect_str(&slice)
    }
}

/// Apply `didChange` as a server would. Each range refers to the text left by earlier changes.
pub fn apply_changes(
    text: &mut String,
    changes: &[TextDocumentContentChangeEvent],
    encoding: PositionEncoding,
) {
    let whole = changes.iter().rposition(|change| change.range.is_none());
    if let Some(at) = whole {
        text.clone_from(&changes[at].text);
    }
    let ranged = &changes[whole.map_or(0, |at| at + 1)..];
    if last_first(ranged) {
        apply_last_first(text, ranged, encoding);
    } else {
        apply_in_order(text, ranged, encoding);
    }
}

fn last_first(changes: &[TextDocumentContentChangeEvent]) -> bool {
    let ordered = |range: &LspRange| range.start <= range.end;
    changes
        .windows(2)
        .all(|pair| match (pair[0].range, pair[1].range) {
            (Some(later), Some(earlier)) => {
                ordered(&later) && ordered(&earlier) && earlier.end <= later.start
            }
            _ => false,
        })
}

/// Resolves last-first changes against the original `text` since later ranges leave earlier ones
/// untouched. Walking the changes in reverse writes the result once, from start to end.
fn apply_last_first(
    text: &mut String,
    changes: &[TextDocumentContentChangeEvent],
    encoding: PositionEncoding,
) {
    let mut lines = LineStarts::default();
    let ranges: Vec<Range<usize>> = changes
        .iter()
        .filter_map(|change| change.range)
        .map(|range| lines.byte_range(text, range, encoding))
        .collect();
    let inserted: usize = changes.iter().map(|change| change.text.len()).sum();
    let mut out = String::with_capacity(text.len() + inserted);
    let mut at = 0;
    for (range, change) in ranges.iter().zip(changes).rev() {
        out.push_str(&text[at..range.start.max(at)]);
        out.push_str(&change.text);
        at = range.end.max(at);
    }
    out.push_str(&text[at..]);
    *text = out;
}

fn apply_in_order(text: &mut String, changes: &[TextDocumentContentChangeEvent], encoding: PositionEncoding) {
    let mut lines = LineStarts::default();
    for change in changes {
        let Some(range) = change.range else {
            continue;
        };
        let bytes = lines.byte_range(text, range, encoding);
        text.replace_range(bytes, &change.text);
        lines.forget_after(range.start.line);
    }
}

struct LineStarts(Vec<usize>);

impl Default for LineStarts {
    fn default() -> Self {
        Self(vec![0])
    }
}

impl LineStarts {
    fn byte_range(&mut self, text: &str, range: LspRange, encoding: PositionEncoding) -> Range<usize> {
        let start = self.offset(text, range.start, encoding);
        start..self.offset(text, range.end, encoding).max(start)
    }

    fn start(&mut self, text: &str, line: usize) -> Option<usize> {
        let bytes = text.as_bytes();
        while self.0.len() <= line {
            let last = *self.0.last()?;
            let at = last + memchr::memchr2(b'\r', b'\n', &bytes[last..])?;
            self.0
                .push(at + 1 + usize::from(bytes[at..].starts_with(b"\r\n")));
        }
        Some(self.0[line])
    }

    fn offset(&mut self, text: &str, p: Position, encoding: PositionEncoding) -> usize {
        let Some(start) = self.start(text, p.line as usize) else {
            return text.len();
        };
        let bytes = text.as_bytes();
        let end = memchr::memchr2(b'\r', b'\n', &bytes[start..]).map_or(text.len(), |i| start + i);
        let target = p.character as usize;
        let mut units = 0;
        for (i, c) in text[start..end].char_indices() {
            let width = match encoding {
                PositionEncoding::Utf8 => c.len_utf8(),
                PositionEncoding::Utf16 => c.len_utf16(),
                PositionEncoding::Utf32 => 1,
            };
            if units + width > target {
                return start + i;
            }
            units += width;
        }
        end
    }

    fn forget_after(&mut self, line: u32) {
        // An insertion at the start of a line can complete a preceding CRLF.
        self.0.truncate((line as usize).max(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(len: usize, edits: &[(Range<Pos>, &str)]) -> ChangeSet {
        let mut builder = ChangeSet::builder(len);
        for (at, text) in edits {
            builder.replace(at.clone(), text);
        }
        builder.build()
    }

    /// A text of `head` and enough lines after it that small changes go incremental.
    fn document(head: &str) -> Text {
        Text::from(format!("{head}{}", "// a line that pads the document\n".repeat(40)).as_str())
    }

    fn edit(sync: &mut DocSync, text: &mut Text, changes: &ChangeSet, encoding: PositionEncoding) {
        let before = text.clone();
        changes.apply(text);
        sync.record(&before, changes, encoding);
    }

    #[test]
    fn small_batches_reuse_the_document_line_map() {
        for head in ["a\nb\n", "a\rb\r\n"] {
            let mut text = document(&format!("{head}{}", "line\n".repeat(20_000)));
            let mut sync = DocSync::new(SyncKind::Incremental);
            let before = ned_text::bytes_read();
            for _ in 0..16 {
                let insert = change(text.len(), &[(2..2, "x")]);
                edit(&mut sync, &mut text, &insert, PositionEncoding::Utf16);
                let SyncBatch::Incremental { ranges, .. } = sync.take(&text).unwrap() else {
                    panic!("expected a small incremental edit");
                };
                assert_eq!(ranges[0].0.start, Position::new(1, 0));
            }
            assert!(ned_text::bytes_read() - before < 1024);
        }
    }

    #[test]
    fn edits_inside_a_crlf_send_the_whole_text() {
        let mut text = document("a\r\nb\r\n");
        let mut sync = DocSync::new(SyncKind::Incremental);
        let enc = PositionEncoding::Utf8;
        let inside = change(text.len(), &[(2..2, "x")]);
        edit(&mut sync, &mut text, &inside, enc);
        assert!(sync.take(&text).unwrap().is_full(), "between a CR and its LF");
        let elsewhere = change(text.len(), &[(0..0, "y")]);
        edit(&mut sync, &mut text, &elsewhere, enc);
        assert!(!sync.take(&text).unwrap().is_full());
    }

    #[test]
    fn the_servers_kind_and_broken_sequences_decide_the_batch() {
        let enc = PositionEncoding::Utf8;
        let mut text = Text::from("abc");
        let mut full = DocSync::new(SyncKind::Full);
        edit(&mut full, &mut text, &change(3, &[(0..0, "x")]), enc);
        assert!(full.take(&text).unwrap().is_full());
        let mut none = DocSync::new(SyncKind::None);
        edit(&mut none, &mut text, &change(4, &[(0..0, "x")]), enc);
        assert!(none.take(&text).is_none());
        let mut broken = DocSync::new(SyncKind::Incremental);
        edit(&mut broken, &mut text, &change(5, &[(0..0, "x")]), enc);
        broken.record(&Text::from("other"), &change(5, &[(0..0, "!")]), enc);
        assert!(broken.take(&text).unwrap().is_full(), "a change of another text");
        let mut switched = DocSync::new(SyncKind::Incremental);
        edit(&mut switched, &mut text, &change(6, &[(0..0, "x")]), enc);
        edit(
            &mut switched,
            &mut text,
            &change(7, &[(0..0, "x")]),
            PositionEncoding::Utf16,
        );
        assert!(switched.take(&text).unwrap().is_full(), "another encoding");
    }
}
