// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! An import the server sends only when asked for the chosen item (`completionItem/resolve`).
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
use ned_lsp::LspError;
use ned_lsp::lsp_types::{CompletionItem, TextEdit, request::ResolveCompletionItem};
use ned_text::{Assoc, ChangeSet, NodeIx, Text};

use super::{Edit, Insertion, buffer_of, completed, gone, insert, refused, write};
use crate::attach::{self, Prepared, RequestActivity};
use crate::util::{has_reversed_range, symbol_char};

/// How long the accepted text waits for its import.
const HOLD: Duration = Duration::from_millis(150);

const CHANGED: &str = "the file changed before the answer came";

const UNDONE: &str = "it came after an undo, and adding it would end the redo";

type Answer = Result<CompletionItem, LspError>;

struct Asked {
    req: CompletionRequest,
    insertion: Insertion,
    name: Arc<str>,
    prepared: Prepared,
    /// Range in `prepared.synced`, which may be newer than the snapshot that produced the item.
    main: Range<Pos>,
}

struct Named {
    version: Version,
    /// For a snippet, track the text that survives filling in the fields.
    text: String,
    range: Range<Pos>,
    /// Whether a symbol continued across each edge at insertion.
    joined: [bool; 2],
    state: NodeIx,
    step: Option<UndoStep>,
}

