// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Apply formatter and server output as minimal diffs so even whole-file replacements
//! preserve anchors, cursors, folds and undo. Diff against the original snapshot, then
//! map the edits over intervening changes.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::{Either, LocalBoxFuture};
use ned_base::{BufferId, CancelToken, Pos, Prio, SubId, UnitId, Version, ViewId};
use ned_core::command::args::{ArgValue, Args};
use ned_core::edit::{Caps, Origin};
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::exec::program_applier;
use ned_core::option::{INDENT_TABS, TAB_WIDTH, opt};
use ned_core::project::ask::{self, Use};
use ned_core::project::config::{self, Table};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::ops::{active_region, region_lines};
use ned_core::value::ScriptTask;
use ned_core::{
    AsyncCx, Callback, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation, Reentrant,
    ScriptError, ScriptFn, SourceLoc, Value,
};
use ned_lsp::lsp_types::{self, TextEdit, request as req};
use ned_platform::fs::Bytes;
use ned_platform::fs::ssh::RemoteName;
use ned_proc::spec::Capture;
use ned_proc::{ChildContext, Collector, JobError, JobIo, JobSpec, KillPolicy, Owner, Session};
use ned_text::{Assoc, ChangeSet, ChangeSetBuilder, Edit, PreparedChange, SelSnapshot, Text, line_diff};

use crate::attach::{self, Prepared, lsp_error};
use crate::util::{apply_edits, check_exit, provider_enabled, trust_command};

ned_core::option_enum! {
    /// What formats a buffer (`format.with`).
    pub enum FormatWith {
        /// The language's formatter (the project's `[formatter.<mode>]`, clang-format, rustfmt); the
        /// language server when the language has none.
        Formatter = "formatter",
        /// The language server, while one runs and formats; the language's formatter otherwise.
        Server = "server",
    }
}

ned_core::declare_options! {
    /// What `format.buffer`, `format.region` and `lsp.format_on_save` format with: `formatter`, the
    /// language's formatter (the project's `[formatter.<mode>]` command, else clang-format for C, C++ and
    /// GLSL, rustfmt for Rust) and the language server for a language without one; `server`, the language
    /// server. When the chosen one is missing the other formats, and the message says why.
    pub FORMAT_WITH: FormatWith = "format.with", default FormatWith::Formatter, scopes GLOBAL | MODE,
        flags PERSIST, example FormatWith::Server;
    /// Whether a buffer with a language server is formatted before each save, by the tool `format.with`
    /// chooses, as `format.buffer` formats it.
    pub FORMAT_ON_SAVE: bool = "lsp.format_on_save", default false, scopes GLOBAL, flags PERSIST;
    /// The clang-format program. A path (`~` is your home directory), or a name looked up in `PATH`
    /// (`env.path_prepend` included). `format.buffer` and `format.region` run it for C, C++ and GLSL
    /// (`format.with`); `clang-format` when empty.
    pub CLANG_FORMAT_PROGRAM: Arc<str> = "format.clang_format_program", default Arc::from(CLANG_FORMAT),
        scopes GLOBAL, example Arc::from("/usr/lib/llvm18/bin/clang-format"),
        apply program_applier(CLANG_FORMAT);
    /// The rustfmt program. A path (`~` is your home directory), or a name looked up in `PATH`
    /// (`env.path_prepend` included). `format.buffer` and `format.region` run it for Rust (`format.with`);
    /// `rustfmt` when empty.
    pub RUSTFMT_PROGRAM: Arc<str> = "format.rustfmt_program", default Arc::from(RUSTFMT), scopes GLOBAL,
        example Arc::from("~/.cargo/bin/rustfmt"), apply program_applier(RUSTFMT);
}

const CLANG_FORMAT: &str = "clang-format";

const RUSTFMT: &str = "rustfmt";

pub fn minimal_change(old: &Text, new: &str) -> ChangeSet {
    let lines = line_diff(old, &Text::from(new));
    let mut out = ChangeSet::builder(old.len());
    for edit in lines.edits() {
        let before = old.slice(edit.at.clone()).to_cow();
        refine(&mut out, edit.at.start, &before, &edit.text);
    }
    out.build()
}

fn refine(out: &mut ChangeSetBuilder, start: Pos, before: &str, after: &str) {
    let old_lines: Vec<&str> = before.split_inclusive('\n').collect();
    let new_lines: Vec<&str> = after.split_inclusive('\n').collect();
    if old_lines.len() == new_lines.len() {
        let mut at = start;
        for (old, new) in old_lines.iter().zip(&new_lines) {
            trimmed(out, at, old, new);
            at += old.len();
        }
    } else {
        trimmed(out, start, before, after);
    }
}

fn trimmed(out: &mut ChangeSetBuilder, start: Pos, old: &str, new: &str) {
    if old == new {
        return;
    }
    let (at, replacement) = ned_text::diff::changed_text(old, new);
    out.replace(start + at.start..start + at.end, replacement);
}

/// Count insertions at either edge as conflicts. The formatter never saw the adjacent text,
/// and two insertions at the same place have no clear order.
fn touches(a: &Range<Pos>, b: &Range<Pos>) -> bool {
    let within = |p: Pos, r: &Range<Pos>| r.start <= p && p <= r.end;
    match (a.is_empty(), b.is_empty()) {
        (true, true) => a.start == b.start,
        (true, false) => within(a.start, b),
        (false, true) => within(b.start, a),
        (false, false) => a.start < b.end && b.start < a.end,
    }
}

/// A move can be two separate edits. A conflict with either invalidates the whole diff.
pub(crate) fn rebase(change: &ChangeSet, since: &ChangeSet) -> Option<ChangeSet> {
    rebase_edits(change, since, touches)
}

/// Workspace edits must apply in full. Insertions at the edges of a replacement stay outside it.
pub(crate) fn rebase_all(change: &ChangeSet, since: &ChangeSet) -> Option<ChangeSet> {
    rebase_edits(change, since, changes_target)
}

fn changes_target(at: &Range<Pos>, typed: &Range<Pos>) -> bool {
    if !at.is_empty() && typed.is_empty() {
        return at.start < typed.start && typed.start < at.end;
    }
    touches(at, typed)
}

fn rebase_edits(
    change: &ChangeSet,
    since: &ChangeSet,
    conflicts: impl Fn(&Range<Pos>, &Range<Pos>) -> bool,
) -> Option<ChangeSet> {
    // A save may have expanded line endings. Its byte offsets cannot be mapped
    // through the edits of a different base.
    if change.len_before() != since.len_before() {
        return None;
    }
    let concurrent = since.edits();
    let mut out = ChangeSet::builder(since.len_after());
    // Both edit lists are sorted and disjoint, so the scan never needs to backtrack.
    let mut next = 0;
    for edit in change.edits() {
        while concurrent.get(next).is_some_and(|c| c.at.end < edit.at.start) {
            next += 1;
        }
        if concurrent[next..]
            .iter()
            .take_while(|c| c.at.start <= edit.at.end)
            .any(|c| conflicts(&edit.at, &c.at))
        {
            return None;
        }
        // Map inward to keep text typed at either edge outside the replacement.
        let start = since.map(edit.at.start, Assoc::After);
        let end = since.map(edit.at.end, Assoc::Before).max(start);
        out.replace(start..end, &edit.text);
    }
    Some(out.build())
}

/// Join neighboring edits to keep the core's work within its 2 ms budget.
const MAX_EDITS: usize = ned_core::files::diff::MAX_EDITS;

