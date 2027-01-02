// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Context for an agent's next prompt. Resolve paths from the agent's working directory.
//! Unsaved text must travel with the reference because the file on disk differs.

use std::fmt::Write as _;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use ned_base::{BufferId, CancelToken, ColumnUnit, JobId, Pos, SessionId, Version, ViewId};
use ned_core::command::args::ArgValue;
use ned_core::command::args::Args;
use ned_core::command::def::{CmdResult, CommandDef, Handler};
use ned_core::command::dispatch::replays;
use ned_core::command::invocation::{Invocation, Prefix};
use ned_core::diagnostics::{Diagnostic, map};
use ned_core::files::sync;
use ned_core::list::{FileRef, LocPos, Target};
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::waits;
use ned_core::select::ops::active_region;
use ned_core::select::rect;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_text::{SelectionSet, Text};
use rustc_hash::FxHashMap;

use crate::acp::images::Attachment;
use crate::claude::{hooks, ide_server};
use crate::git;
use crate::live::{ReturnPlace, VisitFrom};
use crate::send_target::{self, PendingTarget, Recipient};
use crate::session::{AgentSession, AgentState, Surface};
use crate::{acp, api, detect, first_prompt, hub, resume};

/// Byte limit on source text for a fenced block, terminal region, embedded resource or quoted region.
pub(crate) const MAX_BLOCK: usize = 256 * 1024;

