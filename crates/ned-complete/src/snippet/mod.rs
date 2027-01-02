// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! One snippet engine for the language servers' snippet completions and the user's own snippets,
//! in the LSP snippet syntax ([`syntax`]).

mod active;
mod lua;
mod provider;
pub mod syntax;
pub mod table;

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, Pos, SubId, ViewId};
use ned_core::buffer::Role;
use ned_core::command::def::CommandKind;
use ned_core::command::{
    ArgValue, Args, CmdFlags, CmdResult, CommandDef, CommandEnd, DelSel, Handler, Invocation,
    PostInvocationHook, StaticPlace,
};
use ned_core::event::EventKind;
use ned_core::event::bus::{Scope, Subscription};
use ned_core::face::palette_face;
use ned_core::keymap::layer::{self, LayerDef, LayerWhen};
use ned_core::keymap::map::{Predicate, define_predicate};
use ned_core::keymap::resolve::KeyCtx;
use ned_core::option::opt;
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::{ops, rect, run_each};
use ned_core::value::{Callback, Value};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_text::{Assoc, ChangeSet, Eol, RegionState, Selection, Text};

pub use self::active::{exclude_import, refresh_merged_edges};
pub use self::syntax::{Template, parse};
pub use self::table::{Origin, Snippet};
use crate::inbuffer::Acceptance;
use crate::session::{self, Choice, SessionSpec};
use crate::source::fixed::StaticSource;
use crate::source::{Candidate, Category};

ned_core::declare_options! {
    /// List matching snippet keys first in the completion popup. Choosing one expands it
    /// at each matching prefix. Use `\<snippet-trigger>\[snippet.expand]` to expand different keys at different cursors.
    pub IN_COMPLETION: bool = "snippet.in_completion", default true, scopes GLOBAL | MODE | BUFFER,
        example false;
    /// Let `\<snippet-fields>\[snippet.next_field]` expand snippet keys typed in fields when the region is inactive.
    /// If any key expands, the other cursors stay in place. Otherwise, move to the next field.
    pub EXPAND_IN_FIELDS: bool = "snippet.expand_in_fields", default false, scopes GLOBAL | MODE | BUFFER,
        example true;
}

pub const EXPAND_MAP: &str = "snippet-trigger";
pub const FIELDS_MAP: &str = "snippet-fields";
pub const EXPANDABLE: &str = "snippet.expandable";
pub const FIELD_TYPING: &str = "snippet.field_typing";

/// The expansion layer's priority: over the minor modes' maps (600), under a modal state's (800).
const PRIORITY: i32 = 610;
/// Field navigation must win over expansion when the selected default is a snippet key.
const FIELDS_PRIORITY: i32 = 620;

/// Allow four extra bytes for the character that determines whether the key starts a word.
fn text_before(text: &Text, head: Pos, reach: usize) -> String {
    let head = head.min(text.len());
    let line = text.line_range(text.line_of(head)).start;
    let from = text.floor_char_boundary(head.saturating_sub(reach + 4)).max(line);
    text.slice(from..head).to_cow().into_owned()
}

/// The leading whitespace before an insertion, stopping at the first nonblank.
fn indent_at(text: &Text, at: Pos) -> String {
    let at = at.min(text.len());
    let start = text.line_range(text.line_of(at)).start;
    let mut indent = String::new();
    for chunk in text.chunks(start..at) {
        let rest = chunk.trim_start_matches([' ', '\t']);
        indent.push_str(&chunk[..chunk.len() - rest.len()]);
        if !rest.is_empty() {
            break;
        }
    }
    indent
}

pub(crate) fn serves(ed: &Editor, buffer: BufferId) -> bool {
    ed.buffers
        .get(buffer)
        .is_some_and(|b| matches!(b.props.role, Role::File | Role::Scratch))
}

