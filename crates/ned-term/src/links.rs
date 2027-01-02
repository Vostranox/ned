// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Open terminal links and turn diagnostics into navigable buffer items.
//! Track each diagnostic's first cell so a reflow can change its range without losing its key.

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use futures_util::future::{FutureExt, LocalBoxFuture};
use ned_base::cpu_pool::Prio;
use ned_base::{BufferId, CancelToken, ColumnUnit, ItemKey, Pos, ViewId};
use ned_core::command::StaticPlace;
use ned_core::command::args::Args;
use ned_core::command::invocation::Invocation;
use ned_core::diagnostics::store::Severity;
use ned_core::event::kinds::EventKind;
use ned_core::link::{self, Destination, Writer};
use ned_core::list::target::{self, visit_item};
use ned_core::list::{FileRef, Item, ItemIndex, ItemKind, LocPos, Target, Visit};
use ned_core::option::store::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::{TaskHandle, TaskScope};
use ned_core::value::{Handle, Value};
use ned_core::{AsyncCx, Buffer, CmdError, CmdResult, CommandDef, Cx, Editor, Handler};
use ned_platform::path::{Style, is_absolute_in, share_server_in};
use ned_search::locus::{self, Locus, LocusParser, RuleSet, columns};
use ned_text::Text;
use ned_vt::{GridRefId, Screen, ScreenPoint, ShellCommand, TerminalBackend};
use regex::Regex;
use smallvec::SmallVec;
use tokio::sync::oneshot;

use crate::copy;
use crate::manager::{self, TermListener};
use crate::record::TermEvent;
use crate::text::{self, LINKED, TermText, WRAPPED, Want, clamp_row, on_terminals};

ned_core::declare_options! {
    /// The program that opens a URL found in a terminal, with its arguments, split as a shell splits a
    /// line (quotes keep a path with spaces whole); it gets the URL after them and runs detached. The
    /// default is the system's opener: `xdg-open`, `open` on macOS and `explorer` on Windows, where that
    /// setting alone opens the URL with the program Windows associates with it.
    pub URL_OPENER: Arc<str> = "terminal.url_opener", default Arc::from(ned_platform::url_opener()), scopes GLOBAL;
}

pub const SCAN_INTERVAL: Duration = Duration::from_millis(250);

pub const SCAN_ROWS: u32 = 2048;

/// Read above the batch to include multiline headers such as rustc's line before ` --> `.
pub const CONTEXT_ROWS: u32 = 8;

/// Every tracked message costs the engine work on each reflow.
pub const MAX_ITEMS: usize = 2_000;

const FIRST_COLUMN: u32 = 1;

/// URLs as printed (herdr's bounded word rules).
static URL: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"\b(?:https?|ftp|file)://[^\s<>"'`]+"#).ok());

/// Require a path separator or dot and a letter to exclude timestamps like `12:30:05`.
static PATH_LINE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    // Route segments can include brackets. A colon inside the pair wraps the location instead.
    let inner = r"[^\s:()\[\]]*";
    let part = format!(r#"(?:[^\s:"'<>()\[\]{{}},;|`=]|\[{inner}\]|\[\[{inner}\]\]|\({inner}\))"#);
    Regex::new(&format!(
        r"((?:[A-Za-z]:)?{part}*[/.\\]{part}*):([0-9]+)(?::([0-9]+))?"
    ))
    .ok()
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Link {
    /// A file at a 1-based line and a 0-based column in `unit`.
    File {
        path: PathBuf,
        line: u32,
        col: u32,
        unit: ColumnUnit,
    },
    Url(Arc<str>),
}

impl Link {
    fn resolve_in(&mut self, dir: &Path, host: Option<&str>) -> Option<PathBuf> {
        let Link::File { path, .. } = self else {
            return None;
        };
        if let Some(prefix) = host
            && ned_platform::path::is_posix_absolute(path)
        {
            *path = ned_platform::remote::names::remote_name(prefix, path);
            return None;
        }
        if ned_platform::fs::ssh::is_absolute(path) {
            return None;
        }
        let resolved = dir.join(&*path);
        Some(std::mem::replace(path, resolved))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub link: Link,
    /// OSC 8 ranges cover only the character at the cell.
    pub range: Range<Pos>,
    fallback: Fallbacks,
}

type Fallbacks = SmallVec<[Fallback; 1]>;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Fallback {
    /// The printed name for lookup in the terminal directory and project root.
    name: PathBuf,
    /// If a diagnostic took priority, keep the token resolved in its command's directory too.
    command_path: Option<PathBuf>,
}

impl Fallback {
    fn relative(name: PathBuf) -> Self {
        Self {
            name,
            command_path: None,
        }
    }

    fn of(item: &Item) -> Option<&Fallbacks> {
        item.payload.as_ref()?.downcast_ref()
    }
}

/// Restore spaces trimmed at soft wraps so separate words cannot turn into one path.
struct Joined {
    text: String,
    /// Per row, the byte offset in `text`, the line start in the buffer and the byte length before padding.
    rows: Vec<(usize, Pos, usize)>,
}

impl Joined {
    fn of(base: &Text, lines: Range<u32>, facts: &[u8], cols: u32) -> Joined {
        let mut text = String::new();
        let mut rows = Vec::new();
        for (line, &facts) in lines.zip(facts) {
            let range = base.line_range(line);
            rows.push((text.len(), range.start, range.len()));
            text.push_str(&base.slice(range.clone()).to_cow());
            match text::wrapped_blanks(base, range, facts, cols) {
                Some(blanks) => text.extend(std::iter::repeat_n(' ', blanks as usize)),
                None => text.push('\n'),
            }
        }
        Joined { text, rows }
    }

    /// Padding has no buffer bytes, so it maps to the end of its row.
    fn position(&self, at: usize) -> Pos {
        let i = self
            .rows
            .partition_point(|(start, _, _)| *start <= at)
            .saturating_sub(1);
        self.rows
            .get(i)
            .map_or(0, |(start, line, len)| line + (at - start).min(*len))
    }

    fn offset(&self, pos: Pos) -> Option<usize> {
        let i = self
            .rows
            .partition_point(|(_, line, _)| *line <= pos)
            .checked_sub(1)?;
        let (start, line, len) = self.rows.get(i)?;
        Some(start + (pos - line).min(*len))
    }

    fn range(&self, range: &Range<usize>) -> Range<Pos> {
        self.position(range.start)..self.position(range.end)
    }
}

/// Start with nearby rows and extend the read if the token crosses either edge.
const FIRST_RADIUS: u32 = 64;

fn link_window(line: u32, radius: u32) -> Range<u32> {
    line.saturating_sub(radius)..line.saturating_add(radius).saturating_add(1)
}

/// Reflow can leave the text in place while its new wrap flags are still unknown.
fn joined_line(text: &TermText, base: &Text, line: u32, radius: u32) -> Option<(Joined, bool)> {
    let window = link_window(line, radius);
    let at = (line - window.start) as usize;
    let read = text.rows_read(base, window.clone())?;
    let mut first = at;
    let mut last = at;
    while first > 0 && read.facts.get(first - 1)? & WRAPPED != 0 {
        first -= 1;
    }
    read.facts.get(at)?;
    while last + 1 < read.facts.len() && read.facts[last] & WRAPPED != 0 {
        last += 1;
    }
    let lines = window.start + first as u32..window.start + last as u32 + 1;
    let facts = &read.facts[first..=last];
    let joined = Joined::of(base, lines, facts, read.cols);
    Some((joined, facts.iter().any(|f| f & LINKED != 0)))
}

fn resolve(dir: &Path, relative_to: Option<&str>, file: &Path) -> PathBuf {
    if file.is_absolute() {
        return file.to_path_buf();
    }
    match relative_to {
        Some(base) if Path::new(base).is_absolute() => Path::new(base).join(file),
        Some(base) => dir.join(base).join(file),
        None => dir.join(file),
    }
}

fn locus_link(rules: &RuleSet, dir: &Path, locus: &Locus) -> Option<Link> {
    let file = locus.file.as_deref()?;
    let unit = rules
        .get(locus.rule)
        .map_or(columns::DISPLAY8, |r| columns::unit(r, None));
    Some(Link::File {
        path: resolve(dir, locus.dir.as_deref(), Path::new(file)),
        line: locus.line.unwrap_or(1),
        col: locus.col.map_or(0, |c| c.saturating_sub(FIRST_COLUMN)),
        unit,
    })
}

/// Prefer a matching diagnostic for its column unit. A file name can contain spaces,
/// but keep the shorter token in case the diagnostic included words before the name.
fn link_in<'a>(
    line: &'a str,
    at: usize,
    uri: Option<&str>,
    dir: &Path,
    writer: &Writer,
) -> Option<(Link, Range<usize>, Option<&'a str>)> {
    if let Some(uri) = uri {
        let len = line.get(at..)?.chars().next()?.len_utf8();
        return Some((uri_link(uri, dir, writer), at..at + len, None));
    }
    let around = |re: &Regex| re.find_iter(line).find(|m| m.start() <= at && at < m.end());
    if let Some(m) = URL.as_ref().and_then(around) {
        let url = trim_url(m.as_str());
        let range = m.start()..m.start() + url.len();
        return range
            .contains(&at)
            .then(|| (uri_link(url, dir, writer), range, None));
    }
    let token = path_line(line, at, dir);
    let rules = RuleSet::builtin();
    let settled = LocusParser::parse(Arc::clone(&rules), line);
    let locus = settled
        .loci
        .iter()
        .filter(|l| l.span.start <= at && at < l.span.end.max(l.span.start + 1))
        .find_map(|l| Some((l, locus_link(&rules, dir, l)?)));
    match (locus, token) {
        (Some((l, mut link)), Some((short, file, span))) => {
            if let Some(f) = &l.spans.file
                && let Some(full) = line.get(f.clone())
                && f.end == span.start + file.len()
            {
                // A diagnostic can swallow prose before a link and leave its column
                // in the message ("I changed x.c:3:3 to ..."). Keep the full name
                // in case it contains spaces. For a bare path, digits followed by
                // whitespace could instead start a grep result.
                let prefixed = f.start < span.start && full.contains(char::is_whitespace);
                let after = &line[span.end..];
                if l.col.is_none()
                    && (after.trim().is_empty()
                        || after.starts_with([':', ')', ']'])
                        || after.starts_with(" - ")
                        || (prefixed && after.starts_with(char::is_whitespace)))
                    && let Link::File { line, col, .. } = &short
                    && l.line == Some(*line)
                    && let Link::File { col: dest, .. } = &mut link
                {
                    *dest = *col;
                }
                // Ant strips a task label even without a space. A separator after
                // the bracket instead makes it a route component, as in [id]/page.ts.
                let labeled = !full.starts_with(['/', '\\'])
                    && file
                        .strip_suffix(full)
                        .is_some_and(|prefix| prefix.starts_with('[') && prefix.ends_with(']'));
                if full == file || labeled {
                    return Some((link, l.span.clone(), None));
                }
                if prefixed
                    && !is_absolute_in(file, Style::Windows)
                    && !Path::new(file).has_root()
                    // A source comment such as "// src/a.c:3:" names no server.
                    && share_server_in(full, Style::Windows)
                        .is_none_or(|server| !server.is_empty() && !server.contains(char::is_whitespace))
                {
                    return Some((link, l.span.clone(), Some(file)));
                }
            }
            Some((short, span, None))
        }
        (None, Some((link, _, span))) => Some((link, span, None)),
        (Some((l, link)), None) => Some((link, l.span.clone(), None)),
        (None, None) => None,
    }
}

fn path_line<'a>(line: &'a str, at: usize, dir: &Path) -> Option<(Link, &'a str, Range<usize>)> {
    let caps = PATH_LINE
        .as_ref()?
        .captures_iter(line)
        .find(|c| c.get(0).is_some_and(|m| m.start() <= at && at < m.end()))?;
    let whole = caps.get(0)?;
    let file = caps.get(1)?.as_str();
    if !file.chars().any(char::is_alphabetic) {
        return None;
    }
    let number = |i: usize| caps.get(i).and_then(|m| m.as_str().parse::<u32>().ok());
    let link = Link::File {
        path: resolve(dir, None, Path::new(file)),
        line: number(2).unwrap_or(1),
        col: number(3).map_or(0, |c| c.saturating_sub(FIRST_COLUMN)),
        unit: columns::DISPLAY8,
    };
    Some((link, file, whole.range()))
}