pub(crate) fn too_large(what: &str, how: &str) -> CmdError {
    CmdError::user(format!("The {what} is too large to send (over 256 KiB): {how}"))
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Context {
    /// Lines match the saved file. Both endpoints are one-based and inclusive.
    Lines {
        path: PathBuf,
        rel: String,
        first: u32,
        last: u32,
        /// A snapshot for structured prompts and delayed terminal delivery, up to `MAX_BLOCK`.
        text: Option<String>,
    },
    /// Also covers buffers without a file. Line numbers are one-based and inclusive.
    Unsaved {
        /// The file relative to the agent's directory, or the buffer's name.
        rel: String,
        /// Label non-file buffers so their names cannot be mistaken for paths.
        path: Option<PathBuf>,
        first: u32,
        last: u32,
        text: String,
    },
    /// Files, each with its path relative to the agent's directory.
    Files(Vec<(PathBuf, String)>),
    Item {
        path: PathBuf,
        rel: String,
        /// One-based.
        line: u32,
        message: String,
    },
    Text {
        from: String,
        text: String,
    },
    Diagnostics {
        tools: String,
        /// `path:line:column: severity[code]: message`.
        lines: Vec<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Ide,
    Paste {
        claude: bool,
    },
    /// Attach context to the next prompt, even if the session is still starting.
    Acp,
}

/// Blanks would end an unquoted mention.
pub(crate) fn at(rel: &str) -> String {
    if rel.contains(char::is_whitespace) {
        format!("@\"{rel}\"")
    } else {
        format!("@{rel}")
    }
}

fn mention(rel: &str, first: u32, last: u32, claude: bool) -> String {
    let at = at(rel);
    match (claude, first == last) {
        (true, true) => format!("{at}#L{first}"),
        (true, false) => format!("{at}#L{first}-{last}"),
        (false, true) => format!("{at} (line {first})"),
        (false, false) => format!("{at} (lines {first}-{last})"),
    }
}

/// A longer fence prevents backticks in the selection from closing the block.
pub(crate) fn fenced(header: &str, text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    let body = text.strip_suffix('\n').unwrap_or(text);
    format!("{header}\n{fence}\n{body}\n{fence}\n")
}

fn span(first: u32, last: u32) -> String {
    if first == last {
        first.to_string()
    } else {
        format!("{first}-{last}")
    }
}

fn paste_files(files: &[(PathBuf, String)]) -> String {
    files.iter().map(|(_, rel)| format!("{} ", at(rel))).collect()
}

pub fn paste_text(ctx: &Context, claude: bool) -> String {
    match ctx {
        Context::Lines { rel, first, last, .. } => format!("{} ", mention(rel, *first, *last, claude)),
        Context::Unsaved {
            rel,
            path,
            first,
            last,
            text,
        } => {
            let unsaved = if path.is_some() { " (unsaved)" } else { "" };
            fenced(&format!("From {rel}:{}{unsaved}:", span(*first, *last)), text)
        }
        Context::Files(files) => paste_files(files),
        Context::Item {
            rel, line, message, ..
        } => format!("{}: {message} ", mention(rel, *line, *line, claude)),
        Context::Text { from, text } => fenced(&format!("From {from}:"), text),
        Context::Diagnostics { tools, lines } => {
            let mut out = format!("Diagnostics ({tools}):\n");
            for line in lines {
                let _ = writeln!(out, "{line}");
            }
            out
        }
    }
}

/// A mention the IDE transport sends: the file and its 0-based lines.
type Mention<'a> = (&'a Path, Option<(u32, u32)>);

/// An external IDE connection can take file mentions but has no terminal
/// for unsaved text, messages or paths JSON cannot represent.
fn mentions_only(ctx: &Context) -> bool {
    match ctx {
        Context::Lines { path, .. } => path.to_str().is_some(),
        Context::Files(files) => files.iter().all(|(path, _)| path.to_str().is_some()),
        _ => false,
    }
}

fn ide_parts(ctx: &Context) -> (Vec<Mention<'_>>, Option<String>) {
    match ctx {
        Context::Lines {
            path, first, last, ..
        } => (vec![(path, Some((first - 1, last - 1)))], None),
        Context::Files(files) => (files.iter().map(|(p, _)| (p.as_path(), None)).collect(), None),
        Context::Item {
            path, line, message, ..
        } => (
            vec![(path, Some((line - 1, line - 1)))],
            Some(format!("{message} ")),
        ),
        _ => (Vec::new(), None),
    }
}

pub(crate) fn file_uri(path: &Path, lines: Option<(u32, u32)>) -> Option<String> {
    let mut uri = ned_platform::file_uri::from_path(path)?;
    if let Some((first, last)) = lines {
        let _ = write!(uri, "#L{}", span(first, last));
    }
    Some(uri)
}

/// The text of `ctx`'s lines in a fenced block that says where they are from; the paste of any other context.
pub(crate) fn quoted_text(ctx: &Context) -> String {
    match ctx {
        Context::Lines {
            rel,
            first,
            last,
            text: Some(text),
            ..
        } => fenced(&format!("From {rel}:{}:", span(*first, *last)), text),
        _ => paste_text(ctx, false),
    }
}

fn invalid_name() -> CmdError {
    CmdError::user("Cannot send a file name that is not UTF-8")
}

/// A structured attachment can name a file by its byte-preserving URI.
fn reference(path: &Path, base: Option<&Path>, embed: bool) -> Result<String, CmdError> {
    match relative(path, base) {
        Err(err) if embed => file_uri(path, None).ok_or(err),
        result => result,
    }
}

/// Keep the host on names from another machine.
pub(crate) fn relative(path: &Path, base: Option<&Path>) -> Result<String, CmdError> {
    use ned_platform::fs::ssh::RemoteName;

    let text = |p: &Path| p.to_str().map(str::to_owned).ok_or_else(invalid_name);
    if let Some(name) = RemoteName::parse(path) {
        // Parsing a host path can normalize its separators through text.
        let original = path.to_str().ok_or_else(invalid_name)?;
        let Some(dir) = base
            .and_then(RemoteName::parse)
            .filter(|dir| dir.hops() == name.hops())
        else {
            return Ok(original.to_owned());
        };
        if let Ok(rel) = name.path().strip_prefix(dir.path())
            && !rel.as_os_str().is_empty()
        {
            return Ok(ned_platform::path::shown(rel).into_owned());
        }
        if !ned_platform::path::is_posix_absolute(name.path())
            && let Some(probe) = ned_platform::remote::hosts().and_then(|hosts| hosts.probe(&name))
        {
            return text(&name.host_path(&probe.home));
        }
        return text(name.path());
    }
    let path = base
        .and_then(|b| path.strip_prefix(b).ok())
        .filter(|rel| !rel.as_os_str().is_empty())
        .unwrap_or(path);
    text(path)
}

/// Exclude the last line if the range ends at its start.
fn lines_of(text: &Text, range: &Range<Pos>) -> (u32, u32) {
    let first = text.line_of(range.start);
    let at_line_start = text.line_range(text.line_of(range.end)).start == range.end;
    let last_pos = if range.end > range.start && at_line_start {
        range.end - 1
    } else {
        range.end
    };
    (first + 1, text.line_of(last_pos).max(first) + 1)
}

pub fn gather(
    ed: &Editor,
    view: ViewId,
    buffer: BufferId,
    base: Option<&Path>,
    embed: bool,
) -> Result<Context, CmdError> {
    let (head, region) = selection(ed, view, buffer);
    gather_at(ed, buffer, head, region, base, embed)
}

pub(crate) struct Region {
    pub range: Range<Pos>,
    pub shape: Shape,
}

#[derive(PartialEq, Eq)]
pub(crate) enum Shape {
    Linear,
    /// The source view supplies the tab width for display columns.
    Rectangle(ViewId),
    Ranges(Vec<Range<Pos>>),
}

impl Region {
    pub(crate) fn of(sels: &SelectionSet, view: ViewId) -> Option<Self> {
        if !sels.region.is_active() {
            return None;
        }
        let primary = sels.primary();
        if sels.rect {
            return Some(Self {
                range: primary.range()?,
                shape: Shape::Rectangle(view),
            });
        }
        let mut ranges = sels.as_slice().iter().filter_map(|s| active_region(sels, s));
        let first = ranges.next()?;
        let Some(second) = ranges.next() else {
            return Some(Self {
                range: first,
                shape: Shape::Linear,
            });
        };
        let range = active_region(sels, primary).unwrap_or_else(|| first.clone());
        let mut all = vec![first, second];
        all.extend(ranges);
        Some(Self {
            range,
            shape: Shape::Ranges(all),
        })
    }

    /// A file reference would include the unselected text between these ranges.
    pub(crate) fn pieces(&self, ed: &Editor, buffer: BufferId) -> Result<Option<String>, CmdError> {
        match &self.shape {
            Shape::Linear => Ok(None),
            Shape::Rectangle(view) => rectangle_text(ed, *view, buffer, self.range.clone()).map(Some),
            Shape::Ranges(ranges) => {
                let text = ed.buffers.get(buffer).ok_or(CmdError::Cancelled)?.text();
                joined_ranges(text, ranges.iter().cloned()).map(Some)
            }
        }
    }
}

fn selection(ed: &Editor, view: ViewId, buffer: BufferId) -> (Option<Pos>, Option<Region>) {
    let Some(v) = ed.views.get(view).filter(|v| v.buffer == buffer) else {
        return (None, None);
    };
    (Some(v.sels.primary().head), Region::of(&v.sels, view))
}

/// A direct start only takes an active region, never the file or item at point; `embed` as for [`gather`].
pub(crate) fn gather_region(
    ed: &Editor,
    view: ViewId,
    buffer: BufferId,
    cwd: &Path,
    embed: bool,
) -> Result<Option<Context>, CmdError> {
    let (head, region) = selection(ed, view, buffer);
    region
        .map(|region| gather_at(ed, buffer, head, Some(region), Some(cwd), embed))
        .transpose()
}

/// The byte count can change when copy mode restores blanks at a soft wrap.
pub(crate) fn terminal_region(ed: &Editor, buffer: BufferId, range: Range<Pos>) -> Result<String, CmdError> {
    if range.len() > MAX_BLOCK {
        return Err(too_large("region", "select less"));
    }
    let text = ned_term::copy::prepared_selection(ed, buffer, range)?;
    if text.len() > MAX_BLOCK {
        return Err(too_large("region", "select less"));
    }
    Ok(text)
}

/// Even a saved file needs literal text here. A line reference would include the other columns.
pub(crate) fn rectangle_text(
    ed: &Editor,
    view: ViewId,
    buffer: BufferId,
    range: Range<Pos>,
) -> Result<String, CmdError> {
    let text = ed.buffers.get(buffer).ok_or(CmdError::Cancelled)?.text();
    let tab = ned_core::option::opt(ed, ned_core::option::TAB_WIDTH, buffer, view);
    let block = rect::Rect::of(text, range.start, range.end, tab);
    joined_ranges(text, rect::pieces(text, block, tab).map(|piece| piece.range))
}

fn joined_ranges(text: &Text, ranges: impl Iterator<Item = Range<Pos>>) -> Result<String, CmdError> {
    let mut out = String::new();
    for (i, range) in ranges.enumerate() {
        if i != 0 {
            out.push('\n');
        }
        if out.len() + range.len() > MAX_BLOCK {
            return Err(too_large("region", "select less"));
        }
        for chunk in text.chunks(range) {
            out.push_str(chunk);
        }
    }
    Ok(out)
}

fn can_reference(ed: &Editor, buffer: BufferId) -> bool {
    ed.buffers.get(buffer).is_some_and(|b| !b.modified())
        && sync::state(ed, buffer).is_none_or(|s| s.conflict().is_none() && !s.disk_differs())
}

pub(crate) fn gather_at(
    ed: &Editor,
    buffer: BufferId,
    head: Option<Pos>,
    region: Option<Region>,
    base: Option<&Path>,
    embed: bool,
) -> Result<Context, CmdError> {
    let b = ed
        .buffers
        .get(buffer)
        .ok_or_else(|| CmdError::user("The source buffer was closed"))?;
    if b.is_decrypted() {
        return Err(CmdError::user(
            "Decrypted buffers are excluded from agent context",
        ));
    }
    let file = b.file.as_ref().map(|f| f.path.clone());
    let name = |path: &Path| reference(path, base, embed);
    // Check sizes before copying to avoid allocating a large buffer just to reject it.
    let read = |range: Range<Pos>| {
        b.text()
            .get_slice(range)
            .map(|s| s.to_string())
            .unwrap_or_default()
    };
    let unsaved = |path: Option<PathBuf>, first, last, range| {
        let rel = match &path {
            Some(path) => name(path)?,
            None => format!("buffer {}", b.name()),
        };
        Ok(Context::Unsaved {
            rel,
            path,
            first,
            last,
            text: read(range),
        })
    };
    if let Some(region) = region {
        if ned_term::manager::terminal(ed, buffer).is_none()
            && let Some(text) = region.pieces(ed, buffer)?
        {
            return Ok(Context::Text {
                from: format!("buffer {}", b.name()),
                text,
            });
        }
        let range = region.range;
        if file.is_none()
            && let Some(ctx) = list_context(ed, head, buffer, name, Some(&range))
        {
            return ctx;
        }
        if ned_term::manager::terminal(ed, buffer).is_some() {
            let text = terminal_region(ed, buffer, range)?;
            return Ok(Context::Text {
                from: format!("terminal {}", b.name()),
                text,
            });
        }
        let (first, last) = lines_of(b.text(), &range);
        return match file {
            Some(path) if can_reference(ed, buffer) => Ok(Context::Lines {
                rel: name(&path)?,
                path,
                first,
                last,
                text: (range.len() <= MAX_BLOCK).then(|| read(range)),
            }),
            path => {
                if range.len() > MAX_BLOCK {
                    return Err(too_large("region", "save the buffer, or select less"));
                }
                unsaved(path, first, last, range)
            }
        };
    }
    if let Some(ctx) = list_context(ed, head, buffer, name, None) {
        return ctx;
    }
    match file {
        Some(path) if can_reference(ed, buffer) => {
            let rel = name(&path)?;
            Ok(Context::Files(vec![(path, rel)]))
        }
        Some(path) => {
            let len = b.text().len();
            if len > MAX_BLOCK {
                return Err(too_large("unsaved text", "save it, or send a region"));
            }
            let last = b.text().line_count().max(1);
            unsaved(Some(path), 1, last, 0..len)
        }
        None => Err(CmdError::user(
            "Nothing to send here: no region, file or item at point",
        )),
    }
}

fn target_path(ed: &Editor, dir: &Path, target: &Target) -> Option<PathBuf> {
    match target {
        Target::Location {
            file: FileRef::Path(p),
            ..
        } => Some(dir.join(p)),
        Target::Location {
            file: FileRef::Buffer(other),
            ..
        } => ed.buffers.get(*other)?.file.as_ref().map(|f| f.path.clone()),
        Target::Dir(d) => Some(dir.join(d)),
        _ => None,
    }
}

fn list_context(
    ed: &Editor,
    head: Option<Pos>,
    buffer: BufferId,
    name: impl Fn(&Path) -> Result<String, CmdError>,
    region: Option<&Range<Pos>>,
) -> Option<Result<Context, CmdError>> {
    let b = ed.buffers.get(buffer)?;
    let key = head.and_then(|p| b.items.at(p));
    if ned_core::mode::named(ed, "dir") == Some(b.major) {
        // A marked file has a `*` in the first column of its line.
        let marked = |range: &Range<Pos>| {
            b.text()
                .get_slice(range.start..range.start + 1)
                .is_some_and(|c| c.to_string() == "*")
        };
        // A region takes precedence over marks.
        let picked = |range: &Range<Pos>| match region {
            Some(r) => range.start < r.end && r.start < range.end,
            None => marked(range),
        };
        let mut files: Vec<PathBuf> = b
            .items
            .iter()
            .filter(|(_, range, _)| picked(range))
            .filter_map(|(_, _, item)| target_path(ed, &b.dir, item.target.as_ref()?))
            .collect();
        if region.is_some() && files.is_empty() {
            return None;
        }
        if files.is_empty() {
            files.push(target_path(ed, &b.dir, b.items.get(key?)?.target.as_ref()?)?);
        }
        let files = files
            .into_iter()
            .map(|p| name(&p).map(|rel| (p, rel)))
            .collect::<Result<_, _>>();
        return Some(files.map(Context::Files));
    }
    if let Some(range) = region {
        // Transcript items can contain layout inserted for the current window.
        if range.len() > MAX_BLOCK {
            return None;
        }
        let text = ned_core::kill::copy_range(ed, buffer, range.clone())?;
        if text.len() > MAX_BLOCK {
            return Some(Err(too_large("region", "save the buffer, or select less")));
        }
        let (first, last) = lines_of(b.text(), range);
        return Some(Ok(Context::Unsaved {
            rel: format!("buffer {}", b.name()),
            path: None,
            first,
            last,
            text,
        }));
    }
    let key = key?;
    let target = b.items.get(key)?.target.as_ref()?;
    let Target::Location { file, at, .. } = target else {
        return None;
    };
    let path = target_path(ed, &b.dir, target)?;
    let line = match (*at, file) {
        (LocPos::LineCol { line, .. } | LocPos::Server { line, .. }, _) => line.max(1),
        (LocPos::Byte(pos), FileRef::Buffer(other)) => ed.buffers.get(*other)?.text().line_of(pos) + 1,
        (LocPos::Byte(pos), FileRef::Path(_)) => ed
            .buffers
            .visiting(&path)
            .and_then(|o| ed.buffers.get(o))
            .map_or(1, |o| o.text().line_of(pos) + 1),
    };
    let message = b
        .text()
        .get_slice(b.items.range(key)?)
        .map(|s| s.to_string())
        .unwrap_or_default();
    let message = message.lines().next().unwrap_or_default().trim().to_owned();
    Some(name(&path).map(|rel| Context::Item {
        rel,
        path,
        line,
        message,
    }))
}

fn transport(ed: &Editor, s: &AgentSession) -> Transport {
    let claude = &*s.kind == "claude";
    match s.surface {
        Surface::Acp(_) => Transport::Acp,
        _ if claude && ide_server::connected(ed, s.id) => Transport::Ide,
        _ => Transport::Paste { claude },
    }
}

#[derive(Default)]
struct AttachmentReads(Vec<Weak<CancelToken>>);

impl Drop for AttachmentReads {
    fn drop(&mut self) {
        for read in self.0.iter().filter_map(Weak::upgrade) {
            read.cancel();
        }
    }
}

pub(crate) fn cancel_reads(ed: &mut Editor, b: BufferId) {
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.remove::<AttachmentReads>();
    }
}

