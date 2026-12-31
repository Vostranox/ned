// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The lines of a buffer that hold a search's matches, listed beside its prompt by `isearch.expand`.
//! The core reads pieces of whole lines with a time budget of [`ON_CORE_TIME`]. The CPU pool reads
//! the rest and handles the entire read for patterns that can span lines or need backtracking.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{BufferId, CancelToken, FaceId, FrameId, Pos, Prio, PromptId, Version, ViewId};
use ned_core::event::kinds::EventKind;
use ned_core::option::{TAB_WIDTH, opt};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::{Handle, Value};
use ned_core::{CmdError, Cx, Editor};
use ned_search::buffer::{SearchError, Searcher};
use ned_search::regex::{CaseMode, Context, Engine, Pattern, RegexError, Syntax};
use ned_text::Text;
use smallvec::SmallVec;

use crate::presenter::Layout;
use crate::presenter::canvas::{Canvas, Room};
use crate::presenter::inline::{self, Marks};
use crate::presenter::list::List as ListShown;
use crate::presenter::render::Faces;
use crate::presenter::style::PreviewAt;
use crate::presenter::text_card;
use crate::preview;
use crate::session;

/// Must match `ned_edit::isearch::LIST_EVENT`.
pub const EVENT: &str = "isearch.list";

pub const BUFFER: &str = "isearch-lines";

const COMMAND: &str = "isearch.expand";

/// The read's time budget on the core before the CPU pool takes over. Together with isearch's
/// 0.7 ms step it targets 1 ms of core time per key.
pub const ON_CORE_TIME: Duration = Duration::from_micros(250);

const NUMBER_FACE: &str = "line-number";

const MATCH_FACE: &str = "lazy-highlight";

/// At one match per character, a piece takes about 0.05 ms between clock checks.
const CORE_PIECE: usize = 1 << 10;

/// Approximate bytes between cancellation checks when scanning whole lines.
const POOL_PIECE: usize = 64 << 10;

/// How long the worker scans single-line patterns before sending partial results.
const POOL_SLICE: Duration = Duration::from_millis(24);

/// Limit how far a multiline match can extend beyond the displayed part of the row.
const SPANNING_REACH: usize = 4 << 10;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Query {
    string: String,
    regexp: bool,
    case: CaseMode,
    lax: bool,
    syntax: Syntax,
}

impl Query {
    fn of(table: &BTreeMap<Arc<str>, Value>) -> Option<Query> {
        let flag = |key: &str| matches!(table.get(key), Some(Value::Bool(true)));
        let word = |key: &str| table.get(key).and_then(Value::as_str);
        Some(Query {
            string: word("string")?.to_owned(),
            regexp: flag("regexp"),
            case: match word("case") {
                Some("fold") => CaseMode::Fold,
                Some("exact") => CaseMode::Exact,
                _ => CaseMode::Smart,
            },
            lax: flag("lax"),
            syntax: match word("syntax") {
                Some("ned") => Syntax::Ned,
                Some("emacs") => Syntax::Emacs,
                Some("pcre") => Syntax::Pcre,
                _ => Syntax::Python,
            },
        })
    }

    /// Keep in sync with `ned_edit::isearch::Query::pattern`.
    fn pattern(&self) -> Result<Pattern, RegexError> {
        if self.regexp {
            Pattern::compile(&self.string, self.syntax, self.case, Context::Buffer)
        } else {
            Ok(Pattern::isearch(&self.string, self.lax, self.case))
        }
    }
}

/// Moving between matches changes the selection without restarting the scan.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ReadKey {
    query: Query,
    bound: Option<Range<Pos>>,
    version: Version,
}

/// Store line numbers and find the matches again when drawing each row.
#[derive(Clone)]
struct Rows {
    lines: Arc<Vec<u32>>,
    text: Text,
    searcher: Option<Searcher>,
    scope: Range<Pos>,
}

impl Rows {
    fn none() -> Rows {
        Rows {
            lines: Arc::default(),
            text: Text::default(),
            searcher: None,
            scope: 0..0,
        }
    }
}

struct Reading {
    number: u64,
    key: ReadKey,
    cancel: CancelToken,
}