fn keyed_at(ed: &Editor, buffer: BufferId, head: Pos) -> Option<(Arc<Snippet>, Range<Pos>)> {
    if !serves(ed, buffer) {
        return None;
    }
    let snippets = table::applying(ed, buffer);
    if snippets.is_empty() {
        return None;
    }
    let before = text_before(
        ed.buffers.get(buffer)?.text(),
        head,
        table::longest_key(&snippets),
    );
    let snippet = table::keyed(&snippets, &before)?;
    let start = head - snippet.key.len();
    Some((snippet, start..head))
}

fn expandable(k: &KeyCtx<'_>) -> bool {
    let ed = k.editor();
    let Some(head) = k
        .view()
        .and_then(|v| ed.views.get(v))
        .map(|v| v.sels.primary().head)
    else {
        return false;
    };
    keyed_at(ed, k.buffer(), head).is_some()
}

fn in_snippet(k: &KeyCtx<'_>) -> bool {
    let ed = k.editor();
    k.view()
        .and_then(|v| ed.views.get(v))
        .is_some_and(|v| active::inside(ed, k.buffer(), v.sels.as_slice()))
}

/// With the region off, `edit.self_insert` would type after the default instead of replacing it.
fn field_typing(k: &KeyCtx<'_>) -> bool {
    let ed = k.editor();
    let Some(v) = k.view().and_then(|v| ed.views.get(v)) else {
        return false;
    };
    let sels = v.sels.as_slice();
    active::mirrored(ed, v.id, k.buffer())
        || !active::typing_edges(ed, v.id).is_empty()
        || (!v.sels.region.is_active()
            && sels.iter().any(|s| {
                s.mark
                    .filter(|m| *m < s.head)
                    .is_some_and(|m| active::untouched(ed, k.buffer(), &(m..s.head)))
            }))
}

fn variable(
    ed: &Editor,
    buffer: BufferId,
    head: Pos,
    selected: &str,
    name: &str,
    filters: &[Range<Pos>],
) -> Option<String> {
    let b = ed.buffers.get(buffer)?;
    let text = b.text();
    let line = text.line_of(head.min(text.len()));
    let path = b.file.as_ref().map(|f| f.path.as_path());
    let file_part = |f: fn(&std::path::Path) -> Option<&std::ffi::OsStr>| {
        path.and_then(f).map(|s| s.to_string_lossy().into_owned())
    };
    let today = || {
        let secs = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        let secs = i64::try_from(secs).ok()?;
        let offset = i64::from(ned_platform::time::load_local().offset_at(secs));
        Some(ned_platform::time::civil_from_days(
            (secs + offset).div_euclid(86_400),
        ))
    };
    Some(match name {
        "TM_SELECTED_TEXT" => selected.to_owned(),
        "TM_CURRENT_LINE" => {
            let r = text.line_range(line);
            // M-SPC may have left several temporary filters on this line.
            let first = filters.partition_point(|f| f.end <= r.start);
            let mut start = r.start;
            let mut original = String::new();
            for f in filters[first..].iter().take_while(|f| f.start < r.end) {
                if start <= f.start && f.end <= r.end {
                    original.push_str(&text.slice(start..f.start).to_cow());
                    start = f.end;
                }
            }
            original.push_str(text.slice(start..r.end).to_cow().trim_end_matches(['\n', '\r']));
            original
        }
        "TM_CURRENT_WORD" => {
            // The lookback is bounded on long lines. A longer word contributes its suffix.
            const WORD_REACH: usize = 256;
            text_before(text, head, WORD_REACH)
                .rsplit(|c: char| !(c.is_alphanumeric() || c == '_'))
                .next()
                .unwrap_or_default()
                .to_owned()
        }
        "TM_LINE_INDEX" => line.to_string(),
        "TM_LINE_NUMBER" => (line + 1).to_string(),
        "TM_FILENAME" => file_part(std::path::Path::file_name)?,
        "TM_FILENAME_BASE" => file_part(std::path::Path::file_stem)?,
        "TM_DIRECTORY" => ned_platform::path::shown(path?.parent()?).into_owned(),
        "TM_FILEPATH" => ned_platform::path::shown(path?).into_owned(),
        "CURRENT_YEAR" => today()?.0.to_string(),
        "CURRENT_YEAR_SHORT" => format!("{:02}", today()?.0 % 100),
        "CURRENT_MONTH" => format!("{:02}", today()?.1),
        "CURRENT_DATE" => format!("{:02}", today()?.2),
        _ => return None,
    })
}