/// The reader owns its token so a failed or interrupted read stops blocking send on drop.
pub(crate) fn begin_attachment(
    ed: &mut Editor,
    b: BufferId,
    cancel: &CancelToken,
) -> Result<Rc<CancelToken>, CmdError> {
    let buffer = ed.buffers.get_mut(b).ok_or_else(hub::gone)?;
    let reads = &mut buffer.ext.get_or_default::<AttachmentReads>().0;
    reads.retain(|read| read.strong_count() != 0);
    let token = Rc::new(cancel.child());
    reads.push(Rc::downgrade(&token));
    Ok(token)
}

pub(crate) fn attaching(ed: &Editor, b: BufferId) -> bool {
    ed.buffers
        .get(b)
        .and_then(|buffer| buffer.ext.get::<AttachmentReads>())
        .is_some_and(|reads| reads.0.iter().any(|read| read.strong_count() != 0))
}

pub(crate) fn attach(cx: &mut Cx<'_>, id: SessionId, ctx: impl Into<Attachment>) {
    let ed = cx.editor();
    if let Some(b) = acp::session::buffer_of(ed, id)
        && let Some(buffer) = ed.buffers.get_mut(b)
    {
        acp::draft::prompt_mut(buffer).attached.push(ctx.into());
        ned_core::session::record::changed(cx);
        acp::status::refresh(cx, id);
    }
}

fn report_attachment(ed: &mut Editor, label: &str, what: &str) {
    let what = acp::buffer::shown(what);
    ed.message_literal(format!("→ {label}: {what} attached to the next prompt"));
}

pub(crate) fn attached(ed: &Editor, b: BufferId) -> &[Attachment] {
    ed.buffers
        .get(b)
        .and_then(acp::draft::prompt)
        .map_or(&[], |p| p.attached.as_slice())
}

pub(crate) fn take_attachments(ed: &mut Editor, b: BufferId) -> Vec<Attachment> {
    cancel_reads(ed, b);
    ed.buffers
        .get_mut(b)
        .map(|buf| std::mem::take(&mut acp::draft::prompt_mut(buf).attached))
        .unwrap_or_default()
}

pub(crate) fn attachment_names(items: &[Attachment]) -> Option<String> {
    if items.is_empty() {
        return None;
    }
    let names = items
        .iter()
        .map(|a| summary(&a.ctx))
        .collect::<Vec<_>>()
        .join(", ");
    Some(acp::buffer::shown(&names))
}

/// A short description of `ctx` for the echo area.
fn summary(ctx: &Context) -> String {
    match ctx {
        Context::Lines { rel, first, last, .. } => mention(rel, *first, *last, true),
        Context::Unsaved {
            rel,
            path,
            first,
            last,
            ..
        } => {
            let unsaved = if path.is_some() { " (unsaved)" } else { "" };
            format!("{rel}:{}{unsaved}", span(*first, *last))
        }
        Context::Files(files) if files.len() == 1 => at(&files[0].1),
        Context::Files(files) => format!("{} files", files.len()),
        Context::Item { rel, line, .. } => format!("{}#L{line}", at(rel)),
        Context::Text { from, .. } => format!("text from {from}"),
        Context::Diagnostics { lines, .. } if lines.len() == 1 => "1 diagnostic".to_owned(),
        Context::Diagnostics { lines, .. } => format!("{} diagnostics", lines.len()),
    }
}

pub fn deliver(cx: &mut Cx<'_>, id: SessionId, ctx: &Context) -> Result<(), CmdError> {
    deliver_context(cx, id, ctx).map(drop)
}

/// A queued paste keeps file paths until the terminal is ready for the write.
#[derive(Clone)]
pub(crate) enum Paste {
    Text(Arc<str>),
    Context {
        ctx: Box<Context>,
        claude: bool,
        saved: Option<u128>,
    },
}

fn saved_lines(ed: &mut Editor, ctx: &Context) -> Option<u128> {
    let Context::Lines { path, .. } = ctx else {
        return None;
    };
    let b = ed.buffers.visiting(path)?;
    ed.flush(b);
    if !can_reference(ed, b) {
        return None;
    }
    sync::state(ed, b)?.fingerprint()
}

impl Paste {
    /// A different agent can save the file while this terminal starts, even outside ned.
    pub(crate) async fn check_lines(&mut self, core: &AsyncCx) {
        if let Self::Context { ctx, saved, .. } = self
            && let Context::Lines { path, .. } = ctx.as_ref()
            && saved.is_some()
            && sync::fingerprint_of(core, path).await.ok() != *saved
        {
            *saved = None;
        }
    }

    pub(crate) fn text(&mut self, ed: &mut Editor, id: SessionId) -> Result<Arc<str>, CmdError> {
        match self {
            Self::Text(text) => Ok(Arc::clone(text)),
            Self::Context { ctx, claude, saved } => {
                refresh_names(ctx, ed, id)?;
                if let Context::Lines { text, .. } = ctx.as_ref()
                    && (saved.is_none() || *saved != saved_lines(ed, ctx))
                {
                    if text.is_none() {
                        return Err(too_large("region", "select less"));
                    }
                    return Ok(Arc::from(quoted_text(ctx)));
                }
                Ok(Arc::from(paste_text(ctx, *claude)))
            }
        }
    }
}

