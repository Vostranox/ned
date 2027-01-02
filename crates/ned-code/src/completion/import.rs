// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Imports can arrive with the item or only when asked for it (`completionItem/resolve`).
//! Hold the popup and queued keys briefly so a fast reply can insert the name and import together.
//! A late import joins the name's undo step if the buffer is unchanged.
//! The server may resolve against the original item, the text at request time, or a later sync.
//! Only accept edits whose placement agrees across those versions.

use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, ErrorKind, InvocationId, Kinded, Pos, Version};
use ned_complete::inbuffer::{Acceptance, CompletionRequest};
use ned_core::buffer::Buffer;
use ned_core::edit::commit::commit_buffer;
use ned_core::edit::{Caps, Origin, readonly};
use ned_core::redisplay::modeline::RUNNING_SHOWN_AFTER;
use ned_core::{AsyncCx, CmdError, Cx, Editor, TaskScope, UndoStep};
use ned_lsp::lsp_types::{CompletionItem, TextEdit, request::ResolveCompletionItem};
use ned_lsp::{LspError, PositionEncoding};
use ned_text::{Assoc, ChangeSet, Eol, NodeIx, RegionState, Text};

use super::{Additional, Edit, Insertion, buffer_of, completed, gone, insert, refused, write};
use crate::attach::{self, Prepared, RequestActivity};
use crate::util::symbol_char;

/// How long the accepted text waits for its import.
const HOLD: Duration = Duration::from_millis(150);

const CHANGED: &str = "the file changed before the answer came";

const UNDONE: &str = "it came after an undo, and adding it would end the redo";

type Answer = Result<CompletionItem, LspError>;

struct Asked {
    req: CompletionRequest,
    cursors: Option<Cursors>,
    insertion: Insertion,
    name: Arc<str>,
    prepared: Prepared,
    /// Range in `prepared.synced`, which may be newer than the snapshot that produced the item.
    main: Range<Pos>,
}

/// Mapping an edit through the selections is fine. A new selection, even
/// with the same head, must not be replaced by the completion's fields.
#[derive(PartialEq)]
struct Cursors {
    generation: u64,
    writes: u64,
    count: usize,
    region: RegionState,
    rect: bool,
}

fn cursors(ed: &Editor, req: &CompletionRequest) -> Option<Cursors> {
    let sels = &ed.views.get(req.view).filter(|v| v.buffer == req.buffer)?.sels;
    Some(Cursors {
        generation: sels.generation(),
        writes: sels.writes(),
        count: sels.len(),
        region: sels.region,
        rect: sels.rect,
    })
}

struct Named {
    version: Version,
    text: Text,
    /// Actual extent after earlier cursors expanded, including any snippet fields.
    primary: Range<Pos>,
    /// Fixed parts of all inserted names in this snapshot, primary first.
    ranges: Vec<Range<Pos>>,
    state: NodeIx,
    step: Option<UndoStep>,
}

#[derive(Clone, Copy)]
enum Primary<'a> {
    Pending,
    Inserted(&'a Named),
    Removed,
}