struct List {
    prompt: PromptId,
    frame: FrameId,
    prompt_view: ViewId,
    window: ViewId,
    buffer: BufferId,
    query: Query,
    bound: Option<Range<Pos>>,
    at: Option<Pos>,
    rows: Rows,
    row_version: Version,
    /// The last key handled, including an invalid regexp that left the previous rows in place.
    /// `None` before the first read and while the CPU pool is reading.
    read: Option<ReadKey>,
    reading: Option<Reading>,
    first: usize,
    shown: Option<ListShown>,
    layout: Layout,
    pane: Option<ViewId>,
    room: Option<Room>,
}

/// Read numbers span lists so results from a closed list cannot appear in the next one.
#[derive(Default)]
struct Lists {
    list: Option<List>,
    reads: u64,
}

fn list(ed: &mut Editor) -> Option<&mut List> {
    ed.ext.get_mut::<Lists>()?.list.as_mut()
}

fn heard(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    // The first argument is the event's buffer, the second its table.
    let Some(Value::Map(table)) = args.get(1) else {
        return Ok(Value::Nil);
    };
    let Some(Value::Handle(Handle::Prompt(prompt))) = table.get("prompt") else {
        return Ok(Value::Nil);
    };
    if matches!(table.get("open"), Some(Value::Bool(true))) {
        follow(cx, *prompt, table);
    } else if list(cx.editor()).is_some_and(|l| l.prompt == *prompt) {
        close(cx);
    }
    Ok(Value::Nil)
}

fn follow(cx: &mut Cx<'_>, prompt: PromptId, table: &BTreeMap<Arc<str>, Value>) {
    let Some(query) = Query::of(table) else {
        return;
    };
    let Some(Value::Handle(Handle::View(window))) = table.get("window") else {
        return;
    };
    let position = |value: &Value| value.as_int().and_then(|p| Pos::try_from(p).ok());
    let bound = match table.get("bound") {
        Some(Value::List(ends)) => match (ends.first().and_then(position), ends.get(1).and_then(position)) {
            (Some(start), Some(end)) => Some(start..end.max(start)),
            _ => None,
        },
        _ => None,
    };
    let at = table.get("at").and_then(position);
    if list(cx.editor()).is_some_and(|l| l.prompt != prompt) {
        close(cx);
    }
    if list(cx.editor()).is_none() {
        let Some(opened) = open(cx.editor(), prompt, *window, query.clone()) else {
            return;
        };
        cx.editor().ext.get_or_default::<Lists>().list = Some(opened);
    }
    if let Some(l) = list(cx.editor()) {
        l.query = query;
        l.bound = bound;
        l.at = at;
    }
    read(cx);
    render(cx);
}

fn open(ed: &Editor, prompt: PromptId, window: ViewId, query: Query) -> Option<List> {
    let prompt_view = ed.prompts.get(prompt)?.view;
    let frame = ed
        .frames
        .iter()
        .find(|(_, f)| f.echo.prompts.contains(&prompt))
        .map(|(id, _)| id)?;
    let buffer = ed.views.get(window)?.buffer;
    Some(List {
        prompt,
        frame,
        prompt_view,
        window,
        buffer,
        query,
        bound: None,
        at: None,
        rows: Rows::none(),
        row_version: Version::default(),
        read: None,
        reading: None,
        first: 0,
        shown: None,
        layout: match text_card::layout(ed, prompt) {
            Some(Layout::Inline) => Layout::Inline,
            Some(Layout::Float | Layout::Picker) => Layout::Float,
            Some(Layout::List) | None => Layout::List,
        },
        pane: None,
        room: None,
    })
}