/// Every startup send gets a ticket, including a selection passed directly at launch.
fn deliver_context(
    cx: &mut Cx<'_>,
    id: SessionId,
    ctx: &Context,
) -> Result<Option<first_prompt::TicketId>, CmdError> {
    let session = hub::session(cx.editor(), id).ok_or_else(hub::gone)?;
    let label = session.name(cx.editor());
    if session.source == Some(crate::session::StateSource::Process) {
        return Err(CmdError::user(format!("{label} has exited")));
    }
    let transport = transport(cx.editor(), &session);
    if transport != Transport::Acp {
        if session.state == AgentState::Working {
            return Err(CmdError::user(format!("{label} is working")));
        }
        if session.state == AgentState::Blocked {
            return Err(CmdError::user(format!("{label} is blocked: answer it first")));
        }
    }
    if session.surface == Surface::External
        && (!ide_server::connected(cx.editor(), id) || !mentions_only(ctx))
    {
        return Err(CmdError::user(format!(
            "{label} cannot receive this context outside ned"
        )));
    }
    let mut ticket = None;
    let mut paste = |cx: &mut Cx<'_>, claude: bool, sent: usize| {
        if first_prompt::queues_context(cx.editor(), id) {
            let remaining = match ctx {
                Context::Files(files) => Context::Files(files[sent..].to_vec()),
                _ => ctx.clone(),
            };
            let paste = Paste::Context {
                saved: saved_lines(cx.editor(), &remaining),
                ctx: Box::new(remaining),
                claude,
            };
            if first_prompt::starting(cx.editor(), id) {
                let notice = waiting_for_start(&label, ctx);
                ticket = first_prompt::hold_context(cx, id, paste, notice.into());
            } else {
                drop(first_prompt::hold(cx, id, first_prompt::Input::Context(paste)));
            }
            return Ok(());
        }
        let text = match ctx {
            Context::Files(files) => paste_files(&files[sent..]),
            _ => paste_text(ctx, claude),
        };
        api::paste_now(cx, id, &text).map_err(api::AgentError::cmd)
    };
    match transport {
        Transport::Acp => {
            if !send_target::can_receive(cx.editor(), id) {
                return Err(hub::gone());
            }
            attach(cx, id, ctx.clone());
            report_attachment(cx.editor(), &label, &summary(ctx));
            return Ok(None);
        }
        Transport::Ide => {
            let (mentions, rest) = ide_parts(ctx);
            let ed = cx.editor();
            if mentions.iter().any(|(path, _)| path.to_str().is_none()) {
                return Err(invalid_name());
            }
            let sent = mentions
                .iter()
                .take_while(|(path, lines)| ide_server::at_mention(ed, id, path, *lines))
                .count();
            if mentions.is_empty() || sent != mentions.len() {
                paste(cx, true, sent)?;
            } else if let Some(text) = rest {
                api::paste(cx, id, &text).map_err(api::AgentError::cmd)?;
            }
        }
        Transport::Paste { claude } => paste(cx, claude, 0)?,
    }
    if ticket.is_some() {
        return Ok(ticket);
    }
    let lines = match ctx {
        Context::Lines { first, last, .. } | Context::Unsaved { first, last, .. } => {
            Some((last - first + 1) as usize)
        }
        Context::Text { text, .. } => Some(text.lines().count()),
        _ => None,
    };
    let summary = summary(ctx);
    cx.editor().message_literal(if let Some(lines) = lines {
        format!(
            "Sent {lines} {} to {label}: {summary}",
            if lines == 1 { "line" } else { "lines" }
        )
    } else {
        format!("→ {label}: {summary}")
    });
    Ok(None)
}

fn waiting_for_start(label: &str, ctx: &Context) -> String {
    format!("→ {label}: {}, waiting for the agent to start", summary(ctx))
}

/// Without a known working directory, keep file mentions absolute.
pub(crate) fn base_of(ed: &Editor, id: SessionId) -> Option<PathBuf> {
    hub::cwd(ed, id).map(Path::to_path_buf)
}

#[derive(Default)]
struct Selected(Option<SessionId>);

pub(crate) fn selected(ed: &Editor) -> Option<SessionId> {
    ed.ext
        .get::<Selected>()?
        .0
        .filter(|id| hub::state_of(ed, *id).is_some())
}

pub(crate) fn forget(ed: &mut Editor, id: SessionId) {
    if let Some(q) = ed.ext.get_mut::<Queued>() {
        q.0.remove(&id);
    }
    if let Some(selected) = ed.ext.get_mut::<Selected>()
        && selected.0 == Some(id)
    {
        selected.0 = None;
    }
}

pub(crate) use crate::hub::{current, target};

pub(crate) async fn send_command(core: AsyncCx, inv: Invocation) -> CmdResult {
    let origin = core.read(|r| send_target::agent_origin(r.editor(), &inv))?;
    let source = |ed: &mut Editor| {
        let buffer = ned_core::view::flushed_buffer_of(ed, origin)?;
        if crate::live_panel::existing(ed) == Some(buffer) {
            let (sender, b, region) = crate::live::agent_selection(ed, origin)?;
            Ok::<_, CmdError>((sender, b, Some(region.range.start), Some(region)))
        } else {
            let (head, region) = selection(ed, origin, buffer);
            Ok((origin, buffer, head, region))
        }
    };
    let (view, buffer, _, initial) = core.update(|cx| source(cx.editor()))??;
    if initial.is_some() {
        ned_term::copy::prepare_selection(&core, buffer, view, &inv.cancel).await?;
    }
    send(&core, &inv, view, buffer, |ed, base, embed| {
        // Terminal and compile output can move the selection while the chooser is open.
        let (sender, b, head, region) = source(ed).map_err(|_| source_changed())?;
        if (sender, b) != (view, buffer)
            || initial
                .as_ref()
                .is_some_and(|old| region.as_ref().is_none_or(|now| old.shape != now.shape))
        {
            return Err(source_changed());
        }
        gather_at(ed, buffer, head, region, base, embed)
    })
    .await
}

fn source_changed() -> CmdError {
    CmdError::user("The source buffer changed while choosing the agent")
}

async fn send(
    core: &AsyncCx,
    inv: &Invocation,
    view: ViewId,
    buffer: BufferId,
    collect: impl Fn(&mut Editor, Option<&Path>, bool) -> Result<Context, CmdError>,
) -> CmdResult {
    let allow_external = core.update(|cx| {
        let ed = cx.editor();
        // An IDE needs the absolute name. A local agent may only need its last component.
        let external =
            hub::each(ed).any(|s| s.surface == Surface::External && ide_server::connected(ed, s.id));
        external && collect(ed, None, false).is_ok_and(|ctx| mentions_only(&ctx))
    })?;
    let id = match send_target::agent(core, inv, buffer, false, allow_external).await? {
        Recipient::Session(id) => id,
        Recipient::NewHere => {
            // Reject invalid context before asking, then read the current selection for the new agent.
            let target = core.update(|cx| {
                let ed = cx.editor();
                let dir = ned_core::view::directory_of(ed, view, buffer).map(Path::to_path_buf);
                collect(ed, dir.as_deref(), false)?;
                Ok::<_, CmdError>(PendingTarget::new(ed, buffer))
            })??;
            let (mut spec, adapter) = hub::command_spec(core, inv, buffer, view, hub::At::Here).await?;
            if let Some(adapter) = adapter {
                // Capture what was chosen before the user can edit during the download.
                let (origin, ctx) = core.update(|cx| {
                    let ed = cx.editor();
                    let origin = git::Place::source(ed, inv);
                    collect(ed, Some(&spec.cwd), true).map(|ctx| (origin, ctx))
                })??;
                let Some(connection) =
                    acp::session::prepare(core, Asker::of(inv), adapter, &spec.kind, &spec.cwd).await?
                else {
                    return Ok(());
                };
                let id = core.update(|cx| {
                    if origin.is_none() || git::Place::source(cx.editor(), inv) != origin {
                        spec.placement = ned_term::manager::Placement::Hidden;
                    }
                    let id = hub::start_chosen(cx, inv, spec, Some(connection), view, buffer)?;
                    target.remember(cx.editor(), id);
                    Ok::<_, CmdError>(id)
                })??;
                return acp::images::attach(core, id, ctx, &inv.cancel).await.map(drop);
            }
            return start_and_wait(core, inv, spec, view, target, |ed, cwd| {
                collect(ed, Some(cwd), false)
            })
            .await;
        }
    };
    let ctx = core.update(|cx| {
        let ed = cx.editor();
        let base = base_of(ed, id);
        let session = hub::session_ref(ed, id).ok_or_else(hub::gone)?;
        let embed = transport(ed, session) == Transport::Acp;
        collect(ed, base.as_deref(), embed)
    })??;
    send_to(
        core,
        Asker {
            origin: view,
            ..Asker::of(inv)
        },
        id,
        ctx,
        buffer,
    )
    .await
}

/// Placement can replace the current Live destination before the visit checks for a continuing trip.
pub(crate) fn start_origin(
    ed: &mut Editor,
    view: ViewId,
    source: BufferId,
) -> Result<Rc<ReturnPlace>, CmdError> {
    let buffer = crate::live::origin_buffer(ed, view).unwrap_or(source);
    ReturnPlace::for_send(ed, view, buffer)
}

