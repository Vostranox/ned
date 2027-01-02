// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Grep, occur and exported location lists group editable results by file.
//! Decorate visible rows without changing `file:line:text` or making prefixes editable.

use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ned_base::{BufferId, CancelToken, FaceId, InvocationId, LanguageId, Pos, Prio, Version, ViewId};
use ned_layout::{DecorSource, DecorVisit, StoreDecor};
use ned_text::{
    DecorKind, DecorScope, Decoration, FoldPlaceholder, FringeItem, FringeSide, Gravity, Placement, Reveal,
    StyledText, Text, VRow,
};
use parking_lot::Mutex;
use rustc_hash::{FxHashMap, FxHashSet, FxHasher};

use super::align::{Reader, Row, RowAlign};
use super::header::{Count, GAP, Noun};
use super::index::{FileRef, ItemKind, ItemPayloads, Target};
use super::locus::{self, MessageHighlight};
use crate::buffer::Buffer;
use crate::command::StaticPlace;
use crate::command::args::Args;
use crate::command::def::{CmdError, CmdResult, CommandDef, Handler};
use crate::command::dispatch::InvocationObserver;
use crate::command::invocation::Invocation;
use crate::cx::Cx;
use crate::diagnostics::store::Severity;
use crate::editor::Editor;
use crate::event::bus::{Scope, Subscription};
use crate::event::kinds::EventKind;
use crate::face::fringe::SEVERITY_MARKS;
use crate::face::{ColorRef, FaceSpec, Weight, palette_face};
use crate::option::{TAB_WIDTH, opt};
use crate::redisplay::HeaderLine;
use crate::registry::{RegisterError, Registrar};
use crate::runtime::TaskScope;
use crate::syntax::languages::{self, LanguageService, language_def};
use crate::syntax::snippet::SnippetFaces;
use crate::value::{Callback, Handle, Value};
use crate::view::display_rule::StreamsOutput;

crate::declare_options! {
    /// Whether the messages of compilation output and diagnostics lists tint their lines across the
    /// window in their severity's colour (`list-error-line`, `list-warning-line`, `list-info-line`),
    /// beside the icon each has in the fringe; the current locus's line flashes over its tint
    /// (`locus.message_highlight`).
    pub MESSAGE_TINTS: bool = "list.message_tints", default false, scopes GLOBAL | MODE | BUFFER,
        example true;
}

pub const NUMBER_FACE: &str = "list-row-number";
pub const DIR_FACE: &str = "list-file-dir";
pub const NAME_FACE: &str = "list-file-name";
pub const COUNT_FACE: &str = "list-file-count";
pub const MATCH_FACE: &str = "list-match";
pub const CONTEXT_FACE: &str = "list-context";
pub const ERROR_LINE_FACE: &str = "list-error-line";
pub const WARNING_LINE_FACE: &str = "list-warning-line";
pub const INFO_LINE_FACE: &str = "list-info-line";
pub const LOCUS_LINE_FACE: &str = "list-locus-line";

const MATCH_FACES: [&str; 1] = ["match"];
pub const CONTEXT_LINES: u32 = 2;
const NUMBER_MARGIN: usize = 2;
const NUMBER_GAP: usize = 2;

/// Byte limit for highlighting code and showing virtual context lines.
const MAX_CODE: usize = 1024;
/// Counts cached (file, line) pairs, even when one line has many spans.
const MAX_SPANS: usize = 8192;
/// Visible files stay cached even if they exceed this budget.
const MAX_CONTEXT_BYTES: usize = 16 << 20;
const MAX_FILE_BYTES: u64 = 8 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Faces {
    number: FaceId,
    dir: FaceId,
    name: FaceId,
    count: FaceId,
    context: FaceId,
    matched: FaceId,
    lines: [FaceId; 3],
    marks: [FaceId; 3],
    locus: FaceId,
}