fn template_at(
    ed: &Editor,
    buffer: BufferId,
    prefix: Range<Pos>,
    body: &str,
    filters: &[Range<Pos>],
    remaining: &mut usize,
) -> Result<Template, CmdError> {
    let b = ed.buffers.get(buffer).ok_or(CmdError::Cancelled)?;
    let template = template_unindented_at(ed, buffer, prefix.end, body, "", filters);
    indent_completion(
        template,
        b.text(),
        b.form().text_eol(),
        prefix.start,
        true,
        remaining,
    )
}

/// Resolve variables at this cursor while keeping the snippet's own indentation.
pub fn template_unindented_at(
    ed: &Editor,
    buffer: BufferId,
    at: Pos,
    body: &str,
    selected: &str,
    filters: &[Range<Pos>],
) -> Template {
    parse(body, &|name| variable(ed, buffer, at, selected, name, filters))
}

/// Budget all cursors together before allocating their continuation lines.
/// A language server can request that its indentation be used as written.
pub fn indent_completion(
    mut template: Template,
    text: &Text,
    eol: Eol,
    at: Pos,
    adjust: bool,
    budget: &mut usize,
) -> Result<Template, CmdError> {
    if !adjust {
        for stop in template.stops.values_mut().filter(|s| !s.choices.is_empty()) {
            stop.verbatim_choices = true;
        }
    }
    let indent = if adjust && template.text.contains('\n') {
        indent_at(text, at)
    } else {
        String::new()
    };
    *budget = budget
        .checked_sub(template.indented_len(indent.len(), eol))
        .ok_or_else(|| CmdError::user("The completion would be too large"))?;
    Ok(template.indented(&indent, eol))
}

/// The caller has inserted all templates and mapped the cursors through the edits.
/// Set their first fields together so intermediate selections cannot merge.
pub fn expand_completions<'a>(
    cx: &mut Cx<'_>,
    view: ViewId,
    buffer: BufferId,
    starts: impl IntoIterator<Item = (usize, Pos, &'a Template)>,
) -> Acceptance {
    let ed = cx.editor();
    ed.flush(buffer);
    let Some(v) = ed.views.get(view).filter(|v| v.buffer == buffer) else {
        return Acceptance::Done;
    };
    let mut selections = v.sels.as_slice().to_vec();
    let mut has_choices = false;
    for (index, start, template) in starts {
        let Some(sel) = selections.get_mut(index) else {
            continue;
        };
        *sel = active::record(ed, buffer, start, template);
        has_choices |= template
            .stops
            .values()
            .next()
            .is_some_and(|field| !field.choices.is_empty());
    }
    active::separate_fields(&mut selections);
    ed.views[view].sels.update(|i, s| *s = selections[i]);
    active::settle(ed, view, buffer);
    let core = cx.core();
    if has_choices && let Some(inv) = core.invocation().filter(|i| i.view == view && i.buffer == buffer) {
        return Acceptance::Waits(Box::pin(async move { choose(&core, &inv).await }));
    }
    Acceptance::Done
}

