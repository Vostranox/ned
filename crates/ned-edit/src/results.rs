// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Listing and editing the lines of a buffer that match a pattern.
//! Stream batches from a snapshot and map source positions through intervening edits.
//! Live edits affect only single-line occurrences. Abort can restore only unchanged replacements.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, FaceId, ItemKey, Pos, Prio, Version, ViewId};
use ned_core::buffer::{BufferFlags, BufferKind, BufferProvider, BufferSpec, Refresh};
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdResult, CommandDef, Handler, Initial, Invocation, StaticPlace,
};
use ned_core::cx::{AsyncCx, Cx, ReadCx};
use ned_core::edit::commit::commit_buffer;
use ned_core::edit::open_tx::{Caps, Origin};
use ned_core::editor::Editor;
use ned_core::event::kinds::EventKind;
use ned_core::face::palette_face;
use ned_core::files::save::EditedFile;
use ned_core::files::visit::resolve_path;
use ned_core::list::align::{self, RowShape};
use ned_core::list::editable::{
    CommitReport, EditPolicy, EditTarget, FieldEdit, FieldSpec, is_aborting, is_editing,
};
use ned_core::list::header::{Count, Noun, Place, search_header};
use ned_core::list::{FileRef, Item, ItemKind, ListBehavior, LocPos, Target, Visit, define_named_behavior};
use ned_core::list::{provider, target};
use ned_core::mode::activate::set_major;
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::task::TaskScope;
use ned_core::view::display_rule::POPUP_MAX_ROWS;
use ned_core::view::{DisplayAction, DisplayParams, display_buffer};
use ned_search::buffer::{SearchError, Searcher};
use ned_search::regex::{Context, Pattern};
use ned_text::{Anchor, Assoc, ChangeSet, Gravity, Selection, SpanKeys, SpanPatch, SpanProps, Sticky, Text};

use crate::insert::edit_error;
use crate::isearch::{case_rule, char_descriptions, regex_syntax};

pub const MODE: &str = ned_core::list::RESULTS_MODE;

pub const RESULTS_KIND: &str = ned_core::list::RESULTS_KIND;

/// Picker exports look up this behaviour by name.
pub const BEHAVIOR: &str = ned_core::list::LINES_BEHAVIOR;

pub const MATCH_FACE: &str = "match";

const PREFIX_FACE: &str = "shadow";

pub const LINES_SOURCE: &str = "lines";

/// Approximate bytes per chunk, rounded to whole lines.
const CHUNK: usize = 8 << 20;

/// One occurrence can have too many matches to paint in a single update.
const FACES_PER_UPDATE: usize = 1024;

const CONTINUATION: &str = "       :";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedLine {
    /// The 0-based number of its first line.
    pub line: u32,
    pub start: Pos,
    /// Its text, without the last line break.
    pub text: String,
    /// The matches, relative to `start`.
    pub matches: Vec<Range<usize>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rendered {
    pub text: String,
    pub prefixes: Vec<Range<usize>>,
    pub matches: Vec<Range<usize>>,
    /// Each occurrence's range in `text`, without its last line break.
    pub items: Vec<Range<usize>>,
}

/// Limits apply between occurrences. The last may exceed the match or byte budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatchLimit {
    pub lines: usize,
    pub matches: usize,
    pub bytes: usize,
}

impl BatchLimit {
    pub const STREAM: BatchLimit = BatchLimit {
        lines: 1024,
        matches: 1024,
        bytes: 256 << 10,
    };

    pub const fn lines(lines: usize) -> BatchLimit {
        BatchLimit {
            lines,
            matches: usize::MAX,
            bytes: usize::MAX,
        }
    }
}

/// Return occurrences and the next start. A match ending in a newline includes the next line.
pub fn collect(
    searcher: &Searcher,
    text: &Text,
    range: Range<Pos>,
    limit: BatchLimit,
    cancel: &CancelToken,
) -> Result<(Vec<ListedLine>, Pos), SearchError> {
    // A multiline match can reach the next chunk. Finish its last line, including
    // any further matches on that line, before handing the next batch its start.
    let mut end = range.end;
    let (lines, next) = collect_by(text, end, limit, cancel, |full, each| {
        let mut from = range.start;
        loop {
            let stop = end;
            searcher.for_each(text, from..stop, full, |m| {
                if m.end >= stop && stop <= text.len() {
                    from = m.end;
                    let next = text.line_of(m.end) + 1;
                    end = if next >= text.line_count() {
                        text.len() + 1
                    } else {
                        text.line_range(next).start
                    };
                }
                each(m);
            })?;
            if stop == end {
                return Ok(());
            }
        }
    })?;
    Ok((lines, if next == range.end { end } else { next }))
}

/// [`collect`] for a search limited to `range`. Even a greedy match must end within the range,
/// but assertions can still see text beyond it.
pub fn collect_bounded(
    searcher: &Searcher,
    text: &Text,
    range: Range<Pos>,
    limit: BatchLimit,
    cancel: &CancelToken,
) -> Result<(Vec<ListedLine>, Pos), SearchError> {
    let end = range.end;
    collect_by(text, end, limit, cancel, |full, each| {
        searcher.for_each_bounded(text, range, full, each)
    })
}

/// Cancelling the child token ends a full batch without cancelling the search.
fn collect_by(
    text: &Text,
    end: Pos,
    limit: BatchLimit,
    cancel: &CancelToken,
    search: impl FnOnce(&CancelToken, &mut dyn FnMut(Range<Pos>)) -> Result<(), SearchError>,
) -> Result<(Vec<ListedLine>, Pos), SearchError> {
    let full = cancel.child();
    let mut batch = Collecting::new(text, limit);
    let mut resume = end;
    let searched = search(&full, &mut |m| {
        if full.is_cancelled() || past_the_last_line(text, &m) {
            return;
        }
        let first = text.line_of(m.start);
        let last = text.line_of(m.end).max(first);
        if batch.joins(first) {
            batch.widen(m, last);
        } else if batch.full() {
            resume = text.line_range(first).start;
            full.cancel();
        } else {
            batch.open(m, first, last);
        }
    });
    let lines = batch.finish();
    match searched {
        Err(SearchError::Cancelled) if !cancel.is_cancelled() => Ok((lines, resume)),
        Err(e) => Err(e),
        Ok(()) => Ok((lines, resume)),
    }
}