impl Faces {
    fn severity(&self, severity: Severity) -> (FaceId, FringeItem) {
        let i = match severity {
            Severity::Error => 0,
            Severity::Warning => 1,
            _ => 2,
        };
        let mark = FringeItem {
            bitmap: SEVERITY_MARKS[i],
            face: self.marks[i],
            priority: 5,
        };
        (self.lines[i], mark)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Counts {
    rows: usize,
    /// Runs per file, sorted by first line, as `(first line, row count)`.
    files: FxHashMap<Box<str>, Vec<(u32, u32)>>,
    /// The virtual rows of the files' headers, including any blank rows before them.
    headers: usize,
    digits: u32,
    context: bool,
    cache: Arc<Cache>,
}

impl Counts {
    pub(crate) fn reset(&mut self) {
        self.rows = 0;
        self.files.clear();
        self.headers = 0;
        self.digits = 0;
        self.cache.clear();
    }

    pub(crate) fn add(&mut self, tally: Tally) {
        self.rows += tally.rows;
        self.headers += tally.headers;
        self.digits = self.digits.max(tally.digits);
        for (file, line, starts, n) in tally.files {
            let runs = self.files.entry(file).or_default();
            let at = runs.partition_point(|&(first, _)| first <= line);
            match at.checked_sub(1).map(|i| &mut runs[i]) {
                Some((first, rows)) if !starts || *first == line => *rows += n,
                _ => runs.insert(at, (line, n)),
            }
        }
    }

    fn of_run(&self, file: &str, line: u32) -> u32 {
        self.files
            .get(file)
            .and_then(|runs| {
                runs.binary_search_by_key(&line, |&(first, _)| first)
                    .ok()
                    .map(|i| runs[i].1)
            })
            .unwrap_or(0)
    }
}

/// Each run records the file, first line, whether it starts a header, and row count.
#[derive(Debug, Default)]
pub(crate) struct Tally {
    rows: usize,
    last_file_line: Option<u32>,
    files: Vec<(Box<str>, u32, bool, u32)>,
    headers: usize,
    digits: u32,
}

impl Tally {
    pub(crate) fn is_empty(&self) -> bool {
        self.rows == 0 && self.digits == 0
    }

    /// Context rows affect the number column's width but don't count as results.
    pub(crate) fn count(&mut self, reader: &Reader<'_>, line: u32, row: &Row<'_>) {
        self.digits = self
            .digits
            .max(u32::try_from(row.number().len()).unwrap_or(u32::MAX));
        if row.parts.context {
            return;
        }
        self.rows += 1;
        if let Some(file) = row.file() {
            // Consecutive matches already tell us what file the previous row named.
            let starts = match self.files.last() {
                Some((last, ..)) if self.last_file_line == line.checked_sub(1) => **last != *file,
                _ => starts_file(reader, line, file),
            };
            self.last_file_line = Some(line);
            match self.files.last_mut() {
                Some((last, .., n)) if **last == *file && !starts => *n += 1,
                _ => self.files.push((Box::from(file), line, starts, 1)),
            }
            if starts {
                self.headers += if line > 1 { 2 } else { 1 };
            }
        }
    }
}

/// Byte ranges start at the row's code.
type Spans = Arc<[(Range<u32>, FaceId)]>;

type RowKey = (Arc<str>, u32);

/// Layout can read the cache on another thread while workers fill it.
#[derive(Debug, Default)]
pub(crate) struct Cache {
    inner: Mutex<CacheInner>,
    /// Changes invalidate views showing these rows.
    epoch: AtomicU64,
}

#[derive(Debug, Default)]
struct CacheInner {
    /// The hash identifies the text these colours were computed for.
    spans: FxHashMap<RowKey, (u64, Spans)>,
    highlighting: FxHashSet<RowKey>,
    files: FxHashMap<Arc<str>, Source>,
    bytes: usize,
    reading: FxHashSet<Arc<str>>,
    preparing: FxHashSet<LanguageId>,
}

impl CacheInner {
    fn finish_read(&mut self, name: Arc<str>, text: Option<Text>) {
        if self
            .reading
            .get(&name)
            .is_some_and(|active| Arc::ptr_eq(active, &name))
        {
            self.keep(name, Source { text, buffer: None });
        }
    }

    fn keep(&mut self, name: Arc<str>, source: Source) {
        self.reading.remove(&name);
        self.bytes += source.len();
        if let Some(old) = self.files.insert(name, source) {
            self.bytes -= old.len();
        }
    }
}

/// Cache failed reads as `None`. Buffer snapshots carry their source version.
#[derive(Debug)]
struct Source {
    text: Option<Text>,
    buffer: Option<(BufferId, Version)>,
}

impl Source {
    fn len(&self) -> usize {
        self.text.as_ref().map_or(0, Text::len)
    }
}

impl Cache {
    fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Relaxed)
    }

    fn bump(&self) {
        self.epoch.fetch_add(1, Ordering::Relaxed);
    }

    fn clear(&self) {
        *self.inner.lock() = CacheInner::default();
        self.bump();
    }

    fn forget_files(&self) {
        let mut inner = self.inner.lock();
        inner.files.clear();
        inner.reading.clear();
        inner.bytes = 0;
        drop(inner);
        self.bump();
    }

    fn spans(&self, key: &RowKey, code: &str) -> Option<Spans> {
        let inner = self.inner.lock();
        let (hash, spans) = inner.spans.get(key)?;
        (*hash == hash_of(code)).then(|| Arc::clone(spans))
    }

    fn lines(&self, file: &str, lines: Range<u32>) -> Option<Vec<(u32, String)>> {
        let inner = self.inner.lock();
        let text = inner.files.get(file)?.text.as_ref()?;
        Some(
            lines
                .filter(|&line| line >= 1 && line <= text.line_count())
                .map(|line| {
                    let range = text.line_range(line - 1);
                    let end = text.floor_char_boundary(range.end.min(range.start + MAX_CODE));
                    (line, text.slice(range.start..end).to_string())
                })
                .collect(),
        )
    }
}

fn hash_of(code: &str) -> u64 {
    let mut h = FxHasher::default();
    code.hash(&mut h);
    h.finish()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RowsLook {
    faces: Faces,
    tints: bool,
    highlight: MessageHighlight,
}

impl RowsLook {
    fn of(ed: &Editor, b: BufferId, view: ViewId) -> Option<RowsLook> {
        Some(RowsLook {
            faces: *ed.ext.get::<Faces>()?,
            tints: opt(ed, MESSAGE_TINTS, b, view),
            highlight: opt(ed, locus::MESSAGE_HIGHLIGHT, b, view),
        })
    }
}

pub(crate) fn of(ed: &Editor, b: BufferId, view: ViewId) -> Option<RowsLook> {
    RowsLook::of(ed, b, view).filter(|_| shows(ed, b, view))
}

pub(crate) fn paint_look(ed: &Editor, b: BufferId, view: ViewId) -> Option<RowsLook> {
    RowsLook::of(ed, b, view)
}

pub fn shows(ed: &Editor, b: BufferId, _view: ViewId) -> bool {
    ed.buffers
        .get(b)
        .is_some_and(|buffer| buffer.ext.get::<RowAlign>().is_some())
        && ed.ext.get::<Faces>().is_some()
}

pub const TRUNCATION_MARKS: ned_layout::WrapMarks = ned_layout::WrapMarks {
    trunc_right: crate::face::fringe::ELLIPSIS_MARK,
    ..crate::face::fringe::WRAP_MARKS
};

#[derive(Debug)]
pub(crate) struct LookRows<'a> {
    reader: Reader<'a>,
    locations: Option<ItemPayloads<'a>>,
    source: Option<Arc<str>>,
    counts: &'a Counts,
    look: RowsLook,
    width: usize,
}

impl<'a> LookRows<'a> {
    pub(crate) fn new(buffer: &'a Buffer, align: &'a RowAlign, look: RowsLook) -> Self {
        // Occur's rows lead into one buffer; its first item says which.
        let source = buffer
            .items
            .first(|_, _| true)
            .and_then(|key| match &buffer.items.get(key)?.target {
                Some(Target::Location {
                    file: file @ FileRef::Buffer(_),
                    ..
                }) => Some(file_key(file)),
                _ => None,
            });
        LookRows {
            reader: Reader::new(buffer, align.shape()),
            locations: (align.location_width > 0).then(|| buffer.items.payloads()),
            source,
            counts: &align.counts,
            look,
            width: NUMBER_MARGIN + align.location_width.max(align.counts.digits.max(1) as usize),
        }
    }