/// Keep the individual edits for cursor mapping. A joined edit moves interior positions
/// to its edges.
pub fn bounded_change(old: &Text, change: &ChangeSet) -> Option<ChangeSet> {
    let edits = change.edits();
    if edits.len() <= MAX_EDITS {
        return None;
    }
    let group = edits.len().div_ceil(MAX_EDITS);
    let mut out = ChangeSet::builder(old.len());
    for run in edits.chunks(group) {
        let (Some(first), Some(last)) = (run.first(), run.last()) else {
            continue;
        };
        let mut text = String::new();
        for (k, edit) in run.iter().enumerate() {
            text.push_str(&edit.text);
            if let Some(next) = run.get(k + 1) {
                text.push_str(&old.slice(edit.at.end..next.at.start).to_cow());
            }
        }
        out.replace(first.at.start..last.at.end, &text);
    }
    Some(out.build())
}

fn server_change<'a>(
    text: &Text,
    encoding: ned_lsp::PositionEncoding,
    replies: impl IntoIterator<Item = &'a [TextEdit]>,
    server: &str,
    ranges: &[Range<Pos>],
) -> Result<ChangeSet, CmdError> {
    let eof = encoding.position(text, text.len());
    let lines = text.with_cr_lines();
    let mut candidates = Vec::new();
    let mut formatted = text.clone();
    for (i, edits) in replies.into_iter().enumerate() {
        // Only a document request can use a single oversized edit as a whole-file replacement.
        let whole = ranges.is_empty()
            && matches!(edits, [e] if e.range.start == lsp_types::Position::default() && e.range.end >= eof);
        if !whole && edits.iter().any(|edit| edit.range.end > eof) {
            return Err(CmdError::user(
                "The server sent a formatting edit past the end of the file",
            ));
        }
        if ranges.is_empty() {
            apply_edits(&mut formatted, encoding, edits)?;
            break;
        }
        let start = lines.line_range(lines.line_of(ranges[i].start)).start;
        let end = lines.line_range(lines.line_of(ranges[i].end)).end;
        // Compose each reply separately so same-position insertions retain their server order.
        let change = apply_edits(&mut text.clone(), encoding, edits)?;
        let mut actual = ChangeSet::builder(text.len());
        for edit in change.edits() {
            let before = text.slice(edit.at.clone()).to_cow();
            // Only split a block by line when each line retains its content.
            if spacing_only(&before, &edit.text) {
                refine(&mut actual, edit.at.start, &before, &edit.text);
            } else {
                trimmed(&mut actual, edit.at.start, &before, &edit.text);
            }
        }
        for edit in actual.build().edits() {
            candidates.push((edit.clone(), start <= edit.at.start && edit.at.end <= end));
        }
    }
    if !ranges.is_empty() {
        merge_replies(text, candidates)?.apply(&mut formatted);
    }
    let output = formatted.slice(0..formatted.len()).to_cow();
    if blank_result(text, &output) {
        return Err(CmdError::user(format!(
            "{server} returned no text for nonblank input"
        )));
    }
    Ok(minimal_change(text, &output))
}

fn spacing_only(before: &str, after: &str) -> bool {
    let content = |&b: &u8| !matches!(b, b' ' | b'\t');
    before.bytes().filter(content).eq(after.bytes().filter(content))
}

fn merge_replies(text: &Text, mut edits: Vec<(Edit, bool)>) -> Result<ChangeSet, CmdError> {
    edits.sort_unstable_by_key(|(e, _)| (e.at.start, e.at.end));
    edits.dedup_by(|(a, requested), (b, keep)| {
        if a != b {
            return false;
        }
        *keep |= *requested;
        true
    });
    if edits.windows(2).any(|pair| touches(&pair[0].0.at, &pair[1].0.at)) {
        return Err(CmdError::user("The server sent overlapping edits"));
    }

    // A reflow can remove an argument on one line and insert it on another. If part of
    // the content change falls outside the requests, keep only independent spacing.
    let spacing = |edit: &Edit| spacing_only(&text.slice(edit.at.clone()).to_cow(), &edit.text);
    let complete = edits.iter().all(|(edit, requested)| *requested || spacing(edit));
    let mut result = ChangeSet::builder(text.len());
    for (edit, requested) in edits {
        if requested && (complete || spacing(&edit)) {
            result.replace_shared(edit.at, &edit.text);
        }
    }
    Ok(result.build())
}

/// Count each affected line once in the new text.
pub fn lines_changed(old: &Text, change: &ChangeSet) -> usize {
    let mut shift: i64 = 0;
    let mut last: Option<i64> = None;
    let mut count: i64 = 0;
    for edit in change.edits() {
        let first_old = i64::from(old.line_of(edit.at.start));
        let removed = i64::from(old.line_of(edit.at.end)) - first_old;
        let added = i64::try_from(edit.text.bytes().filter(|&b| b == b'\n').count()).unwrap_or(i64::MAX);
        let first = first_old + shift;
        // Inserting whole lines leaves the following line untouched.
        let whole_lines = edit.text.ends_with('\n')
            && (edit.at.end == 0 || edit.at.end == old.len() || old.rope().byte(edit.at.end - 1) == b'\n');
        let end = first + added - i64::from(whole_lines);
        let from = last.map_or(first, |l| first.max(l + 1));
        if end >= from {
            count += end - from + 1;
        }
        last = Some(last.map_or(end, |l| l.max(end)));
        shift += added - removed;
    }
    usize::try_from(count).unwrap_or(0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Skip {
    Nothing,
    Dropped,
}

/// Prepared change, optional unjoined edits for cursor mapping, and line count.
type Planned = (PreparedChange, Option<ChangeSet>, usize);

/// `since` is `None` for no changes and `Some(None)` for a gap in the change log.
/// Joining edits could erase guards on unchanged text between them.
fn plan(
    text: &Text,
    now: Version,
    change: ChangeSet,
    since: Option<Option<ChangeSet>>,
    guarded: bool,
) -> Result<Planned, Skip> {
    if change.is_empty() {
        return Err(Skip::Nothing);
    }
    let change = match since {
        None => Some(change),
        Some(since) => since.and_then(|since| rebase(&change, &since)),
    };
    let change = change
        .filter(|c| !c.is_empty() && c.len_before() == text.len())
        .ok_or(Skip::Dropped)?;
    let lines = lines_changed(text, &change);
    let joined = if guarded {
        None
    } else {
        bounded_change(text, &change)
    };
    Ok(match joined {
        Some(joined) => (PreparedChange::from_edits(text, now, joined), Some(change), lines),
        None => (PreparedChange::from_edits(text, now, change), None, lines),
    })
}

fn apply_planned(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    prepared: PreparedChange,
    fine: Option<&ChangeSet>,
) -> CmdResult {
    cx.editor().flush(buffer);
    // Guards added since the plan was made would be lost in its joined edits.
    if fine.is_some()
        && cx
            .editor()
            .buffers
            .get(buffer)
            .is_some_and(|b| b.spans().has_guards())
    {
        return Err(ned_core::edit::prepared::changed());
    }
    ned_core::edit::readonly::user_changes(cx.editor(), buffer, fine.unwrap_or(&prepared.changes))
        .map_err(|err| CmdError::user(err.to_string()))?;
    let before: Vec<(ViewId, SelSnapshot, Assoc)> = match fine {
        Some(_) => cx
            .editor()
            .views
            .iter()
            .filter(|(_, v)| v.buffer == buffer)
            .map(|(id, v)| (id, v.sels.snapshot(), v.head_gravity))
            .collect(),
        None => Vec::new(),
    };
    cx.edit_with(buffer, Origin::User, Caps::empty())
        .map_err(|e| CmdError::user(e.to_string()))?
        .apply_prepared(prepared)
        .map_err(ned_core::edit::prepared::refused)?;
    let Some(fine) = fine else {
        return Ok(());
    };
    let ed = cx.editor();
    ed.flush(buffer);
    for (id, sels, head) in before {
        let Some(view) = ed.views.get_mut(id) else {
            continue;
        };
        view.sels.restore(&sels);
        view.sels.map(fine, head);
    }
    Ok(())
}

/// Returns the number of lines changed, zero if already formatted, or `None` for a stale change.
pub(crate) async fn apply_change(
    core: &AsyncCx,
    buffer: BufferId,
    at: Version,
    change: ChangeSet,
    cancel: &CancelToken,
) -> Result<Option<usize>, CmdError> {
    let found = core.read(|r| {
        let b = r.editor().buffers.get(buffer)?;
        let since = (b.version() != at).then(|| b.changes().since(at));
        Some((b.version(), b.text().clone(), since, b.spans().has_guards()))
    })?;
    let (now, text, since, guarded) = found.ok_or_else(|| CmdError::user("The buffer was killed"))?;
    let pool = core.services().cpu.clone();
    let planned = pool
        .run(Prio::Interactive, cancel.clone(), move |_| {
            plan(&text, now, change, since, guarded)
        })
        .await?;
    let (prepared, fine, lines) = match planned {
        Ok(planned) => planned,
        Err(Skip::Nothing) => return Ok(Some(0)),
        Err(Skip::Dropped) => return Ok(None),
    };
    core.update(|cx| {
        cancel.check()?;
        apply_planned(cx, buffer, prepared, fine.as_ref())
    })??;
    Ok(Some(lines))
}

/// The texts [`snapshot`] kept, oldest first, for every buffer together.
#[derive(Default)]
struct Bases(VecDeque<(BufferId, Version, Text)>);

const BASES_KEPT: usize = 16;

/// Take a snapshot before starting an external formatter. Pass its version to [`apply_formatted`]
/// so intervening edits can be preserved.
pub fn snapshot(ed: &mut Editor, b: BufferId) -> Option<Version> {
    ed.flush(b);
    let buffer = ed.buffers.get(b)?;
    let (version, text) = (buffer.version(), buffer.text().clone());
    let bases = &mut ed.ext.get_or_default::<Bases>().0;
    bases.retain(|(id, v, _)| (*id, *v) != (b, version));
    if bases.len() == BASES_KEPT {
        bases.pop_front();
    }
    bases.push_back((b, version, text));
    Some(version)
}

/// Concurrent formatters can share a snapshot, so reading it must leave it in the cache.
fn base_text(ed: &mut Editor, b: BufferId, at: Version) -> Option<Text> {
    let bases = &mut ed.ext.get_or_default::<Bases>().0;
    let kept = bases
        .iter()
        .find(|(id, v, _)| (*id, *v) == (b, at))
        .map(|(_, _, text)| text.clone());
    let buffer = ed.buffers.get(b)?;
    if buffer.version() == at {
        return Some(buffer.text().clone());
    }
    kept.or_else(|| attach::text_at(ed, b, at))
}

/// The base version must still be current, cached by [`snapshot`], or retained by the server sync.
pub async fn apply_formatted(
    core: &AsyncCx,
    buffer: BufferId,
    at: Version,
    formatted: String,
) -> Result<(), CmdError> {
    let base = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(buffer);
        ed.buffers
            .get(buffer)
            .is_some()
            .then(|| base_text(ed, buffer, at))
    })?;
    let Some(base) = base.ok_or_else(|| CmdError::user("The buffer was killed"))? else {
        return Err(CmdError::user(
            "The buffer changed while it was formatted, from a text no longer known",
        ));
    };
    apply_output(core, buffer, at, base, &CancelToken::never(), move |_| {
        Ok(formatted)
    })
    .await
    .map(drop)
}