/// An empty buffer or a trailing newline leaves an empty line at EOF with no row to list.
fn past_the_last_line(text: &Text, m: &Range<Pos>) -> bool {
    m.is_empty() && m.start == text.len() && text.line_range(text.line_of(m.start)).start == m.start
}

/// Defer copying until the last match so each line is copied once.
struct Collecting<'t> {
    text: &'t Text,
    limit: BatchLimit,
    closed: Vec<ListedLine>,
    open: Option<Open>,
    matches: usize,
    bytes: usize,
}

struct Open {
    line: u32,
    start: Pos,
    last: u32,
    end: Pos,
    matches: Vec<Range<usize>>,
}

impl<'t> Collecting<'t> {
    fn new(text: &'t Text, limit: BatchLimit) -> Self {
        Collecting {
            text,
            limit,
            closed: Vec::new(),
            open: None,
            matches: 0,
            bytes: 0,
        }
    }

    fn joins(&self, first: u32) -> bool {
        self.open.as_ref().is_some_and(|open| open.last >= first)
    }

    fn full(&self) -> bool {
        let lines = self.closed.len() + usize::from(self.open.is_some());
        lines > 0
            && (lines >= self.limit.lines
                || self.matches >= self.limit.matches
                || self.bytes >= self.limit.bytes)
    }

    fn widen(&mut self, m: Range<Pos>, last: u32) {
        let Some(open) = self.open.as_mut() else {
            return;
        };
        if last > open.last {
            let end = self.text.line_range(last).end;
            self.bytes += end - open.end;
            open.last = last;
            open.end = end;
        }
        open.matches.push(m.start - open.start..m.end - open.start);
        self.matches += 1;
    }

    fn open(&mut self, m: Range<Pos>, first: u32, last: u32) {
        self.close();
        let start = self.text.line_range(first).start;
        let end = self.text.line_range(last).end;
        self.bytes += end - start;
        self.matches += 1;
        self.open = Some(Open {
            line: first,
            start,
            last,
            end,
            matches: vec![Range {
                start: m.start - start,
                end: m.end - start,
            }],
        });
    }

    fn close(&mut self) {
        let Some(open) = self.open.take() else {
            return;
        };
        let text = self
            .text
            .get_slice(open.start..open.end)
            .map(|s| s.to_cow().into_owned())
            .unwrap_or_default();
        self.closed.push(ListedLine {
            line: open.line,
            start: open.start,
            text,
            matches: open.matches,
        });
    }

    fn finish(mut self) -> Vec<ListedLine> {
        self.close();
        self.closed
    }
}

/// Use line boundaries and end past the text so a match at EOF is included.
fn chunk_end(text: &Text, from: Pos) -> Pos {
    let target = from.saturating_add(CHUNK);
    if target >= text.len() {
        return text.len() + 1;
    }
    let next = text.line_of(target) + 1;
    if next >= text.line_count() {
        text.len() + 1
    } else {
        text.line_range(next).start
    }
}

/// Keep the `{:7}:` prefix in sync with `prefix_len` so live edits skip the line number.
pub fn render(lines: &[ListedLine]) -> Rendered {
    let mut out = Rendered::default();
    for line in lines {
        let prefix = format!("{:7}:", line.line + 1);
        let start = out.text.len();
        out.prefixes.push(start..start + prefix.len());
        out.text.push_str(&prefix);
        let body = out.text.len();
        for (i, part) in line.text.split('\n').enumerate() {
            if i > 0 {
                out.text.push('\n');
                let at = out.text.len();
                out.prefixes.push(at..at + CONTINUATION.len());
                out.text.push_str(CONTINUATION);
            }
            out.text.push_str(part);
        }
        // Ordered matches let us account for continuation prefixes in one pass.
        let mut breaks = Breaks::new(&line.text);
        for m in &line.matches {
            let start = body + m.start + breaks.before(m.start) * CONTINUATION.len();
            let end = body + m.end + breaks.before(m.end) * CONTINUATION.len();
            out.matches.push(start..end);
        }
        out.items.push(start..out.text.len());
        out.text.push('\n');
    }
    out
}

/// Counts the line breaks of a text before offsets that never decrease.
struct Breaks<'a> {
    bytes: &'a [u8],
    at: usize,
    count: usize,
}

impl<'a> Breaks<'a> {
    fn new(text: &'a str) -> Self {
        Breaks {
            bytes: text.as_bytes(),
            at: 0,
            count: 0,
        }
    }

    fn before(&mut self, offset: usize) -> usize {
        let to = offset.min(self.bytes.len());
        if let Some(more) = self.bytes.get(self.at..to) {
            self.count += more.iter().filter(|&&b| b == b'\n').count();
            self.at = to;
        }
        self.count
    }
}

pub fn header(source: &str, matches: usize, lines: usize, pattern: &str, buffer: &str) -> String {
    let found = Count::new(matches, Noun::MATCH);
    let found = if lines == matches {
        found
    } else {
        found.within(lines, Noun::LINE)
    };
    search_header(source, pattern, Place::Buffer(buffer), Some(found))
}

pub fn summary(matches: usize, pattern: &str) -> String {
    let count = if matches == 0 {
        Cow::Borrowed("no")
    } else {
        Cow::Owned(matches.to_string())
    };
    let what = plural(matches, "match", "matches");
    format!("Searched 1 buffer; {count} {what} for \"{pattern}\"")
}

fn plural<'a>(n: usize, one: &'a str, many: &'a str) -> &'a str {
    if n == 1 { one } else { many }
}