fn trim_url(url: &str) -> &str {
    let mut url = url.trim_end_matches(['.', ',', ';', ':', '!', '?', '\'', '"']);
    for (open, close) in [('(', ')'), ('[', ']'), ('{', '}')] {
        while url.ends_with(close) && url.matches(open).count() < url.matches(close).count() {
            url = &url[..url.len() - 1];
        }
    }
    url
}

fn uri_link(uri: &str, dir: &Path, writer: &Writer) -> Link {
    match writer.destination(uri) {
        Destination::File(path) => Link::File {
            path: resolve(dir, None, &path),
            line: 1,
            col: 0,
            unit: columns::DISPLAY8,
        },
        _ => Link::Url(Arc::from(uri)),
    }
}

/// A `file:` URI can name this host explicitly. Look up its name off the core.
fn learn_host(cx: &mut Cx<'_>) {
    if ned_platform::host_name_read().is_none() {
        cx.spawn(TaskScope::Detached, "terminal.host", |core| {
            Box::pin(async move {
                let _known = Writer::learn(&core, Path::new("")).await;
            })
        });
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum LinkAt {
    Point(ViewId),
    Cell(ViewId, ScreenPoint, text::RowLayout),
}

/// Read point after refreshing rows because the refresh can move it.
fn prepare_link(cx: &mut Cx<'_>, b: BufferId, at: LinkAt) -> Option<(Arc<TermText>, Want)> {
    cx.editor().flush(b);
    let text = text::current(cx.editor(), b)?;
    let want = match at {
        LinkAt::Point(view) => {
            let head = cx
                .editor()
                .views
                .get(view)
                .filter(|v| v.buffer == b)?
                .sels
                .primary()
                .head;
            let line = cx.editor().buffers.get(b)?.text().line_of(head);
            Want::Lines(link_window(line, FIRST_RADIUS))
        }
        LinkAt::Cell(view, cell, _) => {
            cx.editor().views.get(view).filter(|v| v.buffer == b)?;
            Want::Rows(link_window(cell.row, FIRST_RADIUS))
        }
    };
    Some((text, want))
}

/// Wait for the requested rows before creating the temporary visit item. A changed grid invalidates
/// the pointer coordinates, and a switched view no longer owns the keyboard request.
pub(crate) async fn opening(core: &AsyncCx, b: BufferId, at: LinkAt) -> Result<Option<Opening>, CmdError> {
    let Some((text, mut rows, layout, point)) = core.update(|cx| {
        let (text, want) = prepare_link(cx, b, at)?;
        let layout = text.row_layout();
        if let LinkAt::Cell(_, _, clicked) = at
            && clicked != layout
        {
            return None;
        }
        let read = text::refresh(cx, b, &want, text::CHUNK);
        let base = text::flushed_buffer(cx.editor(), b)?.text();
        let rows = (!read).then(|| text.wanted(base, &want));
        let point = match at {
            LinkAt::Point(view) => crate::osc133::head_cell(cx.editor(), b, view),
            _ => None,
        };
        Some((text, rows, layout, point))
    })?
    else {
        return Ok(None);
    };
    let mut radius = FIRST_RADIUS;
    loop {
        if let Some(rows) = rows.take() {
            text::read_off_core(core, b, &text, vec![rows]).await?;
        }
        let result = core.update(|cx| {
            if manager::buffer_of(cx.editor(), text.shared()) != Some(b) || text.row_layout() != layout {
                return None;
            }
            if let (LinkAt::Point(view), Some(expected)) = (at, point)
                && crate::osc133::head_cell(cx.editor(), b, view) != Some(expected)
            {
                return None;
            }
            link_at(cx, b, at, &text, radius)
        })?;
        match result {
            Some(Lookup::More(next)) => {
                radius = radius.saturating_mul(2);
                rows = Some(next);
            }
            Some(Lookup::Open(opening)) => return Ok(Some(opening)),
            None => return Ok(None),
        }
    }
}

enum Lookup {
    More(Range<u64>),
    Open(Opening),
}

/// Only the scan sees make's directory changes. Check the printed name and line because
/// the item can still describe older output, and ItemIndex::at also returns items ending at point.
fn scanned_path<'a>(items: &'a ItemIndex, at: Pos, name: &Path, line: u32) -> Option<&'a Path> {
    let name = name.strip_prefix(".").unwrap_or(name);
    if name.as_os_str().is_empty() || name.has_root() {
        return None;
    }
    let key = items.at(at)?;
    let Target::Location {
        file: FileRef::Path(path),
        at: LocPos::LineCol { line: scanned, .. },
        ..
    } = items.get(key)?.target.as_ref()?
    else {
        return None;
    };
    (items.range(key)?.contains(&at) && *scanned == line && path.ends_with(name)).then_some(path.as_path())
}

