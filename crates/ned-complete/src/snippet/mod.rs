// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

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
use ned_text::{Assoc, ChangeSet, RegionState, Text};

pub use self::syntax::{Template, parse};
pub use self::table::{Origin, Snippet};
use crate::inbuffer::Acceptance;
use crate::session::{self, Choice, SessionSpec};
use crate::source::fixed::StaticSource;
use crate::source::{Candidate, Category};

ned_core::declare_options! {
    /// Whether the completion popup lists the snippets whose key starts with the typed text, before the
    /// other candidates; choosing one expands it as `\<snippet-trigger>\[snippet.expand]` after its key does.
    pub IN_COMPLETION: bool = "snippet.in_completion", default true, scopes GLOBAL | MODE | BUFFER,
        example false;
    /// Whether `\<snippet-fields>\[snippet.next_field]` in a field of an expanded snippet first expands a snippet whose key was typed there;
    /// off, `\<snippet-fields>\[snippet.next_field]` goes to the next field.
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
        .is_some_and(|v| active::inside(ed, k.buffer(), v.sels.primary().head))
}

/// With the region off, `edit.self_insert` would type after the default instead of replacing it.
fn field_typing(k: &KeyCtx<'_>) -> bool {
    let ed = k.editor();
    let Some(v) = k.view().and_then(|v| ed.views.get(v)) else {
        return false;
    };
    let sels = v.sels.as_slice();
    let heads: Vec<Pos> = sels.iter().map(|s| s.head).collect();
    active::mirrored(ed, k.buffer(), &heads)
        || (!v.sels.region.is_active()
            && sels.iter().any(|s| {
                s.mark
                    .filter(|m| *m < s.head)
                    .is_some_and(|m| active::untouched(ed, k.buffer(), &(m..s.head)))
            }))
}

fn variable(ed: &Editor, buffer: BufferId, head: Pos, selected: &str, name: &str) -> Option<String> {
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
            text.slice(r).to_cow().trim_end_matches(['\n', '\r']).to_owned()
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

pub fn template_at(ed: &Editor, buffer: BufferId, at: Pos, body: &str, selected: &str) -> Template {
    let indent = ed
        .buffers
        .get(buffer)
        .map(|b| indent_at(b.text(), at))
        .unwrap_or_default();
    parse(body, &|name| variable(ed, buffer, at, selected, name)).indented(&indent)
}

/// LSP completion has already inserted `template` at `start` along with its other edits.
/// The accepting command awaits the first field's choice.
pub fn expand_lsp(
    cx: &mut Cx<'_>,
    view: ViewId,
    buffer: BufferId,
    start: Pos,
    template: &Template,
) -> Acceptance {
    let ed = cx.editor();
    let sel = active::record(ed, buffer, start, template);
    if let Some(v) = ed.views.get_mut(view) {
        v.sels.set(v.sels.primary_index(), sel);
    }
    active::settle(ed, view, buffer);
    let core = cx.core();
    if template
        .stops
        .values()
        .next()
        .is_some_and(|field| !field.choices.is_empty())
        && let Some(inv) = core.invocation().filter(|i| i.view == view && i.buffer == buffer)
    {
        return accept_choices(core, inv);
    }
    Acceptance::Done
}

fn accept_choices(core: AsyncCx, inv: Invocation) -> Acceptance {
    Acceptance::Waits(Box::pin(async move { choose(&core, &inv).await }))
}

fn expand_keys(cx: &mut Cx<'_>, inv: &Invocation) -> Result<bool, CmdError> {
    expand_each(cx, inv, keyed_at)
}

fn expand_each(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    find: impl Fn(&Editor, BufferId, Pos) -> Option<(Arc<Snippet>, Range<Pos>)>,
) -> Result<bool, CmdError> {
    let mut expanded = false;
    run_each(cx, inv, |s| {
        let head = s.selection().head;
        let buffer = s.buffer();
        let Some((snippet, key)) = find(s.cx().editor(), buffer, head) else {
            return Ok(());
        };
        let template = template_at(s.cx().editor(), buffer, key.start, &snippet.body, "");
        s.replace(key.clone(), &template.text)
            .map_err(|e| CmdError::user(e.to_string()))?;
        let sel = active::record(s.cx().editor(), buffer, key.start, &template);
        s.set_head(sel.head);
        s.set_mark(sel.mark);
        expanded = true;
        Ok(())
    })?;
    if expanded {
        active::settle(cx.editor(), inv.view, inv.buffer);
    }
    Ok(expanded)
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
        core.update(|cx| active::choose(cx, view, buffer, &choices, &value))??;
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
        s.insert(&text).map_err(|e| CmdError::user(e.to_string()))
    })?;
    active::sync(cx, inv.view, inv.buffer)
}