struct LineHit {
    source: BufferId,
    /// Inward anchors meet when the row disappears, even if its neighbour is identical.
    row: (Anchor, Anchor),
    first: Anchor,
    len: usize,
}

/// An empty line has only its terminator to distinguish it from the next line.
fn row_end(text: &Text, start: Pos, len: usize) -> Pos {
    if len == 0 {
        text.line_range(text.line_of(start) + 1).start
    } else {
        start + len
    }
}

/// Only a list edit can leave a valid row with neither text nor a line break.
struct EmptiedLast(ItemKey);

struct LinesSearch {
    source: BufferId,
    pattern: Pattern,
    kind: &'static str,
    range: Option<(Anchor, Anchor)>,
}

pub(crate) async fn run(
    core: &AsyncCx,
    source: (ViewId, BufferId),
    pattern: &Pattern,
    kind: &'static str,
    name: &str,
    range: Option<Range<Pos>>,
) -> CmdResult {
    let (occur, generation, token) = core.update(|cx| {
        let occur = prepare(cx, source, pattern, kind, name, range)?;
        let (generation, token) =
            provider::begin(cx.editor(), occur).ok_or_else(|| CmdError::user("The buffer was killed"))?;
        Ok::<_, CmdError>((occur, generation, token))
    })??;
    let quit = CancelToken::quit_scoped(&core.services().interrupt.quit);
    let stream_core = core.clone();
    core.spawn(TaskScope::Detached, "lines.stream", async move {
        let result = match ned_core::command::args::cancellable(
            &quit,
            stream(&stream_core, occur, generation),
        )
        .await
        {
            Ok(result) => result,
            Err(err) => {
                token.cancel();
                Err(err)
            }
        };
        let _ = stream_core.update(|cx| {
            provider::end(cx.editor(), occur, generation);
            if provider::is_current(cx.editor(), occur, generation)
                && let Err(err) = result
                && !matches!(err, CmdError::Cancelled)
            {
                cx.editor().report_error("search.lines", &err);
            }
        });
    });
    Ok(())
}

/// Keep the old rows until a fresh batch is ready.
fn prepare(
    cx: &mut Cx<'_>,
    (view, source): (ViewId, BufferId),
    pattern: &Pattern,
    kind: &'static str,
    name: &str,
    range: Option<Range<Pos>>,
) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    // Results is an ordinary, reusable buffer that can outlive its source.
    if ed.buffers.get(source).is_some_and(|b| b.is_decrypted()) {
        return Err(CmdError::user("Use in-buffer search for decrypted text"));
    }
    let dir = ned_core::view::directory_of(ed, view, source)
        .ok_or_else(|| CmdError::user("The buffer was killed"))?
        .to_owned();
    let occur = match ed.buffers.find(RESULTS_KIND, name) {
        Some(existing) if existing == source => {
            return Err(CmdError::user("A list of lines cannot list its own buffer"));
        }
        Some(existing) if is_editing(ed, existing) => {
            return Err(CmdError::user("The list of lines is being edited"));
        }
        Some(existing) => {
            if let Some(b) = ed.buffers.get_mut(existing) {
                b.dir = dir;
            }
            existing
        }
        None => create(cx, name, dir)?,
    };
    let search = LinesSearch {
        source,
        pattern: pattern.clone(),
        kind,
        range: if let Some(range) = range {
            let ed = cx.editor();
            ed.flush(source);
            let b = ed
                .buffers
                .get_mut(source)
                .ok_or_else(|| CmdError::user("The buffer was killed"))?;
            let range = clamp_to(b.text(), &range);
            let anchors = b.derived().anchors;
            Some((
                anchors.hold(range.start, Gravity::Right),
                anchors.hold(range.end, Gravity::Left),
            ))
        } else {
            None
        },
    };
    if let Some(b) = cx.editor().buffers.get_mut(occur) {
        b.ext.insert(search);
        b.provider = Some(Rc::new(LinesProvider));
    }
    Ok(occur)
}

fn create(cx: &mut Cx<'_>, name: &str, dir: PathBuf) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    let mode =
        ned_core::mode::named(ed, MODE).ok_or_else(|| CmdError::user("The results mode is not defined"))?;
    let spec = BufferSpec::new(name, BufferKind::Special)
        .tool(RESULTS_KIND)
        .in_dir(dir)
        .with_flags(BufferFlags::READ_ONLY);
    let buf = ed.create_buffer(spec);
    if let Some(b) = ed.buffers.get_mut(buf) {
        b.items.set_locus(true);
        b.items.behavior = Some(Rc::new(LinesBehavior));
    }
    set_major(cx, buf, mode).map_err(|e| CmdError::user(e.to_string()))?;
    if let Some(b) = cx.editor().buffers.get_mut(buf) {
        align::enable(b, RowShape::Lines);
    }
    cx.emit(EventKind::BufferCreated, Some(buf), Vec::new());
    Ok(buf)
}