fn command_dir(start: &Path, fallback: &Path, command: &ShellCommand) -> PathBuf {
    let reported = command
        .cwd
        .as_deref()
        .and_then(|raw| crate::pty_handler::reported_directory(start, raw));
    let dir = reported.as_deref().unwrap_or(fallback);
    ned_core::shell::output::terminal_dir(command.line.as_deref().unwrap_or_default(), dir)
}

fn link_at(cx: &mut Cx<'_>, b: BufferId, at: LinkAt, text: &TermText, radius: u32) -> Option<Lookup> {
    let ed = cx.editor();
    let buffer = text::flushed_buffer(ed, b)?;
    let (base, dir) = (buffer.text().clone(), buffer.dir.clone());
    let start = manager::start_dir(ed, b);
    let at = match at {
        LinkAt::Point(view) => ed.views.get(view).filter(|v| v.buffer == b)?.sels.primary().head,
        LinkAt::Cell(view, cell, _) => {
            ed.views.get(view).filter(|v| v.buffer == b)?;
            text.with_engine(&base, |_, place| copy::position(&base, &place?, cell))?
        }
    }
    .min(base.len());
    let line = base.line_of(at);
    let (joined, linked) = joined_line(text, &base, line, radius)?;
    let offset = joined.offset(at)?;
    let uri = linked.then(|| hyperlink(text, &base, at)).flatten();
    if uri.is_none() {
        let window = link_window(line, radius);
        let left = window.start > 0
            && joined.position(0) == base.line_range(window.start).start
            && !joined.text.get(..offset)?.contains(char::is_whitespace);
        let right =
            window.end < base.line_count() && !joined.text.get(offset..)?.contains(char::is_whitespace);
        if left || right {
            let more = Want::Lines(link_window(line, radius.saturating_mul(2)));
            return Some(Lookup::More(text.wanted(&base, &more)));
        }
    }
    let command = text.with_engine(&base, |vt, place| {
        let row = place?.row(base.line_of(at))?;
        let mut block = vt.command_block(Some(ScreenPoint { row, col: 0 }))?;
        if row < block.output.start.row {
            block.command.line = None;
        }
        Some(block.command)
    });
    let dir = command
        .map(|command| command_dir(&start, &dir, &command))
        .unwrap_or(dir);
    let writer = Writer::of(&start);
    let (mut link, bytes, token) = link_in(&joined.text, offset, uri.as_deref(), Path::new(""), &writer)?;
    let printed_path = link.resolve_in(&dir, crate::remote::host_prefix(&start).as_deref());
    let mut fallback = Fallbacks::new();
    if let Some(name) = printed_path {
        let mut relative = Fallback::relative(name);
        if uri.is_none()
            && let Link::File { path, line, .. } = &mut link
            && let Some(scanned) = scanned_path(&ed.buffers.get(b)?.items, at, &relative.name, *line)
            && scanned != path.as_path()
        {
            relative.command_path = Some(std::mem::replace(path, scanned.to_owned()));
        }
        fallback.push(relative);
    }
    if let Some(name) = token {
        fallback.push(Fallback {
            name: name.into(),
            command_path: Some(dir.join(name)),
        });
    }
    let found = Found {
        link,
        fallback,
        range: joined.range(&bytes),
    };
    Opening::of(cx, b, found).map(Lookup::Open)
}

fn hyperlink(text: &TermText, base: &Text, at: Pos) -> Option<String> {
    text.with_engine(base, |vt, place| {
        let place = place?;
        let cell = copy::cell(base, &place, at, vt.size().cols)?;
        let mut uri = String::new();
        vt.hyperlink_at(cell, &mut uri).ok()?.then_some(uri)
    })
}

/// Create a temporary item before the next core turn can move the range.
/// The visit owns the item, so scans must leave it alone.
pub(crate) enum Opening {
    Item(ItemKey),
    Url(Arc<str>),
}

impl Opening {
    pub(crate) fn of(cx: &mut Cx<'_>, b: BufferId, found: Found) -> Option<Opening> {
        match found.link {
            Link::File {
                path,
                line,
                col,
                unit,
            } => {
                let buffer = cx.editor().buffers.get_mut(b)?;
                let mut item = file_item(path, line, col, unit, Severity::Info);
                if !found.fallback.is_empty() {
                    item = item.with_payload(Arc::new(found.fallback));
                }
                Some(Opening::Item(buffer.items.insert(found.range, item)))
            }
            Link::Url(url) => Some(Opening::Url(url)),
        }
    }

    pub(crate) async fn run(self, core: &AsyncCx, b: BufferId, how: Visit) -> CmdResult {
        match self {
            Opening::Item(key) => {
                let visited = visit_item(core, b, key, how).await;
                core.update(|cx| {
                    if let Some(buffer) = cx.editor().buffers.get_mut(b) {
                        buffer.items.remove(key);
                    }
                })?;
                visited
            }
            Opening::Url(url) => open_url(core, b, &url).await,
        }
    }
}

pub async fn open(core: &AsyncCx, b: BufferId, found: Found, how: Visit) -> CmdResult {
    let opening = core
        .update(|cx| Opening::of(cx, b, found))?
        .ok_or_else(manager::not_terminal)?;
    opening.run(core, b, how).await
}

fn file_item(path: PathBuf, line: u32, col: u32, unit: ColumnUnit, severity: Severity) -> Item {
    Item::new(ItemKind::Message { severity }).with_target(Target::Location {
        file: FileRef::Path(path),
        at: LocPos::LineCol { line, col, unit },
        end: None,
    })
}

/// Detach the opener so a browser it launches can outlive the editor.
async fn open_url(core: &AsyncCx, b: BufferId, url: &str) -> CmdResult {
    let (program, dir, writer) = core.read(|r| {
        let ed = r.editor();
        let program = opt(ed, URL_OPENER, b, ViewId::default());
        let writer = Writer::of(&manager::start_dir(ed, b));
        (program, crate::api::dir_of(ed, b), writer)
    })?;
    let words = ned_core::shell::words("terminal.url_opener", &program)?;
    if words.is_empty() {
        return Err(CmdError::user("terminal.url_opener is empty"));
    }
    link::open_address(core, &writer, &words, url, dir, "terminal").await
}

async fn open_at_point(core: AsyncCx, inv: Invocation, how: Visit) -> CmdResult {
    let opening = opening(&core, inv.buffer, LinkAt::Point(inv.view)).await?;
    let opening = opening.ok_or_else(|| CmdError::user("No link here"))?;
    opening.run(&core, inv.buffer, how).await
}

fn open_here(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(open_at_point(core, inv, Visit::Here))
}

fn open_other(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(open_at_point(core, inv, Visit::Other))
}

fn open_preview(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(open_at_point(core, inv, Visit::Preview))
}

#[derive(Default)]
struct Scans(HashMap<BufferId, Scan>);

#[derive(Default)]
struct Scan {
    last: Option<Instant>,
    task: Option<TaskHandle>,
    /// Output came while one ran, or it left rows: another follows it.
    again: bool,
    /// Engine and row epoch in which the items were last placed.
    owner: Option<(Arc<TermText>, u64)>,
    /// The row the next batch resumes from, before adding context.
    mark: Option<GridRefId>,
    /// Where the scan under way leaves the mark, once its messages are kept.
    next: Option<GridRefId>,
    /// `Planner::tail` scans backwards and stops early, so keep items in position order.
    items: Vec<Made>,
}

#[derive(Clone, Debug)]
struct Made {
    key: ItemKey,
    link: Link,
    cell: GridRefId,
    screen: Screen,
    rows: u32,
    /// The grid's width when its rows were counted: a reflow to a narrower grid may wrap them into more.
    cols: u16,
}

fn scan_of(ed: &mut Editor, b: BufferId) -> Option<&mut Scan> {
    ed.ext.get_mut::<Scans>()?.0.get_mut(&b)
}

struct Starting(oneshot::Receiver<()>);

/// Holds a hidden terminal's first diagnostic scan until the caller drops the sender.
/// This keeps compiling the diagnostic rules out of the way of an agent's first prompt.
pub fn defer_scans(ed: &mut Editor, b: BufferId) -> Option<oneshot::Sender<()>> {
    if manager::entry(ed, b)?.shared.visible() {
        return None;
    }
    let (resume, wait) = oneshot::channel();
    ed.buffers.get_mut(b)?.ext.insert(Starting(wait));
    Some(resume)
}