pub(super) fn accept(
    cx: &mut Cx<'_>,
    req: &CompletionRequest,
    mut insertion: Insertion,
    name: &Arc<str>,
) -> Result<Acceptance, CmdError> {
    let ed = cx.editor();
    let source = &insertion.source.synced;
    // A file can change names or servers without a buffer edit. Check even imports
    // that arrived with the item, but sync newer typing only for a resolve request.
    let resolve = insertion.unresolved.take();
    let ready = resolve
        .as_ref()
        .and_then(|_| attach::prepared_now(ed, req.buffer));
    let current = match &ready {
        Some(ready) => Some(&ready.synced),
        None if resolve.is_none() => attach::synced(ed, req.buffer),
        None => None,
    };
    let why = match current {
        None => Some("its language server is not running"),
        Some(now) if now.uri != source.uri => Some(CHANGED),
        Some(now) if now.connection != source.connection => Some("its language server was started again"),
        Some(_)
            if attach::attachment(ed, req.buffer).map(|(_, serial)| serial)
                != Some(insertion.source.serial) =>
        {
            Some(CHANGED)
        }
        Some(now) if resolve.is_some() && buffer_of(ed, req)?.version() != now.version => Some(CHANGED),
        Some(_) => None,
    };
    if let Some(why) = why {
        insertion.additional = None;
        let accepted = insert(cx, req, &insertion, name)?;
        cx.editor().message(may_lack(name, why));
        return Ok(accepted);
    }
    let Some((item, prepared)) = resolve.zip(ready) else {
        return insert(cx, req, &insertion, name);
    };
    let main = completed(ed, req, &insertion)?;
    readonly::user_range(ed, req.buffer, &main).map_err(refused)?;
    let asked = Asked {
        req: req.clone(),
        cursors: cursors(ed, req),
        insertion,
        name: Arc::clone(name),
        prepared,
        main,
    };
    let until = cx.services().clock.now() + HOLD;
    cx.gate().hold_frame_for(req.buffer, HOLD);
    let core = cx.core();
    // Both deadlines can expire in the same turn. Keep queued keys behind the insertion
    // even if the input gate wakes before the import timeout.
    let invocation = core.invocation();
    let held = invocation
        .as_ref()
        .map(|inv| inv.id)
        .filter(|&id| cx.gate().keep_until_prompt(id));
    let cancel = invocation.map_or_else(CancelToken::never, |inv| inv.cancel);
    Ok(Acceptance::Waits(Box::pin(
        asked.insert(core, *item, until, cancel, held),
    )))
}