fn erase(cx: &mut Cx<'_>, occur: BufferId) -> CmdResult {
    let len = cx.editor().buffers.get(occur).map_or(0, |b| b.text().len());
    if len > 0 {
        cx.edit_with(occur, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .and_then(|mut tx| tx.delete(0..len).map(drop))
            .map_err(edit_error)?;
    }
    let ed = cx.editor();
    ed.flush(occur);
    if let Some(b) = ed.buffers.get_mut(occur) {
        b.derived().items.clear();
        b.ext.remove::<EmptiedLast>();
        align::reset(b);
    }
    Ok(())
}

struct Job {
    occur: BufferId,
    source: BufferId,
    name: Arc<str>,
    text: Text,
    version: Version,
    searcher: Searcher,
    pattern: Arc<str>,
    kind: &'static str,
    range: Option<Range<Pos>>,
    cancel: CancelToken,
}

async fn stream(core: &AsyncCx, occur: BufferId, generation: ned_base::Generation) -> CmdResult {
    let _activity =
        ned_core::redisplay::modeline::RunningActivity::begin(core, "lines", "Searching lines".to_owned())?;
    let (job, reading) = core.update(|cx| {
        let cancel = provider::token(cx.editor(), occur, generation).ok_or(CmdError::Cancelled)?;
        let ed = cx.editor();
        if let Some(source) = ed
            .buffers
            .get(occur)
            .and_then(|b| b.ext.get::<LinesSearch>())
            .map(|s| s.source)
        {
            ed.flush(source);
        }
        let job = job(ed, occur, cancel)?;
        let reading = provider::Reading::start(cx, occur, generation, "Searching lines", move |cx| {
            if cx
                .editor()
                .buffers
                .get(occur)
                .is_some_and(|b| !b.items.is_empty())
            {
                show_once(cx, occur);
            }
        });
        Ok::<_, CmdError>((job, reading))
    })??;
    let popup_rows =
        core.read(|r| opt(r.editor(), POPUP_MAX_ROWS, BufferId::default(), ViewId::default()))?;
    let (mut lines, mut matches) = (0, 0);
    let mut from = job.range.as_ref().map_or(0, |r| r.start);
    while job
        .range
        .as_ref()
        .map_or(from <= job.text.len(), |r| from < r.end)
    {
        // Use the full region as the bound so a chunk boundary can't cut a greedy match short.
        let (end, bounded) = match &job.range {
            Some(r) => (r.end, true),
            None => (chunk_end(&job.text, from), false),
        };
        let (searcher, text, cancel) = (job.searcher.clone(), job.text.clone(), job.cancel.clone());
        let (found, rendered, next) = core
            .services()
            .cpu
            .run(Prio::Interactive, job.cancel.clone(), move |_| {
                let collect = if bounded { collect_bounded } else { collect };
                let (found, next) = collect(&searcher, &text, from..end, BatchLimit::STREAM, &cancel)?;
                let rendered = render(&found);
                Ok::<_, SearchError>((found, rendered, next))
            })
            .await
            .map_err(|_| CmdError::Cancelled)?
            .map_err(|e| CmdError::user(e.to_string()))?;
        if !found.is_empty() {
            let first = lines == 0;
            lines += found.len();
            matches += found.iter().map(|l| l.matches.len()).sum::<usize>();
            let mut painted = Painted::default();
            let at = core.update(|cx| append(cx, &job, &found, &rendered, &mut painted, first))??;
            while !painted.done(&rendered) {
                crate::YieldOnce::default().await;
                core.update(|cx| paint_more(cx, &job, &rendered, at, &mut painted))??;
            }
            // Opening earlier would size the popup to the first few lines.
            if lines >= popup_rows {
                core.update(|cx| show_once(cx, job.occur))?;
            }
        }
        from = next.max(from + 1);
    }
    core.update(|cx| finish(cx, &job, matches, lines))??;
    reading.finish();
    Ok(())
}

fn job(ed: &Editor, occur: BufferId, cancel: CancelToken) -> Result<Job, CmdError> {
    let b = ed
        .buffers
        .get(occur)
        .ok_or_else(|| CmdError::user("The list of lines was killed"))?;
    let search = b
        .ext
        .get::<LinesSearch>()
        .ok_or_else(|| CmdError::user("This is no list of a buffer's lines"))?;
    let source = ed
        .buffers
        .get(search.source)
        .ok_or_else(|| CmdError::user("The searched buffer was killed"))?;
    let searcher = Searcher::new(&search.pattern).map_err(|e| CmdError::user(e.to_string()))?;
    Ok(Job {
        occur,
        source: search.source,
        name: Arc::clone(source.name()),
        text: source.text().clone(),
        version: source.version(),
        searcher,
        pattern: Arc::from(search.pattern.source()),
        kind: search.kind,
        range: search.range.as_ref().map(|(left, right)| {
            let start = source.anchors().pos(left.id()).unwrap_or_default();
            start..source.anchors().pos(right.id()).unwrap_or(start).max(start)
        }),
        cancel,
    })
}

/// The source may have changed since the search captured the range.
fn clamp_to(text: &Text, range: &Range<Pos>) -> Range<Pos> {
    let clamp = |p: Pos| text.floor_char_boundary(p.min(text.len()));
    clamp(range.start)..clamp(range.end)
}

fn going_on(ed: &Editor, job: &Job) -> CmdResult {
    if job.cancel.is_cancelled() || ed.buffers.get(job.occur).is_none() {
        return Err(CmdError::Cancelled);
    }
    if is_editing(ed, job.occur) {
        job.cancel.cancel();
        return Err(CmdError::user(
            "The list of lines is being edited; its search stopped",
        ));
    }
    Ok(())
}

fn append(
    cx: &mut Cx<'_>,
    job: &Job,
    lines: &[ListedLine],
    rendered: &Rendered,
    painted: &mut Painted,
    first: bool,
) -> Result<Pos, CmdError> {
    let ed = cx.editor();
    going_on(ed, job)?;
    let moved = source_moved(ed, job, lines).inspect_err(|_| job.cancel.cancel())?;
    if first {
        erase(cx, job.occur)?;
        // An interrupted list keeps its source header without claiming a final count.
        let pending = search_header(
            job.kind,
            &char_descriptions(&job.pattern),
            Place::Buffer(&job.name),
            None,
        );
        cx.edit_with(job.occur, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .and_then(|mut tx| tx.insert(0, &format!("{pending}\n")))
            .map_err(edit_error)?;
    }
    let ed = cx.editor();
    ed.flush(job.occur);
    let at = ed.buffers.get(job.occur).map_or(0, |b| b.text().len());
    cx.edit_with(job.occur, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.insert(at, &rendered.text))
        .map_err(edit_error)?;
    add_items(cx.editor(), job, lines, rendered, at, moved.as_ref());
    if let Some(b) = cx.editor().buffers.get_mut(job.occur) {
        align::widen_rows(b, at..at + rendered.text.len());
    }
    paint(cx, job, rendered, at, painted)?;
    Ok(at)
}

fn paint_more(cx: &mut Cx<'_>, job: &Job, rendered: &Rendered, at: Pos, painted: &mut Painted) -> CmdResult {
    going_on(cx.editor(), job)?;
    paint(cx, job, rendered, at, painted)
}

#[derive(Clone, Copy, Debug, Default)]
struct Painted {
    prefixes: usize,
    matches: usize,
}

impl Painted {
    fn done(&self, rendered: &Rendered) -> bool {
        self.prefixes >= rendered.prefixes.len() && self.matches >= rendered.matches.len()
    }
}

fn paint(cx: &mut Cx<'_>, job: &Job, rendered: &Rendered, at: Pos, painted: &mut Painted) -> CmdResult {
    let ed = cx.editor();
    let (prefix_face, match_face) = (ed.reg.faces.id(PREFIX_FACE), ed.reg.faces.id(MATCH_FACE));
    let mut tx = cx
        .edit_with(job.occur, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .map_err(edit_error)?;
    let mut budget = FACES_PER_UPDATE;
    for (face, ranges, done) in [
        (prefix_face, &rendered.prefixes, &mut painted.prefixes),
        (match_face, &rendered.matches, &mut painted.matches),
    ] {
        let next = ranges.len().min(*done + budget);
        if let Some(face) = face {
            for r in &ranges[*done..next] {
                tx.set_span(at + r.start..at + r.end, face_patch(face))
                    .map_err(edit_error)?;
            }
        }
        budget -= next - *done;
        *done = next;
    }
    Ok(())
}

/// The stream stops if a mapped occurrence no longer covers whole lines with the same text.
fn source_moved(ed: &Editor, job: &Job, lines: &[ListedLine]) -> Result<Option<ChangeSet>, CmdError> {
    let source = ed
        .buffers
        .get(job.source)
        .ok_or_else(|| CmdError::user("The searched buffer was killed"))?;
    if source.version() == job.version {
        return Ok(None);
    }
    let changed = || CmdError::user(format!("{} changed while its lines were searched", job.name));
    let changes = source.changes().since(job.version).ok_or_else(changed)?;
    let text = source.text();
    let unchanged = |line: &ListedLine| {
        let start = changes.map(line.start, Assoc::After);
        let end = start + line.text.len();
        let old_end = row_end(&job.text, line.start, line.text.len());
        let mapped_end = changes.map(old_end, Assoc::Before);

        start < mapped_end
            && mapped_end == row_end(text, start, line.text.len())
            && text.line_range(text.line_of(start)).start == start
            && text.line_range(text.line_of(end)).end == end
            && text
                .get_slice(start..end)
                .is_some_and(|s| s.to_cow() == line.text.as_str())
    };
    if lines.iter().all(unchanged) {
        Ok(Some(changes))
    } else {
        Err(changed())
    }
}

/// Typed text must not inherit the prefix or match face.
fn face_patch(face: FaceId) -> SpanPatch {
    SpanPatch {
        keys: SpanKeys::FACE,
        props: SpanProps {
            face: Some(face),
            sticky: Sticky {
                front: SpanKeys::empty(),
                rear_nonsticky: SpanKeys::FACE,
            },
            ..SpanProps::default()
        },
    }
}

fn add_items(
    ed: &mut Editor,
    job: &Job,
    lines: &[ListedLine],
    rendered: &Rendered,
    at: Pos,
    moved: Option<&ChangeSet>,
) {
    ed.flush(job.occur);
    ed.flush(job.source);
    let Some(source) = ed.buffers.get_mut(job.source) else {
        return;
    };
    let anchors = source.derived().anchors;
    let items: Vec<(Range<Pos>, Item)> = lines
        .iter()
        .zip(&rendered.items)
        .map(|(line, range)| {
            let start = moved.map_or(line.start, |changes| changes.map(line.start, Assoc::After));
            let end = row_end(&job.text, line.start, line.text.len());
            let end = moved.map_or(end, |changes| changes.map(end, Assoc::Before));
            let first = line.matches.first().map_or(0..0, Clone::clone);
            let hit = LineHit {
                source: job.source,
                row: (
                    anchors.hold(start, Gravity::Right),
                    anchors.hold(end, Gravity::Left),
                ),
                first: anchors.hold(start + first.start, Gravity::Right),
                len: first.len(),
            };
            let item = Item::new(ItemKind::Match)
                .with_target(Target::Location {
                    file: FileRef::Buffer(job.source),
                    at: LocPos::Byte(start + first.start),
                    end: Some(LocPos::Byte(start + first.end)),
                })
                .with_payload(Arc::new(hit));
            (at + range.start..at + range.end, item)
        })
        .collect();
    if let Some(occur) = ed.buffers.get_mut(job.occur) {
        let index = occur.derived().items;
        for (range, item) in items {
            index.insert(range, item);
        }
    }
}

fn show_once(cx: &mut Cx<'_>, occur: BufferId) {
    if cx.editor().views.iter().any(|(_, v)| v.buffer == occur) {
        return;
    }
    let params = DisplayParams {
        select: false,
        ..DisplayParams::POPUP
    };
    display_buffer(cx, occur, DisplayAction::BottomPopup, params);
}

fn finish(cx: &mut Cx<'_>, job: &Job, matches: usize, lines: usize) -> CmdResult {
    let ed = cx.editor();
    going_on(ed, job)?;
    let pattern = char_descriptions(&job.pattern);
    ed.message(summary(matches, &pattern));
    if matches == 0 {
        ed.kill_buffer(job.occur);
        return Ok(());
    }
    let header = header(job.kind, matches, lines, &pattern, &job.name);
    let first = ed
        .buffers
        .get(job.occur)
        .ok_or(CmdError::Cancelled)?
        .text()
        .line_range(0);
    cx.edit_with(job.occur, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.replace(first, &header).map(drop))
        .map_err(edit_error)?;
    show_once(cx, job.occur);
    Ok(())
}

struct LinesProvider;

impl BufferProvider for LinesProvider {
    fn refresh(&self, cx: AsyncCx, buf: BufferId, _why: Refresh) -> LocalBoxFuture<'static, CmdResult> {
        Box::pin(async move {
            let generation = cx
                .read(|r| provider::current(r.editor(), buf))?
                .ok_or(CmdError::Cancelled)?;
            stream(&cx, buf, generation).await
        })
    }

    fn describe(&self) -> Cow<'static, str> {
        Cow::Borrowed("lines")
    }
}

fn line_hit(ed: &Editor, list: BufferId, item: ItemKey) -> Option<&LineHit> {
    let payload = ed.buffers.get(list)?.items.get(item)?.payload.as_ref()?;
    payload.downcast_ref::<LineHit>()
}

fn anchored(ed: &mut Editor, list: BufferId, item: ItemKey) -> Option<(BufferId, Pos, usize)> {
    let hit = line_hit(ed, list, item)?;
    let (source, anchor) = (hit.source, hit.first.id());
    ed.flush(source);
    let b = ed.buffers.get(source)?;
    let first = b.anchors().pos(anchor)?;
    let start = b.text().line_range(b.text().line_of(first)).start;
    Some((source, start, first - start))
}

struct LinesBehavior;

impl ListBehavior for LinesBehavior {
    fn visit(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        how: Visit,
    ) -> LocalBoxFuture<'static, CmdResult> {
        Box::pin(async move {
            let found = cx.update(|cx| anchored(cx.editor(), buf, item))?;
            match found {
                Some((source, start, first)) => cx.update(|cx| visit_at(cx, source, start, first, how))?,
                None => target::visit_target(&cx, buf, item, how).await,
            }
        })
    }

    fn editable(&self) -> Option<Rc<dyn EditTarget>> {
        Some(Rc::new(LinesEdit::default()))
    }
}