fn output(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let Some(scan) = scan_of(ed, b) else {
        return;
    };
    if scan.task.is_some() {
        scan.again = true;
        return;
    }
    let starting = ed.buffers.get_mut(b).and_then(|buf| buf.ext.remove::<Starting>());
    let task = cx.spawn(TaskScope::Detached, "terminal.scan", move |core| {
        Box::pin(async move {
            if let Some(Starting(wait)) = starting {
                let _ = wait.await;
            }
            scans(&core, b).await;
        })
    });
    if let Some(scan) = scan_of(cx.editor(), b) {
        scan.task = Some(task);
    }
}

/// Stop the task before it can apply a pending read or consume another program's output.
fn end_scan(ed: &mut Editor, b: BufferId) {
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.remove::<Starting>();
    }
    if let Some(scan) = scan_of(ed, b) {
        if let Some(task) = scan.task.take() {
            task.cancel();
        }
        scan.again = false;
        scan.last = None;
    }
}

async fn scans(core: &AsyncCx, b: BufferId) {
    loop {
        let now = core.services().clock.now();
        let due = core
            .read(|r| r.editor().ext.get::<Scans>()?.0.get(&b)?.last)
            .ok()
            .flatten()
            .map_or(now, |last| last + SCAN_INTERVAL);
        if due > now {
            core.sleep_until(due).await;
        }
        let scanned = run_scan(core, b).await;
        let again = core.update(|cx| {
            let scan = scan_of(cx.editor(), b)?;
            let again = scanned
                .as_ref()
                .is_ok_and(|kept| std::mem::take(&mut scan.again) || !kept);
            if !again {
                scan.task = None;
            }
            Some(again)
        });
        if again.ok().flatten() != Some(true) {
            return;
        }
    }
}

/// Return false to retry if the rows or text changed during the scan.
async fn run_scan(core: &AsyncCx, b: BufferId) -> Result<bool, CmdError> {
    let plan = core
        .update(|cx| scan_plan(cx, b))?
        .ok_or_else(manager::not_terminal)?;
    let rows = plan.windows.iter().map(|w| w.rows.clone()).collect();
    text::read_off_core(core, b, &plan.text, rows).await?;
    let Some(job) = core.update(|cx| scan_job(cx, b, plan))? else {
        return Ok(false);
    };
    let parsed = core
        .services()
        .cpu
        .run(Prio::Background, CancelToken::detached(), move |_| job.parse())
        .await
        .map_err(|_| CmdError::Cancelled)?;
    Ok(core.update(|cx| replace_items(cx, b, parsed))?)
}

struct ScanPlan {
    text: Arc<TermText>,
    epoch: u64,
    windows: Vec<Window>,
    /// Indices in `Scan::items` whose tracked rows were pruned.
    gone: Vec<usize>,
}

/// Rows parsed together and the items they replace. [`Planner`] uses screen rows, [`ScanPlan`] virtual rows.
#[derive(Clone, Debug)]
struct Window {
    rows: Range<u64>,
    /// The first row a new message must reach. Without it a message can only restore an item of `old`.
    from: Option<u64>,
    /// The items it replaces, by their index in [`Scan::items`].
    old: Vec<usize>,
}

fn scan_plan(cx: &mut Cx<'_>, b: BufferId) -> Option<ScanPlan> {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let text = text::current(ed, b)?;
    let base = text::flushed_buffer(ed, b)?.text().clone();
    let scan = scan_of(ed, b)?;
    scan.last = Some(now);
    let placed_in = scan.owner.as_ref().map(|(_, epoch)| *epoch);
    scan.owner.get_or_insert_with(|| (Arc::clone(&text), 0));
    let (mark, items) = (scan.mark, std::mem::take(&mut scan.items));
    let (look, windows, gone, next, left) = text.with_look(&base, |vt, look, place| {
        let total = look.total;
        let row = |id| vt.resolve(id).map(|at| u64::from(at.row));
        let planner = Planner {
            row: &row,
            items: &items,
            screen: vt.screen(),
            context: u64::from(CONTEXT_ROWS),
            cols: vt.size().cols,
        };
        let (mut tail, next) = planner.batch(mark, total, look.history);
        let left = tail.rows.end < total;
        let (again, gone) = if place.is_none() || placed_in != Some(look.epoch) {
            planner.again(&mut tail)
        } else {
            (Vec::new(), Vec::new())
        };
        let mut windows = vec![tail];
        windows.extend(again);
        let row = clamp_row(next);
        let next = vt.track(ScreenPoint { row, col: 0 }).ok();
        (*look, windows, gone, next, left)
    });
    let scan = scan_of(ed, b)?;
    scan.items = items;
    // Output that arrived before this snapshot is already covered, up to the scan's row limit.
    scan.again = left;
    if let Some(stale) = std::mem::replace(&mut scan.next, next) {
        text.shared().with_backend(|vt| vt.untrack(stale));
    }
    // Virtual row numbers stay fixed as scrollback is pruned during the reads.
    let windows = windows
        .into_iter()
        .map(|w| Window {
            rows: w.rows.start + look.shift..w.rows.end + look.shift,
            from: w.from.map(|f| f + look.shift),
            old: w.old,
        })
        .collect();
    Some(ScanPlan {
        text,
        epoch: look.epoch,
        windows,
        gone,
    })
}

struct Planner<'a> {
    row: &'a dyn Fn(GridRefId) -> Option<u64>,
    items: &'a [Made],
    screen: Screen,
    context: u64,
    cols: u16,
}

impl Planner<'_> {
    /// Recheck the live screen even after catching up. Programs can still rewrite those rows.
    fn batch(&self, mark: Option<GridRefId>, total: u64, history: u64) -> (Window, u64) {
        let limit = u64::from(SCAN_ROWS);
        let from = match mark {
            // A fast command can fill several batches before the first scan runs.
            None => 0,
            // After a screen switch the mark can be on the other screen.
            Some(id) => (self.row)(id).unwrap_or_else(|| total.saturating_sub(limit)),
        };
        let end = total.min(from + limit);
        // A header at the end of a batch may need the next row to become a diagnostic.
        // Keep it eligible for a new item, since context alone only restores existing items.
        let next = if end < total {
            end.saturating_sub(self.context)
        } else {
            total.saturating_sub(1)
        };
        (self.tail(from, end), history.min(next))
    }

    fn rows_of(&self, i: usize) -> Option<Range<u64>> {
        let item = self.items.get(i).filter(|item| item.screen == self.screen)?;
        let row = (self.row)(item.cell)?;
        let wrapped = u64::from(item.cols.div_ceil(self.cols.max(1)).max(1));
        Some(row..row + u64::from(item.rows) * wrapped)
    }

    fn tail(&self, from: u64, end: u64) -> Window {
        let mut old = Vec::new();
        let mut start = from;
        for (i, item) in self.items.iter().enumerate().rev() {
            if item.screen != self.screen {
                continue;
            }
            match self.rows_of(i) {
                Some(rows) if rows.end > from => {
                    start = start.min(rows.start);
                    old.push(i);
                }
                Some(_) => break,
                None => {}
            }
        }
        old.reverse();
        Window {
            rows: start.saturating_sub(self.context)..end.max(from),
            from: Some(from),
            old,
        }
    }

    /// After a screen switch or reflow, revisit surviving items outside the batch.
    /// Include context on both sides to allow for extra wraps.
    fn again(&self, tail: &mut Window) -> (Vec<Window>, Vec<usize>) {
        let mut windows: Vec<Window> = Vec::new();
        let mut gone = Vec::new();
        let mut joining = Vec::new();
        for (i, item) in self.items.iter().enumerate() {
            if item.screen != self.screen || tail.old.binary_search(&i).is_ok() {
                continue;
            }
            let Some(rows) = self.rows_of(i) else {
                gone.push(i);
                continue;
            };
            let rows = rows.start.saturating_sub(self.context)..rows.end + self.context;
            match windows.last_mut() {
                Some(last) if last.rows.end >= rows.start => {
                    last.rows.end = last.rows.end.max(rows.end);
                    last.old.push(i);
                }
                _ => windows.push(Window {
                    rows,
                    from: None,
                    old: vec![i],
                }),
            }
        }
        while let Some(last) = windows.pop_if(|last| last.rows.end >= tail.rows.start) {
            tail.rows.start = tail.rows.start.min(last.rows.start);
            joining.extend(last.old);
        }
        if !joining.is_empty() {
            tail.old.extend(joining);
            tail.old.sort_unstable();
        }
        (windows, gone)
    }
}