/// Check and convert potentially large formatter output on the CPU pool.
async fn apply_output<F>(
    core: &AsyncCx,
    buffer: BufferId,
    at: Version,
    base: Text,
    cancel: &CancelToken,
    output: F,
) -> Result<Option<usize>, CmdError>
where
    F: FnOnce(&Text) -> Result<String, CmdError> + Send + 'static,
{
    let pool = core.services().cpu.clone();
    let change = pool
        .run(Prio::Interactive, cancel.clone(), move |_| {
            output(&base).map(|formatted| minimal_change(&base, &formatted))
        })
        .await??;
    apply_change(core, buffer, at, change, cancel).await
}

fn options(ed: &Editor, buffer: BufferId) -> lsp_types::FormattingOptions {
    let view = ed.view_showing(buffer).unwrap_or_default();
    lsp_types::FormattingOptions {
        tab_size: opt(ed, TAB_WIDTH, buffer, view),
        insert_spaces: !opt(ed, INDENT_TABS, buffer, view),
        ..lsp_types::FormattingOptions::default()
    }
}

fn formats(caps: &lsp_types::ServerCapabilities, range: bool) -> bool {
    if range {
        provider_enabled(caps.document_range_formatting_provider.as_ref())
    } else {
        provider_enabled(caps.document_formatting_provider.as_ref())
    }
}