fn visit_at(cx: &mut Cx<'_>, source: BufferId, start: Pos, first: usize, how: Visit) -> CmdResult {
    let view = target::show(cx, source, how)?;
    let ed = cx.editor();
    let Some(text) = ed.buffers.get(source).map(|b| b.text().clone()) else {
        return Ok(());
    };
    let line = text.line_range(text.line_of(start));
    let at = text.floor_char_boundary((start + first).min(line.end));
    if let Some(v) = ed.views.get_mut(view).filter(|v| v.buffer == source) {
        let i = v.sels.primary_index();
        v.sels.set(i, Selection::at(at));
    }
    target::flash(cx, source, line);
    Ok(())
}

fn prefix_len(line: &str) -> Option<usize> {
    let colon = line.find(':')?;
    let digits = line[..colon].trim_start_matches(' ');
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some(colon + 1)
}

/// The exact text last written for a field. Edits at either edge stay outside the replacement.
struct Written {
    source: BufferId,
    start: Anchor,
    end: Anchor,
    /// On an emptied line, track its terminator so abort can detect a deleted row.
    through_break: bool,
    original_hit: Option<OriginalHit>,
}

#[derive(Clone)]
struct OriginalHit {
    line: Arc<str>,
    at: usize,
}

impl OriginalHit {
    /// The live queue can combine edits on both sides of a match into one replacement.
    /// Restoring the original field, including on abort, always restores the exact offset.
    fn remap(
        &self,
        e: &FieldEdit,
        offset: usize,
        len: usize,
        changed: &Range<usize>,
        replacement: &str,
    ) -> Option<usize> {
        if e.new == self.line {
            return Some(self.at);
        }
        if !changed.contains(&offset) {
            return None;
        }
        if let Some(from) = e.new.find(&*e.old) {
            return Some(from + offset);
        }
        let needle = self.line.get(self.at..self.at + len).filter(|s| !s.is_empty())?;
        // The common suffix may contain the end of the match.
        e.new[changed.start..]
            .find(needle)
            .filter(|&from| from < replacement.len())
            .map(|from| changed.start + from)
    }
}