struct ScanJob {
    base: Text,
    windows: Vec<JobWindow>,
    cols: u32,
    dir: PathBuf,
    start: PathBuf,
    epoch: u64,
    gone: Vec<usize>,
}

struct JobWindow {
    /// Marked output starts a fresh build. A range without a command is prompt or input.
    commands: Vec<(Range<u32>, Option<ShellCommand>)>,
    lines: Range<u32>,
    facts: Vec<u8>,
    from: Option<u32>,
    old: Vec<usize>,
}

#[derive(Clone, Debug)]
struct Message {
    range: Range<Pos>,
    link: Link,
    severity: locus::Severity,
    printed_path: Option<PathBuf>,
    line: u32,
    rows: u32,
}

struct Parsed {
    stamp: u64,
    epoch: u64,
    cols: u16,
    windows: Vec<(JobWindow, Vec<Message>)>,
    gone: Vec<usize>,
}

impl ScanJob {
    fn parse(self) -> Parsed {
        let rules = RuleSet::builtin();
        let host = crate::remote::host_prefix(&self.start);
        let windows = self
            .windows
            .into_iter()
            .map(|window| {
                let mut messages = Vec::new();
                let mut first = window.lines.start;
                // An interrupted make may never print "Leaving directory". Start a fresh
                // parser for each command and for unmarked output between commands.
                let mut parse = |first: u32, end: u32, command: Option<&ShellCommand>| {
                    let end = end.min(window.lines.end);
                    if first >= end {
                        return;
                    }
                    let facts = &window.facts[(first - window.lines.start) as usize..];
                    let joined = Joined::of(&self.base, first..end, facts, self.cols);
                    let resolved = command.map(|command| command_dir(&self.start, &self.dir, command));
                    let dir = resolved.as_deref().unwrap_or(&self.dir);
                    let settled = LocusParser::parse(Arc::clone(&rules), &joined.text);
                    messages.extend(settled.loci.iter().filter_map(|l| {
                        let range = joined.range(&l.span);
                        let line = self.base.line_of(range.start);
                        let last = self.base.line_of(range.end.saturating_sub(1).max(range.start));
                        let mut link = locus_link(&rules, Path::new(""), l)?;
                        Some(Message {
                            printed_path: link.resolve_in(dir, host.as_deref()),
                            link,
                            severity: l.severity,
                            rows: last.saturating_sub(line) + 1,
                            line,
                            range,
                        })
                    }));
                };
                for (lines, command) in &window.commands {
                    parse(first, lines.start, None);
                    if command.is_some() {
                        parse(first.max(lines.start), lines.end, command.as_ref());
                    }
                    first = first.max(lines.end);
                }
                parse(first, window.lines.end, None);
                (window, messages)
            })
            .collect();
        Parsed {
            stamp: self.base.stamp(),
            epoch: self.epoch,
            cols: u16::try_from(self.cols).unwrap_or(u16::MAX),
            windows,
            gone: self.gone,
        }
    }
}

fn scan_job(cx: &mut Cx<'_>, b: BufferId, plan: ScanPlan) -> Option<ScanJob> {
    let ed = cx.editor();
    let buffer = text::flushed_buffer(ed, b)?;
    let (base, dir) = (buffer.text().clone(), buffer.dir.clone());
    let (place, cols) = plan
        .text
        .with_engine(&base, |vt, place| Some((place?, u32::from(vt.size().cols))))?;
    if place.look.epoch != plan.epoch {
        return None;
    }
    let windows = place_windows(&plan.text, &base, place, plan.windows)?;
    let start = manager::start_dir(ed, b);
    Some(ScanJob {
        base,
        windows,
        cols,
        dir,
        start,
        epoch: plan.epoch,
        gone: plan.gone,
    })
}

/// A lost boundary invalidates the batch. Advancing the mark for only the remaining windows
/// would skip diagnostics that survived pruning of their context.
fn place_windows(
    text: &TermText,
    base: &Text,
    place: text::Place,
    windows: Vec<Window>,
) -> Option<Vec<JobWindow>> {
    windows
        .into_iter()
        .map(|window| {
            let first = place.line_of_vrow(window.rows.start)?;
            let last = place.line_of_vrow(window.rows.end.checked_sub(1)?)?;
            let lines = first..last + 1;
            let rows = place.row(first)?..place.row(last)?.saturating_add(1);
            let (blocks, waiting) = text
                .shared()
                .with_backend(|vt| (vt.command_blocks(rows), vt.shell_prompt_rows()));
            let mut commands = Vec::new();
            for block in blocks {
                if let Some(prompt) = block.prompt.or(block.input)
                    && let Some(lines) = place.lines_showing(prompt.row..block.output.start.row)
                {
                    commands.push((lines, None));
                }
                let end = block
                    .output
                    .end
                    .row
                    .saturating_add(u32::from(block.output.end.col > 0));
                if let Some(lines) = place.lines_showing(block.output.start.row..end) {
                    commands.push((lines, Some(block.command)));
                }
            }
            if let Some(lines) = waiting.and_then(|rows| place.lines_showing(rows)) {
                commands.push((lines, None));
            }
            Some(JobWindow {
                commands,
                facts: text.rows_read(base, lines.clone())?.facts,
                lines,
                from: window.from.map(|f| place.line_of_vrow(f).unwrap_or(last + 1)),
                old: window.old,
            })
        })
        .collect()
}

#[derive(Debug, Default)]
struct Outcome {
    kept: Vec<(usize, Message)>,
    new: Vec<Message>,
    gone: Vec<usize>,
}

/// Match repeated links in order so each old item can keep its own visited flag.
fn outcome(items: &[Made], old: &[usize], messages: Vec<Message>, from: Option<u32>) -> Outcome {
    let mut out = Outcome::default();
    let mut left: Vec<usize> = old.to_vec();
    for message in messages {
        match left
            .iter()
            .position(|&i| items.get(i).is_some_and(|item| item.link == message.link))
        {
            Some(at) => out.kept.push((left.remove(at), message)),
            None if from.is_some_and(|f| message.line.saturating_add(message.rows) > f) => {
                out.new.push(message);
            }
            None => {}
        }
    }
    out.gone = left;
    out
}

fn replace_items(cx: &mut Cx<'_>, b: BufferId, parsed: Parsed) -> bool {
    let ed = cx.editor();
    let Some(scan) = scan_of(ed, b) else {
        return true;
    };
    let next = scan.next.take();
    let Some((text, placed_in)) = scan.owner.clone() else {
        return true;
    };
    let base = match text::flushed_buffer(ed, b) {
        Some(buf) if buf.text().stamp() == parsed.stamp => buf.text().clone(),
        _ => {
            if let Some(id) = next {
                text.shared().with_backend(|vt| vt.untrack(id));
            }
            return false;
        }
    };
    let Some(scan) = scan_of(ed, b) else {
        return true;
    };
    let items = std::mem::take(&mut scan.items);
    let old_mark = next.and_then(|id| scan.mark.replace(id));
    let mut outcomes: Vec<Outcome> = parsed
        .windows
        .into_iter()
        .map(|(window, messages)| outcome(&items, &window.old, messages, window.from))
        .collect();
    let epoch_changed = placed_in != parsed.epoch;
    let buffers = &ed.buffers;
    let new_cells: Vec<Option<(GridRefId, Screen)>> = text.with_engine(&base, |vt, place| {
        if let Some(id) = old_mark {
            vt.untrack(id);
        }
        let screen = vt.screen();
        // Pruning can collapse ranges outside the scanned windows too.
        let mut pruned = collapsed(buffers.get(b), &items, &outcomes, screen);
        if epoch_changed {
            pruned.extend(&parsed.gone);
            pruned.sort_unstable();
            pruned.dedup();
        }
        pruned.retain(|i| outcomes.iter().all(|o| !o.kept.iter().any(|(k, _)| k == i)));
        outcomes.push(Outcome {
            gone: pruned,
            ..Outcome::default()
        });
        for i in outcomes.iter().flat_map(|o| o.gone.iter()) {
            if let Some(item) = items.get(*i) {
                vt.untrack(item.cell);
            }
        }
        outcomes
            .iter()
            .flat_map(|o| o.new.iter())
            .map(|m| {
                let row = place.and_then(|p| p.row(m.line))?;
                Some((vt.track(ScreenPoint { row, col: 0 }).ok()?, screen))
            })
            .collect()
    });
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return true;
    };
    let made = if epoch_changed {
        put_back(buffer, &items, outcomes, new_cells, parsed.cols)
    } else {
        update(buffer, &items, outcomes, new_cells, parsed.cols)
    };
    let made = keep_newest(buffer, &text, made);
    if let Some(scan) = scan_of(ed, b) {
        scan.items = made;
        scan.owner = Some((text, parsed.epoch));
    }
    true
}