pub(super) fn accept(
    cx: &mut Cx<'_>,
    req: &CompletionRequest,
    insertion: Insertion,
    item: CompletionItem,
    name: &Arc<str>,
) -> Result<Acceptance, CmdError> {
    let ed = cx.editor();
    let source = &insertion.source.synced;
    let ready = attach::prepared_now(ed, req.buffer)
        .ok_or("its language server is not running")
        .and_then(|ready| {
            if ready.synced.uri != source.uri {
                Err(CHANGED)
            } else if ready.synced.connection != source.connection {
                Err("its language server was started again")
            } else if buffer_of(ed, req).is_ok_and(|b| b.version() == ready.synced.version) {
                Ok(ready)
            } else {
                Err(CHANGED)
            }
        });
    let prepared = match ready {
        Ok(ready) => ready,
        Err(why) => {
            let accepted = insert(cx, req, &insertion)?;
            cx.editor().message(may_lack(name, why));
            return Ok(accepted);
        }
    };
    let main = completed(ed, req, &insertion)?;
    readonly::user_range(ed, req.buffer, &main).map_err(refused)?;
    let asked = Asked {
        req: req.clone(),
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
        asked.insert(core, item, until, cancel, held),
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
        let (import, missing) = match answer.map(|answer| self.import(ed, answer)) {
            Some(Ok(import)) => (import, None),
            Some(Err(missing)) => (Vec::new(), Some(missing)),
            None => (Vec::new(), None),
        };
        let (range, accepted) = write(cx, &self.req, main, &self.insertion, &import)?;
        if let Some(missing) = missing {
            cx.editor().message(missing);
        }
        if answered {
            return Ok((None, accepted));
        }
        let step = cx.undo_step();
        let text = buffer_of(cx.editor(), &self.req)?
            .text()
            .slice(range.clone())
            .to_string();
        // Committed now, so that the version is the name's own.
        commit_buffer(cx, self.req.buffer);
        let b = buffer_of(cx.editor(), &self.req)?;
        let named = Named {
            version: b.version(),
            text,
            joined: joined(b.text(), &range),
            range,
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
        // Once the name is gone, neither the import nor a warning about it is useful.
        if ed.buffers.get(self.req.buffer).is_none_or(|b| named.gone(b)) {
            return;
        }
        let message = match self.import(ed, answer) {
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
        let import = apart(import);
        let buffer = self.req.buffer;
        // From the last to the first, so that no edit moves the next one.
        cx.edit_in_step(buffer, Origin::User, Caps::empty(), step)
            .and_then(|mut tx| {
                let mut edits = import.iter().rev();
                edits.try_for_each(|(range, text)| tx.replace(range.clone(), text))
            })
            .map_err(|err| {
                cx.rollback(buffer);
                refused(err)
            })
    }

    fn server(&self) -> &str {
        self.prepared.server.name()
    }

    fn typed(&self, ed: &Editor) -> Option<Range<Pos>> {
        let b = ed.buffers.get(self.req.buffer)?;
        moved(
            &self.main,
            &since(b, self.prepared.synced.version)?,
            Assoc::Before,
        )
    }

    fn import(&self, ed: &Editor, answer: Answer) -> Result<Vec<Edit>, String> {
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
        if has_reversed_range(&edits) || self.already_in(ed, &edits) {
            return Ok(Vec::new());
        }
        self.placed(ed, &edits).ok_or_else(|| {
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
        let edits = edits.iter().map(|edit| {
            let range = self.prepared.encoding.byte_range(text, edit.range);
            (range, edit.new_text.clone())
        });
        // Coalesce adjacent edits as the buffer does before comparing them.
        let mut wanted = ChangeSet::builder(text.len());
        for (range, text) in apart(edits.collect()) {
            wanted.replace(range, &text);
        }
        let wanted = wanted.build();
        let there = |edit| {
            b.changes()
                .steps_since(version)
                .is_some_and(|steps| stands(steps, edit))
        };
        !wanted.is_empty() && wanted.edits().iter().all(there)
    }

    fn placed(&self, ed: &Editor, edits: &[TextEdit]) -> Option<Vec<Edit>> {
        let b = ed.buffers.get(self.req.buffer)?;
        let (asked, source) = (&self.prepared.synced, &self.insertion.source.synced);
        let later = attach::sent_since(ed, &self.prepared)?;
        let (place, import) = self.placed_from(b, asked.version, &asked.text, edits)?;
        let (at, other) = self.placed_from(b, source.version, &source.text, edits)?;
        // A server that no longer finds the text to complete may answer without edits.
        if other != import || (import.is_empty() && at != place) {
            return None;
        }
        // Later snapshots may include the name, shifting all positions after it.
        let above = import.iter().all(|(range, _)| range.end <= place);
        let agree = later.iter().all(|(version, text)| {
            above
                && self
                    .placed_from(b, *version, text, edits)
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
    ) -> Option<(Pos, Vec<Edit>)> {
        let asked = &self.prepared;
        let since = since(b, version)?;
        let main = asked.encoding.byte_range(text, asked.range(self.main.clone()));
        let import = edits
            .iter()
            .map(|edit| {
                let range = asked.encoding.byte_range(text, edit.range);
                let beside = if range.start == main.end && main.start < range.end {
                    Some(Assoc::After)
                } else {
                    (range.end == main.start).then_some(Assoc::Before)
                };
                let range = place(&range, &edit.new_text, beside, &since, b.text())?;
                Some((range, edit.new_text.clone()))
            })
            .collect::<Option<Vec<Edit>>>()?;
        Some((since.map(main.start, Assoc::Before), import))
    }
}

impl Named {
    /// Redo restores the accepted name. Retyping identical text creates a different name.
    fn gone(&self, b: &Buffer) -> bool {
        let text = b.text();
        let place = |since: &ChangeSet| moved(&self.range, since, Assoc::Before);
        let now = since(b, self.version)
            .and_then(|since| place(&since))
            .or_else(|| {
                // Reloading resets the history and pruning can remove this state.
                if b.history_base() > self.version || !b.history().contains(self.state) {
                    return None;
                }
                // The history path excludes edits that have since been undone.
                let back = b.history().plan_goto(self.state).changes;
                place(&back.invert(text))
            });
        now.is_none_or(|now| {
            let there = text
                .get_slice(now.clone())
                .is_some_and(|text| text.to_cow() == self.text);
            let [before, after] = joined(text, &now);
            !there || (before && !self.joined[0]) || (after && !self.joined[1])
        })
    }
}

fn can_redo(ed: &Editor, b: BufferId) -> bool {
    ed.buffers.get(b).is_some_and(|b| b.history().can_redo())
}

fn joined(text: &Text, range: &Range<Pos>) -> [bool; 2] {
    let first = |from: Pos| {
        let chunk = text.chunks(from..text.len()).next();
        chunk.and_then(|chunk| chunk.chars().next())
    };
    [range.start, range.end].map(|at| {
        let before = at
            .checked_sub(1)
            .map(|p| text.floor_char_boundary(p))
            .and_then(first);
        before.is_some_and(symbol_char) && first(at).is_some_and(symbol_char)
    })
}

fn apart(mut edits: Vec<Edit>) -> Vec<Edit> {
    edits.sort_by_key(|(range, _)| (range.start, range.end));
    let mut end = 0;
    edits.retain(|(range, _)| {
        let apart = end <= range.start;
        end = end.max(range.end);
        apart
    });
    edits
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
    now: &Text,
) -> Option<Range<Pos>> {
    let to = moved(range, changes, beside.unwrap_or(Assoc::Before))?;
    let edits = changes.edits();
    let first = edits.partition_point(|e| e.at.end < range.start);
    let touched = edits.get(first).is_some_and(|e| e.at.start <= range.end);
    (beside.is_some() || !touched || whole_lines(&to, text, now)).then_some(to)
}

/// The line breaks can belong to either the start or the end of the edit.
fn whole_lines(range: &Range<Pos>, text: &str, now: &Text) -> bool {
    let breaks = |at: Range<Pos>| now.get_slice(at).is_some_and(|text| text.to_cow() == "\n");
    let starts = |p: Pos| p == 0 || breaks(p - 1..p);
    let ends = |p: Pos| p == now.len() || breaks(p..p + 1);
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