#[derive(Default)]
struct Changes {
    written: HashMap<usize, Written>,
    sources: HashMap<BufferId, Source>,
}

struct Source {
    /// The visit at the first edit, advanced only by this list.
    file: Option<EditedFile>,
    /// Clean text and saved version for restoring the modified flag on abort.
    original: Option<Text>,
    saved: Option<Version>,
}

#[derive(Default)]
struct LinesEdit {
    list: Cell<Option<BufferId>>,
    changes: Rc<RefCell<Changes>>,
}

impl EditTarget for LinesEdit {
    fn fields(&self, cx: &ReadCx<'_>, buf: BufferId) -> Vec<FieldSpec> {
        let Some(b) = cx.editor().buffers.get(buf) else {
            return Vec::new();
        };
        let text = b.text();
        b.items
            .iter()
            .filter(|(_, _, item)| matches!(item.target, Some(Target::Location { .. })))
            .filter_map(|(key, range, _)| {
                if text.get_slice(range.clone())?.to_cow().contains('\n') {
                    return None;
                }
                // Replacing a field can leave the item shorter than its line.
                let line = text.line_range(text.line_of(range.start));
                let prefix = prefix_len(&text.get_slice(line.clone())?.to_cow())?;
                Some(FieldSpec::new(line.start + prefix..line.end, Some(key)))
            })
            .collect()
    }

    fn armed(&self, ed: &mut Editor, buf: BufferId) {
        self.list.set(Some(buf));
        // Even a quick commit or abort must not let a late batch replace these rows.
        if let Some(token) = provider::current(ed, buf).and_then(|g| provider::token(ed, buf, g)) {
            token.cancel();
        }
    }

    fn policy(&self) -> EditPolicy {
        EditPolicy::Live
    }

    fn single_line(&self) -> bool {
        true
    }

