// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `Messages` logs every occurrence. `Errors` keeps tracebacks and skips adjacent duplicates.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::SystemTime;

use ned_base::{BufferId, ColumnUnit, Pos, ViewId};
use ned_platform::dirs::Dirs;
use ned_text::{Selection, SelectionSet};
use regex::Regex;

use crate::buffer::BufferSpec;
use crate::command::def::CmdError;
use crate::cx::Cx;
use crate::diagnostics::store::Severity;
use crate::edit::{Caps, Origin};
use crate::editor::Editor;
use crate::event::kinds::EventKind;
use crate::list::index::{FileRef, Item, ItemKind, LocPos, Target};
use crate::registry::{RegisterError, Registrar};

pub const MESSAGES_LIMIT: usize = 1_000;

pub const ERRORS_BUFFER: &str = "Errors";

const ERRORS_KIND: &str = "errors";

#[derive(Clone, Debug, Default)]
pub struct Messages {
    pub buffer: Option<BufferId>,
    lines: VecDeque<Arc<str>>,
    /// The core loop appends these to the buffer once per batch.
    unsynced: Vec<(Arc<str>, Logged)>,
    /// Decorations follow the buffer's lines, which can lag behind the log until the batch ends.
    pub(super) shown: VecDeque<Shown>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Logged {
    Message(Option<Severity>),
    /// Tracebacks share the preceding message's icon and time.
    Continuation,
}

/// `head` is false if trimming the log removed the message's first line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Shown {
    pub(super) lines: u32,
    pub(super) severity: Option<Severity>,
    pub(super) at: SystemTime,
    pub(super) head: bool,
}

impl Messages {
    pub fn push(&mut self, line: impl Into<Arc<str>>) {
        self.record(line.into(), Logged::Message(None));
    }

    pub fn push_as(&mut self, line: impl Into<Arc<str>>, severity: Severity) {
        self.record(line.into(), Logged::Message(Some(severity)));
    }

    pub fn push_continuation(&mut self, lines: impl Into<Arc<str>>) {
        self.record(lines.into(), Logged::Continuation);
    }

    fn record(&mut self, line: Arc<str>, logged: Logged) {
        if self.buffer.is_some() {
            self.unsynced.push((Arc::clone(&line), logged));
        }
        self.lines.push_back(line);
        if self.lines.len() > MESSAGES_LIMIT {
            self.lines.pop_front();
        }
    }

    pub(crate) fn take_unsynced(&mut self) -> Vec<(Arc<str>, Logged)> {
        std::mem::take(&mut self.unsynced)
    }

    pub(super) fn showed(&mut self, appended: &[(Arc<str>, Logged)], dropped: usize, at: SystemTime) {
        for (line, logged) in appended {
            let lines = u32::try_from(line.split('\n').count()).unwrap_or(u32::MAX);
            match (logged, self.shown.back_mut()) {
                (Logged::Continuation, Some(message)) => {
                    message.lines = message.lines.saturating_add(lines);
                }
                (Logged::Continuation, None) => self.shown.push_back(Shown {
                    lines,
                    severity: None,
                    at,
                    head: false,
                }),
                (&Logged::Message(severity), _) => self.shown.push_back(Shown {
                    lines,
                    severity,
                    at,
                    head: true,
                }),
            }
        }
        let mut dropped = u32::try_from(dropped).unwrap_or(u32::MAX);
        while dropped > 0
            && let Some(oldest) = self.shown.front_mut()
        {
            let cut = dropped.min(oldest.lines);
            oldest.lines -= cut;
            oldest.head = false;
            dropped -= cut;
            if oldest.lines == 0 {
                self.shown.pop_front();
            }
        }
    }

    pub fn lines(&self) -> impl Iterator<Item = &Arc<str>> {
        self.lines.iter()
    }

    pub fn last(&self) -> Option<&Arc<str>> {
        self.lines.back()
    }
}

/// Repeated lines fold into the first line of the run, so point goes there.
fn newest_entry(ed: &mut Editor, buffer: BufferId) -> Pos {
    ed.flush(buffer);
    let Some(text) = ed.buffers.get(buffer).map(|b| b.text()) else {
        return 0;
    };
    let lines = text.line_count();
    if lines == 0 {
        return 0;
    }
    let newest = ed.messages.shown.back().map_or(1, |m| m.lines).clamp(1, lines);
    let line = super::messages_look::run_start(text, &ed.messages.shown, lines - newest);
    text.line_range(line).start
}

/// An active region must stop following because `mark.set` can itself log "Mark set".
pub(crate) fn followers(ed: &mut Editor, buffer: BufferId) -> Vec<ViewId> {
    let newest = newest_entry(ed, buffer);
    let end = ed.buffers.get(buffer).map_or(0, |b| b.text().len());
    ed.views
        .iter()
        .filter(|(_, v)| {
            let head = v.sels.primary().head;
            v.buffer == buffer
                && v.sels.len() == 1
                && !v.sels.region.is_active()
                && (head == newest || head == end)
        })
        .map(|(id, _)| id)
        .collect()
}