    pub(crate) fn text(&self) -> &'a Text {
        self.reader.text
    }

    pub(crate) fn epoch(&self, placed: u64) -> u64 {
        let mut h = FxHasher::default();
        (
            self.look,
            placed,
            self.width,
            self.counts.context,
            self.counts.cache.epoch(),
        )
            .hash(&mut h);
        h.finish()
    }

    pub(crate) fn line(&self, line: u32, f: &mut dyn FnMut(Decoration)) {
        if line == 0 && self.reader.is_summary(0) {
            // The sticky header already shows the summary.
            let range = self.reader.text.line_range(0);
            if !range.is_empty() {
                f(fold(range));
            }
            return;
        }
        let Some(row) = self.reader.row(line) else {
            return;
        };
        let faces = self.look.faces;
        let number = row.number();
        let label;
        let location = match self.locations.and_then(|items| items.column_at_start(row.start)) {
            Some(col) => {
                label = format!("{number}:{col}");
                &label
            }
            _ => number,
        };
        f(conceal(
            hidden_run(&row),
            StyledText::plain(&self.number_column(location), Some(faces.number)),
        ));
        let mut above = Vec::new();
        if !row.parts.context
            && let Some(file) = row.file()
            && starts_file(&self.reader, line, file)
        {
            if line > 1 {
                above.push(blank_row());
            }
            above.push(self.file_header(file, line));
        }
        let (before, after) = if self.counts.context && !row.parts.context {
            self.context_rows(line, &row)
        } else {
            (Vec::new(), Vec::new())
        };
        above.extend(before);
        if !above.is_empty() {
            f(virtual_lines(row.start, Placement::Above, above));
        }
        if !after.is_empty() {
            f(virtual_lines(row.start, Placement::Below, after));
        }
    }

    fn number_column(&self, number: &str) -> String {
        format!("{number:>width$}{:NUMBER_GAP$}", "", width = self.width)
    }

    fn file_header(&self, file: &str, line: u32) -> VRow {
        let faces = self.look.faces;
        let n = self.counts.of_run(file, line) as usize;
        let mut text = String::from(file);
        if n > 0 {
            let _ = write!(text, "  {}", Count::new(n, Noun::MATCH));
        }
        let mut styled: Vec<_> = file_heading(file, faces.dir, faces.name)
            .map(|(range, face)| (span32(range), face))
            .into();
        styled.push((span32(file.len()..text.len()), faces.count));
        styled.retain(|(range, _)| !range.is_empty());
        VRow {
            indent: 0,
            text: StyledText {
                text: Arc::from(text),
                faces: Arc::from(styled),
            },
            face: None,
            extend: false,
        }
    }

    /// Exclude neighbouring results. Occur continuations take the place of context below.
    fn context_rows(&self, line: u32, row: &Row<'_>) -> (Vec<VRow>, Vec<VRow>) {
        let (Some(file), Ok(number)) = (self.file_of(row), row.number().parse::<u32>()) else {
            return (Vec::new(), Vec::new());
        };
        let neighbour = |other: Option<u32>| {
            let other = self.reader.row(other?).filter(|other| !other.parts.context)?;
            if self.file_of(&other) != Some(file) {
                return None;
            }
            other.number().parse::<u32>().ok()
        };
        let previous = neighbour(line.checked_sub(1));
        let next = neighbour(Some(line + 1));
        let continued = self
            .reader
            .row(line + 1)
            .is_some_and(|next| next.number().is_empty());
        let first = number
            .saturating_sub(CONTEXT_LINES)
            .max(previous.map_or(1, |p| p.saturating_add(CONTEXT_LINES + 1)));
        let last = if continued {
            number
        } else {
            number
                .saturating_add(CONTEXT_LINES)
                .min(next.map_or(u32::MAX, |n| n.saturating_sub(1)))
        };
        let rows = |lines: Range<u32>| -> Vec<VRow> {
            self.counts
                .cache
                .lines(file, lines)
                .unwrap_or_default()
                .into_iter()
                .map(|(n, text)| self.context_row(n, &text))
                .collect()
        };
        (
            rows(first..number),
            rows(number.saturating_add(1)..last.saturating_add(1)),
        )
    }

    fn file_of<'r>(&'r self, row: &'r Row<'_>) -> Option<&'r str> {
        row.file().or(self.source.as_deref())
    }

    fn context_row(&self, n: u32, text: &str) -> VRow {
        let line = format!(
            "{}{}",
            self.number_column(&n.to_string()),
            text.trim_start_matches([' ', '\t'])
        );
        VRow {
            indent: 0,
            text: StyledText::plain(&line, Some(self.look.faces.context)),
            face: None,
            extend: false,
        }
    }
}

fn starts_file(reader: &Reader<'_>, line: u32, file: &str) -> bool {
    let mut above = line;
    while above > 0 {
        above -= 1;
        if let Some(row) = reader.row(above) {
            return row.file() != Some(file);
        }
        let head = reader.head(reader.text.line_range(above));
        if head != "--" {
            // A title line naming the file (a location list's group) is its header already.
            return head != file;
        }
    }
    true
}

fn conceal(range: Range<Pos>, replacement: StyledText) -> Decoration {
    Decoration {
        range,
        kind: DecorKind::Conceal {
            replacement: Some(replacement),
        },
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Right),
        evaporate: false,
        data: None,
    }
}

fn fold(range: Range<Pos>) -> Decoration {
    Decoration {
        range,
        kind: DecorKind::Fold {
            placeholder: FoldPlaceholder::None,
            reveal: Reveal::Never,
        },
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Right),
        evaporate: false,
        data: None,
    }
}