    fn commit(&self, cx: AsyncCx, edits: Vec<FieldEdit>) -> LocalBoxFuture<'static, CommitReport> {
        let changes = Rc::clone(&self.changes);
        Box::pin(async move {
            let cancel = cx
                .invocation()
                .map_or_else(CancelToken::detached, |inv| inv.cancel);
            let _interrupt = cx.keep_interruptible(&cancel);
            let sources = cx
                .read(|r| edited_files(r.editor(), &changes.borrow(), &edits))
                .unwrap_or_default();
            let mut report = CommitReport {
                applied: edits.len(),
                ..CommitReport::default()
            };
            report.save_files(&cx, sources, &cancel, "search.lines").await;
            report
        })
    }

    fn live(&self, cx: AsyncCx, e: FieldEdit) -> LocalBoxFuture<'static, Result<(), CmdError>> {
        let (list, changes) = (self.list.get(), Rc::clone(&self.changes));
        Box::pin(async move {
            let list = list.ok_or_else(|| CmdError::user("The list of lines is not being edited"))?;
            cx.update(|cx| propagate(cx, list, &mut changes.borrow_mut(), &e))?
        })
    }

    fn aborted(&self, cx: &mut Cx<'_>) -> CmdResult {
        let sources = std::mem::take(&mut self.changes.borrow_mut().sources);
        let ed = cx.editor();
        for (source, Source { original, saved, .. }) in sources {
            ed.flush(source);
            if let Some(b) = ed.buffers.get_mut(source)
                && b.saved_version() == saved
                && original.is_some_and(|text| text.rope() == b.text().rope())
            {
                b.set_unmodified();
            }
        }
        Ok(())
    }
}

/// Group the fields by the file they reached, even if its buffer now visits another file.
fn edited_files(ed: &Editor, changes: &Changes, edits: &[FieldEdit]) -> Vec<(EditedFile, Vec<usize>)> {
    let mut sources = BTreeMap::<BufferId, Vec<usize>>::new();
    for e in edits {
        if let Some(written) = changes.written.get(&e.field) {
            sources.entry(written.source).or_default().push(e.field);
        }
    }
    sources
        .into_iter()
        .filter_map(|(b, fields)| {
            let file = changes.sources.get(&b)?.file.as_ref()?;
            if ed
                .buffers
                .get(b)
                .is_some_and(|b| file.current(b) && !b.modified())
            {
                return None;
            }
            Some((file.clone(), fields))
        })
        .collect()
}

/// Check the whole source line initially, then track the field even during an abort.
fn source_range(
    ed: &mut Editor,
    list: BufferId,
    written: Option<&Written>,
    item: ItemKey,
) -> Option<(BufferId, Range<Pos>, Option<PathBuf>)> {
    if let Some(written) = written {
        ed.flush(written.source);
        let buffer = ed.buffers.get(written.source)?;
        let anchors = buffer.anchors();
        let start = anchors.pos(written.start.id())?;
        let end = anchors.pos(written.end.id())?;

        // An empty replacement must still be at the beginning of its own line.
        // At EOF the preceding line break can be its only boundary.
        if start == end || written.through_break {
            let text = buffer.text();
            let line = text.line_of(start);
            if text.line_range(line).start != start {
                return None;
            }
            if written.through_break
                && (text.line_of(end) != line + 1 || text.line_range(line + 1).start != end)
            {
                return None;
            }
            return Some((written.source, start..start, None));
        }

        return Some((written.source, start..end, None));
    }

    if let Some(hit) = line_hit(ed, list, item) {
        let source = hit.source;
        let (left, right) = (hit.row.0.id(), hit.row.1.id());
        ed.flush(source);

        let buffer = ed.buffers.get(source)?;
        let start = buffer.anchors().pos(left)?;
        let end = buffer.anchors().pos(right)?;
        let text = buffer.text();
        let row = text.line_range(text.line_of(start));
        if start == end && start == text.len() && row.is_empty() {
            let last = ed.buffers.get(list)?.ext.get::<EmptiedLast>()?;
            return (last.0 == item).then_some((source, row, None));
        }
        if start >= end || end > row_end(text, row.start, row.len()) {
            return None;
        }
        return Some((source, row, None));
    }

    // A picker export has a location but no occurrence anchor.
    let b = ed.buffers.get(list)?;
    let Target::Location { file, at, .. } = b.items.get(item)?.target.as_ref()? else {
        return None;
    };
    let at = *at;
    let (source, name) = match file {
        FileRef::Buffer(source) => (*source, None),
        FileRef::Path(path) => {
            let name = resolve_path(&b.dir, path);
            (ed.buffers.visiting(&name)?, Some(name))
        }
    };
    ed.flush(source);
    let text = ed.buffers.get(source)?.text();
    let line = match at {
        LocPos::Byte(p) => text.line_of(p),
        LocPos::Server { .. } => text.line_of(ned_core::list::target::byte_of(text, at)),
        LocPos::LineCol { line, .. } => line.saturating_sub(1),
    };
    Some((source, text.line_range(line), name))
}