/// The scan mark has passed the evicted items, so later scans won't recreate them.
fn keep_newest(buffer: &mut Buffer, text: &TermText, mut made: Vec<Made>) -> Vec<Made> {
    let extra = made.len().saturating_sub(MAX_ITEMS);
    if extra > 0 {
        let oldest: Vec<Made> = made.drain(..extra).collect();
        text.shared()
            .with_backend(|vt| oldest.iter().for_each(|item| vt.untrack(item.cell)));
        for item in oldest {
            buffer.items.remove(item.key);
        }
    }
    made
}

fn collapsed(buffer: Option<&Buffer>, items: &[Made], outcomes: &[Outcome], screen: Screen) -> Vec<usize> {
    let Some(buffer) = buffer else {
        return Vec::new();
    };
    let replaced = |i: usize| {
        outcomes
            .iter()
            .any(|o| o.gone.contains(&i) || o.kept.iter().any(|(k, _)| *k == i))
    };
    items
        .iter()
        .enumerate()
        .filter(|(i, item)| {
            item.screen == screen
                && !replaced(*i)
                && buffer.items.range(item.key).is_none_or(|r| r.is_empty())
        })
        .map(|(i, _)| i)
        .collect()
}

fn new_items<'a>(
    outcomes: &'a [Outcome],
    cells: &'a [Option<(GridRefId, Screen)>],
) -> impl Iterator<Item = (&'a Message, GridRefId, Screen)> + 'a {
    outcomes
        .iter()
        .flat_map(|o| o.new.iter())
        .zip(cells)
        .filter_map(|(m, cell)| cell.map(|(id, screen)| (m, id, screen)))
}

fn update(
    buffer: &mut Buffer,
    items: &[Made],
    outcomes: Vec<Outcome>,
    cells: Vec<Option<(GridRefId, Screen)>>,
    cols: u16,
) -> Vec<Made> {
    let mut made: Vec<Made> = Vec::with_capacity(items.len());
    let mut keep = vec![true; items.len()];
    for outcome in &outcomes {
        for &i in &outcome.gone {
            if let (Some(item), Some(k)) = (items.get(i), keep.get_mut(i)) {
                *k = false;
                buffer.items.remove(item.key);
            }
        }
        for (i, message) in &outcome.kept {
            let (Some(item), Some(k)) = (items.get(*i), keep.get_mut(*i)) else {
                continue;
            };
            if buffer.items.range(item.key).as_ref() == Some(&message.range) {
                if let Some(old) = buffer.items.get(item.key) {
                    let path = Fallback::of(old).and_then(|names| names.first()).map(|f| &f.name);
                    if old.kind
                        != (ItemKind::Message {
                            severity: severity(message),
                        })
                        || path != message.printed_path.as_ref()
                    {
                        let mut renewed = message_item(message);
                        renewed.flags |= old.flags;
                        buffer.items.renew(item.key, renewed);
                    }
                }
                continue;
            }
            *k = false;
            let flags = buffer
                .items
                .get(item.key)
                .map(|old| old.flags)
                .unwrap_or_default();
            buffer.items.remove(item.key);
            let mut renewed = message_item(message);
            renewed.flags |= flags;
            made.push(Made {
                key: buffer.items.insert(message.range.clone(), renewed),
                rows: message.rows,
                cols,
                ..item.clone()
            });
        }
    }
    made.extend(
        items
            .iter()
            .zip(&keep)
            .filter(|(_, k)| **k)
            .map(|(item, _)| item.clone()),
    );
    for (message, cell, screen) in new_items(&outcomes, &cells) {
        made.push(Made {
            key: buffer.items.insert(message.range.clone(), message_item(message)),
            link: message.link.clone(),
            cell,
            screen,
            rows: message.rows,
            cols,
        });
    }
    buffer.items.set_locus(true);
    sorted(buffer, made)
}

/// Reflow can collapse ranges. Rebuild them with the same keys to preserve
/// the current locus and visited marks.
fn put_back(
    buffer: &mut Buffer,
    items: &[Made],
    outcomes: Vec<Outcome>,
    cells: Vec<Option<(GridRefId, Screen)>>,
    cols: u16,
) -> Vec<Made> {
    let mut gone = vec![false; items.len()];
    let mut placed: HashMap<ItemKey, (Range<Pos>, Item)> = HashMap::new();
    let mut rows: HashMap<ItemKey, u32> = HashMap::new();
    for outcome in &outcomes {
        for &i in &outcome.gone {
            if let Some(g) = gone.get_mut(i) {
                *g = true;
            }
        }
        for (i, message) in &outcome.kept {
            if let Some(item) = items.get(*i) {
                placed.insert(item.key, (message.range.clone(), message_item(message)));
                rows.insert(item.key, message.rows);
            }
        }
    }
    let mut all: Vec<(Range<Pos>, Item)> = Vec::with_capacity(buffer.items.len());
    let mut reuse: Vec<Option<ItemKey>> = Vec::with_capacity(buffer.items.len());
    let ours: HashMap<ItemKey, usize> = items.iter().enumerate().map(|(i, item)| (item.key, i)).collect();
    for (key, range, item) in buffer.items.iter() {
        if ours
            .get(&key)
            .is_some_and(|&i| gone.get(i).copied().unwrap_or(false))
        {
            continue;
        }
        let (range, item) = placed.remove(&key).unwrap_or_else(|| (range, item.clone()));
        all.push((range, item));
        reuse.push(Some(key));
    }
    let fresh: Vec<(&Message, GridRefId, Screen)> = new_items(&outcomes, &cells).collect();
    for (message, _, _) in &fresh {
        all.push((message.range.clone(), message_item(message)));
        reuse.push(None);
    }
    let (keys, displaced) = buffer.items.update_all(all, reuse);
    drop(displaced);
    let mut made: Vec<Made> = items
        .iter()
        .zip(&gone)
        .filter(|(_, g)| !**g)
        .map(|(item, _)| match rows.get(&item.key) {
            // Only reparsed items have row counts measured at the new width.
            Some(&rows) => Made {
                rows,
                cols,
                ..item.clone()
            },
            None => item.clone(),
        })
        .collect();
    let first_new = keys.len().saturating_sub(fresh.len());
    for ((message, cell, screen), key) in fresh.into_iter().zip(keys.iter().skip(first_new)) {
        made.push(Made {
            key: *key,
            link: message.link.clone(),
            cell,
            screen,
            rows: message.rows,
            cols,
        });
    }
    buffer.items.set_locus(true);
    sorted(buffer, made)
}

fn sorted(buffer: &Buffer, mut made: Vec<Made>) -> Vec<Made> {
    made.sort_by_key(|m| buffer.items.range(m.key).map_or(Pos::MAX, |r| r.start));
    made
}

fn severity(message: &Message) -> Severity {
    match message.severity {
        locus::Severity::Error => Severity::Error,
        locus::Severity::Warning => Severity::Warning,
        locus::Severity::Info => Severity::Info,
    }
}

fn message_item(message: &Message) -> Item {
    let severity = severity(message);
    match &message.link {
        Link::File {
            path,
            line,
            col,
            unit,
        } => {
            let mut item = file_item(path.clone(), *line, *col, *unit, severity);
            if let Some(relative) = &message.printed_path {
                let names = Fallbacks::from_buf([Fallback::relative(relative.clone())]);
                item = item.with_payload(Arc::new(names));
            }
            item
        }
        Link::Url(_) => Item::new(ItemKind::Message { severity }),
    }
}

fn drop_items(ed: &mut Editor, b: BufferId) {
    end_scan(ed, b);
    let Some(scan) = scan_of(ed, b) else {
        return;
    };
    let items = std::mem::take(&mut scan.items);
    if let Some((owner, _)) = scan.owner.take() {
        let refs = items
            .iter()
            .map(|item| item.cell)
            .chain(scan.mark.take())
            .chain(scan.next.take());
        for id in refs {
            owner.shared().release(id);
        }
    }
    if let Some(buffer) = ed.buffers.get_mut(b) {
        for item in items {
            buffer.items.remove(item.key);
        }
    }
}

pub(crate) fn began(cx: &mut Cx<'_>, b: BufferId, first: bool) -> CmdResult {
    if !first {
        drop_items(cx.editor(), b);
    }
    cx.editor()
        .ext
        .get_or_default::<Scans>()
        .0
        .insert(b, Scan::default());
    if first {
        learn_host(cx);
        let listener: TermListener = Rc::new(|cx, b, event| match event {
            TermEvent::Output { .. } => output(cx, b),
            TermEvent::Exited(_) => {
                end_scan(cx.editor(), b);
                // The last batch and footer may still be waiting for the next output event.
                if !manager::closing(cx.editor(), b) {
                    output(cx, b);
                }
            }
            _ => {}
        });
        manager::subscribe(cx, b, listener)?;
    }
    Ok(())
}

fn killed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first() {
        drop_items(cx.editor(), *b);
        if let Some(scans) = cx.editor().ext.get_mut::<Scans>() {
            scans.0.remove(b);
        }
    }
    Ok(Value::Nil)
}