fn offers(prepared: &Prepared, range: bool) -> bool {
    prepared
        .server
        .capabilities()
        .is_some_and(|caps| formats(&caps, range))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Done {
    by: String,
    /// `None` means the edits no longer fit the current text.
    lines: Option<usize>,
    /// A region was requested but the tool formats whole files.
    whole: bool,
}

async fn format_with_server(
    core: &AsyncCx,
    buffer: BufferId,
    range: Option<Region>,
    cancel: &CancelToken,
    progress: Option<&mut Progress>,
) -> Result<Done, CmdError> {
    let prepared = attach::prepare(core, buffer, cancel).await?;
    let by = prepared.server.name().to_string();
    if let Some(progress) = progress {
        core.update(|cx| progress.update(cx, buffer, by.clone()))??;
    }
    if !offers(&prepared, range.is_some()) {
        return Err(CmdError::user(format!(
            "{} does not format",
            prepared.server.name()
        )));
    }
    let options = core.read(|r| options(r.editor(), buffer))?;
    let replies = match &range {
        Some(range) => {
            let ranges = range.checked(prepared.synced.version)?;
            let requests = ranges.iter().map(|span| {
                let params = lsp_types::DocumentRangeFormattingParams {
                    text_document: prepared.document(),
                    range: prepared.range(span.clone()),
                    options: options.clone(),
                    work_done_progress_params: Default::default(),
                };
                prepared
                    .server
                    .request_on::<req::RangeFormatting>(prepared.synced.connection, params, cancel)
            });
            futures_util::future::try_join_all(requests).await
        }
        None => {
            let params = lsp_types::DocumentFormattingParams {
                text_document: prepared.document(),
                options,
                work_done_progress_params: Default::default(),
            };
            prepared
                .server
                .request_on::<req::Formatting>(prepared.synced.connection, params, cancel)
                .await
                .map(|reply| vec![reply])
        }
    }
    .map_err(|err| lsp_error(&err))?;
    if replies
        .iter()
        .all(|reply| reply.as_ref().is_none_or(Vec::is_empty))
    {
        return Ok(Done {
            by,
            lines: Some(0),
            whole: false,
        });
    }
    let (text, encoding) = (prepared.synced.text, prepared.encoding);
    let server = by.clone();
    let pool = core.services().cpu.clone();
    let change = pool
        .run(Prio::Interactive, cancel.clone(), move |_| {
            let ranges = range.as_ref().map_or(&[][..], |r| r.ranges.as_slice());
            let edits = replies.iter().map(|reply| reply.as_deref().unwrap_or_default());
            server_change(&text, encoding, edits, &server, ranges)
        })
        .await??;
    let lines = apply_change(core, buffer, prepared.synced.version, change, cancel).await?;
    Ok(Done {
        by,
        lines,
        whole: false,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Formatter {
    program: OsString,
    args: Vec<OsString>,
    /// The option naming the program, for the error of a missing one; `None` for a project's command.
    option: Option<&'static str>,
    edition: bool,
    ranges: bool,
}

const DEFAULT_EDITION: &str = "2021";

const CONFIG_LIMIT: u64 = 1 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
enum RustConfig {
    Rustfmt(String),
    Manifest(String),
}

/// Check rustfmt files in rustfmt's search order.
const RUST_CONFIGS: [(&str, bool); 3] = [
    (".rustfmt.toml", false),
    ("rustfmt.toml", false),
    ("Cargo.toml", true),
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ManifestEdition {
    package: bool,
    edition: Option<String>,
    inherits: bool,
    workspace: Option<String>,
}

fn manifest_edition(text: &str) -> ManifestEdition {
    let Ok(manifest) = text.parse::<toml::Table>() else {
        return ManifestEdition::default();
    };
    let package = manifest.get("package").and_then(toml::Value::as_table);
    // TOML parses `edition.workspace = true` and `edition = { workspace = true }` alike.
    let edition = package.and_then(|p| p.get("edition"));
    let workspace = manifest
        .get("workspace")
        .and_then(|w| w.get("package"))
        .and_then(|p| p.get("edition"))
        .and_then(toml::Value::as_str);
    ManifestEdition {
        package: package.is_some(),
        edition: edition.and_then(toml::Value::as_str).map(str::to_owned),
        inherits: edition
            .and_then(|e| e.get("workspace"))
            .and_then(toml::Value::as_bool)
            .unwrap_or(false),
        workspace: workspace.map(str::to_owned),
    }
}

fn sets_edition(text: &str) -> bool {
    text.parse::<toml::Table>()
        .is_ok_and(|config| config.contains_key("edition"))
}

/// Cargo's package edition wins over rustfmt.toml, even when inherited from a workspace.
#[derive(Default)]
struct EditionSearch {
    inherits: bool,
    rustfmt: Option<bool>,
}

impl EditionSearch {
    fn read(&mut self, config: &RustConfig) -> Option<String> {
        match config {
            RustConfig::Rustfmt(text) => {
                self.rustfmt.get_or_insert_with(|| sets_edition(text));
                None
            }
            RustConfig::Manifest(text) => {
                let m = manifest_edition(text);
                if self.inherits {
                    return m.workspace;
                }
                if !m.package {
                    return None;
                }
                self.inherits = m.inherits;
                if self.inherits {
                    m.workspace
                } else {
                    // Match Cargo's 2015 default for a package that omits its edition.
                    Some(m.edition.unwrap_or_else(|| String::from("2015")))
                }
            }
        }
    }

    fn fallback(&self) -> Option<String> {
        (self.inherits || self.rustfmt != Some(true)).then(|| String::from(DEFAULT_EDITION))
    }
}

async fn rust_edition(core: &AsyncCx, dir: &Path, cancel: &CancelToken) -> Result<Option<String>, CmdError> {
    let vfs = Arc::clone(&core.services().vfs);
    let mut search = EditionSearch::default();
    for dir in dir.ancestors() {
        for (name, manifest) in RUST_CONFIGS {
            if !manifest && (search.rustfmt.is_some() || search.inherits) {
                continue;
            }
            let path = dir.join(name);
            let read = vfs.read_max(&path, CONFIG_LIMIT);
            if let Ok(bytes) = ned_core::command::args::cancellable(cancel, read).await? {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                let config = if manifest {
                    RustConfig::Manifest(text)
                } else {
                    RustConfig::Rustfmt(text)
                };
                if let Some(edition) = search.read(&config) {
                    return Ok(Some(edition));
                }
            }
        }
    }
    Ok(search.fallback())
}

fn builtin(name: &str, file: &Path, ranges: &[Range<Pos>]) -> Option<Formatter> {
    match name {
        CLANG_FORMAT => {
            // On stdin, clang-format uses the file name to find the nearest .clang-format.
            let mut args = vec![OsString::from("-style=file")];
            let mut assume = OsString::from("--assume-filename=");
            assume.push(file.as_os_str());
            args.push(assume);
            for region in ranges {
                args.push(OsString::from(format!("--offset={}", region.start)));
                args.push(OsString::from(format!("--length={}", region.len())));
            }
            Some(Formatter {
                program: OsString::from(CLANG_FORMAT),
                args,
                option: Some("format.clang_format_program"),
                edition: false,
                ranges: true,
            })
        }
        RUSTFMT => Some(Formatter {
            program: OsString::from(RUSTFMT),
            args: vec![OsString::from("--emit=stdout")],
            option: Some("format.rustfmt_program"),
            edition: true,
            ranges: false,
        }),
        _ => None,
    }
}

fn project_command(entry: &serde_json::Value, file: &Path) -> Option<Formatter> {
    let argv = config::argv(entry)?;
    let (program, args) = argv.split_first()?;
    let path = file.to_string_lossy();
    Some(Formatter {
        program: OsString::from(program),
        args: args
            .iter()
            .map(|a| OsString::from(a.replace("{path}", &path)))
            .collect(),
        option: None,
        edition: false,
        ranges: false,
    })
}

fn formatter_keys(ed: &Editor, buffer: BufferId) -> Vec<Arc<str>> {
    let mode = ed
        .buffers
        .get(buffer)
        .and_then(|b| ed.reg.modes.get(b.major))
        .map(|m| Arc::clone(&m.name));
    let language = ned_core::syntax::languages::language_def(ed, buffer).map(|def| Arc::clone(&def.name));
    mode.into_iter().chain(language).collect()
}

fn formatter_for(ed: &Editor, buffer: BufferId, region: Option<&Region>) -> Result<Formatter, Failed> {
    let b = ed
        .buffers
        .get(buffer)
        .ok_or_else(|| CmdError::user("The buffer was killed"))?;
    let ranges = region
        .map(|r| r.checked(b.version()))
        .transpose()?
        .unwrap_or_default();
    let file =
        ned_core::files::context::save_path(b).map_or_else(|| b.dir.join(&**b.name()), Path::to_path_buf);
    // The job's cwd selects the host. Only filename arguments use its local spelling.
    let file = RemoteName::parse(&file).map_or(file, |name| {
        ned_core::files::remote::hosts(ed)
            .and_then(|hosts| hosts.probe(&name))
            .map_or_else(|| name.path().to_owned(), |probe| name.host_path(&probe.home))
    });
    let def = ned_core::syntax::languages::language_def(ed, buffer);
    let language = def.as_ref().map(|def| Arc::clone(&def.display_name));
    let formatter = def.and_then(|def| def.formatter.clone());
    let keys = formatter_keys(ed, buffer);
    if let Some(part) = config::trusted(ed, &b.dir)
        && let Some((key, entry)) = part.program(Table::Formatter, &keys)
    {
        return project_command(entry, &file).ok_or_else(|| {
            CmdError::user(format!("The project's [formatter.{key}] has no command (cmd)")).into()
        });
    }
    let language = language.ok_or_else(|| CmdError::user("The buffer has no language to format"))?;
    if let Some(found) = formatter.and_then(|formatter| builtin(&formatter, &file, ranges)) {
        return Ok(found);
    }
    if waiting_formatter(ed, &b.dir, &keys) {
        return Err(Failed::Untrusted(language.to_string()));
    }
    Err(CmdError::user(format!("No formatter for {language}")).into())
}

fn waiting_formatter<K: AsRef<str>>(ed: &Editor, dir: &Path, keys: &[K]) -> bool {
    config::files_of(ed, dir)
        .and_then(|files| {
            files
                .parsed()
                .map(|c| c.programs.program(Table::Formatter, keys).is_some())
        })
        .unwrap_or(false)
}

const FORMATTER_OUTPUT_LIMIT: usize = 256 << 20;

/// Truncated output must never replace the buffer.
fn formatter_output(finished: ned_proc::Finished, shown: &str) -> Result<Bytes, CmdError> {
    check_exit(&finished, shown)?;
    if finished.truncated {
        return Err(CmdError::user(format!(
            "{shown}'s output exceeds {} MiB: nothing was changed",
            FORMATTER_OUTPUT_LIMIT >> 20
        )));
    }
    Ok(finished.stdout)
}

fn blank_result(input: &Text, output: &str) -> bool {
    output.trim().is_empty() && input.chunks(0..input.len()).any(|s| !s.trim().is_empty())
}

fn formatted_text(input: &Text, output: Bytes, shown: &str) -> Result<String, CmdError> {
    let text = String::from_utf8(Vec::from(output))
        .map_err(|_| CmdError::user(format!("{shown} printed text that is not UTF-8")))?;
    if blank_result(input, &text) {
        return Err(CmdError::user(format!(
            "{shown} printed no text for nonblank input"
        )));
    }
    Ok(text)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Missing {
    shown: String,
    option: Option<&'static str>,
}

impl Missing {
    fn note(&self) -> String {
        let option = self.option.map(|o| format!(" ({o})")).unwrap_or_default();
        format!("{} is not installed{option}", self.shown)
    }

    fn error(&self) -> CmdError {
        CmdError::user(format!("The formatter {}", self.note()))
    }
}

enum Failed {
    Missing(Missing),
    Untrusted(String),
    Error(CmdError),
}

impl From<CmdError> for Failed {
    fn from(err: CmdError) -> Self {
        Failed::Error(err)
    }
}

impl From<Reentrant> for Failed {
    fn from(err: Reentrant) -> Self {
        Failed::Error(err.into())
    }
}

async fn run_formatter(
    core: &AsyncCx,
    buffer: BufferId,
    formatter: &Formatter,
    text: &Text,
    dir: PathBuf,
    cancel: &CancelToken,
) -> Result<(Bytes, String), Failed> {
    let services = core.services().clone();
    let program = services.jobs.program(OsStr::new(&formatter.program));
    let shown = program.to_string_lossy().into_owned();
    let extra_env = core.read(|r| config::environment(r.editor(), &dir))?;
    let source = text.clone();
    let input = services
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |_| {
            Bytes::from(source.slice(0..source.len()).to_cow().into_owned())
        })
        .await
        .map_err(CmdError::from)?;
    let spec = JobSpec {
        program,
        args: formatter.args.clone(),
        cwd: dir,
        context: ChildContext::Job,
        extra_env,
        io: JobIo::Pipes {
            stdin: true,
            stdout: Capture::Stream,
            stderr: Capture::Stream,
        },
        input: Some(input),
        label: format!("format with {shown}"),
        session: Session::Group,
        owner: Owner::Buffer(buffer),
        kill: KillPolicy::immediate(),
        cancel: cancel.clone(),
        query_on_exit: false,
    };
    let collector = Collector::limited(FORMATTER_OUTPUT_LIMIT);
    if !core.read(|r| r.editor().buffers.get(buffer).is_some())? {
        return Err(CmdError::Cancelled.into());
    }
    let handle = services.jobs.spawn(spec, collector.sink());
    let _running = handle.terminate_on_drop();
    match handle.started().await {
        Ok(_) => {}
        Err(JobError::Cancelled) => return Err(CmdError::Cancelled.into()),
        Err(JobError::Spawn {
            kind: ned_base::ErrorKind::NotFound,
            ..
        }) => {
            return Err(Failed::Missing(Missing {
                shown,
                option: formatter.option,
            }));
        }
        Err(err) => return Err(CmdError::user(format!("{shown}: {err}")).into()),
    }
    let exit = handle.exited().await;
    if cancel.is_cancelled() {
        return Err(CmdError::Cancelled.into());
    }
    let output = formatter_output(collector.finish(exit), &shown)?;
    Ok((output, shown))
}

async fn format_externally(
    core: &AsyncCx,
    buffer: BufferId,
    region: Option<Region>,
    cancel: &CancelToken,
    progress: Option<&mut Progress>,
) -> Result<Done, Failed> {
    // Even a built-in formatter can inherit the project's `[env]`. Check trust before running it.
    let (dir, keys, command) = core.read(|r| {
        let ed = r.editor();
        let dir = ed.buffers.get(buffer).map(|b| b.dir.clone()).unwrap_or_default();
        let command = formatter_for(ed, buffer, region.as_ref())
            .map(|f| trust_command(&f.program, &f.args))
            .unwrap_or_default();
        (dir, formatter_keys(ed, buffer), command)
    })?;
    let wants = Use::Program {
        table: Table::Formatter,
        keys: &keys,
        command: &command,
    };
    ask::settled(core, &dir, wants).await?;
    // A disconnected buffer can have lost the cached home of a relative remote name.
    if let Some((conn, name)) = ned_platform::remote::connection_of(&dir)
        && !ned_platform::path::is_posix_absolute(name.path())
    {
        ned_core::command::args::cancellable(cancel, conn.open())
            .await?
            .map_err(|err| CmdError::failed(ned_base::ErrorKind::of_io(&err), &err))?;
    }
    let found = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(buffer);
        let b = ed
            .buffers
            .get(buffer)
            .ok_or_else(|| CmdError::user("The buffer was killed"))?;
        let version = b.version();
        let formatter = formatter_for(ed, buffer, region.as_ref())?;
        Ok::<_, Failed>((formatter, version, b.text().clone(), b.dir.clone()))
    })??;
    let (mut formatter, version, text, dir) = found;
    if let Some(progress) = progress {
        let tool = core.services().jobs.program(&formatter.program);
        core.update(|cx| progress.update(cx, buffer, tool.to_string_lossy().into_owned()))??;
    }
    let whole = region.is_some() && !formatter.ranges;
    if formatter.edition
        && let Some(edition) = rust_edition(core, &dir, cancel).await?
    {
        formatter
            .args
            .push(OsString::from(format!("--edition={edition}")));
    }
    let (output, shown) = run_formatter(core, buffer, &formatter, &text, dir, cancel).await?;
    let by = Path::new(&shown)
        .file_name()
        .map_or_else(|| shown.clone(), |name| name.to_string_lossy().into_owned());
    let lines = apply_output(core, buffer, version, text, cancel, move |input| {
        formatted_text(input, output, &shown)
    })
    .await?;
    Ok(Done { by, lines, whole })
}

fn server_formats(ed: &Editor, buffer: BufferId, range: bool) -> bool {
    attach::server_for(ed, buffer)
        .and_then(|server| server.capabilities())
        .is_some_and(|caps| formats(&caps, range))
}

/// Count untrusted project entries here so [`format_externally`] can ask for trust.
fn has_formatter(ed: &Editor, buffer: BufferId) -> bool {
    let Some(b) = ed.buffers.get(buffer) else {
        return false;
    };
    let keys = formatter_keys(ed, buffer);
    let trusted =
        config::trusted(ed, &b.dir).is_some_and(|part| part.program(Table::Formatter, &keys).is_some());
    if trusted || waiting_formatter(ed, &b.dir, &keys) {
        return true;
    }
    ned_core::syntax::languages::language_def(ed, buffer)
        .and_then(|def| def.formatter.clone())
        .is_some_and(|name| builtin(&name, Path::new(""), &[]).is_some())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Formatter,
    Server,
}

/// The flag requests a fallback notice only when a preferred server cannot format.
/// Using a server for a language without a formatter is silent.
fn choose(with: FormatWith, formatter: bool, server: bool) -> Option<(Route, bool)> {
    match (with, formatter, server) {
        (FormatWith::Formatter, true, _) => Some((Route::Formatter, false)),
        (_, _, true) => Some((Route::Server, false)),
        (FormatWith::Server, true, false) => Some((Route::Formatter, true)),
        (_, false, false) => None,
    }
}

const NO_SERVER: &str = "no language server formats this buffer";

fn fallback_note(whole: Option<&str>) -> String {
    whole.map_or_else(
        || NO_SERVER.to_owned(),
        |server| format!("{server} does not format a region"),
    )
}

fn untrusted_note(language: &str) -> String {
    format!("the project's {language} formatter is not trusted (\\[project.trust])")
}

fn report(done: &Done, note: Option<&str>) -> String {
    let by = &done.by;
    let mut text = match done.lines {
        Some(0) => format!("Already formatted ({by})"),
        Some(1) => format!("Formatted 1 line with {by}"),
        Some(n) => format!("Formatted {n} lines with {by}"),
        None => format!("Nothing formatted: the text changed meanwhile ({by})"),
    };
    if done.whole {
        text.push_str(&format!("; {by} formats the whole buffer"));
    }
    match note {
        Some(note) => format!("{text}; {note}"),
        None => text,
    }
}

struct Choice {
    route: Route,
    note: Option<String>,
    server: bool,
}

fn pick(ed: &Editor, buffer: BufferId, range: bool, with: Option<FormatWith>) -> Result<Choice, CmdError> {
    let with = with.unwrap_or_else(|| opt(ed, FORMAT_WITH, buffer, ViewId::default()));
    let server = server_formats(ed, buffer, range);
    let whole = (range && !server && server_formats(ed, buffer, false))
        .then(|| attach::server_for(ed, buffer).map(|s| s.name().to_string()))
        .flatten();
    let Some((route, other)) = choose(with, has_formatter(ed, buffer), server) else {
        let language = ned_core::syntax::languages::language_def(ed, buffer)
            .map_or_else(|| String::from("this buffer"), |def| def.display_name.to_string());
        return Err(CmdError::user(match whole {
            Some(server) => format!(
                "Nothing formats a region of {language}: it has no formatter, and {server} does not format a \
                 region (\\[format.buffer] formats the buffer)"
            ),
            None => format!(
                "Nothing formats {language}: it has no formatter, and no language server formats this buffer"
            ),
        }));
    };
    Ok(Choice {
        route,
        note: other.then(|| fallback_note(whole.as_deref())),
        server,
    })
}

#[derive(Clone)]
struct Region {
    ranges: Vec<Range<Pos>>,
    version: Version,
}

impl Region {
    fn checked(&self, version: Version) -> Result<&[Range<Pos>], CmdError> {
        (self.version == version)
            .then_some(self.ranges.as_slice())
            .ok_or_else(ned_core::edit::prepared::changed)
    }
}

struct Progress {
    tool: String,
    work: ned_core::redisplay::modeline::WorkerActivity,
}

impl Progress {
    fn begin(cx: &mut Cx<'_>, buffer: BufferId, tool: String) -> Result<Self, CmdError> {
        let name = cx
            .editor()
            .buffers
            .get(buffer)
            .ok_or_else(|| CmdError::user("The buffer was killed"))?
            .name();
        let message = format!("Formatting {name} with {tool}");
        let work =
            ned_core::redisplay::modeline::WorkerActivity::begin(cx, message, Some("keyboard.quit_dwim"));
        Ok(Self { tool, work })
    }

    fn update(&mut self, cx: &mut Cx<'_>, buffer: BufferId, tool: String) -> CmdResult {
        if self.tool != tool {
            *self = Self::begin(cx, buffer, tool)?;
        }
        Ok(())
    }
}

async fn format(
    core: &AsyncCx,
    buffer: BufferId,
    region: Option<Region>,
    cancel: &CancelToken,
    server_wait: Option<std::time::Duration>,
    choice: Choice,
    mut progress: Option<&mut Progress>,
) -> Result<String, CmdError> {
    let Choice {
        route,
        mut note,
        server,
    } = choice;
    let done = match route {
        Route::Server => serve(core, buffer, region, cancel, server_wait, progress).await?,
        Route::Formatter => {
            match format_externally(core, buffer, region.clone(), cancel, progress.as_deref_mut()).await {
                Ok(done) => done,
                Err(Failed::Missing(missing)) if server => {
                    note = Some(missing.note());
                    serve(core, buffer, region, cancel, server_wait, progress).await?
                }
                Err(Failed::Missing(missing)) => return Err(missing.error()),
                Err(Failed::Untrusted(language)) if server => {
                    note = Some(untrusted_note(&language));
                    serve(core, buffer, region, cancel, server_wait, progress).await?
                }
                Err(Failed::Untrusted(language)) => {
                    return Err(CmdError::user(format!(
                        "No formatter for {language}: the project's is not trusted (\\[project.trust])"
                    )));
                }
                Err(Failed::Error(err)) => return Err(err),
            }
        }
    };
    Ok(report(&done, note.as_deref()))
}

/// The timeout covers both the request and application of the edits.
async fn serve(
    core: &AsyncCx,
    buffer: BufferId,
    region: Option<Region>,
    cancel: &CancelToken,
    wait: Option<std::time::Duration>,
    progress: Option<&mut Progress>,
) -> Result<Done, CmdError> {
    let Some(wait) = wait else {
        return format_with_server(core, buffer, region, cancel, progress).await;
    };
    let mine = cancel.child();
    let formatting = std::pin::pin!(format_with_server(core, buffer, region, &mine, progress));
    let deadline = core.services().clock.now() + wait;
    let late = std::pin::pin!(core.sleep_until(deadline));
    match futures_util::future::select(formatting, late).await {
        Either::Left((done, _)) => done,
        Either::Right(_) => {
            mine.cancel();
            Err(CmdError::user("The language server did not format in time"))
        }
    }
}

fn with_of(args: &Args) -> Result<Option<FormatWith>, CmdError> {
    let name = match args.get(0) {
        None => return Ok(None),
        Some(ArgValue::Text(s) | ArgValue::Value(Value::Str(s))) => s.as_ref(),
        Some(_) => {
            return Err(CmdError::user(
                "The format commands take \"formatter\" or \"server\"",
            ));
        }
    };
    match name {
        "formatter" => Ok(Some(FormatWith::Formatter)),
        "server" => Ok(Some(FormatWith::Server)),
        other => Err(CmdError::user(format!(
            "The format commands take \"formatter\" or \"server\", not {other:?}"
        ))),
    }
}

async fn format_for(
    core: &AsyncCx,
    inv: &Invocation,
    region: Option<Region>,
    with: Option<FormatWith>,
) -> CmdResult {
    let (choice, mut progress) = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        let choice = pick(ed, inv.buffer, region.is_some(), with)?;
        let tool = match choice.route {
            Route::Server => attach::server_for(ed, inv.buffer).map(|s| s.name().to_owned()),
            Route::Formatter => formatter_for(ed, inv.buffer, region.as_ref()).ok().map(|f| {
                cx.services()
                    .jobs
                    .program(&f.program)
                    .to_string_lossy()
                    .into_owned()
            }),
        }
        .unwrap_or_else(|| "project formatter".to_owned());
        Ok::<_, CmdError>((choice, Progress::begin(cx, inv.buffer, tool)?))
    })??;
    let result = format(
        core,
        inv.buffer,
        region,
        &inv.cancel,
        None,
        choice,
        Some(&mut progress),
    )
    .await;
    let work = progress.work;
    match result {
        Ok(said) => core.update(|cx| work.finish(cx, &said))?,
        Err(err) => {
            core.update(|cx| work.finish(cx, &format!("Formatting ended: {err}")))?;
            return Err(err);
        }
    }
    Ok(())
}

fn format_buffer(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let with = with_of(&args)?;
        format_for(&core, &inv, None, with).await
    })
}