fn propagate(cx: &mut Cx<'_>, list: BufferId, changes: &mut Changes, e: &FieldEdit) -> CmdResult {
    let ed = cx.editor();
    let gone = || CmdError::user("The occurrence's source is gone");
    let item = e.item.ok_or_else(gone)?;
    let (source, range, name) =
        source_range(ed, list, changes.written.get(&e.field), item).ok_or_else(gone)?;
    let killed = || CmdError::user("The occurrence's source was killed");
    let buffer = ed.buffers.get(source).ok_or_else(killed)?;
    let text = buffer.text();
    let start = range.start;
    if range.end < start
        || !text
            .get_slice(range.clone())
            .is_some_and(|s| s.to_cow() == *e.old)
    {
        let n = text.line_of(start) + 1;
        return Err(CmdError::user(format!(
            "Line {n} of {} was changed outside the list of lines",
            buffer.name()
        )));
    }
    let state = changes.sources.entry(source).or_insert_with(|| Source {
        file: EditedFile::of(buffer),
        original: (!buffer.modified()).then(|| text.clone()),
        saved: buffer.saved_version(),
    });
    // An abort can still restore its exact range after edits outside it. It cannot make those edits
    // part of a later save if another row refuses the abort.
    let mut current = true;
    if let Some(file) = &mut state.file {
        current = file.version == buffer.version();
        if !file.still_visits(buffer) || (!current && !is_aborting(ed, list)) {
            return Err(CmdError::user("The buffer changed meanwhile; try again"));
        }
        if let Some(name) = name {
            file.include(&name);
        }
    }
    // Keep match anchors and other cursors in the unchanged parts of the line.
    let (changed, replacement) = ned_core::files::diff::changed_text(&e.old, &e.new);
    let hit = line_hit(ed, list, item);
    let row = hit.map(|h| (h.row.0.id(), h.row.1.id()));
    let offset = hit.and_then(|h| buffer.anchors().pos(h.first.id())?.checked_sub(start));
    let original_hit = match changes.written.get(&e.field) {
        Some(written) => written.original_hit.clone(),
        None => offset.map(|at| OriginalHit {
            line: Arc::clone(&e.old),
            at,
        }),
    };
    let moved = hit.and_then(|hit| {
        let at = original_hit
            .as_ref()?
            .remap(e, offset?, hit.len, &changed, replacement)?;
        Some((hit.first.id(), start + at))
    });
    cx.edit(source)
        .and_then(|mut tx| tx.replace(start + changed.start..start + changed.end, replacement))
        .map_err(edit_error)?;
    let version = commit_buffer(cx, source);
    if current && let (Some(file), Some(version)) = (&mut state.file, version) {
        file.version = version;
    }
    let ed = cx.editor();
    ed.flush(source);
    let buffer = ed.buffers.get_mut(source).ok_or_else(killed)?;
    let end = row_end(buffer.text(), start, e.new.len());
    let anchors = buffer.derived().anchors;

    // A replacement of the whole field can collapse both anchors. Keep the
    // replacement editable in the next session, including after an abort.
    if let Some((left, right)) = row {
        anchors.set(left, start);
        anchors.set(right, end);
    }
    if let Some((anchor, at)) = moved {
        anchors.set(anchor, at);
    }

    // An empty replacement has one position. Keep it before any text added there.
    let gravity = if e.new.is_empty() {
        Gravity::Left
    } else {
        Gravity::Right
    };
    changes.written.insert(
        e.field,
        Written {
            source,
            start: anchors.hold(start, gravity),
            end: anchors.hold(end, Gravity::Left),
            through_break: e.new.is_empty() && end > start,
            original_hit,
        },
    );

    if row.is_some()
        && let Some(list) = ed.buffers.get_mut(list)
    {
        if start == end {
            list.ext.insert(EmptiedLast(item));
        } else if list.ext.get::<EmptiedLast>().is_some_and(|last| last.0 == item) {
            list.ext.remove::<EmptiedLast>();
        }
    }
    Ok(())
}

fn search_lines(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let Some(ArgValue::Text(typed)) = args.get(0) else {
            return Err(CmdError::user("search.lines needs a regexp"));
        };
        if typed.is_empty() {
            return Err(CmdError::user("Empty regexp"));
        }
        let (buffer, pattern) = core
            .update(|cx| {
                let ed = cx.editor();
                let buffer = ed.views.get(inv.view).map(|v| v.buffer)?;
                let case = case_rule(ed, buffer, inv.view).mode();
                let syntax = regex_syntax(ed, buffer, inv.view);
                Some((buffer, Pattern::compile(typed, syntax, case, Context::Buffer)))
            })?
            .ok_or_else(|| CmdError::user(ned_core::view::WINDOW_CLOSED))?;
        let pattern = pattern.map_err(|e| CmdError::user(e.to_string()))?;
        run(&core, (inv.view, buffer), &pattern, LINES_SOURCE, "Results", None).await
    })
}

fn rename_buffer(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let source = ed
        .buffers
        .get(inv.buffer)
        .and_then(|b| b.ext.get::<LinesSearch>())
        .map(|search| search.source)
        .ok_or_else(|| CmdError::user("This is no list of a buffer's lines"))?;
    let name = ed
        .buffers
        .get(source)
        .map(|b| Arc::clone(b.name()))
        .ok_or_else(|| CmdError::user("The searched buffer was killed"))?;
    let wanted = format!("Results: {name}");
    ned_core::buffer::name::rename(ed, inv.buffer, &wanted).map(drop)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.face(MATCH_FACE, palette_face(Some("green"), None));
    define_named_behavior(reg, BEHAVIOR, Rc::new(LinesBehavior));
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["results"]),
        "results.rename_buffer",
        "In a list of a buffer's lines (`search.lines`): rename it to Results: SOURCE, so the next search \
         gets a list of its own.",
        Handler::Sync(rename_buffer),
    ))?;
    reg.command(
        CommandDef::anywhere(
            "search.lines",
            "List the lines of the buffer that match a regexp, in Results.",
            Handler::Async(search_lines),
        )
        .with_args([ArgSpec::Text {
            prompt: Arc::from("List lines matching regexp: "),
            history: Some(Arc::from("regexp")),
            initial: Initial::Empty,
        }]),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_search::regex::{CaseMode, Syntax};

    use super::*;

    fn searcher(re: &str) -> Searcher {
        Searcher::new(&Pattern::compile(re, Syntax::Ned, CaseMode::Smart, Context::Buffer).unwrap()).unwrap()
    }

    fn all(re: &str, text: &Text) -> Vec<ListedLine> {
        let everything = BatchLimit::lines(usize::MAX);
        let (lines, next) = collect(
            &searcher(re),
            text,
            0..text.len() + 1,
            everything,
            &CancelToken::never(),
        )
        .unwrap();
        assert_eq!(next, text.len() + 1);
        lines
    }

    #[test]
    fn continuation_line_is_listed_once_across_chunks() {
        let text = Text::from("xx\nxy\nend");
        let (rows, next) = collect(
            &searcher(r"x\nx|y"),
            &text,
            0..3,
            BatchLimit::STREAM,
            &CancelToken::never(),
        )
        .unwrap();
        assert_eq!(rows, all(r"x\nx|y", &text));
        assert_eq!(next, 6);
    }
}
