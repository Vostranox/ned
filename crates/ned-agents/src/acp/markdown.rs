// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! One rendering in flight per message. Chunks arriving meanwhile extend the source for the
//! next job. Item keys survive interleaved edits and go stale when a replay replaces the thread.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, ItemKey, Pos, Prio};
use ned_core::decor::{self, CodeRow, Markdown, MarkdownBlock};
use ned_core::view::ops;
use ned_core::{AsyncCx, Cx, Editor, TaskScope};
use ned_text::diff::word_changes;
use ned_text::{ChangeSet, DecorFilter, Decoration, Gravity, Text};
use rustc_hash::FxHashMap;

use super::buffer::{self, Style};

#[derive(Default)]
struct Message {
    source: Text,
    // Bytes before the last block, in the Markdown and in the buffer item.
    tail: (usize, usize),
    /// Rendered start and decoration key of the last fragment.
    marks_key: Option<(usize, u64)>,
    busy: bool,
    page: Option<u64>,
    stale: bool,
    finished: bool,
    links: bool,
    fragmented: bool,
    drawn: usize,
}

impl Message {
    fn needs_whole(&self) -> bool {
        self.finished && self.fragmented && self.links
    }
}

#[derive(Default)]
struct Messages {
    entries: FxHashMap<ItemKey, Message>,
    /// The last page for which the redraw queue was built.
    page: Option<u64>,
    queue: Vec<ItemKey>,
    worker: Option<CancelToken>,
}

pub(super) fn clear(ed: &mut Editor, b: BufferId) {
    let ns = decor::namespace(ed, "agents.markdown");
    if let Some(buf) = ed.buffers.get_mut(b) {
        buf.ext.remove::<Messages>();
        buf.derived().decor.replace(ns, None, Vec::new());
    }
}

pub(super) fn forget(ed: &mut Editor, b: BufferId, key: ItemKey, range: Range<Pos>) {
    let ns = decor::namespace(ed, "agents.markdown");
    if let Some(buf) = ed.buffers.get_mut(b)
        && let Some(messages) = buf.ext.get_mut::<Messages>()
        && messages.entries.remove(&key).is_some()
    {
        buf.derived().decor.replace(ns, Some(range), Vec::new());
    }
}

pub(super) fn append(cx: &mut Cx<'_>, b: BufferId, key: ItemKey, chunk: &str) {
    let Some(buf) = cx.editor().buffers.get_mut(b) else {
        return;
    };
    let message = buf
        .ext
        .get_or_default::<Messages>()
        .entries
        .entry(key)
        .or_default();
    message.source = message.source.appended(&Text::from(chunk));
    if message.busy {
        return;
    }
    message.busy = true;
    cx.spawn(TaskScope::Detached, "agents.markdown", move |core| {
        Box::pin(async move { render(&core, b, key).await })
    });
}

async fn render(core: &AsyncCx, b: BufferId, key: ItemKey) {
    while let Ok(Some(job)) = core.update(|cx| gather(cx, b, key)) {
        let Ok(done) = job.await else { break };
        if !matches!(core.update(|cx| land(cx, b, key, done)), Ok(Some(true))) {
            break;
        }
    }
}

/// Heading numbering and reference definitions belong to the whole message.
pub(super) fn finish(ed: &mut Editor, b: BufferId) {
    let Some(messages) = ed
        .buffers
        .get_mut(b)
        .and_then(|buf| buf.ext.get_mut::<Messages>())
    else {
        return;
    };
    for message in messages.entries.values_mut().filter(|m| !m.finished) {
        message.finished = true;
        if message.needs_whole() {
            message.stale = true;
            messages.page = None;
        }
    }
}