impl Asked {
    async fn insert(
        self,
        core: AsyncCx,
        item: CompletionItem,
        until: Instant,
        cancel: CancelToken,
        held: Option<InvocationId>,
    ) -> Result<(), CmdError> {
        let (server, token) = (self.prepared.server.clone(), cancel.clone());
        let connection = self.prepared.synced.connection;
        let mut request: LocalBoxFuture<'static, Answer> = Box::pin(async move {
            server
                .request_on::<ResolveCompletionItem>(connection, item, &token)
                .await
        });
        let answer = tokio::select! {
            biased;
            answer = &mut request => Some(answer),
            () = core.sleep_until(until) => None,
        };
        let (named, accepted) = core.update(|cx| {
            cx.gate().release_frame_for(self.req.buffer);
            if let Some(id) = held {
                cx.gate().asks_nothing(id);
            }
            self.insert_now(cx, answer)
        })??;
        if let Some(named) = named {
            let task = self.follow(core.clone(), request, named);
            core.spawn_cooperative(TaskScope::QuitScoped, "lsp.completion_import", cancel, task);
        }
        accepted.finish().await
    }

    fn insert_now(
        &self,
        cx: &mut Cx<'_>,
        answer: Option<Answer>,
    ) -> Result<(Option<Named>, Acceptance), CmdError> {
        let ed = cx.editor();
        ed.flush(self.req.buffer);
        buffer_of(ed, &self.req)?;
        let main = self.typed(ed).ok_or_else(gone)?;
        let answered = answer.is_some();
        let (import, missing) = match answer.map(|answer| self.import(ed, answer, Primary::Pending)) {
            Some(Ok(import)) => (Some(import), None),
            Some(Err(missing)) => (None, Some(missing)),
            None => (None, None),
        };
        let same_cursors = self.cursors.is_some() && self.cursors == cursors(ed, &self.req);
        let additional = match import.as_deref() {
            Some(edits) => Additional::Ready(edits),
            None if answered => Additional::Unavailable,
            None => Additional::Pending,
        };
        let (targets, accepted) = write(
            cx,
            &self.req,
            main,
            &self.insertion,
            &self.name,
            additional,
            same_cursors,
        )?;
        if let Some(missing) = missing {
            cx.editor().message(missing);
        }
        if answered {
            return Ok((None, accepted));
        }
        let step = cx.undo_step();
        // Committed now, so that the version is the name's own.
        commit_buffer(cx, self.req.buffer);
        let b = buffer_of(cx.editor(), &self.req)?;
        let primary = &targets[0];
        let named = Named {
            version: b.version(),
            text: b.text().clone(),
            primary: primary.start..primary.start + primary.template.text.len(),
            ranges: targets.iter().map(super::Replacement::fixed_range).collect(),
            state: b.history().current(),
            step,
        };
        Ok((Some(named), accepted))
    }

    async fn follow(self, core: AsyncCx, mut request: LocalBoxFuture<'static, Answer>, named: Named) {
        let shown = core.services().clock.sleep(RUNNING_SHOWN_AFTER);
        let answer = tokio::select! {
            biased;
            answer = &mut request => answer,
            () = shown => {
                let text = format!("Waiting for {}: {} may need an import", self.server(), self.name);
                let _activity = core.update(|cx| RequestActivity::begin(cx, text));
                request.await
            }
        };
        let _ = core.update(|cx| self.add_import(cx, answer, &named));
    }

    fn add_import(&self, cx: &mut Cx<'_>, answer: Answer, named: &Named) {
        let ed = cx.editor();
        ed.flush(self.req.buffer);
        // A shared import is useful as long as any original completion remains.
        let primary = match ed.buffers.get(self.req.buffer).and_then(|b| named.survivor(b)) {
            Some(0) => Primary::Inserted(named),
            Some(_) => Primary::Removed,
            None => return,
        };
        let message = match self.import(ed, answer, primary) {
            Ok(import) if import.is_empty() => return,
            Ok(_) if can_redo(ed, self.req.buffer) => lacks(&self.name, UNDONE),
            Ok(import) => match self.write_import(cx, import, named.step) {
                Ok(()) => return,
                Err(err) => lacks(&self.name, &err.to_string()),
            },
            Err(missing) => missing,
        };
        cx.editor().message(message);
    }

    fn write_import(
        &self,
        cx: &mut Cx<'_>,
        import: Vec<Edit>,
        step: Option<UndoStep>,
    ) -> Result<(), CmdError> {
        let buffer = self.req.buffer;
        let mut changes = ChangeSet::builder(buffer_of(cx.editor(), &self.req)?.text().len());
        for (range, text) in import {
            changes.replace(range, &text);
        }
        let changes = changes.build();
        // Validate the entire batch before touching any line, as for an immediate import.
        cx.edit_in_step(buffer, Origin::User, Caps::empty(), step)
            .and_then(|mut tx| tx.apply_user_changes(&changes))
            .map_err(refused)?;
        ned_complete::snippet::exclude_import(cx.editor(), &self.req, &changes);
        // There is no command hook for this reply. Record field positions on
        // the actual undo node, whether the import joined the name or not.
        if commit_buffer(cx, buffer).is_some()
            && let Some(b) = cx.editor().buffers.get_mut(buffer)
        {
            ned_complete::snippet::refresh_merged_edges(b);
        }
        Ok(())
    }

    fn server(&self) -> &str {
        self.prepared.server.name()
    }

    fn typed(&self, ed: &Editor) -> Option<Range<Pos>> {
        let b = ed.buffers.get(self.req.buffer)?;
        let asked = &self.prepared.synced;
        let main = moved(&self.main, &since(b, asked.version)?, Assoc::Before)?;
        // An insertion at the left edge can turn a whole receiver into the
        // tail of a longer expression while completionItem/resolve is pending.
        if self.main.start < self.req.prefix.start
            && super::before_receiver(&asked.text, self.main.start)
                != super::before_receiver(b.text(), main.start)
        {
            return None;
        }
        Some(main)
    }

    fn import(&self, ed: &Editor, answer: Answer, primary: Primary<'_>) -> Result<Vec<Edit>, String> {
        let edits = match answer {
            Ok(item) => item.additional_text_edits.unwrap_or_default(),
            // The server knows no such request: it sent all it has with the item.
            Err(LspError::Remote(err)) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(LspError::Cancelled) => return Err(may_lack(&self.name, "the wait was cancelled")),
            Err(LspError::Timeout { .. }) => {
                let why = format!("{} did not answer in time", self.server());
                return Err(may_lack(&self.name, &why));
            }
            Err(err) => return Err(may_lack(&self.name, &err.to_string())),
        };
        if self.already_in(ed, &edits) {
            return Ok(Vec::new());
        }
        self.placed(ed, &edits, primary).ok_or_else(|| {
            if edits.is_empty() {
                may_lack(&self.name, CHANGED)
            } else {
                lacks(&self.name, CHANGED)
            }
        })
    }

    /// Accepting the same item twice may have applied its import already.
    fn already_in(&self, ed: &Editor, edits: &[TextEdit]) -> bool {
        let (asked, source) = (&self.prepared.synced, &self.insertion.source.synced);
        ed.buffers.get(self.req.buffer).is_some_and(|b| {
            self.made_since(b, asked.version, &asked.text, edits)
                || self.made_since(b, source.version, &source.text, edits)
        })
    }

    fn made_since(&self, b: &Buffer, version: Version, text: &Text, edits: &[TextEdit]) -> bool {
        let Some(edits) = ranges(text, self.prepared.encoding, edits) else {
            return false;
        };
        // Coalesce adjacent edits as the buffer does before comparing them.
        let mut wanted = ChangeSet::builder(text.len());
        for (range, text) in edits {
            wanted.replace(range, &edit_text(b, text));
        }
        let wanted = wanted.build();
        let there = |edit| {
            b.changes()
                .steps_since(version)
                .is_some_and(|steps| stands(steps, edit))
        };
        !wanted.is_empty() && wanted.edits().iter().all(there)
    }

    fn placed(&self, ed: &Editor, edits: &[TextEdit], primary: Primary<'_>) -> Option<Vec<Edit>> {
        let b = ed.buffers.get(self.req.buffer)?;
        let (asked, source) = (&self.prepared.synced, &self.insertion.source.synced);
        let later = attach::sent_since(ed, &self.prepared)?;
        let (place, import) = self.placed_from(b, asked.version, &asked.text, edits, primary)?;
        let (at, other) = self.placed_from(b, source.version, &source.text, edits, primary)?;
        // A server that no longer finds the text to complete may answer without edits.
        if other != import || (import.is_empty() && at != place) {
            return None;
        }
        // Later snapshots may include the name, shifting all positions after it.
        let above = import.iter().all(|(range, _)| range.end <= place);
        let agree = later.iter().all(|(version, text)| {
            above
                && self
                    .placed_from(b, *version, text, edits, primary)
                    .is_some_and(|(at, other)| at == place && other == import)
        });
        agree.then_some(import)
    }

    fn placed_from(
        &self,
        b: &Buffer,
        version: Version,
        text: &Text,
        edits: &[TextEdit],
        primary: Primary<'_>,
    ) -> Option<(Pos, Vec<Edit>)> {
        let asked = &self.prepared;
        let since = since(b, version)?;
        let filters = if matches!(primary, Primary::Pending) && b.version() == self.req.version {
            self.req.filter_ranges()
        } else {
            Vec::new()
        };
        // A multiline completion at an earlier cursor can shift the primary to another
        // line. Only the unedited snapshot of that completion has a known new range.
        let main = match primary {
            Primary::Inserted(named)
                if named.ranges.len() > 1 && version == named.version && version == b.version() =>
            {
                named.primary.clone()
            }
            _ => asked.encoding.byte_range(text, asked.range(self.main.clone())),
        };
        let import = ranges(text, asked.encoding, edits)?
            .into_iter()
            .map(|(range, new_text)| {
                let beside = if range.start == main.end && main.start < range.end {
                    Some(Assoc::After)
                } else {
                    (range.end == main.start).then_some(Assoc::Before)
                };
                let placed = place(&range, &new_text, beside, &since, text, b.text(), &filters)?;
                // A surviving secondary name can still need a whole-line import.
                // Inline edits beside the deleted primary belong to that expression.
                if matches!(primary, Primary::Removed)
                    && beside.is_some()
                    && (!range.is_empty()
                        || !whole_lines(&range, &new_text, text)
                        || !whole_lines(&placed, &new_text, b.text()))
                {
                    return None;
                }
                Some((placed, edit_text(b, new_text)))
            })
            .collect::<Option<Vec<Edit>>>()?;
        apart(&import).then(|| (since.map(main.start, Assoc::Before), import))
    }
}