fn expand_keys(cx: &mut Cx<'_>, inv: &Invocation) -> Result<bool, CmdError> {
    let ed = cx.editor();
    if ned_core::view::flushed_buffer_of(ed, inv.view)? != inv.buffer {
        return Err(CmdError::Cancelled);
    }
    let sels = &ed.views[inv.view].sels;
    let primary = sels.primary_index();
    let mut cursors = sels.as_slice().to_vec();
    // Replacing a key can expose a different key under a neighbouring cursor.
    // Match once in the original text, giving overlapping keys to the primary.
    let primary_key = keyed_at(ed, inv.buffer, sels.primary().head).map(|(_, key)| key);
    let b = ed.buffers.get(inv.buffer).ok_or(CmdError::Cancelled)?;
    let mut edits = ChangeSet::builder(b.text().len());
    let mut templates = Vec::new();
    let mut remaining = ned_core::edit::MAX_REPEATED;
    let (mut removed, mut added, mut end) = (0, 0, 0);
    for (i, cursor) in cursors.iter().enumerate() {
        inv.cancel.check()?;
        let Some((snippet, key)) = keyed_at(ed, inv.buffer, cursor.head) else {
            continue;
        };
        if key.start < end
            || (i != primary
                && primary_key
                    .as_ref()
                    .is_some_and(|p| p.start < key.end && key.start < p.end))
        {
            continue;
        }
        let template = template_at(ed, inv.buffer, key.clone(), &snippet.body, &[], &mut remaining)?;
        let at = key.start - removed + added;
        end = key.end;
        removed += key.len();
        added += template.text.len();
        edits.replace(key, &template.text);
        templates.push((i, at, template));
    }
    if templates.is_empty() {
        return Ok(false);
    }
    let edits = edits.build();
    for cursor in &mut cursors {
        cursor.head = edits.map(cursor.head, Assoc::After);
        cursor.mark = cursor.mark.map(|p| edits.map(p, Assoc::Before));
    }
    apply_templates(cx, inv, &edits, templates, cursors, primary)?;
    Ok(true)
}

/// Cancelling the choice prompt leaves the field unchanged and the snippet active.
async fn choose(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    let (view, buffer) = (inv.view, inv.buffer);
    let groups = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(buffer);
        active::current_choices(ed, view, buffer)
    })?;
    for choices in groups {
        let targets = core.read(|r| active::choice_targets(r.editor(), view, buffer, &choices))??;
        let candidates = choices.iter().map(|c| Candidate::new(Arc::clone(c))).collect();
        let source = StaticSource::choices("snippet-choices", Category::Text, candidates);
        let spec = SessionSpec {
            require_match: true,
            ..SessionSpec::new("Choose: ", Rc::new(source))
        };
        let value = match session::pick(core, Asker::of(inv), spec).await {
            Ok(Choice::Candidate(c)) => c.text,
            Ok(Choice::Input(text)) => text,
            Err(CmdError::Quit) => return Ok(()),
            Err(e) => return Err(e),
        };
        core.update(|cx| active::choose(cx, view, buffer, &choices, targets, &value))??;
    }
    Ok(())
}

fn expand(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        if !core.update(|cx| expand_keys(cx, &inv))?? {
            return Err(CmdError::user("No snippet's key before point"));
        }
        choose(&core, &inv).await
    })
}

async fn step(core: AsyncCx, inv: Invocation, forward: bool) -> CmdResult {
    let nested = forward
        && core.update(|cx| {
            let ed = cx.editor();
            ed.flush(inv.buffer);
            let region = ed.views.get(inv.view).is_some_and(|v| v.sels.region.is_active());
            if region || !opt(ed, EXPAND_IN_FIELDS, inv.buffer, inv.view) {
                Ok(false)
            } else {
                expand_keys(cx, &inv)
            }
        })??;
    if !nested {
        core.update(|cx| -> CmdResult {
            active::sync(cx, inv.view, inv.buffer)?;
            active::step(cx.editor(), inv.view, inv.buffer, forward);
            Ok(())
        })??;
    }
    choose(&core, &inv).await
}

fn next_field(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(step(core, inv, true))
}

fn previous_field(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(step(core, inv, false))
}

fn exit(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    active::sync(cx, inv.view, inv.buffer)?;
    let ed = cx.editor();
    active::end_all(ed, inv.buffer);
    ned_core::select::ops::deactivate(ed, inv.view);
    Ok(())
}