/// A divider drag replaces the remaining work. Only the job already drawing may
/// still land at the old width, with its original tail.
pub(super) fn resize(cx: &mut Cx<'_>, b: BufferId) {
    let Some(hook) = cx.editor().ext.get::<Markdown>().copied() else {
        return;
    };
    let Some(page) = (hook.page)(cx, b) else { return };
    let ed = cx.editor();
    let Some(messages) = ed.buffers.get(b).and_then(|buf| buf.ext.get::<Messages>()) else {
        return;
    };
    if messages.page == Some(page) {
        return;
    }
    ed.flush(b);
    let windows = ops::visible_windows(ed);
    let Some(buf) = ed.buffers.get_mut(b) else { return };
    let Some(messages) = buf.ext.get_mut::<Messages>() else {
        return;
    };
    messages.page = Some(page);
    messages.queue.clear();
    let mut visible = Vec::new();
    let views: Vec<_> = windows
        .into_iter()
        .filter_map(|view| ed.views.get(view).filter(|v| v.buffer == b))
        .collect();
    for (key, range, _) in buf.items.iter() {
        let Some(message) = messages.entries.get_mut(&key) else {
            continue;
        };
        message.stale = message.page != Some(page) || message.needs_whole();
        if message.busy || !message.stale {
            continue;
        }
        if views.iter().any(|v| {
            range.contains(&v.sels.primary().head)
                || v.shown.iter().any(|r| r.start < range.end && range.start < r.end)
        }) {
            visible.push(key);
        } else {
            messages.queue.push(key);
        }
    }
    messages.queue.extend(visible);
    if messages.queue.is_empty() || messages.worker.is_some() {
        return;
    }
    let worker = CancelToken::detached();
    messages.worker = Some(worker.clone());
    cx.spawn(TaskScope::Detached, "agents.markdown", move |core| {
        Box::pin(async move {
            while let Ok(Some(key)) = core.update(|cx| next(cx.editor(), b, &worker)) {
                render(&core, b, key).await;
            }
        })
    });
}

fn next(ed: &mut Editor, b: BufferId, worker: &CancelToken) -> Option<ItemKey> {
    let visible = ops::visibly_showing(ed, b);
    let buf = ed.buffers.get_mut(b)?;
    let messages = buf.ext.get_mut::<Messages>()?;
    if !messages.worker.as_ref()?.same(worker) {
        return None;
    }
    if visible {
        while let Some(key) = messages.queue.pop() {
            if let Some(message) = messages.entries.get_mut(&key)
                && message.stale
                && !message.busy
                && buf.items.get(key).is_some()
            {
                message.busy = true;
                return Some(key);
            }
        }
    } else {
        messages.page = None;
    }
    messages.worker = None;
    None
}

struct Done {
    read: usize,
    refresh: bool,
    marks_key: u64,
    links: bool,
    tail: (usize, usize),
    changes: ChangeSet,
    marks: Vec<Decoration>,
}

fn gather(
    cx: &mut Cx<'_>,
    b: BufferId,
    key: ItemKey,
) -> Option<impl Future<Output = Result<Done, ned_base::Cancelled>> + use<>> {
    cx.editor().flush(b);
    let hook = cx.editor().ext.get::<Markdown>().copied();
    let (page, render) = match hook {
        Some(hook) => {
            let (page, draw) = (hook.render)(cx, b);
            (page, Some(draw))
        }
        None => (None, None),
    };
    let buf = cx.editor().buffers.get_mut(b)?;
    let item = buf.items.range(key)?;
    let old = buf.text().clone();
    let messages = buf.ext.get_mut::<Messages>()?;
    let message = messages.entries.get_mut(&key)?;
    let refresh = message.stale || message.page != page;
    if refresh {
        message.tail = (0, 0);
        message.stale = false;
    }
    message.page = page;
    if messages.page != page {
        messages.page = None;
    }
    let source = message.source.clone();
    let (from, offset) = message.tail;
    Some(
        cx.services()
            .cpu
            .run(Prio::Interactive, CancelToken::detached(), move |cancel| {
                let raw = source.slice(from..source.len()).to_cow();
                // A leading rule in a message or suffix is never document metadata.
                let mut safe = format!("\n{}", buffer::multiline(&raw));
                // The Markdown grammar needs the item's final newline to recognize a closing fence.
                safe.push('\n');
                let mut block = render
                    .and_then(|draw| draw(&safe, cancel))
                    .unwrap_or(MarkdownBlock {
                        text: safe,
                        marks: Vec::new(),
                        marks_key: 0,
                        tail: (0, 0),
                    });
                // Escaping controls changes byte offsets but preserves the source lines.
                let (input, output) = block.tail;
                let line = source.line_of(from) + input.saturating_sub(1);
                let tail = (source.line_range(line).start, offset + output);
                block.text.pop(); // The item already owns its final newline.
                let before = old.slice(item.start + offset..item.end - 1).to_cow();
                Done {
                    read: source.len(),
                    refresh,
                    marks_key: block.marks_key,
                    links: raw.contains("](#") || raw.lines().any(|s| s.starts_with('[') && s.contains("]:")),
                    tail,
                    changes: word_changes(&before, &block.text),
                    marks: block.marks,
                }
            }),
    )
}