impl Named {
    /// Redo restores the accepted name. Retyping identical text creates a different name.
    fn survivor(&self, b: &Buffer) -> Option<usize> {
        let text = b.text();
        let changes = since(b, self.version);
        let mut history = None;
        self.ranges.iter().position(|range| {
            let place = |since: &ChangeSet| moved(range, since, Assoc::Before);
            let now = changes.as_ref().and_then(place).or_else(|| {
                // Reloading resets the history and pruning can remove this state.
                if b.history_base() > self.version || !b.history().contains(self.state) {
                    return None;
                }
                // The history path excludes edits that have since been undone.
                place(history.get_or_insert_with(|| b.history().plan_goto(self.state).changes.invert(text)))
            });
            now.is_some_and(|now| {
                let there = text
                    .get_slice(now.clone())
                    .is_some_and(|s| s.to_cow() == self.text.slice(range.clone()).to_cow());
                let [before, after] = joined(text, &now);
                let original = joined(&self.text, range);
                there && (!before || original[0]) && (!after || original[1])
            })
        })
    }
}

fn can_redo(ed: &Editor, b: BufferId) -> bool {
    ed.buffers.get(b).is_some_and(|b| b.history().can_redo())
}

fn symbol_at(text: &Text, at: Pos) -> bool {
    text.chunks(at..text.len())
        .next()
        .and_then(|chunk| chunk.chars().next())
        .is_some_and(symbol_char)
}