fn format_region(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let with = with_of(&args)?;
        let region = core.update(|cx| {
            let ed = cx.editor();
            ed.flush(inv.buffer);
            let view = ed.views.get(inv.view)?;
            let buffer = ed.buffers.get(inv.buffer)?;
            let text = buffer.text().with_cr_lines();
            let mut ranges: Vec<Range<Pos>> = Vec::new();
            for sel in view.sels.as_slice() {
                let Some(mut r) = active_region(&view.sels, sel) else {
                    continue;
                };
                // Exclude the next line when the selection ends at its start, also for CRLF.
                let (first, last) = region_lines(text, &r);
                r.end = r.end.min(text.line_range(last).end).max(r.start);
                if let Some(prev) = ranges.last_mut()
                    && text.line_of(prev.end) >= first
                {
                    prev.end = prev.end.max(r.end);
                } else {
                    ranges.push(r);
                }
            }
            (!ranges.is_empty()).then(|| Region {
                ranges,
                version: buffer.version(),
            })
        })?;
        format_for(&core, &inv, region, with).await
    })
}

const SAVE_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// The save timeout applies only to server formatting, including fallback to the server.
/// Report formatting failures and let the save proceed.
struct FormatOnSave;

impl ScriptFn for FormatOnSave {
    fn call(&self, _core: &AsyncCx, _args: Vec<Value>) -> Result<Value, ScriptError> {
        Ok(Value::Nil)
    }