fn self_insert(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let Some(ArgValue::Text(text)) = args.get(0) else {
        return Err(CmdError::user("snippet.self_insert runs from a printable key"));
    };
    let Some(text) = ned_core::edit::repeat::typed(cx, inv, text)? else {
        return Ok(());
    };
    let ed = cx.editor();
    let edges = active::typing_edges(ed, inv.view);
    let count = ed.views[inv.view].sels.len();
    let mut inserted = (!edges.is_empty()).then(|| vec![false; count]);
    run_each(cx, inv, |s| {
        let sel = s.selection();
        if let Some(mark) = sel.mark.filter(|m| *m < sel.head) {
            let (field, buffer) = (mark..sel.head, s.buffer());
            if active::untouched(s.cx().editor(), buffer, &field) {
                s.delete(field).map_err(|e| CmdError::user(e.to_string()))?;
                s.set_head(mark);
                s.set_mark(None);
            }
        }
        s.insert(&text).map_err(|e| CmdError::user(e.to_string()))?;
        if let Some(done) = inserted.as_mut().and_then(|v| v.get_mut(s.index())) {
            *done = true;
        }
        Ok(())
    })?;
    let ed = cx.editor();
    let sels = &ed.views[inv.view].sels;
    if let Some(inserted) = inserted
        && sels.len() == count
        && let Some(b) = ed.buffers.get_mut(inv.buffer)
    {
        let anchors = b.derived().anchors;
        for (id, (i, side)) in edges {
            // A protected selection kept its old head. Subtracting the input
            // length there can move a neighbour's mirror into unrelated text.
            if !inserted[i] {
                continue;
            }
            let back = if side == Assoc::Before { text.len() } else { 0 };
            anchors.set(id, sels.as_slice()[i].head.saturating_sub(back));
        }
    }
    active::sync(cx, inv.view, inv.buffer)
}

fn insert(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        // The picker can outlive the regions the user asked to replace.
        let destination = |ed: &mut Editor| {
            let sels = ops::checked_selections(ed, &inv)?;
            let cursors = (sels.generation(), sels.writes(), sels.region, sels.rect);
            let b = ed
                .buffers
                .get(inv.buffer)
                .ok_or_else(ned_core::edit::prepared::changed)?;
            Ok::<_, CmdError>((b.version(), cursors))
        };
        let (candidates, original) = core.update(|cx| {
            let ed = cx.editor();
            let original = destination(ed)?;
            let candidates = table::applying(ed, inv.buffer)
                .iter()
                .map(provider::candidate)
                .collect::<Vec<_>>();
            Ok::<_, CmdError>((candidates, original))
        })??;
        if candidates.is_empty() {
            return Err(CmdError::user("No snippet for this buffer's mode"));
        }
        let source = StaticSource::new("snippets", Category::Custom(Arc::from("snippet")), candidates);
        let spec = SessionSpec {
            require_match: true,
            ..SessionSpec::new("Snippet: ", Rc::new(source))
        };
        let Choice::Candidate(chosen) = session::pick(&core, Asker::of(&inv), spec).await? else {
            return Ok(());
        };
        let Some(snippet) = provider::snippet_of(&chosen) else {
            return Ok(());
        };
        core.update(|cx| {
            if destination(cx.editor())? != original {
                return Err(ned_core::edit::prepared::changed());
            }
            insert_body(cx, &inv, &snippet.body)
        })??;
        choose(&core, &inv).await
    })
}