fn follows_symbol(text: &Text, at: Pos) -> bool {
    at > 0 && symbol_at(text, text.floor_char_boundary(at - 1))
}

pub(super) fn joined(text: &Text, range: &Range<Pos>) -> [bool; 2] {
    [range.start, range.end].map(|at| follows_symbol(text, at) && symbol_at(text, at))
}

/// A deletion may be paired with an insertion. Never clamp a range or keep just part of a batch.
pub(super) fn ranges(text: &Text, encoding: PositionEncoding, edits: &[TextEdit]) -> Option<Vec<Edit>> {
    let mut edits = edits
        .iter()
        .map(|edit| {
            Some((
                encoding.edit_range(text, edit.range)?,
                super::logical_lines(&edit.new_text),
            ))
        })
        .collect::<Option<Vec<_>>>()?;
    edits.sort_by_key(|(range, _)| (range.start, range.end));
    apart(&edits).then_some(edits)
}

pub(super) fn apart(edits: &[Edit]) -> bool {
    edits.windows(2).all(|pair| pair[0].0.end <= pair[1].0.start)
}

/// Match the main completion's line endings without indenting an import.
pub(super) fn edit_text(b: &Buffer, text: String) -> String {
    if b.form().text_eol() == Eol::CrLf && text.contains('\n') {
        text.replace('\n', "\r\n")
    } else {
        text
    }
}

/// An edit stands only if no later step touched its result.
fn stands<'a>(steps: impl Iterator<Item = &'a ChangeSet>, edit: &ned_text::Edit) -> bool {
    let (mut at, mut written) = (Some(edit.at.clone()), None);
    for step in steps {
        written = written.and_then(|written| moved(&written, step, Assoc::Before));
        let made = |e: &ned_text::Edit| at.as_ref() == Some(&e.at) && e.text == edit.text;
        if let Some(i) = step.edits().iter().position(made) {
            written = Some(step.post_range(i));
        }
        at = at.and_then(|at| moved(&at, step, Assoc::Before));
    }
    written.is_some()
}