fn insert(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let candidates = core.update(|cx| {
            table::applying(cx.editor(), inv.buffer)
                .iter()
                .map(provider::candidate)
                .collect::<Vec<_>>()
        })?;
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
        core.update(|cx| insert_body(cx, &inv, &snippet.body))??;
        choose(&core, &inv).await
    })
}

/// Expand against the original rows. Fields belong to the snippet text after any padding,
/// and are registered only once the whole rectangle has passed the edit checks.
fn insert_block(cx: &mut Cx<'_>, inv: &Invocation, body: &str, block: ops::BlockEdit) -> CmdResult {
    let ed = cx.editor();
    let text = ed
        .buffers
        .get(inv.buffer)
        .ok_or_else(ned_core::edit::prepared::changed)?
        .text();
    let mut edits = ChangeSet::builder(text.len());
    let mut templates = Vec::new();
    let mut remaining = ned_core::edit::MAX_REPEATED;
    for rect::Piece { range, short } in block.pieces(text) {
        inv.cancel.check()?;
        let start = range.start;
        let selected = text.slice(range.clone()).to_cow();
        let template = parse(body, &|name| variable(ed, inv.buffer, start, &selected, name));
        let mut indent = indent_at(text, start);
        let pad = short as usize;
        let blank = indent.len() == start - text.line_range(text.line_of(start)).start;
        let extra = if blank { pad } else { 0 };
        let breaks = template.text.matches('\n').count();
        remaining = remaining
            .checked_sub(pad)
            .and_then(|n| n.checked_sub(template.text.len()))
            .and_then(|n| n.checked_sub(breaks.saturating_mul(indent.len() + extra)))
            .ok_or_else(rect::too_large)?;
        if breaks > 0 {
            indent.extend(std::iter::repeat_n(' ', extra));
        }
        let template = template.indented(&indent);
        if pad > 0 {
            edits.insert(start, &" ".repeat(pad));
        }
        edits.replace(range, &template.text);
        templates.push((start, pad, template));
    }
    let edits = edits.build();
    cx.edit(inv.buffer)
        .and_then(|mut tx| tx.apply_user_changes(&edits))
        .map_err(|e| CmdError::user(e.to_string()))?;
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let rows: Vec<_> = templates
        .into_iter()
        .map(|(start, pad, template)| {
            let at = edits.map(start, Assoc::Before) + pad;
            active::record(ed, inv.buffer, at, &template)
        })
        .collect();
    ed.views[inv.view]
        .sels
        .assign(&rows, block.primary_index(), RegionState::Active, false);
    active::settle(ed, inv.view, inv.buffer);
    Ok(())
}

fn insert_body(cx: &mut Cx<'_>, inv: &Invocation, body: &str) -> CmdResult {
    let ed = cx.editor();
    if let Some(block) = ops::selected_block(ed, inv)? {
        return insert_block(cx, inv, body, block);
    }
    let region = ed.views.get(inv.view).is_some_and(|v| v.sels.region.is_active());
    run_each(cx, inv, |s| {
        let sel = s.selection();
        let range = sel
            .mark
            .filter(|_| region)
            .map_or(sel.head..sel.head, |m| m.min(sel.head)..m.max(sel.head));
        let buffer = s.buffer();
        let selected = s
            .cx()
            .editor()
            .buffers
            .get(buffer)
            .map(|b| b.text().slice(range.clone()).to_cow().into_owned())
            .unwrap_or_default();
        let template = template_at(s.cx().editor(), buffer, range.start, body, &selected);
        s.replace(range.clone(), &template.text)
            .map_err(|e| CmdError::user(e.to_string()))?;
        let at = active::record(s.cx().editor(), buffer, range.start, &template);
        s.set_head(at.head);
        s.set_mark(at.mark);
        Ok(())
    })?;
    active::settle(cx.editor(), inv.view, inv.buffer);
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
                    cx.editor().message_literal(err.to_string());
                } else {
                    ned_core::kill::remap_yank(cx.editor(), inv);
                }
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
        "Expand the snippet whose key is before each cursor (`\\<snippet-trigger>\\[snippet.expand]` right after a snippet's key).",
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
        "In an expanded snippet (`\\<snippet-trigger>\\[snippet.expand]` after a snippet's key): end it where the cursor is, its mirrors \
         taking their fields' text.",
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
        "Choose one of the snippets of the buffer's mode by its key and expand it at every cursor, in \
         place of the region.",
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
    reg.face(active::FIELD_FACE, palette_face(None, Some("bg2")));
    install_commands(reg)?;
    install_layers(reg)?;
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