/// Check the host before probing an unopened file. Relative links may need a second
/// lookup because the terminal can change directory between commands.
struct TerminalLocations;

impl ned_core::list::ListBehavior for TerminalLocations {
    fn visit(
        &self,
        core: AsyncCx,
        b: BufferId,
        key: ItemKey,
        how: Visit,
    ) -> LocalBoxFuture<'static, CmdResult> {
        Box::pin(async move {
            let (mut target, open, fallback, dir, start) = core
                .read(|r| {
                    let ed = r.editor();
                    let buffer = ed.buffers.get(b)?;
                    let item = buffer.items.get(key)?;
                    let fallback = Fallback::of(item).cloned().unwrap_or_default();
                    let start = manager::start_dir(ed, b);
                    let target = item.target.clone()?;
                    let open = matches!(&target, Target::Location { file: FileRef::Path(path), .. }
                        if ed.buffers.visiting(path).is_some());
                    Some((target, open, fallback, buffer.dir.clone(), start))
                })?
                .ok_or_else(|| CmdError::user("Nothing to visit here"))?;
            if let Target::Location {
                file: FileRef::Path(path),
                ..
            } = &mut target
            {
                *path = existing_location(&core, path, open, &fallback, &dir, &start).await?;
            }
            let how = core.update(|cx| -> Result<_, CmdError> {
                if how == Visit::Other && ned_core::server::leave_quick_terminal(cx)? {
                    Ok(Visit::Here)
                } else {
                    Ok(how)
                }
            })??;
            target::visit_resolved(&core, b, target, how, target::Flash::Locations).await
        })
    }
}