pub(super) fn since(b: &Buffer, version: Version) -> Option<ChangeSet> {
    if version == b.version() {
        return Some(ChangeSet::empty(b.text().len()));
    }
    b.changes().since(version)
}

/// Whether `changes` replaces or splits a part of `range`; text inserted at its ends does not.
fn touches(changes: &ChangeSet, range: &Range<Pos>) -> bool {
    let edits = changes.edits();
    let first = edits.partition_point(|e| e.at.end <= range.start);
    edits.get(first).is_some_and(|e| e.at.start < range.end)
}

/// Edits beside the completion stay on their original side. Other imports at a changed
/// boundary are safe only when they still insert or replace whole lines.
pub(super) fn place(
    range: &Range<Pos>,
    text: &str,
    beside: Option<Assoc>,
    changes: &ChangeSet,
    old: &Text,
    now: &Text,
    filters: &[Range<Pos>],
) -> Option<Range<Pos>> {
    let edits = changes.edits();
    let first = edits.partition_point(|e| e.at.end < range.start);
    // An M-SPC filter can sit beside or inside a second cursor's server edit.
    // Ignore only an exact insertion. A replacement or any extra typing stays protected.
    let touched = edits[first..]
        .iter()
        .take_while(|e| e.at.start <= range.end)
        .enumerate()
        .any(|(i, edit)| {
            if filters.is_empty() || !edit.at.is_empty() {
                return true;
            }
            let inserted = changes.post_range(first + i);
            let at = filters.partition_point(|f| f.start < inserted.start);
            filters.get(at) != Some(&inserted)
        });
    let to = if touched || range.is_empty() {
        // An insertion after a secondary prefix must follow its verified filter.
        // With an empty prefix a leading import stays before the replacement.
        let after = !touched && !filters.is_empty() && follows_symbol(old, range.start);
        let side = beside.unwrap_or(if after { Assoc::After } else { Assoc::Before });
        moved(range, changes, side)?
    } else {
        changes.map(range.start, Assoc::After)..changes.map(range.end, Assoc::Before)
    };
    // A postfix receiver can be deleted by a separate edit immediately before the word.
    if beside == Some(Assoc::Before)
        && !range.is_empty()
        && text.is_empty()
        && old.line_of(range.start) == old.line_of(range.end)
        && super::before_receiver(old, range.start) != super::before_receiver(now, to.start)
    {
        return None;
    }
    (beside.is_some() || !touched || whole_lines(&to, text, now)).then_some(to)
}

/// The line breaks can belong to either the start or the end of the edit.
fn whole_lines(range: &Range<Pos>, text: &str, now: &Text) -> bool {
    let starts = |p| now.line_range(now.line_of(p)).start == p;
    let ends = |p| now.line_range(now.line_of(p)).end == p;
    (text.ends_with('\n') && starts(range.start) && starts(range.end))
        || (text.starts_with('\n') && ends(range.start) && ends(range.end))
}

/// Exclude insertions at either end. Empty ranges follow the text on `side`
/// and disappear if that text is replaced.
pub(super) fn moved(range: &Range<Pos>, changes: &ChangeSet, side: Assoc) -> Option<Range<Pos>> {
    if range.is_empty() {
        let p = range.start;
        let edits = changes.edits();
        let first = edits.partition_point(|e| e.at.end < p);
        let gone = edits.get(first).is_some_and(|e| match side {
            Assoc::Before => e.at.start < p,
            Assoc::After => e.at.start <= p && p < e.at.end,
        });
        let at = changes.map(p, side);
        return (!gone).then_some(at..at);
    }
    let start = changes.map(range.start, Assoc::After);
    let end = changes.map(range.end, Assoc::Before);
    (!touches(changes, range) && start <= end).then_some(start..end)
}

fn may_lack(name: &str, why: &str) -> String {
    format!("{name} may lack an import: {why}")
}

fn lacks(name: &str, why: &str) -> String {
    format!("{name} lacks its import: {why}")
}