/// The terminal can take over the sending window. Save its place for Back before opening it.
pub(crate) fn start_with_context(
    cx: &mut Cx<'_>,
    spec: hub::AgentSpec,
    view: ViewId,
    target: PendingTarget,
    ctx: &Context,
) -> CmdResult {
    let origin = (spec.placement != ned_term::manager::Placement::Hidden)
        .then(|| start_origin(cx.editor(), view, target.source))
        .transpose()?;
    let id = hub::start(cx, spec)?;
    deliver(cx, id, ctx)?;
    target.remember(cx.editor(), id);
    if let Some(origin) = origin {
        show_recipient(cx, VisitFrom::Saved(origin), id)?;
    }
    Ok(())
}

/// Cancelling a script withdraws unwritten context. An API cancellation only ends the wait.
/// Macro replay skips the wait so subsequent keys can run.
async fn start_and_wait(
    core: &AsyncCx,
    inv: &Invocation,
    spec: hub::AgentSpec,
    view: ViewId,
    target: PendingTarget,
    collect: impl FnOnce(&mut Editor, &Path) -> Result<Context, CmdError>,
) -> CmdResult {
    let waiting = core.update(|cx| {
        let own = waits::own_token(inv)?;
        let ctx = collect(cx.editor(), &spec.cwd)?;
        let visible = spec.placement != ned_term::manager::Placement::Hidden;
        if visible {
            send_target::select_origin(cx, inv, view)?;
        }
        if replays(cx, inv) {
            return start_with_context(cx, spec, view, target, &ctx).map(|()| None);
        }
        // Read the key before the agent can replace the sending window.
        let key = waits::key(cx.editor(), view);
        let origin = visible
            .then(|| start_origin(cx.editor(), view, target.source))
            .transpose()?;
        let id = hub::start(cx, spec)?;
        let ticket = deliver_context(cx, id, &ctx)?;
        target.remember(cx.editor(), id);
        let shown = origin.map_or(Ok(()), |origin| show_recipient(cx, VisitFrom::Saved(origin), id));
        let Some(ticket) = ticket else {
            return shown.map(|()| None);
        };
        if let Err(err) = shown {
            first_prompt::withdraw(cx, ticket);
            return Err(err);
        }
        let watched = first_prompt::watch(cx, inv, ticket, key);
        Ok::<_, CmdError>(watched.map(|(outcome, guard)| (own, outcome, guard)))
    })??;
    let Some((own, outcome, _guard)) = waiting else {
        return Ok(());
    };
    tokio::select! {
        biased;
        outcome = outcome => outcome.unwrap_or(Err(CmdError::Cancelled)),
        () = own.cancelled() => Err(CmdError::Cancelled),
    }
}

#[derive(Default)]
struct Queued(FxHashMap<SessionId, Vec<Context>>);

fn keep_queued(state: AgentState) -> bool {
    matches!(
        state,
        AgentState::Working | AgentState::Unknown | AgentState::Blocked
    )
}

/// Keep the selected paths and text, but name the files from where the agent now runs.
fn refresh_names(ctx: &mut Context, ed: &Editor, id: SessionId) -> CmdResult {
    let base = hub::cwd(ed, id);
    let embed = matches!(hub::surface_of(ed, id), Some(Surface::Acp(_)));
    match ctx {
        Context::Lines { path, rel, .. }
        | Context::Unsaved {
            path: Some(path),
            rel,
            ..
        }
        | Context::Item { path, rel, .. } => *rel = reference(path, base, embed)?,
        Context::Files(files) => {
            for (path, rel) in files {
                *rel = reference(path, base, embed)?;
            }
        }
        Context::Unsaved { path: None, .. } | Context::Text { .. } | Context::Diagnostics { .. } => {}
    }
    Ok(())
}

fn deliver_queued(cx: &mut Cx<'_>, id: SessionId, mut ctx: Context) -> CmdResult {
    refresh_names(&mut ctx, cx.editor(), id)?;
    // The turn that just ended may have moved or replaced the selected lines.
    if matches!(hub::surface_of(cx.editor(), id), Some(Surface::Terminal(_)))
        && let Context::Lines {
            rel,
            first,
            last,
            text,
            ..
        } = ctx
    {
        ctx = Context::Text {
            from: format!("{rel}:{}", span(first, last)),
            text: text.ok_or_else(|| too_large("region", "select less"))?,
        };
    }
    deliver(cx, id, &ctx)
}

pub(crate) fn queued(cx: &mut Cx<'_>, session: &AgentSession) {
    if keep_queued(session.state) {
        return;
    }
    let Some(messages) = cx
        .editor()
        .ext
        .get_mut::<Queued>()
        .and_then(|q| q.0.remove(&session.id))
    else {
        return;
    };
    for ctx in messages {
        if let Err(e) = deliver_queued(cx, session.id, ctx) {
            cx.editor().report_error("Queued agent context", &e);
        }
    }
}

pub(crate) async fn send_to(
    core: &AsyncCx,
    asker: Asker,
    id: SessionId,
    ctx: Context,
    source: BufferId,
) -> CmdResult {
    let session = core
        .read(|r| hub::session(r.editor(), id))?
        .ok_or_else(hub::gone)?;
    let target = core.update(|cx| PendingTarget::new(cx.editor(), source))?;
    if matches!(session.surface, Surface::Acp(_)) {
        asker.cancel.check()?;
        let origin = core.update(|cx| {
            let ed = cx.editor();
            if !send_target::can_receive(ed, id) {
                return Err(hub::gone());
            }
            // The choice belongs to this send. A later choice must survive a slow picture read.
            target.remember(ed, id);
            Ok(
                (ed.focused_frame().and_then(|f| ed.focused_view(f)) == Some(asker.origin))
                    .then(|| git::Place::now(ed)),
            )
        })??;
        let what = summary(&ctx);
        let warned = acp::images::attach(core, id, ctx, &asker.cancel).await?;
        return core.update(|cx| {
            let ed = cx.editor();
            let label = hub::name_of(ed, id).ok_or_else(hub::gone)?;
            if !warned {
                report_attachment(ed, &label, &what);
            }
            if origin.is_some_and(|place| place.undisturbed(ed)) && target.remember(ed, id) {
                focus_recipient(cx, asker.origin, id);
            }
            Ok(())
        })?;
    }
    let queue = session.state == AgentState::Working;
    if queue {
        if matches!(session.surface, Surface::Terminal(_)) && matches!(ctx, Context::Lines { text: None, .. })
        {
            return Err(too_large("region", "select less"));
        }
        let question = |name: &str| format!("{name} is working. Queue context for its next prompt? ");
        let confirmed = if let Some(b) = session.surface.buffer() {
            prompt::ask_about_buffer(core, asker.clone(), b, question).await? == ArgValue::Bool(true)
        } else {
            crate::live_actions::confirm(core, &asker, question(&core.read(|r| session.name(r.editor()))?))
                .await?
        };
        if !confirmed {
            return Ok(());
        }
    }
    core.update(|cx| {
        let s = hub::session(cx.editor(), id).ok_or_else(hub::gone)?;
        if s.source == Some(crate::session::StateSource::Process) {
            return Err(CmdError::user(format!("{} has exited", s.name(cx.editor()))));
        }
        if queue && keep_queued(s.state) {
            cx.editor()
                .ext
                .get_or_default::<Queued>()
                .0
                .entry(id)
                .or_default()
                .push(ctx);
            let name = s.name(cx.editor());
            cx.editor().message_literal(format!("Queued context for {name}"));
        } else if queue {
            // The turn ended while the user was answering.
            deliver_queued(cx, id, ctx)?;
        } else {
            deliver(cx, id, &ctx)?;
        }
        if target.remember(cx.editor(), id) {
            focus_recipient(cx, asker.origin, id);
        }
        Ok(())
    })?
}

/// Focus is best-effort after the context has been delivered or queued.
pub(crate) fn focus_recipient(cx: &mut Cx<'_>, origin: ViewId, id: SessionId) {
    if let Err(err) = show_recipient(cx, VisitFrom::Window(origin), id) {
        cx.editor()
            .message_literal(format!("Could not show the receiving agent: {err}"));
    }
}