fn close(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some(l) = ed.ext.get_mut::<Lists>().and_then(|lists| lists.list.take()) else {
        return;
    };
    if let Some(reading) = &l.reading {
        reading.cancel.cancel();
    }
    if let Some(shown) = l.shown {
        shown.close(ed);
    }
    match l.layout {
        Layout::Inline => inline::show_after(ed, l.prompt_view, None),
        Layout::Float => {
            if let Some(pane) = l.pane {
                preview::detach(cx, pane);
            }
            text_card::show_rows(cx, l.prompt, None);
        }
        Layout::List | Layout::Picker => {}
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    Current,
    Running,
    Read,
}

fn next_read(read: Option<&ReadKey>, reading: Option<&ReadKey>, key: &ReadKey) -> Next {
    if read == Some(key) {
        Next::Current
    } else if reading == Some(key) {
        Next::Running
    } else {
        Next::Read
    }
}

fn read(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some((buffer, query, bound)) = list(ed).map(|l| (l.buffer, l.query.clone(), l.bound.clone())) else {
        return;
    };
    ed.flush(buffer);
    let Some((text, version)) = ed.buffers.get(buffer).map(|b| (b.text().clone(), b.version())) else {
        return;
    };
    let key = ReadKey {
        query,
        bound,
        version,
    };
    let Some(l) = list(ed) else {
        return;
    };
    let next = next_read(l.read.as_ref(), l.reading.as_ref().map(|r| &r.key), &key);
    if next == Next::Running {
        return;
    }
    if let Some(reading) = l.reading.take() {
        reading.cancel.cancel();
    }
    if next == Next::Current {
        return;
    }
    let searcher = if key.query.string.is_empty() {
        None
    } else {
        match key.query.pattern().and_then(|p| Searcher::new(&p)) {
            Ok(searcher) => Some(searcher),
            Err(_) => {
                l.read = Some(key);
                return;
            }
        }
    };
    l.row_version = key.version;
    let Some(searcher) = searcher else {
        l.rows = Rows::none();
        l.read = Some(key);
        return;
    };
    let scope = key.bound.clone().unwrap_or(0..text.len());
    let mut reader = Reader::new(searcher, text, scope);
    l.rows = Rows::none();
    l.read = None;
    if reader.on_core() {
        let deadline = Instant::now() + ON_CORE_TIME;
        // An engine that gives up on the text lists nothing; isearch says why.
        match reader.read(CORE_PIECE, &CancelToken::never(), Some(deadline)) {
            Ok(true) => {
                l.rows = reader.into_rows();
                l.read = Some(key);
                return;
            }
            Err(_) => {
                l.rows = Rows::none();
                l.read = Some(key);
                return;
            }
            Ok(false) => {}
        }
    }
    read_on_pool(cx, reader, key);
}

fn read_on_pool(cx: &mut Cx<'_>, mut reader: Reader, key: ReadKey) {
    let lists = cx.editor().ext.get_or_default::<Lists>();
    lists.reads += 1;
    let number = lists.reads;
    // A newer read or the list's closing cancels it; a quit leaves the list as it is.
    let cancel = CancelToken::detached();
    if let Some(l) = list(cx.editor()) {
        l.rows = reader.snapshot();
    }
    let (send, mut batches) = tokio::sync::mpsc::channel(2);
    let job = cx
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |tok| {
            loop {
                let first = reader.lines.len();
                let done = reader.read_slice(POOL_PIECE, tok)?;
                if done {
                    return Ok::<_, SearchError>(reader.into_rows());
                }
                #[expect(
                    clippy::disallowed_methods,
                    reason = "the CPU worker waits while the core draws earlier matches"
                )]
                if first < reader.lines.len() && send.blocking_send(reader.lines[first..].to_vec()).is_err() {
                    return Err(SearchError::Cancelled);
                }
            }
        });
    if let Some(l) = list(cx.editor()) {
        l.reading = Some(Reading {
            number,
            key: key.clone(),
            cancel,
        });
    }
    cx.spawn(TaskScope::Detached, "lines.read", move |core| {
        Box::pin(async move {
            let drain = async {
                while let Some(batch) = batches.recv().await {
                    let _ = core.update(|cx| {
                        let Some(l) = list(cx.editor())
                            .filter(|l| l.reading.as_ref().is_some_and(|r| r.number == number))
                        else {
                            return;
                        };
                        Arc::make_mut(&mut l.rows.lines).extend(batch);
                        render(cx);
                    });
                }
            };
            let (answer, ()) = futures_util::future::join(job, drain).await;
            let rows = match answer {
                Ok(Ok(rows)) => rows,
                Ok(Err(SearchError::Cancelled)) | Err(_) => return,
                Ok(Err(_)) => Rows::none(),
            };
            // The editor is never borrowed here: the task runs between the loop's turns.
            let _ = core.update(|cx| read_done(cx, number, key, rows));
        })
    });
}

fn read_done(cx: &mut Cx<'_>, number: u64, key: ReadKey, rows: Rows) {
    let Some(l) = list(cx.editor()) else {
        return;
    };
    if l.reading.as_ref().is_none_or(|r| r.number != number) {
        return;
    }
    l.reading = None;
    l.rows = rows;
    l.read = Some(key);
    render(cx);
}

/// The search bound applies to the end of a match too, as in isearch.
struct Reader {
    searcher: Searcher,
    text: Text,
    scope: Range<Pos>,
    from: Pos,
    lines: Vec<u32>,
    /// A match starting on the line break still belongs to this line.
    line_end: Pos,
}