    fn start(&self, core: &AsyncCx, args: Vec<Value>, cancel: CancelToken) -> ScriptTask {
        let core = core.clone();
        Box::pin(async move {
            let Some(buffer) = args.first().and_then(Value::as_buffer) else {
                return Ok(Value::Nil);
            };
            let choice = core.read(|r| {
                let ed = r.editor();
                if !opt(ed, FORMAT_ON_SAVE, buffer, ViewId::default()) {
                    return None;
                }
                pick(ed, buffer, false, None).ok()
            });
            let Ok(Some(choice)) = choice else {
                return Ok(Value::Nil);
            };
            if let Err(err) = format(&core, buffer, None, &cancel, Some(SAVE_WAIT), choice, None).await {
                let _ = core.update(|cx| cx.editor().report_error("lsp.format_on_save", &err));
            }
            Ok(Value::Nil)
        })
    }

    fn origin(&self) -> SourceLoc {
        SourceLoc {
            file: Arc::from("(Rust) lsp.format_on_save"),
            line: 0,
        }
    }
}

pub(crate) fn subscribe_pre_save(ed: &mut Editor, b: BufferId, unit: UnitId) -> SubId {
    ed.subscribe(Subscription {
        id: Default::default(),
        kind: EventKind::BufferPreSave,
        priority: 0,
        scope: Scope::Buffer(b),
        once: false,
        is_async: false,
        callback: Callback::Script(Rc::new(FormatOnSave)),
        owner: unit,
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(CommandDef::anywhere(
        "format.buffer",
        "Format this buffer with its language's formatter or its language server, as `format.with` chooses, or as \
         its argument says (`\"formatter\"` or `\"server\"`, from Lua).",
        Handler::Async(format_buffer),
    ))?;
    reg.command(CommandDef::anywhere(
        "format.region",
        "Format the active regions or, without one, the whole buffer. \
         Project commands and rustfmt always format the whole buffer.\n\n\
         Pass `\"formatter\"` or `\"server\"` from Lua to override `format.with`. For example, \
         `ned.command.alias(\"format.prefer_external\", \"format.region\", { args = { \"formatter\" } })`.",
        Handler::Async(format_region),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_lsp::PositionEncoding;
    use ned_lsp::lsp_types::{Position, Range as LspRange};

    use super::*;

    fn apply(old: &str, change: &ChangeSet) -> String {
        let mut text = Text::from(old);
        change.apply(&mut text);
        text.slice(0..text.len()).to_cow().into_owned()
    }

    fn finished(stdout: &[u8], truncated: bool) -> ned_proc::Finished {
        ned_proc::Finished {
            exit: ned_proc::ExitInfo {
                status: ned_proc::ExitStatus::Code(0),
                ..ned_proc::ExitInfo::NOT_STARTED
            },
            stdout: Bytes::copy_from_slice(stdout),
            stderr: Bytes::new(),
            truncated,
        }
    }

    #[test]
    fn output_cut_at_the_limit_or_not_utf8_changes_nothing() {
        let whole = formatter_output(finished(b"int x;\n", false), "clang-format").expect("the output");
        let input = Text::from("int x;\n");
        assert_eq!(
            formatted_text(&input, whole, "clang-format").expect("text"),
            "int x;\n"
        );
        let cut = formatter_output(finished(b"int x;\n", true), "clang-format");
        assert!(matches!(cut, Err(CmdError::User(_))));
        let bytes = Bytes::copy_from_slice(b"\xff\xfe");
        assert!(matches!(
            formatted_text(&input, bytes, "rustfmt"),
            Err(CmdError::User(_))
        ));
    }

    #[test]
    fn successful_but_blank_formatter_output_cannot_erase_code() {
        for blank in ["", "\n", "  ", "\t\r\n", "\u{2003}"] {
            let output = formatter_output(finished(blank.as_bytes(), false), "wrapper").expect("exit zero");
            let code = Text::from("\nfn main() {}\n");
            let whitespace = Text::from(" \n");
            let err = formatted_text(&code, output.clone(), "wrapper").unwrap_err();
            assert!(err.to_string().contains("wrapper"));
            assert_eq!(formatted_text(&whitespace, output, "wrapper").unwrap(), blank);

            let from_server = |input: &Text| {
                let encoding = PositionEncoding::Utf16;
                let edit = TextEdit {
                    range: encoding.range(input, 0..input.len()),
                    new_text: blank.to_owned(),
                };
                server_change(input, encoding, [&[edit][..]], "server", &[])
            };
            let err = from_server(&code).unwrap_err();
            assert!(
                err.to_string()
                    .contains("server returned no text for nonblank input")
            );
            assert!(from_server(&whitespace).is_ok());
        }
    }

    #[test]
    fn hunks_of_other_sizes_keep_their_common_ends() {
        let old = "a\nb c\nd\n";
        let new = "a\nb x\ny c\nd\n";
        let change = minimal_change(&Text::from(old), new);
        assert_eq!(apply(old, &change), new);
        assert!(
            change.edits().iter().all(|e| e.at.is_empty()),
            "{:?}",
            change.edits()
        );
        assert!(minimal_change(&Text::from(old), old).is_empty());
        let multibyte = minimal_change(&Text::from("é1é\n"), "é2é\n");
        assert_eq!(multibyte.edits()[0].at, 2..3);
    }

    #[test]
    fn formatting_moves_over_later_edits_only_if_every_edit_fits() {
        let mut format = ChangeSet::builder(20);
        format.replace(2..3, "X").replace(10..11, "Y");
        let format = format.build();
        let mut typed = ChangeSet::builder(20);
        typed.insert(5, "ab");
        let moved = rebase(&format, &typed.build()).expect("both edits fit");
        let at: Vec<Range<Pos>> = moved.edits().iter().map(|e| e.at.clone()).collect();
        assert_eq!(at, [2..3, 12..13]);
        let mut clash = ChangeSet::builder(20);
        clash.delete(9..12);
        assert!(rebase(&format, &clash.build()).is_none());
        let mut both = ChangeSet::builder(20);
        both.delete(1..15);
        assert!(rebase(&format, &both.build()).is_none());
    }

    #[test]
    fn typing_at_the_destination_of_a_move_preserves_the_original_import() {
        let old = Text::from("use b;\nuse c;\nuse d;\nuse a;\n");
        let sorted = minimal_change(&old, "use a;\nuse b;\nuse c;\nuse d;\n");
        let mut typed = ChangeSet::builder(old.len());
        typed.insert(0, "// note\n");
        assert!(rebase(&sorted, &typed.build()).is_none());
    }

    #[test]
    fn text_typed_at_an_edge_of_an_edit_stays() {
        let old = "let x = 1;  \n";
        let mut format = ChangeSet::builder(old.len());
        format.delete(10..12);
        let format = format.build();
        let mut typed = ChangeSet::builder(old.len());
        typed.insert(12, " // note");
        let typed = typed.build();
        assert!(rebase(&format, &typed).is_none(), "typed at its end");
        let mut before = ChangeSet::builder(old.len());
        before.insert(10, "!");
        assert!(rebase(&format, &before.build()).is_none(), "typed at its start");
        let mut insert = ChangeSet::builder(old.len());
        insert.insert(10, "    ");
        let mut replaced = ChangeSet::builder(old.len());
        replaced.replace(4..10, "y = 2;");
        assert!(
            rebase(&insert.build(), &replaced.build()).is_none(),
            "an insertion at the end of a replaced range"
        );
    }

    #[test]
    fn a_workspace_edit_keeps_what_was_typed_beside_its_ranges() {
        let edit = |at: Range<Pos>, text: &str| {
            let mut change = ChangeSet::builder(10);
            change.replace(at, text);
            change.build()
        };
        let rename = edit(3..6, "new");
        assert!(
            rebase_all(&rename, &ChangeSet::empty(9)).is_none(),
            "different bases"
        );
        for (at, moved) in [(3, 4..7), (6, 3..6), (0, 4..7), (9, 3..6)] {
            let change = rebase_all(&rename, &edit(at..at, "x")).expect("beside the range");
            assert_eq!(change.edits()[0].at, moved, "typed at {at}");
        }
        for typed in [4..4, 5..6, 2..4, 0..10] {
            assert!(
                rebase_all(&rename, &edit(typed.clone(), "x")).is_none(),
                "{typed:?}"
            );
        }
        assert!(
            rebase_all(&edit(3..3, "server"), &edit(3..3, "typed")).is_none(),
            "which text comes first would be a guess"
        );
    }

    #[test]
    fn a_partial_edit_past_eof_rejects_the_entire_format() {
        let text = Text::from("fn a() {\n  ping();\n}\nfn b() {}\n");
        let encoding = PositionEncoding::Utf16;
        let edit = |from, to| TextEdit {
            range: LspRange::new(Position::new(from, 0), Position::new(to, 0)),
            new_text: "    ping();\n".to_owned(),
        };
        let format = |edits: &[TextEdit]| server_change(&text, encoding, [edits], "server", &[]);
        assert!(format(&[edit(1, 42)]).is_err());
        assert!(format(&[edit(0, 1), edit(1, 42)]).is_err());
        assert!(format(&[edit(1, 4)]).is_ok(), "end of the final newline");
        assert!(format(&[edit(0, u32::MAX)]).is_ok(), "whole-document replacement");
        let first = TextEdit {
            new_text: "fn a() {\n".into(),
            ..edit(0, 42)
        };
        let selection = 0..8;
        let region = |edits: &[TextEdit]| {
            server_change(
                &text,
                encoding,
                [edits],
                "server",
                std::slice::from_ref(&selection),
            )
        };
        assert!(region(&[first]).is_err());
        assert!(region(&[edit(3, 4)]).unwrap().is_empty());
    }

    #[test]
    fn a_region_never_takes_half_of_a_reflow() {
        let old = "call(a, b,\n    c);";
        let new = "call(a,\n    b, c);";
        let text = Text::from(old);
        let enc = PositionEncoding::Utf16;
        let edit = |at, s: &str| TextEdit {
            range: enc.range(&text, at),
            new_text: s.to_owned(),
        };
        for reply in [
            vec![edit(0..old.len(), new)],
            vec![edit(7..10, ""), edit(15..15, "b, ")],
        ] {
            let format = |span| {
                server_change(
                    &text,
                    enc,
                    [reply.as_slice()],
                    "server",
                    std::slice::from_ref(&span),
                )
                .unwrap()
            };
            for line in [0, 1] {
                assert!(format(text.line_range(line)).is_empty());
            }
            assert_eq!(apply(old, &format(0..old.len())), new);
        }
    }

    #[test]
    fn range_replies_share_edits_but_keep_insertions_in_one_reply_in_order() {
        let old = "a\nkeep\nz\n";
        let text = Text::from(old);
        let enc = PositionEncoding::Utf16;
        let edit = |at, s: &str| TextEdit {
            range: enc.range(&text, at),
            new_text: s.to_owned(),
        };
        let regions = [text.line_range(0), text.line_range(2)];
        let format = |first: &[TextEdit], last: &[TextEdit]| {
            server_change(&text, enc, [first, last], "server", &regions)
        };
        let shared = [edit(1..1, ","), edit(1..1, " "), edit(7..8, "Z")];
        assert_eq!(apply(old, &format(&shared, &shared).unwrap()), "a, \nkeep\nZ\n");
        let block = [edit(0..old.len(), "  a\n  keep\n  z\n")];
        assert_eq!(apply(old, &format(&block, &block).unwrap()), "  a\nkeep\n  z\n");
        assert!(format(&shared, &[edit(1..1, ";")]).is_err());
        assert!(format(&[], &[edit(1..1, ",")]).unwrap().is_empty());
    }

    #[test]
    fn a_formatted_line_keeps_lf_without_converting_mixed_files_or_literal_cr() {
        let format = |old: &str, from, to, new: &str| {
            let edit = TextEdit {
                range: LspRange::new(Position::new(from, 0), Position::new(to, 0)),
                new_text: new.to_owned(),
            };
            let change = server_change(
                &Text::from(old),
                PositionEncoding::Utf16,
                [&[edit][..]],
                "server",
                &[],
            );
            apply(old, &change.unwrap())
        };
        assert_eq!(format("a\nb\n", 1, 2, "x\ry\r\n"), "a\nx\ry\n");
        assert_eq!(format("a\r\nb\n", 1, 2, "x\r\n"), "a\r\nx\r\n");
        assert_eq!(format("a\rb\nc\n", 2, 3, "x\r\n"), "a\rb\nx\r\n");
        assert_eq!(format("a\nb\n", 0, 2, "x\r\n"), "x\r\n");
    }

    #[test]
    fn formatting_counts_breaks_across_edit_boundaries() {
        let first = TextEdit {
            range: LspRange::new(Position::new(0, 0), Position::new(1, 0)),
            new_text: "A\r\n".into(),
        };
        let end = Position::new(1, 1);
        let second = TextEdit {
            range: LspRange::new(end, end),
            new_text: "\r".into(),
        };
        let format = |edits: &[TextEdit]| {
            let old = "a\nb\n";
            let change = server_change(&Text::from(old), PositionEncoding::Utf16, [edits], "server", &[]);
            apply(old, &change.unwrap())
        };
        assert_eq!(format(std::slice::from_ref(&second)), "a\nb\n");
        assert_eq!(format(&[first, second]), "A\r\nb\r\n");
    }

    #[test]
    fn a_whole_document_edit_still_changes_only_what_differs() {
        let text = Text::from("let  a=1;\nlet b = 2;\n");
        let edit = TextEdit {
            range: LspRange::new(Position::new(0, 0), Position::new(2, 0)),
            new_text: "let a = 1;\nlet b = 2;\n".to_owned(),
        };
        let change =
            server_change(&text, PositionEncoding::Utf16, [&[edit][..]], "server", &[]).expect("a change");
        assert!(change.edits().iter().all(|e| e.at.end <= 9), "line 2 untouched");
        assert_eq!(
            apply("let  a=1;\nlet b = 2;\n", &change),
            "let a = 1;\nlet b = 2;\n"
        );
        let overlapping = [
            TextEdit {
                range: LspRange::new(Position::new(0, 0), Position::new(0, 4)),
                new_text: String::new(),
            },
            TextEdit {
                range: LspRange::new(Position::new(0, 2), Position::new(0, 6)),
                new_text: String::new(),
            },
        ];
        assert!(
            server_change(
                &text,
                PositionEncoding::Utf16,
                [overlapping.as_slice()],
                "server",
                &[]
            )
            .is_err()
        );
    }
}