pub(crate) fn show_recipient(cx: &mut Cx<'_>, origin: VisitFrom, id: SessionId) -> CmdResult {
    let surface = hub::surface_of(cx.editor(), id).ok_or_else(hub::gone)?;
    if let Some(buffer) = surface.buffer() {
        crate::live_actions::close_picker(cx, origin.original_view());
        if matches!(surface, Surface::Acp(_)) {
            let views = crate::live::visit_draft(cx, origin, buffer)?;
            return acp::prompt::go_to_in(cx, buffer, views);
        }
        crate::live::visit_from(cx, origin, buffer, None)?;
        if matches!(surface, Surface::Terminal(_))
            && ned_term::manager::state(cx.editor(), buffer) == Some(ned_display::TermState::Copy)
        {
            ned_term::manager::set_state(cx, buffer, ned_display::TermState::Char)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    Point,
    Buffer,
    Project,
}

impl Scope {
    fn of(prefix: Prefix) -> Scope {
        match prefix {
            Prefix::None => Scope::Point,
            Prefix::Universal(n) if n >= 2 => Scope::Project,
            _ => Scope::Buffer,
        }
    }
}

/// One-based character columns.
fn diagnostic_line(rel: &str, text: &Text, d: &Diagnostic) -> String {
    let (line, col) = text.to_line_col(d.range.start, ColumnUnit::Char);
    let code = d.code.as_deref().map(|c| format!("[{c}]")).unwrap_or_default();
    let mut lines = d.message.lines();
    let message = lines.next().unwrap_or_default();
    let mut entry = format!(
        "{rel}:{}:{}: {}{code}: {message}",
        line + 1,
        col + 1,
        d.severity.name()
    );
    for line in lines {
        entry.push_str("\n  ");
        entry.push_str(line);
    }
    entry
}

fn diagnostics(
    ed: &mut Editor,
    view: ViewId,
    buffer: BufferId,
    scope: Scope,
    base: Option<&Path>,
) -> Result<Context, CmdError> {
    let snapshot = map::current(ed);
    let here = ed
        .buffers
        .get(buffer)
        .ok_or_else(|| CmdError::user("No buffer"))?;
    let point_line = ed
        .views
        .get(view)
        .map(|v| here.text().line_of(v.sels.primary().head));
    let project = (scope == Scope::Project)
        .then(|| ned_core::view::directory_of(ed, view, buffer))
        .flatten()
        .and_then(|dir| hub::project_of(ed, dir));
    let mut tools: Vec<Arc<str>> = Vec::new();
    let mut lines = Vec::new();
    let mut bytes = "Diagnostics ():\n".len();
    let too_many = || too_large("diagnostic text", "send fewer diagnostics");
    for (b, found) in snapshot.buffers.iter() {
        let Some(buf) = ed.buffers.get(*b) else {
            continue;
        };
        let path = buf.file.as_ref().map(|f| f.path.as_path());
        let wanted = match scope {
            Scope::Point | Scope::Buffer => *b == buffer,
            Scope::Project => path
                .zip(project.as_deref())
                .is_some_and(|(p, root)| p.starts_with(root)),
        };
        if !wanted {
            continue;
        }
        let rel = match path {
            Some(path) => relative(path, base)?,
            None => format!("buffer {}", buf.name()),
        };
        for d in found.iter() {
            let on_point = || {
                let (first, last) = lines_of(buf.text(), &d.range);
                point_line.is_some_and(|l| (first..=last).contains(&(l + 1)))
            };
            if scope == Scope::Point && !on_point() {
                continue;
            }
            if !d.source.is_empty() && !tools.contains(&d.source) {
                bytes += d.source.len() + if tools.is_empty() { 0 } else { 2 };
                tools.push(Arc::clone(&d.source));
            }
            if bytes + d.message.len() > MAX_BLOCK {
                return Err(too_many());
            }
            let entry = diagnostic_line(&rel, buf.text(), d);
            bytes += entry.len() + 1;
            if bytes > MAX_BLOCK {
                return Err(too_many());
            }
            lines.push(entry);
        }
    }
    if lines.is_empty() {
        return Err(CmdError::user(match scope {
            Scope::Point => "No diagnostic at point",
            Scope::Buffer => "No diagnostic in this buffer",
            Scope::Project => "No diagnostic in this project",
        }));
    }
    let tools = if tools.is_empty() {
        if bytes + "ned".len() > MAX_BLOCK {
            return Err(too_many());
        }
        "ned".to_owned()
    } else {
        tools.join(", ")
    };
    Ok(Context::Diagnostics { tools, lines })
}

pub(crate) async fn send_diagnostics_command(core: AsyncCx, inv: Invocation) -> CmdResult {
    send(&core, &inv, inv.view, inv.buffer, |ed, base, _| {
        if ned_core::view::flushed_buffer_of(ed, inv.view).ok() != Some(inv.buffer) {
            return Err(source_changed());
        }
        diagnostics(ed, inv.view, inv.buffer, Scope::of(inv.prefix), base)
    })
    .await
}

/// Wait briefly for an unfinished frame. A stream of output must not keep the command open.
const REPLY_RETRIES: u32 = 10;
const REPLY_RETRY: Duration = Duration::from_millis(20);

async fn insert_reply_command(core: AsyncCx, inv: Invocation) -> CmdResult {
    let place = core.update(|cx| Place::of(cx.editor(), inv.view, inv.buffer))??;
    let id = target(&core, &inv).await?;
    let asked = core.read(|r| {
        let ed = r.editor();
        let session = hub::session_ref(ed, id).ok_or_else(hub::gone)?;
        let asked = ReplyOrigin::of(ed, session);
        if asked.source == ReplySource::Claude {
            detect::check_idle(session.state, &session.name(ed))?;
        }
        Ok::<_, CmdError>(asked)
    })??;
    if asked.reported() {
        let read = asked.reported_reply(&core).await?;
        return core.update(|cx| {
            inv.cancel.check()?;
            let ed = cx.editor();
            let Some(reply) = asked.newest_reply(ed, read)? else {
                if asked.job.is_none() {
                    return Err(detect::no_terminal());
                }
                let name = hub::name_of(ed, id).ok_or_else(hub::gone)?;
                return Err(CmdError::user(format!("{name} has not reported a reply yet")));
            };
            place.insert(cx, &reply)
        })?;
    }
    for retry in 0..=REPLY_RETRIES {
        if retry > 0 {
            core.services().clock.sleep(REPLY_RETRY).await;
        }
        inv.cancel.check()?;
        let Some(reading) = detect::read_reply(&core, id, &inv.cancel).await? else {
            continue;
        };
        let inserted = core.update(|cx| {
            inv.cancel.check()?;
            asked.check(cx.editor())?;
            if !reading.holds(cx.editor()) {
                return Ok(false);
            }
            place.insert(cx, &reading.text).map(|()| true)
        })??;
        if inserted {
            return Ok(());
        }
    }
    Err(CmdError::Cancelled)
}

#[derive(PartialEq, Eq)]
enum ReplySource {
    Acp,
    Claude,
    Screen,
}

/// The session and turn a reply belongs to. Claude can switch transcripts without restarting.
#[derive(PartialEq, Eq)]
pub(crate) struct ReplyOrigin {
    session: SessionId,
    source: ReplySource,
    // A known message can grow after TurnEnded, including during a pool read.
    acp_reply: Option<acp::reply::Completed>,
    native_id: Option<Arc<str>>,
    turn: u64,
    request: u64,
    job: Option<JobId>,
}

impl ReplyOrigin {
    pub(crate) fn of(ed: &Editor, session: &AgentSession) -> Self {
        let terminal = session
            .surface
            .buffer()
            .and_then(|b| ned_term::manager::terminal(ed, b));
        Self {
            session: session.id,
            acp_reply: hub::acp_ref(ed, session.id).and_then(|link| link.reply.completed()),
            source: match session.surface {
                Surface::Acp(_) => ReplySource::Acp,
                _ if &*session.kind == "claude" => ReplySource::Claude,
                _ => ReplySource::Screen,
            },
            native_id: session.native_id.clone(),
            turn: session.turn,
            request: session.request,
            job: terminal.map(|t| t.job()),
        }
    }

    fn check(&self, ed: &Editor) -> CmdResult {
        let session = hub::session_ref(ed, self.session).ok_or_else(hub::gone)?;
        if Self::of(ed, session) != *self {
            return Err(CmdError::Cancelled);
        }
        Ok(())
    }

    pub(crate) fn reported(&self) -> bool {
        self.source != ReplySource::Screen
    }

    /// ACP supplies the full reply. Claude's hook can omit it or send only a prefix.
    pub(crate) async fn reported_reply(&self, core: &AsyncCx) -> Result<Option<Arc<str>>, CmdError> {
        if self.source == ReplySource::Acp {
            return acp::reply::read(core, self.session).await.map(Some);
        }
        if let Some(reply) = core.read(|r| hooks::last_reply(r.editor(), self.session))? {
            return Ok(Some(reply));
        }
        if let Some(native) = &self.native_id
            && let Some(reply) = resume::last_reply(core, Arc::clone(native)).await?
        {
            return Ok(Some(Arc::from(reply)));
        }
        // A known partial reply must also prevent Live from falling back to terminal output.
        core.read(|r| self.newest_reply(r.editor(), None))?
    }

    /// Check again in the turn that uses the reply. Stop can arrive during the transcript read.
    pub(crate) fn newest_reply(
        &self,
        ed: &Editor,
        read: Option<Arc<str>>,
    ) -> Result<Option<Arc<str>>, CmdError> {
        self.check(ed)?;
        if self.source == ReplySource::Acp {
            return Ok(read);
        }
        hooks::resolve_reply(ed, self.session, read)
    }
}

/// A reply can arrive after the buffer or selection changes. Recheck both before inserting.
#[derive(PartialEq, Eq)]
struct Place {
    view: ViewId,
    buffer: BufferId,
    version: Version,
    head: Pos,
    selection: (u64, u64),
}

impl Place {
    fn of(ed: &mut Editor, view: ViewId, buffer: BufferId) -> Result<Place, CmdError> {
        ed.flush(buffer);
        let sels = ed.views.get(view).filter(|v| v.buffer == buffer).map(|v| &v.sels);
        let (Some(sels), Some(b)) = (sels, ed.buffers.get(buffer)) else {
            return Err(CmdError::user("No window shows the buffer"));
        };
        Ok(Place {
            view,
            buffer,
            version: b.version(),
            head: sels.primary().head,
            selection: (sels.generation(), sels.version()),
        })
    }

    fn insert(&self, cx: &mut Cx<'_>, text: &str) -> CmdResult {
        if Place::of(cx.editor(), self.view, self.buffer)? != *self {
            return Err(CmdError::Cancelled);
        }
        if text.trim().is_empty() {
            return Err(CmdError::user("The agent has no reply to insert"));
        }
        cx.edit(self.buffer)
            .and_then(|mut tx| tx.insert(self.head, text))
            .map_err(|err| CmdError::user(err.to_string()))?;
        let ed = cx.editor();
        ed.flush(self.buffer);
        if let Some(v) = ed.views.get_mut(self.view) {
            v.sels = SelectionSet::new(self.head + text.len());
        }
        Ok(())
    }
}

/// An agent elsewhere must not redirect a change to this project's sharing.
fn toggle_sharing_command(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    let ed = cx.editor();
    let project = match hub::project_target(ed, inv.view, inv.buffer)? {
        Some(id) => {
            let session = hub::session(ed, id).ok_or_else(hub::gone)?;
            session
                .project
                .clone()
                .ok_or_else(|| CmdError::user(format!("{} has no project to share", session.name(ed))))?
        }
        None => ned_core::view::directory_of(ed, inv.view, inv.buffer)
            .and_then(|dir| hub::project_of(ed, dir))
            .ok_or_else(|| CmdError::user("No project to share the selection with"))?,
    };
    if ide_server::server(ed).is_none() {
        return Err(CmdError::user(
            "The Claude IDE integration is off: nothing is shared (agents.claude.integration)",
        ));
    }
    let on = !ide_server::sharing(ed, &project);
    ide_server::set_sharing(ed, &project, on);
    let name = ned_core::project::root::display_name(ed, &project);
    ed.message_literal(format!(
        "Claude IDE selection sharing for {name} is {}",
        if on { "on" } else { "off" }
    ));
    Ok(())
}

async fn select_command(core: AsyncCx, inv: Invocation) -> CmdResult {
    let id = send_target::pick_session(&core, &inv, "Current agent: ").await?;
    core.update(|cx| {
        let ed = cx.editor();
        hub::touch(ed, id);
        ed.ext.get_or_default::<Selected>().0 = Some(id);
        send_target::remember_agent(ed, inv.buffer, id);
        let label = hub::name_of(ed, id).unwrap_or_default();
        let state = hub::state_of(ed, id).unwrap_or(AgentState::Unknown);
        ed.message_literal(format!("→ {label} ({})", state.name()));
    })?;
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let commands: [(&str, &str, Handler); 5] = [
        (
            "agents.send",
            "Send the region, marked files, item at point or file to an agent and focus it. Type your question in \
             the agent. If needed, start one as in \\[agents.new_here]. ACP attaches the context to the next \
             prompt. For a terminal, cancelling the wait keeps the context back unless its paste already began.",
            Handler::Async(|core, inv, _| Box::pin(send_command(core, inv))),
        ),
        (
            "agents.send_diagnostics",
            "Send the diagnostics at point and focus the agent. Use \\[prefix.universal] for the buffer or \
             \\[prefix.universal] \\[prefix.universal] for the project. If needed, start an agent as in \\[agents.new_here]. \
             ACP attaches the diagnostics to the next prompt. For a terminal, cancelling the wait keeps the \
             diagnostics back unless their paste already began.",
            Handler::Async(|core, inv, _| Box::pin(send_diagnostics_command(core, inv))),
        ),
        (
            "agents.insert_reply",
            "Insert the current agent's last reply at point.",
            Handler::Async(|core, inv, _| Box::pin(insert_reply_command(core, inv))),
        ),
        (
            "agents.toggle_sharing",
            "Toggle Claude IDE selection sharing for this project. Use \\[agents.send] to attach a selection to an ACP prompt.",
            Handler::Sync(toggle_sharing_command),
        ),
        (
            "agents.select",
            "Choose the agent the agents' commands act on.",
            Handler::Async(|core, inv, _| Box::pin(select_command(core, inv))),
        ),
    ];
    for (name, doc, handler) in commands {
        reg.command(CommandDef::anywhere(name, doc, handler))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::Duration;

    use ned_app::headless::Harness;
    use ned_core::command::InvokeOrigin;
    use ned_core::runtime::{TaskHandle, TaskScope};
    use ned_term::manager::Placement;

    use super::*;
    use crate::first_prompt::tests::{
        assert_pending_context, encoded, invocation, recorded, recorder, report, terminals,
    };

    struct Sending {
        inv: Invocation,
        task: TaskHandle,
        done: Rc<RefCell<Option<CmdResult>>>,
    }

    impl Sending {
        fn ended(&self) -> Option<String> {
            let done = self.done.borrow();
            done.as_ref().map(|result| match result {
                Ok(()) => "sent".to_owned(),
                Err(err) => format!("{err:?}"),
            })
        }
    }

    fn send_from(h: &mut Harness, origin: InvokeOrigin, collect: fn(&mut Editor)) -> Sending {
        let spec = recorder(h, Placement::Window);
        let inv = Invocation {
            origin,
            ..h.update(invocation)
        };
        let done: Rc<RefCell<Option<CmdResult>>> = Rc::default();
        let (task_core, task_inv, ended) = (h.core().clone(), inv.clone(), Rc::clone(&done));
        let task = h.update(|cx| {
            cx.spawn(TaskScope::Detached, "agents.send", move |_| {
                Box::pin(async move {
                    let (view, source) = (task_inv.view, task_inv.buffer);
                    let target = task_core
                        .update(|cx| PendingTarget::new(cx.editor(), source))
                        .expect("source");
                    let sent = start_and_wait(&task_core, &task_inv, spec, view, target, |ed, cwd| {
                        collect(ed);
                        Ok(Context::Files(vec![(cwd.join("secret"), "secret".into())]))
                    });
                    *ended.borrow_mut() = Some(sent.await);
                })
            })
        });
        Sending { inv, task, done }
    }

    #[test]
    fn a_rectangle_sends_only_the_selected_columns() {
        let mut h = terminals();
        h.update(|cx| {
            let inv = invocation(cx);
            cx.edit(inv.buffer)
                .expect("edit")
                .insert(0, "abc\ndef\nghi")
                .expect("text");
            let ed = cx.editor();
            ed.flush(inv.buffer);
            let sels = &mut ed.views[inv.view].sels;
            sels.set(
                0,
                ned_text::Selection {
                    mark: Some(1),
                    head: 10,
                    goal: None,
                },
            );
            sels.set_region(ned_text::RegionState::Active);
            sels.set_rect(true);
            let sent = gather(ed, inv.view, inv.buffer, None, false).expect("selection");
            let started = gather_region(ed, inv.view, inv.buffer, Path::new("."), true).expect("selection");
            assert_eq!(started, Some(sent.clone()));
            assert!(matches!(sent, Context::Text { text, .. } if text == "b\ne\nh"));
        });
    }

    #[test]
    fn separate_ranges_send_only_the_selected_text_in_document_order() {
        let mut h = terminals();
        h.update(|cx| {
            let inv = invocation(cx);
            cx.edit(inv.buffer)
                .expect("edit")
                .insert(0, "abc def ghi")
                .expect("text");
            let ed = cx.editor();
            ed.flush(inv.buffer);
            let sels = &mut ed.views[inv.view].sels;
            let piece = |start| ned_text::Selection {
                mark: Some(start),
                head: start + 2,
                goal: None,
            };
            sels.set(0, piece(4));
            sels.add(piece(8));
            sels.add(piece(0));
            sels.set_region(ned_text::RegionState::Active);
            let got = gather(ed, inv.view, inv.buffer, None, false).expect("ranges");
            assert!(matches!(got, Context::Text { text, .. } if text == "ab\nde\ngh"));
        });
    }

    #[test]
    fn diagnostic_continuations_stay_in_one_entry() {
        let d = Diagnostic::new(
            0..1,
            ned_core::diagnostics::Severity::Error,
            "wrong type\nexpected u8",
            "lint",
        );
        assert_eq!(
            diagnostic_line("a", &Text::from("x"), &d),
            "a:1:1: error: wrong type\n  expected u8"
        );
    }

    fn send_file(h: &mut Harness) -> Sending {
        send_from(h, InvokeOrigin::Key, |_| {})
    }

    fn waiting(h: &mut Harness, inv: &Invocation) -> bool {
        h.update(|cx| waits::reaches(cx.editor(), inv.frame))
    }

    fn agents(h: &mut Harness) -> Vec<SessionId> {
        h.update(|cx| hub::each(cx.editor()).map(|s| s.id).collect())
    }

    fn stop_agents(h: &mut Harness) {
        for id in agents(h) {
            h.update(|cx| hub::kill(cx, id)).expect("stopped");
        }
    }

    /// `command.execute`, menu suffixes and `ned.command.run` share the outer invocation's token.
    #[test]
    fn a_nested_send_from_m_x_or_lua_leaves_the_outer_token_quit_scoped() {
        for origin in [InvokeOrigin::MetaX, InvokeOrigin::Lua] {
            let mut h = terminals();
            let sending = send_from(&mut h, origin, |_| {});
            h.core().services().interrupt.quit.bump();
            assert!(
                sending.inv.cancel.is_cancelled(),
                "the outer work still hears a quit"
            );
            h.advance(Duration::from_millis(200));
            assert_eq!(sending.ended(), None, "the send waits for its own press");
            stop_agents(&mut h);
        }
    }

    fn agent_gets(h: &mut Harness, expected: Option<&str>) {
        let id = agents(h)[0];
        assert_pending_context(h, id, expected);
        // An input method commit marks the end of the delivery even with the null terminal.
        h.type_text("é");
        assert_eq!(recorded(h, ""), "", "typing waits for the agent");
        report(h, id, AgentState::Working);
        h.advance(first_prompt::QUIET);
        assert!(!h.update(|cx| first_prompt::starting(cx.editor(), id)));
        assert!(!h.buffer("Messages").contains("the context was not sent"));
        let paste = encoded(expected.unwrap_or_default());
        assert_eq!(recorded(h, "é"), format!("{paste}é"));
    }

    #[test]
    fn a_startup_paste_names_the_selected_file_after_a_directory_change() {
        let mut h = terminals();
        let sending = send_file(&mut h);
        let id = agents(&mut h)[0];
        let dir = h.path("other");
        h.update(|cx| hub::set_cwd(cx, id, &dir));
        let expected = format!("{} ", at(h.path("secret").to_str().unwrap()));
        agent_gets(&mut h, Some(&expected));
        assert_eq!(sending.ended().as_deref(), Some("sent"));
        stop_agents(&mut h);
    }

    fn leave(h: &mut Harness, sending: &Sending, dropped: bool) {
        if dropped {
            sending.task.cancel();
        } else {
            sending.inv.cancel.cancel();
        }
        h.advance(Duration::from_millis(1));
        assert_eq!(sending.ended().as_deref(), (!dropped).then_some("Cancelled"));
    }

    /// The Lua VM can drop the waiting future when it cancels a script.
    #[test]
    fn a_cancelled_scripts_send_is_taken_back() {
        for dropped in [false, true] {
            let mut h = terminals();
            let sending = send_from(&mut h, InvokeOrigin::Lua, |_| {});
            assert!(waiting(&mut h, &sending.inv));
            leave(&mut h, &sending, dropped);
            assert!(!waiting(&mut h, &sending.inv));
            agent_gets(&mut h, None);
            stop_agents(&mut h);
        }
    }

    #[test]
    fn each_press_takes_back_one_of_two_sends_and_a_restart() {
        use ned_core::server;
        let mut h = terminals();
        h.update(|cx| {
            let quiet = server::EndRequest(Rc::new(|_, _| panic!("nothing restarts")));
            cx.editor().ext.insert(quiet);
        });
        let restoring = h.update(ned_core::session::record::pause_now);
        let first = send_file(&mut h);
        let inv = h.update(invocation);
        let restart = Rc::new(RefCell::new(None));
        let decided = Rc::clone(&restart);
        h.run("restart", move |core| async move {
            let result = server::restart_command(&core, &inv, server::StopApproval::default()).await;
            *decided.borrow_mut() = Some(result);
        });
        let second = send_file(&mut h);
        let mut press = || h.update(|cx| waits::take(cx, first.inv.frame));
        let ended = || {
            let restart = restart.borrow().is_some();
            [first.ended().is_some(), restart, second.ended().is_some()]
        };
        for expected in [[false, false, true], [false, true, true], [true, true, true]] {
            assert!(press());
            assert_eq!(ended(), expected);
        }
        assert!(!press());
        drop(restoring);
        h.settle();
        stop_agents(&mut h);
    }

    #[test]
    fn an_external_session_cannot_rule_out_a_lossless_local_name() {
        let raw = ned_platform::remote::names::host_path_of_bytes(b"dir\xff");
        if raw.to_str().is_some() {
            return;
        }
        let mut h = terminals();
        let spec = recorder(&h, Placement::Hidden);
        let dir = spec.cwd.join(raw);
        let file = dir.join("main.rs");
        let (inv, id) = h.update(|cx| {
            let inv = invocation(cx);
            hub::register_external(cx, "claude", "outside", None);
            let id = hub::start(cx, spec).unwrap();
            hub::set_cwd(cx, id, &dir);
            send_target::remember_agent(cx.editor(), inv.buffer, id);
            (inv, id)
        });
        assert_eq!(recorded(&mut h, ""), "");
        report(&mut h, id, AgentState::Idle);
        h.run("send", move |core| async move {
            send(&core, &inv, inv.view, inv.buffer, |_, base, _| {
                let name = relative(&file, base)?;
                assert_eq!(name, "main.rs");
                Ok(Context::Files(vec![(file.clone(), name)]))
            })
            .await
        })
        .expect("sent")
        .unwrap();
        assert_eq!(recorded(&mut h, encoded("@main.rs ")), encoded("@main.rs "));
        h.update(|cx| hub::kill(cx, id)).unwrap();
    }

    #[test]
    fn a_file_uri_keeps_the_paths_bytes_and_names_its_lines() {
        let path = std::env::current_dir().unwrap().join("a #b");
        assert_eq!(
            file_uri(&path, Some((2, 4))).unwrap(),
            format!("{}#L2-4", ned_platform::file_uri::from_path(&path).unwrap())
        );
    }

    #[test]
    fn ending_a_session_leaves_attachments_with_the_draft() {
        let mut ed = Editor::new(ned_display::RouteEpoch::new());
        let id = SessionId::default();
        let draft = Context::Text {
            from: "terminal t".into(),
            text: "draft".into(),
        };
        let b = ed.create_buffer(ned_core::buffer::BufferSpec::scratch("thread"));
        let buf = ed.buffers.get_mut(b).unwrap();
        acp::draft::prompt_mut(buf).attached.push(draft.clone().into());
        forget(&mut ed, id);
        assert_eq!(attached(&ed, b), [Attachment::from(draft)]);
    }

    #[test]
    fn a_reconnect_keeps_the_threads_unsent_attachments() {
        let mut h = Harness::new(Default::default()).expect("editor");
        let cwd = h.path("");
        h.update(|cx| {
            let b = cx
                .editor()
                .create_buffer(ned_core::buffer::BufferSpec::scratch("thread"));
            let start = |cx: &mut Cx<'_>| hub::start_acp(cx, b, "codex".into(), None, cwd.clone());
            let id = start(cx);
            let draft = Context::Text {
                from: "terminal t".into(),
                text: "draft".into(),
            };
            attach(cx, id, draft.clone());
            hub::ended(cx, id, None);
            assert_ne!(start(cx), id);
            assert_eq!(take_attachments(cx.editor(), b), [Attachment::from(draft)]);
        });
    }

    #[test]
    fn discarding_a_draft_cancels_its_reads_and_frees_the_next_prompt() {
        let mut h = Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let inv = invocation(cx);
            let ed = cx.editor();
            let b = inv.buffer;
            let first = begin_attachment(ed, b, &inv.cancel).unwrap();
            let second = begin_attachment(ed, b, &inv.cancel).unwrap();
            drop(first);
            assert!(attaching(ed, b));
            take_attachments(ed, b);
            assert!(second.is_cancelled());
            assert!(!attaching(ed, b));
            let next = begin_attachment(ed, b, &inv.cancel).unwrap();
            assert!(!next.is_cancelled());
            drop(next);
            assert!(!attaching(ed, b));
        });
    }
}