async fn existing_location(
    core: &AsyncCx,
    path: &Path,
    open: bool,
    fallback: &[Fallback],
    dir: &Path,
    start: &Path,
) -> Result<PathBuf, CmdError> {
    let exists = async |path: &Path| {
        crate::remote::path_kind(path, core.services().vfs.stat(path).await)
            .map(|kind| kind.is_some())
            .map_err(CmdError::user)
    };
    // A cmd job's drive may already have been released. Check the host before
    // probing either spelling of a link, including the full diagnostic path.
    let checked = async |path: &Path| -> Result<PathBuf, CmdError> {
        link::check_host(core, path, &[dir, start]).await?;
        if let Some(share) = ned_platform::proc::share_drive::link_path(&core.services().rt, path).await {
            link::check_host(core, &share, &[dir, start]).await?;
            return Ok(share);
        }
        Ok(path.to_owned())
    };
    let mut path = if open {
        path.to_owned()
    } else {
        checked(path).await?
    };
    if exists(&path).await? {
        return Ok(path);
    }
    // Exhaust the full diagnostic in every directory before trying a shorter token.
    let project = ned_core::project::root::find_root(core, dir).shared();
    for Fallback { name, command_path } in fallback {
        if let Some(command_path) = command_path {
            path = checked(command_path).await?;
            if exists(&path).await? {
                return Ok(path);
            }
        }
        let candidate = dir.join(name);
        if candidate != path && exists(&candidate).await? {
            return Ok(candidate);
        }
        if let Some(project) = project.clone().await?
            && project.dir != dir
        {
            let candidate = project.dir.join(name);
            if candidate != path && exists(&candidate).await? {
                return Ok(candidate);
            }
        }
    }
    let relative = fallback.last().map(|f| f.name.as_path());
    let name = relative.unwrap_or(&path);
    let base = relative
        .and_then(|r| path.ancestors().nth(r.components().count()))
        .unwrap_or(dir);
    Err(CmdError::user(format!(
        "{}: not found in {}",
        name.display(),
        base.display()
    )))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.extension(Scans::default());
    if let Some(mode) = ned_core::mode::named(reg.editor(), crate::state::TERM_MODE) {
        ned_core::list::define_behavior(reg, mode, Rc::new(TerminalLocations));
    }
    on_terminals(reg, EventKind::BufferKilled, true, killed);
    for (name, doc, run) in [
        (
            "terminal.open_link",
            "In a terminal's copy state (`terminal.copy_mode`): open the link at point: a file at its line, \
             a URL, a hyperlink.",
            open_here as fn(AsyncCx, Invocation, Args) -> LocalBoxFuture<'static, CmdResult>,
        ),
        (
            "terminal.open_link_other",
            "In a terminal's copy state (`terminal.copy_mode`): open the link at point in another window.",
            open_other,
        ),
        (
            "terminal.preview_link",
            "In a terminal's copy state (`terminal.copy_mode`): show the link at point in another window, \
             staying here.",
            open_preview,
        ),
    ] {
        reg.command(CommandDef::at(
            StaticPlace::States(&[crate::state::COPY_MAP]),
            name,
            doc,
            Handler::Async(run),
        ))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, line: u32, col: u32) -> Link {
        Link::File {
            path: PathBuf::from(path),
            line,
            col,
            unit: columns::DISPLAY8,
        }
    }

    #[test]
    fn drive_paths_and_multibyte_links_have_whole_spans() {
        for path in ["C:/src/main.rs", r"C:\src\main.rs"] {
            let line = format!("Edited {path}:12:5 here");
            let (link, range, _) = link_in(&line, 11, None, Path::new(""), &Writer::default()).expect("file");
            assert_eq!(link, file(path, 12, 4));
            assert_eq!(&line[range], format!("{path}:12:5"));
        }
        let (_, range, _) =
            link_in("λ", 0, Some("file:///a"), Path::new(""), &Writer::default()).expect("OSC 8");
        assert_eq!(range, 0..2);
        let url = "https://example.org.";
        assert!(link_in(url, url.len() - 1, None, Path::new(""), &Writer::default()).is_none());
    }

    #[test]
    fn route_segments_belong_to_the_path_but_location_delimiters_do_not() {
        for (line, path, row, col) in [
            (
                "src/routes/[id]/+page.ts:12:6 - error TS2322: Type",
                "src/routes/[id]/+page.ts",
                12,
                5,
            ),
            ("src/routes/[id]/+page.ts:12", "src/routes/[id]/+page.ts", 12, 0),
            ("[id]/page.ts:12:6", "[id]/page.ts", 12, 5),
            ("app/(shop)/page.tsx:12:6", "app/(shop)/page.tsx", 12, 5),
            ("app/[[...slug]]/page.tsx:12", "app/[[...slug]]/page.tsx", 12, 0),
            ("[javac]src/Foo.java:7: error", "src/Foo.java", 7, 0),
            ("logs/build.log:17:2026-12-30 started", "logs/build.log", 17, 0),
            ("logs/build.log:17:2026 entries", "logs/build.log", 17, 0),
            ("(src/a.c:3)", "src/a.c", 3, 0),
            ("[src/a.c:3:2]", "src/a.c", 3, 1),
        ] {
            let at = line.find(':').expect("line number") - 1;
            let (link, _, _) = link_in(line, at, None, Path::new(""), &Writer::default()).expect("a path");
            let Link::File {
                path: name,
                line,
                col: column,
                ..
            } = link
            else {
                panic!("expected a file");
            };
            assert_eq!((name, line, column), (PathBuf::from(path), row, col));
        }
    }

    #[test]
    fn a_location_in_prose_keeps_its_column_and_the_whole_path_candidate() {
        for (path, token, suffix, col) in [
            ("I changed src/util.c", "src/util.c", "3 to fix it.", 2),
            ("My Project/src/util.c", "Project/src/util.c", "3 here", 2),
            (
                "My Project/src/util.c",
                "Project/src/util.c",
                "2026-12-30 started",
                0,
            ),
        ] {
            let line = format!("{path}:3:{suffix}");
            let at = line.find("util.c").expect("file name");
            let (link, _, fallback) =
                link_in(&line, at, None, Path::new(""), &Writer::default()).expect("file");
            assert_eq!(link, file(path, 3, col), "{line}");
            assert_eq!(fallback, Some(token), "{line}");
        }
    }

    #[test]
    fn a_diagnostic_with_spaces_keeps_the_token_as_a_fallback() {
        for (path, token) in [
            (
                r"C:\Users\Sam\OneDrive\My Project\src\main.cpp",
                r"Project\src\main.cpp",
            ),
            (r"\\server\share\My Project\main.cpp", r"Project\main.cpp"),
            ("//server/Team Share/src/main.cpp", "Share/src/main.cpp"),
            ("/usr/bin/tool src/main.cpp", "src/main.cpp"),
            ("-Für main.cpp", "main.cpp"),
            ("Edited src/main.cpp", "src/main.cpp"),
        ] {
            let line = format!("{path}:42:9:TODO");
            let at = line.find("main.cpp").expect("file name");
            let (link, _, fallback) =
                link_in(&line, at, None, Path::new(""), &Writer::default()).expect("file");
            assert_eq!(link, file(path, 42, 8));
            assert_eq!(fallback, Some(token));
        }
        let line = "// src/main.cpp:42: TODO";
        let (link, _, fallback) = link_in(line, 8, None, Path::new(""), &Writer::default()).expect("file");
        assert_eq!(link, file("src/main.cpp", 42, 0));
        assert_eq!(fallback, None);
    }

    #[test]
    fn a_hosts_absolute_links_have_no_local_fallback() {
        let dir = Path::new("/ssh:h:/work");
        let writer = Writer::of(dir);
        let host = crate::remote::host_prefix(dir);
        for (line, uri) in [
            ("/src/x.c:3:2: error: bad\n", None),
            ("link", Some("file:///src/x.c")),
            ("link", Some("file://localhost/src/x.c")),
        ] {
            let (mut link, _, _) = link_in(line, 1, uri, Path::new(""), &writer).expect("a file");
            assert_eq!(link.resolve_in(dir, host.as_deref()), None);
            assert!(matches!(link, Link::File { path, .. } if path == Path::new("/ssh:h:/src/x.c")));
        }
        let mut link = file("src/x.c", 3, 0);
        assert_eq!(link.resolve_in(dir, host.as_deref()), Some("src/x.c".into()));
        assert_eq!(link, file("/ssh:h:/work/src/x.c", 3, 0));
    }

    #[test]
    fn a_scan_keeps_absolute_files_and_make_directories_on_the_host() {
        let dir = PathBuf::from("/ssh:h:/work");
        let scan = ScanJob {
            base: Text::from(
                "/src/x.c:3:2: error: bad\nmake: Entering directory '/build'\ny.c:4:1: error: bad\n",
            ),
            windows: vec![JobWindow {
                commands: vec![],
                lines: 0..3,
                facts: vec![0; 3],
                from: None,
                old: vec![],
            }],
            cols: 80,
            start: dir.clone(),
            dir,
            epoch: 0,
            gone: vec![],
        }
        .parse();
        let messages = &scan.windows[0].1;
        let paths: Vec<_> = messages
            .iter()
            .filter_map(|m| match &m.link {
                Link::File { path, .. } => Some(path.as_path()),
                Link::Url(_) => None,
            })
            .collect();
        assert_eq!(
            paths,
            [Path::new("/ssh:h:/src/x.c"), Path::new("/ssh:h:/build/y.c")]
        );
        assert!(messages.iter().all(|m| m.printed_path.is_none()));
    }

    #[test]
    fn only_a_matching_diagnostic_supplies_the_build_directory() {
        let path = Path::new("/wsl:Debian:/home/sam/app/tests/main.c");
        let mut items = ItemIndex::default();
        items.insert(
            10..24,
            file_item(path.to_owned(), 7, 4, columns::DISPLAY8, Severity::Error),
        );
        let name = Path::new("main.c");
        assert_eq!(scanned_path(&items, 12, name, 7), Some(path));
        assert_eq!(scanned_path(&items, 12, Path::new("./main.c"), 7), Some(path));
        assert_eq!(scanned_path(&items, 12, path, 7), None);
        assert_eq!(scanned_path(&items, 12, Path::new("other.c"), 7), None);
        assert_eq!(scanned_path(&items, 12, name, 8), None);
        assert_eq!(scanned_path(&items, 24, name, 7), None);
    }

    #[cfg(feature = "ghostty")]
    #[test]
    fn a_short_link_survives_a_line_longer_than_the_first_read() {
        use ned_core::buffer::ExternalText;

        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let shared = crate::record::tests::terminal(rt.handle().clone(), ned_core::term::TermWaker::inert());
        let text = TermText::new(shared);
        let url = "https://example.org/log";
        let line = format!("{url} {}\r\n", "x".repeat(10_000));
        text.shared()
            .with_backend(|vt| vt.feed(line.as_bytes(), &mut ned_vt::Effects::default()));
        text.shared().changed();
        let base = text
            .materialize(
                &Text::default(),
                ned_base::Version::default(),
                None,
                &CancelToken::never(),
            )
            .result;
        let (joined, _) = joined_line(&text, &base, 0, FIRST_RADIUS).unwrap();
        let (link, _, _) = link_in(&joined.text, 0, None, Path::new(""), &Writer::default()).unwrap();
        assert_eq!(link, Link::Url(Arc::from(url)));
    }

    #[cfg(feature = "ghostty")]
    #[test]
    fn a_link_waits_for_the_wraps_of_the_resized_rows() {
        use ned_core::buffer::ExternalText;
        use ned_vt::{Effects, TermSize};

        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let shared = crate::record::tests::terminal(rt.handle().clone(), ned_core::term::TermWaker::inert());
        let text = TermText::new(shared);
        text.set_copy(true);
        let url = "https://example.org/some/path";
        text.shared()
            .with_backend(|vt| vt.feed(url.as_bytes(), &mut Effects::default()));
        text.shared().changed();
        let read = |base: &Text| {
            text.materialize(base, ned_base::Version::default(), None, &CancelToken::never())
                .result
        };
        let base = read(&Text::default());
        text.resize(TermSize::new(10, 24, 8, 20), &mut Effects::default())
            .unwrap();
        let carried = text.carried(&base).expect("reflow").result;
        let scan = |base| {
            let window = Window {
                rows: 0..3,
                old: Vec::new(),
                from: Some(0),
            };
            text.with_engine(base, |_, place| place)
                .and_then(|place| place_windows(&text, base, place, vec![window]))
        };
        assert!(scan(&carried).is_none());
        assert!(joined_line(&text, &carried, 1, FIRST_RADIUS).is_none());
        let refreshed = read(&carried);
        assert!(scan(&refreshed).is_some());
        let (joined, _) = joined_line(&text, &refreshed, 1, FIRST_RADIUS).unwrap();
        assert_eq!(joined.text.trim_end(), url);
    }

    #[test]
    fn after_a_reflow_every_item_is_read_whole_in_some_window() {
        // Distinct slots of version 1 (`from_ffi` takes the slot from the low half).
        let id = |n: u64| slotmap::KeyData::from_ffi((1 << 32) | n);
        let made = |n: u64| Made {
            key: ItemKey::from(id(n)),
            link: file("/a", u32::try_from(n).unwrap_or(0), 0),
            cell: GridRefId::from(id(n)),
            screen: Screen::Primary,
            rows: 2,
            cols: 80,
        };
        let items: Vec<Made> = (1..=6).map(made).collect();
        let rows: HashMap<GridRefId, u64> = HashMap::from(
            [(1, 10), (2, 24), (3, 300), (4, 994), (5, 1002)].map(|(n, row)| (GridRefId::from(id(n)), row)),
        );
        let row = |cell: GridRefId| rows.get(&cell).copied();
        let planner = Planner {
            row: &row,
            items: &items,
            screen: Screen::Primary,
            context: 8,
            cols: 38,
        };
        assert_eq!(
            planner.rows_of(0),
            Some(10..16),
            "two rows of 80 columns may wrap into six"
        );
        let mut tail = planner.tail(1000, 1100);
        assert_eq!(tail.old, vec![4], "the item reaching the rows scanned");
        let (windows, gone) = planner.again(&mut tail);
        let spans: Vec<(Range<u64>, Vec<usize>)> = windows.into_iter().map(|w| (w.rows, w.old)).collect();
        assert_eq!(
            spans,
            vec![(2..38, vec![0, 1]), (292..314, vec![2])],
            "context above and below each, the windows that meet merged"
        );
        assert_eq!(tail.rows, 986..1100, "the item in the tail's context joins it");
        assert_eq!(tail.old, vec![3, 4]);
        assert_eq!(tail.from, Some(1000), "and is only put back");
        assert_eq!(gone, vec![5]);
    }
}