/// Read every selection from the original text. Register fields only after all
/// the replacements, including any rectangle padding, pass the edit checks.
fn insert_body(cx: &mut Cx<'_>, inv: &Invocation, body: &str) -> CmdResult {
    let ed = cx.editor();
    let block = ops::selected_block(ed, inv)?;
    let sels = &ed.views[inv.view].sels;
    let buffer = ed
        .buffers
        .get(inv.buffer)
        .ok_or_else(ned_core::edit::prepared::changed)?;
    let text = buffer.text();
    let eol = buffer.form().text_eol();
    let primary = block.map_or(sels.primary_index(), ops::BlockEdit::primary_index);
    let pieces: Box<dyn Iterator<Item = rect::Piece> + '_> = match block {
        Some(block) => Box::new(block.pieces(text)),
        None => Box::new(sels.as_slice().iter().map(|s| {
            rect::Piece {
                range: s
                    .range()
                    .filter(|_| sels.region.is_active())
                    .unwrap_or(s.head..s.head),
                short: 0,
            }
        })),
    };
    let mut edits = ChangeSet::builder(text.len());
    let mut templates = Vec::new();
    let mut remaining = ned_core::edit::MAX_REPEATED;
    let (mut removed, mut added) = (0, 0);
    for rect::Piece { range, short } in pieces {
        inv.cancel.check()?;
        let start = range.start;
        let selected = text.slice(range.clone()).to_cow();
        let mut indent = indent_at(text, start);
        // The selected lines already have their indentation. Add the base
        // indent to literal lines before substituting the selection, so
        // fields and mirrors retain blank and outdented lines verbatim.
        let template = if !indent.is_empty() && selected.contains('\n') && body.contains("TM_SELECTED_TEXT") {
            if body.matches('\n').count().saturating_mul(indent.len()) > remaining {
                return Err(CmdError::user("The expanded snippets would be too large"));
            }
            let template = syntax::parse_indented(
                body,
                &|name| variable(ed, inv.buffer, start, &selected, name, &[]),
                &indent,
            );
            indent.clear();
            template
        } else {
            template_unindented_at(ed, inv.buffer, start, body, &selected, &[])
        };
        let pad = short as usize;
        let blank = indent.len() == start - text.line_range(text.line_of(start)).start;
        let extra = if blank { pad } else { 0 };
        remaining = remaining
            .checked_sub(pad)
            .and_then(|n| n.checked_sub(template.indented_len(indent.len() + extra, eol)))
            .ok_or_else(|| {
                if block.is_some() {
                    rect::too_large()
                } else {
                    CmdError::user("The expanded snippets would be too large")
                }
            })?;
        if extra > 0 && template.text.contains('\n') {
            indent.extend(std::iter::repeat_n(' ', extra));
        }
        let template = template.indented(&indent, eol);
        if pad > 0 {
            edits.insert(start, &" ".repeat(pad));
        }
        // Adjacent replacements can coalesce, losing their shared boundary.
        let at = start - removed + added + pad;
        removed += range.len();
        added += pad + template.text.len();
        edits.replace(range, &template.text);
        templates.push((templates.len(), at, template));
    }
    let rows = vec![Selection::at(0); templates.len()];
    apply_templates(cx, inv, &edits.build(), templates, rows, primary)
}

// Register anchors only when all edits are in their final positions.
fn apply_templates(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    edits: &ChangeSet,
    templates: Vec<(usize, Pos, Template)>,
    mut rows: Vec<Selection>,
    primary: usize,
) -> CmdResult {
    cx.edit(inv.buffer)
        .and_then(|mut tx| tx.apply_user_changes(edits))
        .map_err(|e| CmdError::user(e.to_string()))?;
    let ed = cx.editor();
    ed.flush(inv.buffer);
    for (i, at, template) in templates {
        rows[i] = active::record(ed, inv.buffer, at, &template);
    }
    active::separate_fields(&mut rows);
    // Unmatched cursors may have inactive marks spanning another field.
    // Let settle select just the placeholders before showing any regions.
    ed.views[inv.view]
        .sels
        .assign(&rows, primary, RegionState::Inactive, false);
    active::settle(ed, inv.view, inv.buffer);
    Ok(())
}

struct EndLeft;

impl PostInvocationHook for EndLeft {
    fn after(&self, cx: &mut Cx<'_>, ended: &CommandEnd<'_>) {
        let inv = ended.inv;
        let ed = cx.editor();
        let has = ed
            .buffers
            .get(inv.buffer)
            .is_some_and(|b| b.ext.get::<active::Active>().is_some());
        if has {
            let undo = ed
                .reg
                .commands
                .get(ended.command)
                .is_some_and(|d| d.flags.contains(CmdFlags::UNDO));
            if active::after_command(ed, inv.view, inv.buffer, undo) {
                // The command still owns the undo segment. Record shared edges after the mirrors move.
                if let Err(err) = active::sync(cx, inv.view, inv.buffer) {
                    // The original command has committed. Keep the mirror
                    // writes together if a later copy is read-only.
                    cx.rollback(inv.buffer);
                    cx.editor().message_literal(err.to_string());
                    return;
                }
                ned_core::kill::remap_yank(cx.editor(), inv);
                if ned_core::edit::commit::commit_buffer(cx, inv.buffer).is_some() {
                    active::after_command(cx.editor(), inv.view, inv.buffer, false);
                }
            }
        }
    }
}