fn land(cx: &mut Cx<'_>, b: BufferId, key: ItemKey, done: Done) -> Option<bool> {
    let ed = cx.editor();
    ed.flush(b);
    let buf = ed.buffers.get(b)?;
    let item = buf.items.range(key)?;
    let message = buf.ext.get::<Messages>()?.entries.get(&key)?;
    let start = item.start + message.tail.1;
    let marks_key = (message.tail.1, done.marks_key);
    let refresh = done.refresh || !done.changes.is_empty() || message.marks_key != Some(marks_key);
    if start + done.changes.len_before() + 1 != item.end {
        return None;
    }
    let end = start + done.changes.len_after() + 1;
    if !buffer::rewrite(cx, b, start, &done.changes, Style::Plain) {
        return None;
    }
    let ed = cx.editor();
    let ns = decor::namespace(ed, "agents.markdown");
    let buf = ed.buffers.get_mut(b)?;
    if start == item.start
        && done
            .changes
            .edits()
            .first()
            .is_some_and(|edit| edit.at.start == 0)
    {
        buf.items.set_range(key, start..end);
    }
    if refresh {
        let mut marks = done.marks;
        for mark in &mut marks {
            mark.range = start + mark.range.start..start + mark.range.end;
            // Empty line marks must follow earlier insertions at their anchor.
            if mark.range.is_empty() {
                mark.gravity = (Gravity::Right, Gravity::Right);
            }
        }
        buf.derived().decor.replace(ns, Some(start..end - 1), marks);
    }
    let messages = buf.ext.get_mut::<Messages>()?;
    let message = messages.entries.get_mut(&key)?;
    message.tail = done.tail;
    message.marks_key = Some(marks_key);
    message.drawn = done.read;
    message.fragmented = start != item.start;
    message.links |= done.links;
    message.stale |= message.needs_whole();
    message.busy = message.source.len() > done.read;
    if message.stale && !message.busy {
        messages.page = None;
    }
    Some(message.busy)
}

fn code_offset(row: &CodeRow, column: usize) -> Option<usize> {
    let index = row.parts.partition_point(|(_, at)| *at <= column);
    let (source, at) = row.parts.get(index.saturating_sub(1))?;
    Some(source.start + column.saturating_sub(*at).min(source.len()))
}

/// Take the bytes between the two selected ends of each block. This keeps tabs and
/// whitespace at wrap points, even when neither was drawn verbatim.
pub(super) fn copy(ed: &Editor, b: BufferId, selection: Range<Pos>) -> Option<String> {
    let buf = ed.buffers.get(b)?;
    let text = buf.text();
    let filter = DecorFilter {
        namespaces: Some(vec![ed.reg.namespaces.id("agents.markdown")?]),
        ..DecorFilter::default()
    };
    let from = text.line_range(text.line_of(selection.start)).start;
    let mut rows = buf
        .decor()
        .query(from..selection.end + 1, &filter)
        .filter_map(|(r, _, d)| Some((r.start, d.data.as_ref()?.downcast_ref::<CodeRow>()?)))
        .peekable();
    rows.peek()?;
    let mut output = String::new();
    let mut pos = selection.start;
    while let Some((start, row)) = rows.next() {
        if pos < start {
            output.push_str(&text.slice(pos..start).to_cow());
        }
        let first = code_offset(row, pos.saturating_sub(start))?;
        let mut last = (start, row);
        while let Some(next) = rows.next_if(|(_, next)| Arc::ptr_eq(&next.block, &row.block)) {
            last = next;
        }
        pos = selection.end.min(text.line_range(text.line_of(last.0)).end);
        let end = code_offset(last.1, pos - last.0)?;
        output.push_str(row.block.get(first..end)?);
    }
    output.push_str(&text.slice(pos..selection.end).to_cow());
    Some(output)
}

/// A whole answer quoted with the composer keeps its Markdown.
pub(crate) fn original(ed: &Editor, b: BufferId, selection: Range<Pos>) -> Option<&Text> {
    let buf = ed.buffers.get(b)?;
    let key = buf.items.at(selection.start)?;
    let item = buf.items.range(key)?;
    let message = buf.ext.get::<Messages>()?.entries.get(&key)?;
    if selection.is_empty() || selection.end > item.end || message.drawn != message.source.len() {
        return None;
    }
    let text = buf.text();
    let blank = |range| text.chunks(range).all(|part| part.trim().is_empty());
    (blank(item.start..selection.start) && blank(selection.end..item.end)).then_some(&message.source)
}