/// Update saved points too so a later visit opens on the newest entry.
pub(crate) fn follow(ed: &mut Editor, buffer: BufferId, followers: &[ViewId]) {
    let newest = newest_entry(ed, buffer);
    let Editor { views, buffers, .. } = ed;
    let Some(b) = buffers.get_mut(buffer) else {
        return;
    };
    b.output_point = Some(newest);
    b.last_sels = Some(SelectionSet::new(newest));
    for (id, v) in views {
        let history = v.history.previous.iter().chain(&v.history.next);
        for entry in history.filter(|e| e.buffer == buffer) {
            entry.set_head(b, newest);
        }
        if v.buffer == buffer && followers.contains(&id) {
            let primary = v.sels.primary_index();
            let mark = v.sels.primary().mark;
            v.sels.set(
                primary,
                Selection {
                    head: newest,
                    mark,
                    goal: None,
                },
            );
            v.reveal_end = Some(buffer);
            if let Some(seen) = v.seen.as_ref().filter(|s| s.buffer == buffer) {
                seen.set_head(b, newest);
            }
        }
    }
}

/// Restore the buffer's saved point after a window takes it so the next visit also follows.
pub(crate) fn opened(ed: &mut Editor, switched: &[ViewId]) {
    let Some(buffer) = ed.messages.buffer else {
        return;
    };
    let shows = |ed: &Editor, view: ViewId| ed.views.get(view).is_some_and(|v| v.buffer == buffer);
    let taken = ed.buffers.get(buffer).is_some_and(|b| b.last_sels.is_none());
    if !taken && !switched.iter().any(|&view| shows(ed, view)) {
        return;
    }
    let newest = newest_entry(ed, buffer);
    if taken && let Some(b) = ed.buffers.get_mut(buffer) {
        b.last_sels = Some(SelectionSet::new(newest));
    }
    for &view in switched {
        if let Some(v) = ed.views.get_mut(view)
            && v.buffer == buffer
            && v.sels.primary().head >= newest
        {
            v.reveal_end = Some(buffer);
        }
    }
}

pub fn show_newest(ed: &mut Editor, view: ViewId) {
    let Some(buffer) = ed.messages.buffer else {
        return;
    };
    let newest = newest_entry(ed, buffer);
    if let Some(v) = ed.views.get_mut(view).filter(|v| v.buffer == buffer) {
        v.sels = SelectionSet::new(newest);
        v.reveal_end = Some(buffer);
    }
}