fn virtual_lines(at: Pos, placement: Placement, rows: Vec<VRow>) -> Decoration {
    Decoration {
        range: at..at,
        kind: DecorKind::VirtualLines {
            placement,
            rows: Arc::from(rows),
            wrap: false,
            embed: None,
        },
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

fn indentation<'r>(row: &'r Row<'_>) -> &'r str {
    let code = &row.head[row.parts.len..];
    &code[..code.len() - code.trim_start_matches([' ', '\t']).len()]
}

fn hidden_run(row: &Row<'_>) -> Range<Pos> {
    row.start..(row.text_start() + indentation(row).len()).min(row.end)
}

/// Skip concealed indentation so typing preserves it. Moving back from the visible start
/// skips the whole prefix and lands on the previous line unless it's the folded summary.
pub(crate) fn settle_edited(buffer: &Buffer, before: Option<Pos>, head: Pos) -> Option<Pos> {
    let reader = Reader::new(buffer, buffer.ext.get::<RowAlign>()?.shape());
    let line = reader.text.line_of(head);
    let run = hidden_run(&reader.row(line)?);
    if !run.contains(&head) {
        return None;
    }
    let stepped_back = before == Some(run.end) && head > run.start;
    let line_before = line > 0 && !(line == 1 && reader.is_summary(0));
    Some(if stepped_back && line_before {
        run.start - 1
    } else {
        run.end
    })
}

/// Editing concealed indentation can leave the display unchanged. Echo the new width.
struct IndentNotes;

/// Outermost invocation, view, starting line and indentation in columns.
#[derive(Debug, Default)]
struct IndentBefore(Option<(InvocationId, ViewId, u32, u32)>);

fn edited_rows(ed: &Editor, view: ViewId) -> Option<(Reader<'_>, u32)> {
    let b = ed.views.get(view)?.buffer;
    if !super::editable::is_editing(ed, b) || !shows(ed, b, view) {
        return None;
    }
    let buffer = ed.buffers.get(b)?;
    let reader = Reader::new(buffer, buffer.ext.get::<RowAlign>()?.shape());
    Some((reader, opt(ed, TAB_WIDTH, b, view)))
}

fn columns(indent: &str, tab: u32) -> u32 {
    let tab = tab.max(1);
    indent.chars().fold(0, |col, c| match c {
        '\t' => col + tab - col % tab,
        _ => col + 1,
    })
}

impl InvocationObserver for IndentNotes {
    fn begin(&self, cx: &mut Cx<'_>, inv: &Invocation, _def: &CommandDef, depth: usize) {
        if depth != 1 {
            return;
        }
        let ed = cx.editor();
        let began = edited_rows(ed, inv.view).and_then(|(reader, tab)| {
            let line = reader.text.line_of(ed.views[inv.view].sels.primary().head);
            let width = columns(indentation(&reader.row(line)?), tab);
            Some((inv.id, inv.view, line, width))
        });
        if began.is_some() || ed.ext.get::<IndentBefore>().is_some() {
            ed.ext.get_or_default::<IndentBefore>().0 = began;
        }
    }

    fn end(&self, cx: &mut Cx<'_>, inv: &Invocation, _def: &CommandDef, depth: usize, _: &CmdResult) {
        if depth != 1 {
            return;
        }
        let ed = cx.editor();
        let Some((id, view, line, was)) = ed.ext.get_mut::<IndentBefore>().and_then(|b| b.0.take()) else {
            return;
        };
        let note = edited_rows(ed, view)
            .filter(|_| id == inv.id)
            .and_then(|(reader, tab)| {
                let row = reader.row(line)?;
                let now = columns(indentation(&row), tab);
                let name = match row.file() {
                    Some(file) => format!("{file}:{}", row.number()),
                    None => format!("Line {}", row.number()),
                };
                (now != was).then(|| {
                    format!("{name}: indentation {now} columns, was {was} (hidden by the list's look)")
                })
            });
        if let Some(note) = note {
            ed.message(note);
        }
    }
}

fn blank_row() -> VRow {
    VRow {
        indent: 0,
        text: StyledText::plain("", None),
        face: None,
        extend: false,
    }
}

pub fn sticky_header(ed: &Editor, b: BufferId, view: ViewId) -> Option<HeaderLine> {
    if !shows(ed, b, view) {
        return None;
    }
    let buffer = ed.buffers.get(b)?;
    let align = buffer.ext.get::<RowAlign>()?;
    let reader = Reader::new(buffer, align.shape());
    if !reader.is_summary(0) {
        return None;
    }
    let range = reader.text.line_range(0);
    if range.is_empty() {
        return None;
    }
    let mut left = reader.head(range.clone()).into_owned();
    let line_len = u32::try_from(left.len()).unwrap_or(u32::MAX);
    let mut faces = Vec::new();
    StoreDecor::paint(buffer.decor(), Some(view)).each(range.clone(), &mut |at, decoration| {
        if let DecorKind::Highlight { face } = decoration.kind {
            let offset = |pos: Pos| {
                u32::try_from(pos.saturating_sub(range.start)).map_or(line_len, |o| o.min(line_len))
            };
            let span = offset(at.start)..offset(at.end);
            if !span.is_empty() {
                faces.push((span, face));
            }
        }
    });
    faces.sort_by_key(|(span, _)| span.start);
    let counts = &align.counts;
    if buffer.ext.get::<StreamsOutput>().is_some() && counts.rows > 0 {
        let count = Count::new(counts.rows, Noun::MATCH).within(counts.files.len(), Noun::FILE);
        let _ = write!(left, "{GAP}{count}");
    }
    Some(HeaderLine {
        left: StyledText {
            text: Arc::from(left),
            faces: Arc::from(faces),
        },
        ..HeaderLine::default()
    })
}

/// Reserve full context even when nearby results overlap. The sticky header replaces the summary.
pub fn extra_rows(ed: &Editor, b: BufferId) -> u32 {
    let view = ed.view_showing(b).unwrap_or_default();
    let Some(align) = ed.buffers.get(b).and_then(|buffer| buffer.ext.get::<RowAlign>()) else {
        return 0;
    };
    if !shows(ed, b, view) {
        return 0;
    }
    let counts = &align.counts;
    let context = if counts.context {
        counts.rows.saturating_mul(2 * CONTEXT_LINES as usize)
    } else {
        0
    };
    u32::try_from(counts.headers.saturating_add(context)).unwrap_or(u32::MAX)
}

#[derive(Debug)]
pub struct LookPaint<S> {
    store: S,
    lines: Vec<Decoration>,
    epoch: u64,
}

impl<S: DecorSource> LookPaint<S> {
    pub fn set_lines(&mut self, mut lines: Vec<Decoration>) {
        lines.sort_by_key(|d| d.range.start);
        self.lines = lines;
    }

    pub fn plain(store: S) -> Self {
        let epoch = store.epoch();
        LookPaint {
            store,
            lines: Vec::new(),
            epoch,
        }
    }

    pub fn new(store: S, epoch: u64) -> Self {
        let mut h = FxHasher::default();
        (store.epoch(), epoch).hash(&mut h);
        LookPaint {
            store,
            lines: Vec::new(),
            epoch: h.finish(),
        }
    }
}

impl<S: DecorSource> DecorSource for LookPaint<S> {
    fn epoch(&self) -> u64 {
        self.epoch
    }

    fn each(&self, range: Range<Pos>, f: &mut dyn FnMut(Range<Pos>, &Decoration)) {
        self.each_with_id(range, &mut |range, _, decoration| f(range, decoration));
    }

    fn each_with_id(&self, range: Range<Pos>, f: &mut DecorVisit<'_>) {
        self.store.each_with_id(range.clone(), f);
        let from = self.lines.partition_point(|d| d.range.end < range.start);
        for decoration in &self.lines[from..] {
            if decoration.range.start > range.end {
                break;
            }
            let inside = decoration.range.start < range.end
                || (decoration.range.is_empty() && decoration.range.start == range.end);
            if inside && decoration.range.end >= range.start {
                f(decoration.range.clone(), None, decoration);
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.store.is_empty()
    }
}

pub(crate) fn paint_epoch(buffer: &Buffer, look: Option<&RowsLook>) -> Option<u64> {
    let look = look?;
    let mut h = FxHasher::default();
    look.hash(&mut h);
    buffer.items.generation().hash(&mut h);
    locus::lit_of(buffer, look.highlight).hash(&mut h);
    if let Some(align) = buffer.ext.get::<RowAlign>() {
        align.counts.cache.epoch().hash(&mut h);
    }
    Some(h.finish())
}

pub(crate) fn paint_lines(buffer: &Buffer, look: &RowsLook, lines: Range<u32>) -> Vec<Decoration> {
    let mut out = Vec::new();
    let faces = look.faces;
    let text = buffer.text();
    let lines = lines.start..lines.end.min(text.line_count());
    let Some(align) = buffer.ext.get::<RowAlign>() else {
        messages(buffer, look, lines, &mut out);
        return out;
    };
    let reader = Reader::new(buffer, align.shape());
    let lit = lit_line(buffer, look);
    for line in lines {
        if lit == Some(line) {
            out.push(line_face(text.line_range(line).start, faces.locus));
        }
        let Some(row) = reader.row(line) else {
            continue;
        };
        let code = code_range(text, &row);
        if row.parts.context {
            out.push(Decoration::highlight(code, faces.context));
            continue;
        }
        let Some(key) = row_key(buffer, &row) else {
            continue;
        };
        let source = text.slice(code.clone()).to_cow();
        if let Some(spans) = align.counts.cache.spans(&key, &source) {
            for (range, face) in spans.iter() {
                let at = code.start + range.start as usize..code.start + range.end as usize;
                // Keep syntax colours underneath the match background.
                out.push(Decoration {
                    kind: DecorKind::Underlay { face: *face },
                    priority: -1,
                    ..Decoration::highlight(at, *face)
                });
            }
        }
    }
    out
}

fn lit_line(buffer: &Buffer, look: &RowsLook) -> Option<u32> {
    let key = locus::lit_of(buffer, look.highlight)?;
    Some(buffer.text().line_of(buffer.items.range(key)?.start))
}

fn messages(buffer: &Buffer, look: &RowsLook, lines: Range<u32>, out: &mut Vec<Decoration>) {
    if buffer.items.is_empty() {
        return;
    }
    let text = buffer.text();
    let lit = lit_line(buffer, look);
    for line in lines {
        let start = text.line_range(line).start;
        let Some(key) = buffer.items.at(start) else {
            continue;
        };
        let Some(item) = buffer.items.get(key) else {
            continue;
        };
        let range = buffer.items.range(key).unwrap_or(start..start);
        if range.start != start {
            continue;
        }
        let ItemKind::Message { severity } = item.kind else {
            continue;
        };
        let (tint, mark) = look.faces.severity(severity);
        if lit == Some(line) {
            out.push(line_face(start, look.faces.locus));
        } else if look.tints {
            out.push(line_face(start, tint));
        }
        out.push(Decoration {
            range: start..start,
            kind: DecorKind::Fringe {
                side: FringeSide::Left,
                item: mark,
            },
            priority: 5,
            scope: DecorScope::Buffer,
            gravity: (Gravity::Left, Gravity::Left),
            evaporate: false,
            data: None,
        });
    }
}

fn line_face(start: Pos, face: FaceId) -> Decoration {
    Decoration {
        range: start..start,
        kind: DecorKind::LineFace { face },
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

fn code_range(text: &Text, row: &Row<'_>) -> Range<Pos> {
    let start = row.text_start().min(row.end);
    start..text.floor_char_boundary(row.end.min(start + MAX_CODE))
}

fn row_place<'b>(buffer: &'b Buffer, row: &Row<'_>) -> Option<(&'b FileRef, u32)> {
    let number = row.number().parse::<u32>().ok()?;
    let item = buffer.items.get(buffer.items.at(row.start)?)?;
    let Some(Target::Location { file, .. }) = &item.target else {
        return None;
    };
    Some((file, number))
}

fn row_key(buffer: &Buffer, row: &Row<'_>) -> Option<RowKey> {
    let (file, number) = row_place(buffer, row)?;
    Some((file_key(file), number))
}

fn file_key(file: &FileRef) -> Arc<str> {
    match file {
        FileRef::Path(path) => Arc::from(path.to_string_lossy()),
        FileRef::Buffer(b) => Arc::from(format!("\0{b:?}")),
    }
}

pub(crate) fn match_remap(ed: &Editor, look: Option<&RowsLook>) -> Vec<(FaceId, FaceId)> {
    let Some(look) = look else {
        return Vec::new();
    };
    MATCH_FACES
        .iter()
        .filter_map(|name| ed.reg.faces.id(name))
        .map(|from| (from, look.faces.matched))
        .collect()
}

struct Wanted {
    key: RowKey,
    code: String,
    language: LanguageId,
}

pub(crate) fn refresh(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let views: Vec<(ViewId, Range<u32>)> = ed
        .views
        .iter()
        .filter(|(_, v)| v.buffer == b)
        .filter_map(|(id, v)| Some((id, v.visible?)))
        .map(|(id, shown)| (id, shown.first_line..shown.last_line + 1))
        .collect();
    let Some(view) = views.first().map(|(id, _)| *id) else {
        return;
    };
    if !shows(ed, b, view) {
        return;
    }
    let Some(cache) = cache_of(ed, b) else {
        return;
    };
    let (wanted, files) = wanted(ed, b, &views);
    let mut ready: FxHashMap<LanguageId, SnippetFaces> = FxHashMap::default();
    let mut jobs = Vec::new();
    for want in wanted {
        let ed = cx.editor();
        let prepared = ed
            .ext
            .get::<LanguageService>()
            .is_some_and(|svc| svc.prepared(want.language).is_some());
        if !prepared {
            prepare(cx, b, &cache, want.language);
            continue;
        }
        if !ready.contains_key(&want.language)
            && let Some(faces) = SnippetFaces::of_language(ed, want.language)
        {
            ready.insert(want.language, faces);
        }
        if let Some(faces) = ready.get(&want.language) {
            jobs.push((want, faces.clone()));
        }
    }
    highlight(cx, &cache, jobs);
    read_files(cx, &cache, files);
}

fn wanted(
    ed: &Editor,
    b: BufferId,
    views: &[(ViewId, Range<u32>)],
) -> (Vec<Wanted>, Vec<(Arc<str>, PathBuf)>) {
    let mut wanted = Vec::new();
    let Some(buffer) = ed.buffers.get(b) else {
        return (wanted, Vec::new());
    };
    let Some(align) = buffer.ext.get::<RowAlign>() else {
        return (wanted, Vec::new());
    };
    let cache = &align.counts.cache;
    let reader = Reader::new(buffer, align.shape());
    let mut inner = cache.inner.lock();
    let mut seen: FxHashSet<RowKey> = FxHashSet::default();
    for line in views.iter().flat_map(|(_, lines)| lines.clone()) {
        let Some(row) = reader.row(line).filter(|row| !row.parts.context) else {
            continue;
        };
        let Some((file, number)) = row_place(buffer, &row) else {
            continue;
        };
        let key = (file_key(file), number);
        let code = reader.text.slice(code_range(reader.text, &row)).to_string();
        let known = inner
            .spans
            .get(&key)
            .is_some_and(|(hash, _)| *hash == hash_of(&code));
        if known || inner.highlighting.contains(&key) || !seen.insert(key.clone()) {
            continue;
        }
        let language = match file {
            FileRef::Path(path) => languages::languages(ed).for_file(path, ""),
            FileRef::Buffer(source) => language_def(ed, *source).map(|def| def.id),
        };
        if let Some(language) = language {
            wanted.push(Wanted { key, code, language });
        }
    }
    let files = if align.counts.context {
        let (files, taken) = context_files(ed, buffer, &reader, views, &mut inner);
        drop(inner);
        if taken {
            cache.bump();
        }
        files
    } else {
        Vec::new()
    };
    (wanted, files)
}

/// Prefer live buffers so context includes unsaved edits.
fn context_files(
    ed: &Editor,
    buffer: &Buffer,
    reader: &Reader<'_>,
    views: &[(ViewId, Range<u32>)],
    inner: &mut CacheInner,
) -> (Vec<(Arc<str>, PathBuf)>, bool) {
    let mut read = Vec::new();
    let mut taken = false;
    let mut shown: FxHashSet<Arc<str>> = FxHashSet::default();
    for line in views.iter().flat_map(|(_, lines)| lines.clone()) {
        let Some(row) = reader.row(line).filter(|row| !row.parts.context) else {
            continue;
        };
        let Some((file, _)) = row_place(buffer, &row) else {
            continue;
        };
        // Must match `LookRows::file_of`.
        let name = row.file().map_or_else(|| file_key(file), Arc::from);
        if !shown.insert(Arc::clone(&name)) {
            continue;
        }
        let (path, holder) = match file {
            FileRef::Path(path) => {
                let path = buffer.dir.join(path);
                let holder = ed.buffers.visiting(&path);
                (Some(path), holder)
            }
            FileRef::Buffer(source) => (None, Some(*source)),
        };
        if let Some((id, holder)) = holder.and_then(|id| Some((id, ed.buffers.get(id)?))) {
            let at = Some((id, holder.version()));
            if inner.files.get(&name).is_none_or(|known| known.buffer != at) {
                let text = Some(holder.text().clone());
                inner.keep(name, Source { text, buffer: at });
                taken = true;
            }
        } else if let Some(path) = path
            && !inner.files.contains_key(&name)
            && !inner.reading.contains(&name)
        {
            // `finish_read` uses pointer identity to reject stale reads.
            let request: Arc<str> = Arc::from(name.as_ref());
            inner.reading.insert(Arc::clone(&request));
            read.push((request, path));
        }
    }
    if inner.bytes > MAX_CONTEXT_BYTES {
        inner.files.retain(|name, _| shown.contains(name));
        inner.bytes = inner.files.values().map(Source::len).sum();
    }
    (read, taken)
}

fn cache_of(ed: &Editor, b: BufferId) -> Option<Arc<Cache>> {
    let align = ed.buffers.get(b)?.ext.get::<RowAlign>()?;
    Some(Arc::clone(&align.counts.cache))
}

fn prepare(cx: &mut Cx<'_>, b: BufferId, cache: &Arc<Cache>, language: LanguageId) {
    if !cache.inner.lock().preparing.insert(language) {
        return;
    }
    let cache = Arc::clone(cache);
    cx.spawn(TaskScope::Detached, "list.look-language", move |core| {
        Box::pin(async move {
            let prepared = languages::prepare_at(&core, language, Prio::Background).await;
            cache.inner.lock().preparing.remove(&language);
            if matches!(prepared, Ok(Some(_))) {
                let _ = core.update(|cx| refresh(cx, b));
            }
        })
    });
}

fn highlight(cx: &mut Cx<'_>, cache: &Arc<Cache>, jobs: Vec<(Wanted, SnippetFaces)>) {
    if jobs.is_empty() {
        return;
    }
    cache
        .inner
        .lock()
        .highlighting
        .extend(jobs.iter().map(|(want, _)| want.key.clone()));
    let cpu = cx.services().cpu.clone();
    let cache = Arc::clone(cache);
    cx.spawn(TaskScope::Detached, "list.look-syntax", move |_| {
        Box::pin(async move {
            let keys: Vec<RowKey> = jobs.iter().map(|(want, _)| want.key.clone()).collect();
            let made = cpu
                .run(Prio::Background, CancelToken::detached(), move |_| {
                    jobs.into_iter()
                        .map(|(want, faces)| {
                            let spans: Spans = faces
                                .highlight(&want.code, 0..want.code.len())
                                .into_iter()
                                .map(|(range, face)| (span32(range), face))
                                .collect();
                            (want.key, hash_of(&want.code), spans)
                        })
                        .collect::<Vec<_>>()
                })
                .await
                .unwrap_or_default();
            {
                let mut inner = cache.inner.lock();
                for key in &keys {
                    inner.highlighting.remove(key);
                }
                if inner.spans.len() + made.len() > MAX_SPANS {
                    inner.spans.clear();
                }
                for (key, hash, spans) in made {
                    inner.spans.insert(key, (hash, spans));
                }
            }
            cache.bump();
        })
    });
}

fn read_files(cx: &mut Cx<'_>, cache: &Arc<Cache>, files: Vec<(Arc<str>, PathBuf)>) {
    if files.is_empty() {
        return;
    }
    let vfs = Arc::clone(&cx.services().vfs);
    let cpu = cx.services().cpu.clone();
    let cache = Arc::clone(cache);
    cx.spawn(TaskScope::Detached, "list.look-context", move |_| {
        Box::pin(async move {
            let mut read = Vec::with_capacity(files.len());
            for (name, path) in files {
                let bytes = vfs.read_max(&path, MAX_FILE_BYTES).await.ok();
                read.push((name, bytes));
            }
            let texts = cpu
                .run(Prio::Background, CancelToken::detached(), move |_| {
                    read.into_iter()
                        .map(|(name, bytes)| {
                            let text = bytes.map(|bytes| Text::from(&*String::from_utf8_lossy(&bytes)));
                            (name, text)
                        })
                        .collect::<Vec<_>>()
                })
                .await
                .unwrap_or_default();
            {
                let mut inner = cache.inner.lock();
                for (name, text) in texts {
                    inner.finish_read(name, text);
                }
            }
            cache.bump();
        })
    });
}

fn span32(range: Range<usize>) -> Range<u32> {
    u32::try_from(range.start).unwrap_or(u32::MAX)..u32::try_from(range.end).unwrap_or(u32::MAX)
}

fn toggle_context(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    let ed = cx.editor();
    let shown = shows(ed, inv.buffer, inv.view);
    let counts = ed
        .buffers
        .get_mut(inv.buffer)
        .and_then(|buffer| buffer.ext.get_mut::<RowAlign>())
        .filter(|_| shown)
        .map(|align| &mut align.counts)
        .ok_or_else(|| CmdError::user("Context lines show in result lists (grep, occur, location lists)"))?;
    counts.context = !counts.context;
    if !counts.context {
        counts.cache.forget_files();
    }
    refresh(cx, inv.buffer);
    Ok(())
}

pub(crate) fn reread_context(cx: &mut Cx<'_>, b: BufferId) {
    let Some(cache) = cache_of(cx.editor(), b) else {
        return;
    };
    cache.forget_files();
    refresh(cx, b);
}

pub fn follow_mode(reg: &mut Registrar<'_>, mode: &str) {
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::ViewVisibleRange,
        priority: 0,
        scope: Scope::ModeNamed(Arc::from(mode)),
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(|cx: &mut Cx<'_>, args: &[Value]| {
            if let Some(Value::Handle(Handle::Buffer(b))) = args.first() {
                refresh(cx, *b);
            }
            if let Some(Value::Handle(Handle::View(view))) = args.get(1) {
                leave_summary(cx.editor(), *view);
            }
            Ok(Value::Nil)
        })),
        owner: reg.unit(),
    });
}

const FIRST_ROW_WITHIN: u32 = 8;

/// A new view can leave point hidden on the folded summary until the next command.
pub(crate) fn leave_summary(ed: &mut Editor, view: ViewId) {
    let Some(b) = ed.views.get(view).map(|v| v.buffer) else {
        return;
    };
    if !shows(ed, b, view) {
        return;
    }
    let Some(buffer) = ed.buffers.get(b) else {
        return;
    };
    let Some(align) = buffer.ext.get::<RowAlign>() else {
        return;
    };
    let reader = Reader::new(buffer, align.shape());
    if !reader.is_summary(0) {
        return;
    }
    let summary = reader.text.line_range(0);
    let lines = 1..reader.text.line_count().min(1 + FIRST_ROW_WITHIN);
    let Some(to) = lines
        .filter_map(|line| reader.row(line))
        .map(|row| row.start)
        .next()
    else {
        return;
    };
    if let Some(v) = ed.views.get_mut(view)
        && v.sels.as_slice().iter().any(|s| s.head <= summary.end)
    {
        v.sels.update(|_, s| {
            if s.head <= summary.end {
                s.head = to;
                s.goal = None;
            }
        });
    }
}

pub fn file_heading(file: &str, dir: FaceId, name: FaceId) -> [(Range<usize>, FaceId); 2] {
    let at = file.rfind('/').map_or(0, |slash| slash + 1);
    [(0..at, dir), (at..file.len(), name)]
}

fn weighted(fg: &str, weight: u16) -> FaceSpec {
    FaceSpec {
        weight: Some(Weight(weight)),
        ..palette_face(Some(fg), None)
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    // The list already shows where the matches are. A faint background keeps the syntax colours visible.
    let matched = palette_face(None, Some("bg-yellow-muted"));
    let faces = Faces {
        number: reg.face(NUMBER_FACE, palette_face(Some("fg-dim"), None)),
        dir: reg.face(DIR_FACE, palette_face(Some("fg-dim"), None)),
        name: reg.face(NAME_FACE, weighted("fg", 700)),
        count: reg.face(COUNT_FACE, palette_face(Some("fg-dim"), None)),
        context: reg.face(CONTEXT_FACE, palette_face(Some("fg-dim"), None)),
        matched: reg.face(MATCH_FACE, matched),
        lines: [
            reg.face(ERROR_LINE_FACE, palette_face(None, Some("bg-red"))),
            reg.face(WARNING_LINE_FACE, palette_face(None, Some("bg-yellow"))),
            reg.face(INFO_LINE_FACE, palette_face(None, Some("bg-cyan"))),
        ],
        marks: [
            reg.face("list-error-mark", palette_face(Some("red"), None)),
            reg.face("list-warning-mark", palette_face(Some("yellow"), None)),
            reg.face("list-info-mark", palette_face(Some("cyan"), None)),
        ],
        locus: reg.face(
            LOCUS_LINE_FACE,
            FaceSpec {
                bg: Some(ColorRef::Palette(Arc::from("bg-strong"))),
                ..FaceSpec::default()
            },
        ),
    };
    reg.extension(faces);
    reg.invocation_observer(Rc::new(IndentNotes));
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["results"]),
        "list.toggle_context",
        "In a grep, occur or location list (`grep.project`, `search.lines`): show or hide two lines of each \
         row's file around it.",
        Handler::Sync(toggle_context),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_display::RouteEpoch;

    use super::*;
    use crate::buffer::BufferSpec;
    use crate::list::Item;
    use crate::list::align::{self, Aligned, RowShape, RowsLook};

    fn faces() -> Faces {
        let f = FaceId;
        Faces {
            number: f(1),
            dir: f(2),
            name: f(3),
            count: f(4),
            context: f(5),
            matched: f(6),
            lines: [f(7), f(8), f(9)],
            marks: [f(10), f(11), f(12)],
            locus: f(13),
        }
    }

    #[test]
    fn replaced_reads_cannot_overwrite_an_open_context_file() {
        let mut cache = CacheInner::default();
        let old: Arc<str> = Arc::from("a");
        let new: Arc<str> = Arc::from("a");
        cache.reading.insert(old.clone());
        cache.reading.clear();
        cache.reading.insert(new.clone());
        cache.finish_read(old, None);
        assert!(cache.reading.contains("a"));
        cache.keep(
            new.clone(),
            Source {
                text: Some(Text::from("live")),
                buffer: None,
            },
        );
        cache.finish_read(new, None);
        assert_eq!(cache.files["a"].len(), 4);
    }

    #[test]
    fn file_headers_count_each_run_across_alignment_batches() {
        let hits = [1, 2, 4, 5, 6, 7, 8];
        for width in [1, 2, 3, hits.len()] {
            let mut ed = Editor::new(RouteEpoch::new());
            let text = Text::from(
                "rg x\na.rs:1:x\na.rs:2:x\na.rs-10000-context\na.rs:3:x\nb.rs:1:x\nb.rs:2:x\na.rs:4:x\na.rs:5:x\n",
            );
            let b = ed.create_buffer(BufferSpec::scratch("grep").with_text(text));
            let buffer = ed.buffers.get_mut(b).unwrap();
            align::enable(buffer, RowShape::Grep);
            for batch in hits.chunks(width) {
                let first = buffer.text().line_range(batch[0]).start;
                let last = buffer.text().line_range(*batch.last().unwrap()).end;
                for &line in batch {
                    let range = buffer.text().line_range(line);
                    buffer.items.push(range, Item::new(ItemKind::Match));
                }
                align::widen_rows(buffer, first..last);
            }
            let counts = &buffer.ext.get::<RowAlign>().unwrap().counts;
            assert_eq!(counts.rows, hits.len());
            assert_eq!(counts.files.len(), 2);
            assert_eq!(counts.of_run("a.rs", 1), 3);
            assert_eq!(counts.of_run("a.rs", 4), 0, "context continues the first run");
            assert_eq!(counts.of_run("b.rs", 5), 2);
            assert_eq!(counts.of_run("a.rs", 7), 2);
            assert_eq!(counts.headers, 5, "three headers with two intervening blank rows");
            assert_eq!(counts.digits, 5, "the unindexed context line still affects width");
        }
    }

    #[test]
    fn context_at_extreme_line_numbers_stays_bounded() {
        let mut ed = Editor::new(RouteEpoch::new());
        let text = Text::from("rg x\na.rs:4294967293:x\na.rs:4294967294:x\na.rs:4294967295:x\n");
        let len = text.len();
        let b = ed.create_buffer(BufferSpec::scratch("grep").with_text(text));
        let buffer = ed.buffers.get_mut(b).unwrap();
        align::enable(buffer, RowShape::Grep);
        for line in 1..=3 {
            let range = buffer.text().line_range(line);
            buffer.items.push(range, Item::new(ItemKind::Match));
        }
        align::widen_rows(buffer, 0..len);
        buffer.ext.get_mut::<RowAlign>().unwrap().counts.context = true;
        let look = RowsLook {
            faces: faces(),
            tints: false,
            highlight: MessageHighlight::Flash,
        };
        let aligned = Aligned::new(StoreDecor::doc(buffer.decor(), None), buffer, Some(&look));
        let mut seen = false;
        aligned.each(0..len, &mut |_, _| seen = true);
        assert!(seen);
    }
}