#[derive(Default)]
struct FileLoad(u64);

fn finish_load(ed: &mut Editor, generation: u64, read: Result<(Vec<table::Snippet>, Vec<String>), String>) {
    if ed.ext.get_or_default::<FileLoad>().0 != generation {
        return;
    }
    let (snippets, errors) = match read {
        Ok(loaded) => loaded,
        Err(error) => {
            ed.messages.push(Arc::from(error));
            return;
        }
    };
    table::replace_files(ed, snippets);
    for error in errors {
        ed.messages.push(Arc::from(error));
    }
}

fn load_files(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let Some(dir) = cx
        .editor()
        .ext
        .get::<ned_platform::dirs::Dirs>()
        .map(|dirs| dirs.config().join(table::DIR))
    else {
        return Ok(Value::Nil);
    };
    let load = cx.editor().ext.get_or_default::<FileLoad>();
    load.0 += 1;
    let generation = load.0;
    let vfs = Arc::clone(&cx.services().vfs);
    cx.spawn(ned_core::TaskScope::Detached, "snippet.load", move |core| {
        Box::pin(async move {
            let read = table::read_dir(&*vfs, &dir).await;
            let _ = core.update(|cx| finish_load(cx.editor(), generation, read));
        })
    });
    Ok(Value::Nil)
}

/// Keep the field selected so the first character typed replaces its default.
fn command(
    reg: &mut Registrar<'_>,
    place: StaticPlace,
    name: &str,
    doc: &str,
    handler: Handler,
) -> Result<(), RegisterError> {
    reg.command(CommandDef {
        kind: CommandKind::PerSelection,
        ..CommandDef::at(place, name, doc, handler)
            .with_flags(CmdFlags::REQUIRES_WRITABLE | CmdFlags::KEEP_SELECTION)
            .on_text()
    })
    .map(|_| ())
}

fn install_commands(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    command(
        reg,
        StaticPlace::Anywhere,
        "snippet.expand",
        "Expand the snippet key before each cursor. Use `\\<snippet-trigger>\\[snippet.expand]` when the \
         primary cursor follows a key, or run the command by name when only other cursors do.",
        Handler::Async(expand),
    )?;
    command(
        reg,
        StaticPlace::States(&["snippet-fields"]),
        "snippet.next_field",
        "In an expanded snippet (`\\<snippet-trigger>\\[snippet.expand]` after a snippet's key): go to the next field, its mirrors taking \
         the text of the one left; past the last field the snippet ends at its final stop.",
        Handler::Async(next_field),
    )?;
    command(
        reg,
        StaticPlace::States(&["snippet-fields"]),
        "snippet.previous_field",
        "In an expanded snippet (`\\<snippet-trigger>\\[snippet.expand]` after a snippet's key): go back to the previous field.",
        Handler::Async(previous_field),
    )?;
    command(
        reg,
        StaticPlace::States(&["snippet-fields"]),
        "snippet.exit",
        "Update mirrors and finish all active snippets in this buffer, leaving the cursors in place.",
        Handler::Sync(exit),
    )?;
    reg.command(CommandDef {
        kind: CommandKind::PerSelection,
        delsel: Some(DelSel::Replace),
        ..CommandDef::at(
        StaticPlace::Internal,
            "snippet.self_insert",
            "In a field with mirrors of an expanded snippet (`\\<snippet-trigger>\\[snippet.expand]` after a snippet's key): insert the \
             typed character at every cursor, the field's mirrors following it in the same undo step.",
            Handler::Sync(self_insert),
        )
        .with_flags(CmdFlags::AMALGAMATE | CmdFlags::REQUIRES_WRITABLE)
        .on_text()
    })?;
    command(
        reg,
        StaticPlace::Anywhere,
        "snippet.insert",
        "Choose one snippet by key and expand it at every cursor, replacing each active selection. \
         In a rectangle, expand once per row.",
        Handler::Async(insert),
    )
}