/// Without an active region, copy the whole entry including continuation lines.
pub fn copy_at_point(cx: &mut Cx<'_>, inv: &crate::Invocation, _: &crate::command::Args) -> crate::CmdResult {
    let ed = cx.editor();
    if ed.messages.buffer != Some(inv.buffer) {
        return Err(CmdError::user("Open Messages to copy an entry"));
    }
    ed.flush(inv.buffer);
    let sels = &ed
        .views
        .get(inv.view)
        .ok_or_else(|| CmdError::user("No window"))?
        .sels;
    if crate::select::ops::active_region(sels, sels.primary()).is_some() {
        return crate::kill::copy_regions(cx, inv);
    }
    let point = sels.primary().head;
    let text = ed
        .buffers
        .get(inv.buffer)
        .ok_or_else(|| CmdError::user("No Messages buffer"))?
        .text();
    let line = text.line_of(point);
    let mut start = 0;
    for entry in &ed.messages.shown {
        let end = start + entry.lines;
        if line < end {
            let message = text
                .slice(text.line_range(start).start..text.line_range(end - 1).end)
                .to_cow()
                .into_owned();
            crate::kill::kill_new(cx, crate::kill::KillEntry::text(message));
            return Ok(());
        }
        start = end;
    }
    Err(CmdError::user("No message at point"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorEntry {
    /// What failed: a command, a hook, a load unit.
    pub what: Arc<str>,
    pub message: Arc<str>,
    pub detail: Option<Arc<str>>,
}

impl ErrorEntry {
    pub fn new(what: &str, message: &str) -> ErrorEntry {
        ErrorEntry {
            what: Arc::from(what),
            message: Arc::from(message),
            detail: None,
        }
    }

    fn text(&self) -> String {
        let mut text = format!("{}: {}\n", self.what, self.message);
        for line in self.detail.iter().flat_map(|d| d.lines()) {
            text.push_str("  ");
            text.push_str(line.trim_start());
            text.push('\n');
        }
        text
    }
}

#[derive(Default)]
struct ErrorLog {
    buffer: Option<BufferId>,
    pending: Vec<ErrorEntry>,
    last: Option<ErrorEntry>,
}

/// User errors, quits and cancellations are not the editor's errors.
pub fn record_error(ed: &mut Editor, what: &str, err: &CmdError) {
    let detail = match err {
        CmdError::Failed { traceback, .. } => traceback.clone(),
        CmdError::Internal(report) => {
            let parts = [
                report.location.clone(),
                report
                    .backtrace
                    .as_ref()
                    .filter(|t| t.status() != std::backtrace::BacktraceStatus::Disabled)
                    .map(ToString::to_string),
            ];
            let detail = parts.into_iter().flatten().collect::<Vec<_>>().join("\n");
            (!detail.is_empty()).then(|| Arc::from(detail))
        }
        CmdError::ReadDenied { .. } | CmdError::Reentrant { .. } => None,
        CmdError::User(_)
        | CmdError::UserLiteral(_)
        | CmdError::Reported(_)
        | CmdError::Stopped(_)
        | CmdError::Quit
        | CmdError::Cancelled => return,
    };
    record(
        ed,
        ErrorEntry {
            detail,
            ..ErrorEntry::new(what, &err.to_string())
        },
    );
}

pub fn record(ed: &mut Editor, entry: ErrorEntry) {
    ed.ext.get_or_default::<ErrorLog>().pending.push(entry);
}

/// The `file:line` matches in `text`, in order, as `(file, line)` with a Lua chunk's leading `@` dropped.
pub fn sources(text: &str) -> Vec<(PathBuf, u32)> {
    static LOCATION: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?:^|[\s(])@?((?:[A-Za-z]:[\\/])?[^\s:()\[\]]+\.[A-Za-z0-9]+):(\d+)").ok()
    });
    let Some(location) = LOCATION.as_ref() else {
        return Vec::new();
    };
    location
        .captures_iter(text)
        .filter_map(|c| {
            Some((
                PathBuf::from(c.get(1)?.as_str()),
                c.get(2)?.as_str().parse().ok()?,
            ))
        })
        .collect()
}

fn sync(cx: &mut Cx<'_>) {
    let Some(log) = cx.editor().ext.get_mut::<ErrorLog>() else {
        return;
    };
    if log.pending.is_empty() {
        return;
    }
    let pending = std::mem::take(&mut log.pending);
    if cx.editor().ending() {
        return;
    }
    let buffer = errors_buffer(cx);
    for entry in pending {
        append(cx, buffer, entry);
    }
}

fn errors_buffer(cx: &mut Cx<'_>) -> BufferId {
    let ed = cx.editor();
    if let Some(buffer) = ed
        .ext
        .get::<ErrorLog>()
        .and_then(|l| l.buffer)
        .filter(|b| ed.buffers.get(*b).is_some())
    {
        return buffer;
    }
    let buffer = ed.create_singleton(BufferSpec::log(ERRORS_BUFFER).tool(ERRORS_KIND));
    let log = ed.ext.get_or_default::<ErrorLog>();
    log.buffer = Some(buffer);
    log.last = None;
    ed.queue_event(EventKind::BufferCreated, Some(buffer), Vec::new());
    if let Some(list) = crate::mode::named(ed, "list")
        && let Err(err) = crate::mode::activate::set_major(cx, buffer, list)
    {
        tracing::warn!(target: "ned_core", "Errors cannot enter the list mode: {err}");
    }
    buffer
}

fn append(cx: &mut Cx<'_>, buffer: BufferId, entry: ErrorEntry) {
    let log = cx.editor().ext.get_or_default::<ErrorLog>();
    if log.last.as_ref() == Some(&entry) {
        return;
    }
    let text = entry.text();
    cx.editor().flush(buffer);
    let start = cx.editor().buffers.get(buffer).map_or(0, |b| b.text().len());
    let appended = cx
        .edit_with(buffer, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.insert(start, &text));
    if let Err(err) = appended {
        tracing::error!(target: "ned_core", "cannot append to Errors: {err}");
        return;
    }
    let ed = cx.editor();
    ed.flush(buffer);
    ed.ext.get_or_default::<ErrorLog>().last = Some(entry);
    let config = ed.ext.get::<Dirs>().map(|dirs| dirs.config().to_path_buf());
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let mut at = start;
    for line in text.split_inclusive('\n') {
        let range = at..at + line.trim_end_matches('\n').len();
        at += line.len();
        for (file, line_no) in sources(line) {
            let Some(file) = source_file(config.as_deref(), file) else {
                continue;
            };
            let target = Target::Location {
                file: FileRef::Path(file),
                at: LocPos::LineCol {
                    line: line_no,
                    col: 0,
                    unit: ColumnUnit::Char,
                },
                end: None,
            };
            b.items.insert(
                range.clone(),
                Item::new(ItemKind::Message {
                    severity: Severity::Error,
                })
                .with_target(target),
            );
        }
    }
}

/// Relative paths refer to the config directory. Embedded runtime chunks have no file to visit.
fn source_file(config: Option<&Path>, file: PathBuf) -> Option<PathBuf> {
    if file.is_absolute() {
        return Some(file);
    }
    if file.starts_with("ned") {
        return None;
    }
    Some(config?.join(file))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    crate::session::restore::register_singleton(reg, ERRORS_KIND);
    reg.background("prompt.errors", sync);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_sources_keep_their_drive_and_discard_the_column() {
        for path in [r"C:\src\init.lua", "D:/src/init.lua"] {
            assert_eq!(sources(&format!("@{path}:12:2")), vec![(PathBuf::from(path), 12)]);
        }
    }
}