impl Reader {
    fn new(searcher: Searcher, text: Text, scope: Range<Pos>) -> Reader {
        let from = scope.start.min(scope.end);
        Reader {
            searcher,
            text,
            scope,
            from,
            lines: Vec::new(),
            line_end: 0,
        }
    }

    fn whole_lines(&self) -> bool {
        self.searcher.pattern().newline_reach() == Some(0)
    }

    /// A back-reference can take milliseconds per piece.
    fn on_core(&self) -> bool {
        self.whole_lines() && self.searcher.pattern().engine() == Engine::Rust
    }

    /// `false` hands the rest to the CPU pool when time runs out or a line is too long.
    fn read(
        &mut self,
        piece: usize,
        cancel: &CancelToken,
        deadline: Option<Instant>,
    ) -> Result<bool, SearchError> {
        self.read_until(piece, cancel, deadline, deadline.is_some())
    }

    fn read_until(
        &mut self,
        piece: usize,
        cancel: &CancelToken,
        deadline: Option<Instant>,
        defer_long_lines: bool,
    ) -> Result<bool, SearchError> {
        let Reader {
            searcher,
            text,
            scope,
            from,
            lines,
            line_end,
        } = self;
        let (searcher, text, scope): (&Searcher, &Text, &Range<Pos>) = (searcher, text, scope);
        let mut each = |m: Range<Pos>| note_line(text, lines, line_end, &m);
        if searcher.pattern().newline_reach() != Some(0) {
            searcher.for_each_bounded(text, *from..scope.end, cancel, &mut each)?;
            *from = scope.end;
            return Ok(true);
        }
        while *from < scope.end {
            if cancel.is_cancelled() {
                return Err(SearchError::Cancelled);
            }
            let cut = from.saturating_add(piece);
            let to = if cut < scope.end {
                text.line_range(text.line_of(cut).saturating_add(1))
                    .start
                    .min(scope.end)
            } else {
                scope.end
            };
            if defer_long_lines && to - *from > piece.saturating_mul(4) {
                return Ok(false);
            }
            searcher.for_each_bounded(text, *from..to, cancel, &mut each)?;
            *from = to;
            if deadline.is_some_and(|d| Instant::now() >= d) && *from < scope.end {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn read_slice(&mut self, piece: usize, cancel: &CancelToken) -> Result<bool, SearchError> {
        self.read_until(piece, cancel, Some(Instant::now() + POOL_SLICE), false)
    }

    fn snapshot(&self) -> Rows {
        Rows {
            lines: Arc::new(self.lines.clone()),
            text: self.text.clone(),
            searcher: Some(self.searcher.clone()),
            scope: self.scope.clone(),
        }
    }

    fn into_rows(self) -> Rows {
        Rows {
            lines: Arc::new(self.lines),
            text: self.text,
            searcher: Some(self.searcher),
            scope: self.scope,
        }
    }
}

fn note_line(text: &Text, lines: &mut Vec<u32>, line_end: &mut Pos, m: &Range<Pos>) {
    if m.is_empty() || (!lines.is_empty() && m.start <= *line_end) {
        return;
    }
    let line = text.line_of(m.start);
    *line_end = text.line_range(line).end;
    // A match that starts at the LF of a CR LF is on the line of its CR.
    if lines.last() != Some(&line) {
        lines.push(line);
    }
}

fn selected(l: &List) -> Option<usize> {
    let line = l.rows.text.line_of(l.at?);
    l.rows.lines.binary_search(&line).ok()
}

fn scrolled(first: usize, selected: Option<usize>, height: usize, rows: usize) -> usize {
    let first = match selected {
        Some(s) if s < first => s,
        Some(s) if s >= first + height => s + 1 - height,
        _ => first,
    };
    first.min(rows.saturating_sub(height))
}

struct RowFaces {
    number: Option<FaceId>,
    matched: Option<FaceId>,
}

fn canvas_of(
    l: &List,
    selected: Option<usize>,
    (width, height, tab): (usize, usize, usize),
    faces: &RowFaces,
    painted: impl FnOnce(&[Range<Pos>]) -> Vec<(Range<Pos>, FaceId)>,
) -> Canvas {
    let mut canvas = Canvas::new();
    if l.reading.is_some() && l.rows.lines.is_empty() {
        canvas.push("Searching…", faces.number);
        return canvas;
    }
    let digits = l.rows.lines.last().map_or(1, |line| (line + 1).to_string().len());
    let cells = width.saturating_sub(digits + 1);
    let rows: Vec<(usize, u32, Range<Pos>)> = l
        .rows
        .lines
        .iter()
        .enumerate()
        .skip(l.first)
        .take(height)
        .map(|(i, &line)| (i, line, shown(&l.rows.text, line, cells)))
        .collect();
    let shown: Vec<Range<Pos>> = rows.iter().map(|(_, _, range)| range.clone()).collect();
    let colours = painted(&shown);
    for (i, line, range) in rows {
        if i > l.first {
            canvas.newline();
        }
        if Some(i) == selected {
            canvas.mark_current();
        }
        canvas.push(&format!("{:>digits$} ", line + 1), faces.number);
        push_line(
            &mut canvas,
            &l.rows,
            (line, range),
            (cells, tab),
            faces.matched,
            &colours,
        );
    }
    canvas
}

fn inline_of(
    l: &List,
    selected: Option<usize>,
    (room, tab): (usize, usize),
    (faces, marks): (&RowFaces, Marks),
    painted: impl FnOnce(&[Range<Pos>]) -> Vec<(Range<Pos>, FaceId)>,
) -> Canvas {
    let mut canvas = Canvas::new();
    let first = selected.unwrap_or(0);
    if first >= l.rows.lines.len() {
        if l.reading.is_some() {
            canvas.push("Searching…", faces.number);
        }
        return canvas;
    }
    // Reserve the same space for marks and ellipsis as the inline layout.
    let most = room.saturating_sub(marks.kept());
    let text = &l.rows.text;
    let mut items: Vec<(u32, Range<Pos>)> = Vec::new();
    let mut used = 0;
    for &line in &l.rows.lines[first..] {
        let number = (line + 1).to_string().len() + 1;
        let gap = if items.is_empty() {
            marks.rim()
        } else {
            marks.gap()
        };
        let Some(left) = most.checked_sub(used + gap + number).filter(|left| *left > 0) else {
            break;
        };
        let range = shown(text, line, left);
        let source = text.slice(range.clone()).to_cow();
        let indent = source.bytes().take_while(|b| matches!(b, b' ' | b'\t')).count();
        let cells =
            unicode_width::UnicodeWidthStr::width(expand_tabs(&source[indent..], usize::MAX, tab).0.as_str());
        // Only the first item may be clipped. The ellipsis stands for later items.
        if cells > left && !items.is_empty() {
            break;
        }
        items.push((line, range.start + indent..range.end));
        used += gap + number + cells.min(left);
        if cells > left {
            break;
        }
    }
    let shown_ranges: Vec<Range<Pos>> = items.iter().map(|(_, range)| range.clone()).collect();
    let colours = painted(&shown_ranges);
    marks.open(&mut canvas);
    let mut left = most;
    for (k, (line, range)) in items.iter().enumerate() {
        if k > 0 {
            marks.separate(&mut canvas);
        }
        left = left.saturating_sub(if k > 0 { marks.gap() } else { marks.rim() });
        let mut item = Canvas::new();
        let number = format!("{} ", line + 1);
        item.push(&number, faces.number);
        let width = left.saturating_sub(number.len());
        push_line(
            &mut item,
            &l.rows,
            (*line, range.clone()),
            (width, tab),
            faces.matched,
            &colours,
        );
        left = left.saturating_sub(unicode_width::UnicodeWidthStr::width(item.text()));
        let current = Some(first + k) == selected;
        marks.item(
            &mut canvas,
            None,
            item.text(),
            item.faces().iter().cloned(),
            current,
        );
    }
    marks.close(&mut canvas, first + items.len() < l.rows.lines.len());
    canvas
}

/// Bound row reads even when a minified file occupies a single line.
fn shown(text: &Text, line: u32, width: usize) -> Range<Pos> {
    let range = text.line_range(line);
    let end = text.floor_char_boundary(range.end.min(range.start.saturating_add(width.saturating_mul(4))));
    range.start..end
}

fn line_matches(rows: &Rows, line: u32, shown: &Range<Pos>) -> SmallVec<[Range<Pos>; 4]> {
    let mut found = SmallVec::new();
    let Some(searcher) = &rows.searcher else {
        return found;
    };
    let text = &rows.text;
    let from = text.line_range(line).start.max(rows.scope.start);
    if shown.is_empty() || from >= shown.end {
        return found;
    }
    let reach = shown.end.saturating_add(SPANNING_REACH);
    let end = match searcher.pattern().newline_reach() {
        Some(0) => shown.end,
        Some(lines) => text
            .line_range(line.saturating_add(u32::try_from(lines).unwrap_or(u32::MAX)))
            .end
            .min(reach),
        None => reach,
    };
    let end = text.floor_char_boundary(end.min(rows.scope.end).min(text.len()).max(from));
    // If the engine gives up, the row still shows with any matches found so far.
    let _ = searcher.for_each_within(text, from..end, |m| {
        if !m.is_empty() && m.start < shown.end && m.end > shown.start {
            found.push(m);
        }
    });
    found
}

fn push_line(
    canvas: &mut Canvas,
    rows: &Rows,
    (line, shown): (u32, Range<Pos>),
    (width, tab): (usize, usize),
    matched: Option<FaceId>,
    colours: &[(Range<Pos>, FaceId)],
) {
    let text = &rows.text;
    let Some(slice) = text.get_slice(shown.clone()) else {
        return;
    };
    let source = slice.to_cow();
    let (row, at) = expand_tabs(&source, width, tab);
    let place = |r: &Range<Pos>| {
        let start = at[r.start.saturating_sub(shown.start).min(source.len())];
        let end = at[r.end.saturating_sub(shown.start).min(source.len())];
        (start < end).then_some(start..end)
    };
    let painted = colours
        .iter()
        .filter(|(r, _)| r.start < shown.end && r.end > shown.start)
        .filter_map(|(r, face)| Some((place(r)?, *face)));
    let matches = matched.map_or_else(SmallVec::new, |face| {
        line_matches(rows, line, &shown)
            .into_iter()
            .filter_map(|m| Some((place(&m)?, face)))
            .collect::<SmallVec<[(Range<usize>, FaceId); 4]>>()
    });
    canvas.push_styled(&row, painted.chain(matches));
}

/// The byte map includes the end of the line and clamps offsets past the cut to the displayed end.
fn expand_tabs(line: &str, width: usize, tab: usize) -> (String, Vec<usize>) {
    let tab = tab.max(1);
    let mut shown = String::with_capacity(line.len().min(width.saturating_mul(4)));
    let mut at = Vec::with_capacity(line.len() + 1);
    let mut cells = 0;
    for (i, c) in line.char_indices() {
        at.resize(i + 1, shown.len());
        if c == '\t' {
            let spaces = (tab - cells % tab).min(width - cells);
            shown.extend(std::iter::repeat_n(' ', spaces));
            cells += spaces;
        } else {
            cells += crate::presenter::render::cell_width(c);
            if cells > width {
                break;
            }
            shown.push(c);
        }
    }
    at.resize(line.len() + 1, shown.len());
    (shown, at)
}

/// Recreate the preview pane along with the rows after a nested prompt closes.
pub(crate) fn resume(cx: &mut Cx<'_>, prompt: PromptId) -> bool {
    if !list(cx.editor()).is_some_and(|l| l.prompt == prompt && l.layout == Layout::Float) {
        return false;
    }
    render(cx);
    true
}

fn render(cx: &mut Cx<'_>) {
    let Some(frame) = list(cx.editor()).map(|l| l.frame) else {
        return;
    };
    let room = Room::of(cx, frame);
    let Some(l) = list(cx.editor()) else {
        return;
    };
    l.room = Some(room);
    match l.layout {
        Layout::Inline => render_inline(cx),
        Layout::Float => render_card(cx),
        Layout::List | Layout::Picker => render_list(cx),
    }
}

pub(crate) fn relayout(cx: &mut Cx<'_>) {
    let Some((frame, room)) = list(cx.editor()).map(|l| (l.frame, l.room)) else {
        return;
    };
    if Room::changed(room, cx, frame) {
        render(cx);
    }
}

fn row_faces(ed: &Editor) -> RowFaces {
    RowFaces {
        number: ed.reg.faces.id(NUMBER_FACE),
        matched: ed.reg.faces.id(MATCH_FACE),
    }
}

fn tab_width(ed: &Editor) -> usize {
    let Some(l) = ed.ext.get::<Lists>().and_then(|lists| lists.list.as_ref()) else {
        return 1;
    };
    usize::try_from(opt(ed, TAB_WIDTH, l.buffer, l.window)).unwrap_or(1)
}

/// Syntax colours apply only to rows from the version that is still in the buffer.
fn colours(ed: &Editor, l: &List, shown: &[Range<Pos>]) -> Vec<(Range<Pos>, FaceId)> {
    let fresh = ed
        .buffers
        .get(l.buffer)
        .is_some_and(|b| b.version() == l.row_version);
    if fresh {
        ned_core::syntax::decorator::faces_over(ed, l.buffer, shown)
    } else {
        Vec::new()
    }
}

/// Returns the frame, prompt view and whether rows run bottom up.
pub(crate) fn wheel_target(ed: &Editor, view: ViewId) -> Option<(FrameId, ViewId, bool)> {
    let l = ed.ext.get::<Lists>()?.list.as_ref()?;
    let shows = match l.layout {
        Layout::Float => text_card::card_in(ed, view) == Some(l.prompt),
        Layout::List | Layout::Picker => {
            view == l.prompt_view || l.shown.as_ref().and_then(ListShown::view) == Some(view)
        }
        Layout::Inline => false,
    };
    let bottom_up = l.layout == Layout::List && session::lists_bottom_up(ed);
    shows.then_some((l.frame, l.prompt_view, bottom_up))
}

fn render_inline(cx: &mut Cx<'_>) {
    let Some((frame, prompt_view)) = list(cx.editor()).map(|l| (l.frame, l.prompt_view)) else {
        return;
    };
    let room = inline::room(cx, frame, prompt_view);
    let ed = &*cx.editor();
    let (faces, tab) = (row_faces(ed), tab_width(ed));
    let shared = Faces::of(ed);
    let Some(l) = ed.ext.get::<Lists>().and_then(|lists| lists.list.as_ref()) else {
        return;
    };
    let marks = Marks::of(&shared);
    let canvas = inline_of(l, selected(l), (room, tab), (&faces, marks), |shown| {
        colours(ed, l, shown)
    });
    let shown = (!canvas.text().is_empty()).then_some(&canvas);
    inline::show_after(cx.editor(), prompt_view, shown);
}

/// An empty list needs no preview pane, which would cover the prompt line.
fn render_card(cx: &mut Cx<'_>) {
    let Some((prompt, listed)) = list(cx.editor()).map(|l| (l.prompt, !l.rows.lines.is_empty())) else {
        return;
    };
    let place = if listed {
        session::command_previews(cx.editor(), COMMAND)
    } else {
        PreviewAt::Off
    };
    let Some((width, height, pane)) = text_card::rows_room(cx, prompt, place) else {
        return;
    };
    let old = list(cx.editor()).and_then(|l| std::mem::replace(&mut l.pane, pane));
    if old != pane {
        if let Some(old) = old {
            preview::detach(cx, old);
        }
        if let Some(pane) = pane {
            preview::attach(cx, pane);
        }
    }
    let ed = cx.editor();
    let (faces, tab) = (row_faces(ed), tab_width(ed));
    let Some(l) = list(ed) else {
        return;
    };
    let chosen = selected(l);
    l.first = scrolled(l.first, chosen, height, l.rows.lines.len());
    let ed = &*ed;
    let Some(l) = ed.ext.get::<Lists>().and_then(|lists| lists.list.as_ref()) else {
        return;
    };
    let rows = (!l.rows.lines.is_empty() || l.reading.is_some()).then(|| {
        canvas_of(l, chosen, (width, height, tab), &faces, |shown| {
            colours(ed, l, shown)
        })
    });
    let shown = l.pane.zip(l.at).map(|(pane, at)| (pane, l.buffer, at));
    text_card::show_rows(cx, prompt, rows);
    if let Some((pane, buffer, at)) = shown {
        preview::show_at(cx, pane, buffer, at);
    }
}

fn render_list(cx: &mut Cx<'_>) {
    let Some((frame, prompt_view)) = list(cx.editor()).map(|l| (l.frame, l.prompt_view)) else {
        return;
    };
    let mut shown = list(cx.editor())
        .and_then(|l| l.shown.take())
        .unwrap_or_else(|| ListShown::named(frame, prompt_view, BUFFER));
    let fit = shown.fit(cx);
    let (width, height) = (fit.width, fit.height);
    let ed = cx.editor();
    let (faces, tab) = (row_faces(ed), tab_width(ed));
    let selected_row = list(ed).map(|l| {
        let chosen = selected(l);
        l.first = scrolled(l.first, chosen, height, l.rows.lines.len());
        chosen
    });
    let ed = &*ed;
    let canvas = selected_row.and_then(|chosen| {
        let l = ed.ext.get::<Lists>().and_then(|lists| lists.list.as_ref())?;
        Some(canvas_of(l, chosen, (width, height, tab), &faces, |shown| {
            colours(ed, l, shown)
        }))
    });
    let Some(canvas) = canvas else {
        shown.close(cx.editor());
        return;
    };
    shown.show(cx, canvas, fit);
    match list(cx.editor()) {
        Some(l) => l.shown = Some(shown),
        None => shown.close(cx.editor()),
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::subscribe(reg, EventKind::Feature(Arc::from(EVENT)), heard);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(string: &str, regexp: bool) -> Query {
        Query {
            string: string.to_owned(),
            regexp,
            case: CaseMode::Smart,
            lax: true,
            syntax: Syntax::Python,
        }
    }

    fn reader(q: &Query, text: &Text, scope: Range<Pos>) -> Reader {
        Reader::new(Searcher::new(&q.pattern().unwrap()).unwrap(), text.clone(), scope)
    }

    #[test]
    fn multiline_highlights_only_collect_visible_matches() {
        let text = Text::from("x ".repeat(10_000).as_str());
        let rows = reader(&query(r"\s+", true), &text, 0..text.len()).into_rows();
        assert_eq!(line_matches(&rows, 0, &(0..4)).as_slice(), &[1..2, 3..4]);
    }

    #[test]
    fn a_read_out_of_time_goes_on_where_it_stopped() {
        let text = Text::from("e e e\nnix\ne\n".repeat(4_000).as_str());
        let q = query("e", false);
        let mut whole = reader(&q, &text, 0..text.len());
        assert!(whole.read(POOL_PIECE, &CancelToken::never(), None).unwrap());
        let mut halted = reader(&q, &text, 0..text.len());
        assert!(halted.on_core());
        let past = Instant::now();
        assert!(
            !halted
                .read(CORE_PIECE, &CancelToken::never(), Some(past))
                .unwrap(),
            "one piece, then the deadline stops it"
        );
        let first = halted.snapshot();
        assert!(!first.lines.is_empty() && first.lines.len() < whole.lines.len());
        assert_eq!(first.lines.as_slice(), &whole.lines[..first.lines.len()]);
        assert!(halted.read(POOL_PIECE, &CancelToken::never(), None).unwrap());
        assert_eq!(halted.lines, whole.lines, "the pool reads on from the same place");
        assert_eq!(whole.lines.len(), 8_000);
        assert!(
            !reader(&query("(e)\\1", true), &text, 0..text.len()).on_core(),
            "the backtracking engine reads on the pool"
        );
        assert!(!reader(&query("e\\n", true), &text, 0..text.len()).on_core());
    }

    fn list_of(text: &Text, string: &str) -> List {
        let q = query(string, false);
        let mut reader = reader(&q, text, 0..text.len());
        assert!(reader.read(POOL_PIECE, &CancelToken::never(), None).unwrap());
        List {
            prompt: PromptId::default(),
            frame: FrameId::default(),
            prompt_view: ViewId::default(),
            window: ViewId::default(),
            buffer: BufferId::default(),
            query: q,
            bound: None,
            at: None,
            rows: reader.into_rows(),
            row_version: Version::ZERO,
            read: None,
            reading: None,
            first: 0,
            shown: None,
            layout: Layout::List,
            pane: None,
            room: None,
        }
    }

    #[test]
    fn an_invalid_expression_keeps_the_version_of_the_displayed_rows() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.type_text("let foo");
        let original = h.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().expect("frame")).expect("view");
            let buffer = ed.views[view].buffer;
            let mut initial = list_of(&Text::from("let foo"), "foo");
            initial.buffer = buffer;
            ed.ext.get_or_default::<Lists>().list = Some(initial);
            read(cx);
            list(cx.editor()).expect("first result").row_version
        });
        h.type_text(" edited");
        h.update(|cx| {
            list(cx.editor()).expect("search").query = query("[", true);
            read(cx);
            let current = list(cx.editor()).expect("retained rows");
            assert_eq!(current.row_version, original);
            assert_ne!(current.read.as_ref().expect("handled").version, original);
        });
    }
}