fn install_layers(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    define_predicate(reg, EXPANDABLE, Predicate::Key(expandable))?;
    define_predicate(reg, FIELD_TYPING, Predicate::Key(field_typing))?;
    for (name, priority, when) in [
        (EXPAND_MAP, PRIORITY, LayerWhen::Always),
        (
            FIELDS_MAP,
            FIELDS_PRIORITY,
            LayerWhen::When(Predicate::Key(in_snippet)),
        ),
    ] {
        let keymap = reg.keymap(name);
        layer::register(
            reg,
            LayerDef {
                name: Arc::from(name),
                priority,
                keymap,
                when,
                owner: ned_base::UnitId::default(),
                registered: 0,
            },
        )?;
    }
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.face(active::FIELD_FACE, palette_face(None, Some("bg-highlight")));
    install_commands(reg)?;
    install_layers(reg)?;
    reg.invocation_observer(Rc::new(active::FollowInsertion));
    reg.post_invocation(Rc::new(EndLeft));
    for kind in [EventKind::StartupDone, EventKind::ConfigReloaded] {
        let owner = reg.unit();
        reg.on(Subscription {
            id: SubId::default(),
            kind,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(load_files)),
            owner,
        });
    }
    lua::install(reg)?;
    provider::install(reg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_completion_budget_includes_every_continuation_line() {
        let text = Text::from("  key");
        let template = parse("é\n\n${1:x}\n", &|_| None);
        let expected = "é\n  \n  x\n  ";
        let mut budget = expected.len() + template.text.len();
        let first = indent_completion(template.clone(), &text, Eol::Lf, 2, true, &mut budget).unwrap();
        assert_eq!(first.text, expected);
        assert_eq!(budget, template.text.len());
        assert!(indent_completion(template.clone(), &text, Eol::Lf, 2, true, &mut budget).is_err());
        let second = indent_completion(template.clone(), &text, Eol::Lf, 2, false, &mut budget).unwrap();
        assert_eq!(second, template);
        assert_eq!(budget, 0);
    }

    #[test]
    fn crlf_counts_only_missing_break_bytes_and_keeps_fields_aligned() {
        let text = Text::from("\tkey\r\n");
        let template = parse("call(\n${1:é}\r\n$1\n)$0", &|_| None);
        let expected = "call(\r\n\té\r\n\té\r\n\t)";
        let mut budget = expected.len() - 1;
        assert!(indent_completion(template.clone(), &text, Eol::CrLf, 1, true, &mut budget).is_err());
        budget += 1;
        let result = indent_completion(template, &text, Eol::CrLf, 1, true, &mut budget).unwrap();
        assert_eq!(budget, 0);
        assert_eq!(result.text, expected);
        let stop = &result.stops[&1];
        assert_eq!(&result.text[stop.field.clone()], "é");
        assert_eq!(&result.text[stop.mirrors[0].clone()], "é");
        assert_eq!(result.exit, expected.len());
    }

    #[test]
    fn a_late_or_failed_load_leaves_the_current_snippets_in_place() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().expect("frame")).expect("view");
            let buffer = ed.views[view].buffer;
            ed.ext.get_or_default::<FileLoad>().0 = 2;
            let current = table::Snippet {
                key: "current".into(),
                mode: None,
                body: "body".into(),
                doc: None,
                origin: table::Origin::File("all.json".into()),
            };
            finish_load(ed, 2, Ok((vec![current], Vec::new())));
            finish_load(ed, 1, Ok((Vec::new(), Vec::new())));
            assert_eq!(table::applying(ed, buffer).len(), 1);
            ed.ext.get_or_default::<FileLoad>().0 = 3;
            finish_load(ed, 3, Err("Permission denied".into()));
            assert_eq!(&*table::applying(ed, buffer)[0].key, "current");
        });
    }
}
