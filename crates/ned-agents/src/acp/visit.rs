// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! A tool owns one section item. Diff offsets are relative to its body so a changing heading
//! or a streamed message above it cannot move a visit to the wrong file.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_client_protocol_schema::v1::{ToolCallContent, ToolCallLocation, ToolKind};
use ned_acp::decode::Item;
use ned_acp::thread::ToolCall;
use ned_base::{ColumnUnit, FileLocation, ItemKey, Prio};
use ned_core::command::dispatch::run_nested;
use ned_core::command::{ArgValue, Args};
use ned_core::files::{location, visit};
use ned_core::kill::{KillEntry, kill_new};
use ned_core::list::{FileRef, Item as Row, ItemKind, LocPos, Target, target};
use ned_core::redisplay::modeline::RunningActivity;
use ned_core::section::visibility;
use ned_core::select::{ops::push_mark, run_each};
use ned_core::view::pointer;
use ned_core::{
    AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation, RegisterError, Registrar,
};
use ned_text::{RegionState, Text};
use rustc_hash::FxHashMap;

use super::{buffer, markdown, permission, prompt};

pub(super) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::anywhere(
        "agents.visit",
        "In an ACP conversation, open the file or edit at point in another window, follow a link, or activate a code block's copy icon. Toggle other tool sections and thoughts.",
        Handler::Async(|core, inv, _| Box::pin(command(core, inv))),
    ))?;
    reg.command(CommandDef::anywhere(
        "agents.copy_code",
        "Copy the code block at point in an ACP conversation, preserving indentation and line breaks.",
        Handler::Sync(copy_code),
    ))?;
    reg.command(CommandDef::anywhere(
        "agents.select_code",
        "Select the contents of the code block at point in an ACP conversation, excluding the heading.",
        Handler::Sync(select_code),
    ))?;
    Ok(())
}

fn copy_code(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let ed = cx.editor();
    if ned_core::view::flushed_buffer_of(ed, inv.view)? != inv.buffer {
        return Err(CmdError::Cancelled);
    }
    // A mouse press leaves point in place, often in the draft under the answer.
    let snippet = match args.get(0) {
        Some(ArgValue::Text(key)) => markdown::code_button(ed, inv.buffer, key)
            .ok_or_else(|| CmdError::user("The code block has changed"))?,
        None => markdown::code_at(ed, inv.buffer, ed.views[inv.view].sels.primary().head)
            .ok_or_else(|| CmdError::user("No code block at point"))?,
        _ => return Err(CmdError::user("Invalid code block")),
    };
    if snippet.code.is_empty() {
        return Err(CmdError::user("The code block is empty"));
    }
    kill_new(cx, KillEntry::text(snippet.code));
    cx.editor().message("Copied code block");
    Ok(())
}

fn select_code(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    let ed = cx.editor();
    if ned_core::view::flushed_buffer_of(ed, inv.view)? != inv.buffer {
        return Err(CmdError::Cancelled);
    }
    let old = ed.views[inv.view].sels.primary().mark;
    run_each(cx, inv, |s| {
        let head = s.selection().head;
        let snippet = markdown::code_at(s.cx().editor(), inv.buffer, head)
            .ok_or_else(|| CmdError::user("No code block at point"))?;
        s.set_mark(Some(snippet.range.end));
        s.set_head(snippet.range.start);
        Ok(())
    })?;
    let ed = cx.editor();
    let sels = &mut ed.views[inv.view].sels;
    sels.set_rect(false);
    sels.set_region(RegionState::Active);
    if let Some(mark) = sels.primary().mark {
        push_mark(ed, inv.buffer, old, mark);
    }
    Ok(())
}

/// Pair each file's locations in order only when there is one per diff. Otherwise each
/// diff needs its own snippet search. Keep missing lines in place.
pub(super) fn edit_lines(
    content: &[Item<ToolCallContent>],
    locations: &[ToolCallLocation],
) -> Vec<Option<u32>> {
    let mut lines = vec![None; content.len()];
    if locations.is_empty() {
        return lines;
    }
    let mut files = FxHashMap::<&Path, (Vec<usize>, Vec<Option<u32>>)>::default();
    for (index, item) in content.iter().enumerate() {
        if let Item::Known(ToolCallContent::Diff(diff)) = item {
            files.entry(&diff.path).or_default().0.push(index);
        }
    }
    for location in locations {
        if let Some((_, supplied)) = files.get_mut(location.path.as_path()) {
            supplied.push(location.line.filter(|&line| line > 0));
        }
    }
    for (indices, supplied) in files.into_values() {
        if indices.len() == supplied.len() {
            for (index, line) in indices.into_iter().zip(supplied) {
                lines[index] = line;
            }
        }
    }
    lines
}

pub(super) fn edit_path(call: &ToolCall) -> Option<&Path> {
    call.content
        .iter()
        .find_map(|item| match item {
            Item::Known(ToolCallContent::Diff(diff)) => Some(diff.path.as_path()),
            _ => None,
        })
        .or_else(|| {
            if !matches!(call.kind, ToolKind::Edit | ToolKind::Delete | ToolKind::Move) {
                return None;
            }
            call.locations
                .first()
                .map(|location| location.path.as_path())
                .or_else(|| call.raw_input.as_ref()?.get("path")?.as_str().map(Path::new))
        })
}

pub(super) fn call_target(call: &ToolCall) -> Option<Target> {
    let path = edit_path(call).or_else(|| call.locations.first().map(|l| l.path.as_path()))?;
    Some(Target::Location {
        file: FileRef::Path(path.to_owned()),
        at: LocPos::LineCol {
            line: supplied_line(call, path).unwrap_or(1),
            col: 0,
            unit: ColumnUnit::Char,
        },
        end: None,
    })
}

fn supplied_line(call: &ToolCall, path: &Path) -> Option<u32> {
    call.locations
        .iter()
        .filter(|l| l.path == path)
        .find_map(|l| l.line.filter(|&line| line > 0))
}

#[derive(Clone)]
pub(super) struct Edit {
    pub path: PathBuf,
    pub line: Option<u32>,
    /// Original and proposed text, with a line offset on each side for every row.
    pub snippets: [Arc<str>; 2],
    pub offsets: Arc<[[u32; 2]]>,
}

pub(super) fn edit_at(edits: &[Edit], row: u32) -> Option<File> {
    let mut row = row as usize;
    for edit in edits {
        if let Some(&[old, new]) = edit.offsets.get(row) {
            return Some(File {
                path: edit.path.clone(),
                line: edit.line,
                sides: Some([
                    (Arc::clone(&edit.snippets[0]), old),
                    (Arc::clone(&edit.snippets[1]), new),
                ]),
            });
        }
        row -= edit.offsets.len();
    }
    None
}

struct Edits {
    names: Vec<(Range<usize>, PathBuf)>,
    before: u32,
    refused: bool,
    files: Vec<Edit>,
}

pub(super) fn set_edits(
    row: &mut Row,
    names: Vec<(Range<usize>, PathBuf)>,
    before: u32,
    refused: bool,
    files: Vec<Edit>,
) {
    row.payload = if files.is_empty() && names.is_empty() {
        None
    } else {
        Some(Arc::new(Edits {
            names,
            before,
            refused,
            files,
        }))
    };
}

pub(super) struct File {
    path: PathBuf,
    line: Option<u32>,
    sides: Option<[(Arc<str>, u32); 2]>,
}

impl Edits {
    fn heading_file(&self, column: usize, ed: &Editor, b: ned_base::BufferId, key: ItemKey) -> Option<File> {
        // A search can leave point just after the name, before its separator.
        let (_, path) = self
            .names
            .iter()
            .find(|(r, _)| (r.start..=r.end).contains(&column))?;
        Some(self.at(0, Some(path)).unwrap_or_else(|| File {
            path: path.clone(),
            line: super::render::call_at(ed, b, key).and_then(|call| supplied_line(call, path)),
            sides: None,
        }))
    }

    fn at(&self, row: u32, path: Option<&Path>) -> Option<File> {
        let files = match path {
            Some(path) => std::slice::from_ref(self.files.iter().find(|edit| edit.path == path)?),
            None => self.files.as_slice(),
        };
        let mut file = edit_at(files, row)?;
        // Questions and refusals look for the original first.
        if !self.refused
            && let Some(sides) = &mut file.sides
        {
            sides.swap(0, 1);
        }
        Some(file)
    }
}

fn boundary(c: char) -> bool {
    c.is_whitespace() || "<>\"'`[](){},".contains(c)
}

/// Adapter-written titles can also contain a supplied filename. Prefer the
/// longest complete name under point so a shorter suffix cannot take its place.
fn title_name(call: &ToolCall, dir: &Path, title: &str, col: usize) -> Option<String> {
    let mut best = "";
    for location in &call.locations {
        let path = location.path.as_path();
        let relative = ned_platform::path::relative(dir, path);
        let absolute = ned_platform::path::shown(path);
        for name in [
            relative.as_str(),
            absolute.as_ref(),
            path.to_str().unwrap_or_default(),
        ] {
            if name.len() <= best.len() {
                continue;
            }
            for (start, label) in title.match_indices(name) {
                let end = start + label.len();
                if (start..=end).contains(&col)
                    && title[..start].chars().next_back().is_none_or(boundary)
                    && title[end..].chars().next().is_none_or(boundary)
                {
                    best = label;
                    break;
                }
            }
        }
    }
    (!best.is_empty()).then(|| best.to_owned())
}

fn tool_target(row: &Row) -> Option<File> {
    let Target::Location {
        file: FileRef::Path(path),
        at: LocPos::LineCol { line, .. },
        ..
    } = row.target.as_ref()?
    else {
        return None;
    };
    Some(File {
        path: path.clone(),
        line: Some(*line),
        sides: None,
    })
}

enum Action {
    File(File),
    Link(String),
    CopyCode,
    Tool {
        point: ToolPoint,
        word: Option<String>,
        target: Option<File>,
    },
    Prompt,
}

/// A filesystem lookup can outlive the selection that requested it. Streaming
/// edits may move that selection without the reader having moved it.
struct ToolPoint {
    key: ItemKey,
    selection: (u64, u64),
}

impl ToolPoint {
    fn check(&self, ed: &mut Editor, inv: &Invocation) -> CmdResult {
        inv.cancel.check()?;
        if target::selected_window(ed) != Some(inv.view)
            || ned_core::view::flushed_buffer_of(ed, inv.view)? != inv.buffer
        {
            return Err(CmdError::Cancelled);
        }
        let sels = &ed.views[inv.view].sels;
        let head = sels.primary().head;
        let items = &ed.buffers.get(inv.buffer).ok_or(CmdError::Cancelled)?.items;
        if self.selection != (sels.generation(), sels.writes())
            || items.at(head) != Some(self.key)
            || !items.range(self.key).is_some_and(|r| r.contains(&head))
        {
            return Err(CmdError::Cancelled);
        }
        Ok(())
    }

    fn toggle(&self, cx: &mut Cx<'_>, inv: &Invocation) -> CmdResult {
        self.check(cx.editor(), inv)?;
        visibility::set_streamed(cx, inv, None);
        Ok(())
    }
}

fn at_point(ed: &mut Editor, inv: &Invocation) -> Result<Action, CmdError> {
    let b = inv.buffer;
    let (end, _) = buffer::parts(ed, b).ok_or_else(|| CmdError::user("Not an ACP conversation"))?;
    let view = ed
        .views
        .get(inv.view)
        .filter(|v| v.buffer == b)
        .ok_or(CmdError::Cancelled)?;
    let point = view.sels.primary().head;
    let selection = (view.sels.generation(), view.sels.writes());
    if point >= end {
        return Ok(Action::Prompt);
    }
    if let Some(file) = permission::file_at(ed, b, point) {
        return Ok(Action::File(file));
    }
    if let Some(button) = pointer::button_at(ed, inv.view, point) {
        if &*button.command == "agents.copy_code" {
            return Ok(Action::CopyCode);
        }
        if &*button.command == "markdown.open_link"
            && let Some(args) = button.args
            && let Ok([url]) = serde_json::from_str::<[String; 1]>(&args)
        {
            return Ok(Action::Link(url));
        }
    }
    let buf = ed.buffers.get(b).ok_or(CmdError::Cancelled)?;
    let section = buf.items.at(point).and_then(|key| {
        let row = buf.items.get(key)?;
        let range = buf.items.range(key)?;
        (range.contains(&point) && matches!(row.kind, ItemKind::Section { .. })).then_some((key, row, range))
    });
    let text = buf.text();
    let line = text.line_range(text.line_of(point));
    let start = text.floor_char_boundary(line.start.max(point.saturating_sub(4096)));
    let end = text.floor_char_boundary(line.end.min(point + 4096));
    let line = text.slice(start..end).to_cow();
    let column = (point - start).min(line.len());
    let word = || link_at(&line, column);
    if let Some((key, row, range)) = section {
        let offset = text.line_of(point) - text.line_of(range.start);
        let mut target = tool_target(row);
        let edits = row.payload.as_ref().and_then(|p| p.downcast_ref::<Edits>());
        let mut name = None;
        if offset == 0 {
            if let Some(edits) = edits.filter(|e| !e.names.is_empty()) {
                if let Some(file) = edits.heading_file(point - range.start, ed, b, key) {
                    return Ok(Action::File(file));
                }
            } else if target.is_some()
                && let Some(call) = super::render::call_at(ed, b, key)
            {
                name = title_name(call, &buf.dir, &line, column);
            }
            target = edits.and_then(|e| e.at(0, None)).or(target);
        } else if let Some(edits) = edits
            && let Some(row) = offset.checked_sub(1 + edits.before)
            && let Some(file) = edits.at(row, None)
        {
            return Ok(Action::File(file));
        }
        return Ok(Action::Tool {
            point: ToolPoint { key, selection },
            word: name.or_else(word),
            target,
        });
    }
    Ok(word().map_or(Action::Prompt, Action::Link))
}

/// The raw Markdown may still be streaming when the user follows a link.
fn link_at(line: &str, col: usize) -> Option<String> {
    for (mid, _) in line.match_indices("](") {
        if let Some(start) = line[..mid].rfind('[')
            && let Some((dest, _)) = line[mid + 2..].split_once(')')
            && (start..=mid + 2 + dest.len()).contains(&col)
        {
            return Some(dest.trim().trim_matches(['<', '>']).to_owned());
        }
    }
    let before = line[..col].rsplit(boundary).next()?;
    let after = line[col..].split(boundary).next()?;
    let word = format!("{before}{after}");
    let word = word.trim_end_matches(['.', ':', ';', '!', '?']);
    let base = FileLocation::split(word).map_or(word, |(base, _)| base);
    let quoted = line[..col - before.len()].ends_with('`') && line[col + after.len()..].starts_with('`');
    let looks_like_path = quoted || Path::new(base).extension().is_some() || base.contains(['/', '\\']);
    if word.is_empty() || !looks_like_path || ned_core::link::scheme(base).is_some() {
        return None;
    }
    Some(word.to_owned())
}

async fn command(core: AsyncCx, inv: Invocation) -> CmdResult {
    match core.update(|cx| at_point(cx.editor(), &inv))?? {
        Action::File(file) => open(&core, &inv, file).await,
        Action::CopyCode => core.update(|cx| copy_code(cx, &inv, &Args::default()))?,
        Action::Link(url) => {
            let command = core
                .read(|r| r.editor().reg.commands.id("markdown.open_link"))?
                .ok_or_else(|| CmdError::user("Markdown links are unavailable"))?;
            let args = Args(smallvec::smallvec![ArgValue::Text(url.into())]);
            run_nested(&core, &inv, command, inv.origin, Some(args)).await
        }
        Action::Tool { point, word, target } => {
            if let Some(word) = word
                && open_word(&core, &inv, &point, &word, target.as_ref()).await?
            {
                return Ok(());
            }
            match target {
                Some(file) => {
                    core.update(|cx| point.check(cx.editor(), &inv))??;
                    open(&core, &inv, file).await
                }
                None => core.update(|cx| point.toggle(cx, &inv))?,
            }
        }
        Action::Prompt => core.update(|cx| prompt::go_to(cx, inv.buffer))?,
    }
}

/// A word in a command or diagnostic is only a candidate. Check its host before
/// consulting the filesystem and leave the usual section action intact on a miss.
async fn open_word(
    core: &AsyncCx,
    inv: &Invocation,
    point: &ToolPoint,
    word: &str,
    target: Option<&File>,
) -> Result<bool, CmdError> {
    let base = FileLocation::split(word).map_or(word, |(path, _)| path);
    if base.is_empty()
        || ned_core::link::scheme(base).is_some()
        || word.contains(ned_core::link::hidden_control)
    {
        return Ok(false);
    }
    let dir = core.read(|r| ned_core::view::buffer_dir(r.editor(), inv.view))?;
    let path = visit::resolve_in_text(&dir, Path::new(word));
    // A bare name for the tool's target keeps its more specific edit or line.
    if target.is_some_and(|file| visit::resolve_in_text(&dir, &file.path) == path) {
        return Ok(false);
    }
    ned_core::link::check_host(core, &path, &[&dir]).await?;
    let activity = RunningActivity::begin_for(
        core,
        "visit",
        format!("Opening {}", visit::abbreviate(&path)),
        Some(&inv.cancel),
    )?;
    for (file, at) in location::interpretations(&path) {
        if !activity
            .wait(inv, core.services().vfs.stat(file))
            .await?
            .is_ok_and(|stat| stat.kind == ned_platform::fs::FileKind::File)
        {
            continue;
        }
        let opened = activity
            .wait(inv, visit::find_existing(core, file, &inv.cancel))
            .await??;
        core.update(|cx| {
            point.check(cx.editor(), inv)?;
            let at = at.or_else(|| {
                let call = super::render::call_at(cx.editor(), inv.buffer, point.key)?;
                let line = call.locations.iter().find_map(|l| {
                    l.line
                        .filter(|&n| n > 0 && visit::resolve_in_text(&dir, &l.path) == file)
                })?;
                Some(FileLocation::Point { line, column: 1 })
            });
            let view = target::show_other(cx, inv, opened)?;
            if let Some(at) = at {
                location::apply(at, cx.editor(), view, opened);
            }
            Ok::<_, CmdError>(())
        })??;
        return Ok(true);
    }
    Ok(false)
}

async fn open(core: &AsyncCx, inv: &Invocation, file: File) -> CmdResult {
    if file.path.as_os_str().is_empty() || file.path.to_str().is_some_and(|p| buffer::shown(p) != p) {
        return Err(CmdError::user("Invalid file name in the tool call"));
    }
    let dir = core.read(|r| ned_core::view::buffer_dir(r.editor(), inv.view))?;
    let path = visit::resolve_in_text(&dir, &file.path);
    ned_core::link::check_host(core, &path, &[&dir]).await?;
    let activity = RunningActivity::begin_for(
        core,
        "visit",
        format!("Opening {}", visit::abbreviate(&path)),
        Some(&inv.cancel),
    )?;
    let opened = activity
        .wait(inv, visit::find_existing(core, &path, &inv.cancel))
        .await??;
    let hint = file.line.unwrap_or(1);
    let mut line = hint;
    let mut version = None;
    if let Some(sides) = file.sides {
        let (text, stamp) = core
            .update(|cx| {
                let ed = cx.editor();
                ed.flush(opened);
                ed.buffers.get(opened).map(|b| (b.text().clone(), b.version()))
            })?
            .ok_or(CmdError::Cancelled)?;
        version = Some(stamp);
        let find = core
            .services()
            .cpu
            .run(Prio::Interactive, inv.cancel.clone(), move |_| {
                edit_line(&text, sides, hint)
            });
        line = activity.wait(inv, find).await??;
    }
    core.update(|cx| {
        let ed = cx.editor();
        ed.flush(opened);
        if let Some(version) = version
            && ed.buffers.get(opened).is_none_or(|b| b.version() != version)
        {
            return Err(CmdError::user("The file changed while looking for the edit"));
        }
        let view = target::show_other(cx, inv, opened)?;
        location::apply(FileLocation::Point { line, column: 1 }, cx.editor(), view, opened);
        Ok(())
    })?
}

fn edit_line(text: &Text, sides: [(Arc<str>, u32); 2], hint: u32) -> u32 {
    let contents = text.slice(0..text.len()).to_cow();
    let normalized;
    let contents = if contents.contains("\r\n") {
        normalized = contents.replace("\r\n", "\n");
        normalized.as_str()
    } else {
        contents.as_ref()
    };
    for (snippet, offset) in sides {
        if !snippet.is_empty()
            && let Some(first) = nearest_line(contents, &snippet.replace("\r\n", "\n"), hint)
        {
            return first.saturating_add(offset);
        }
    }
    hint
}

/// A location can be anywhere in the snippet. Count each intervening line only once.
fn nearest_line(contents: &str, snippet: &str, hint: u32) -> Option<u32> {
    let height = snippet.lines().count().saturating_sub(1) as u32;
    let mut best = None;
    let (mut previous, mut first) = (0, 1u32);
    for (at, _) in contents.match_indices(snippet) {
        first += contents[previous..at].bytes().filter(|&b| b == b'\n').count() as u32;
        previous = at;
        let distance = hint.abs_diff(hint.clamp(first, first.saturating_add(height)));
        if best.is_none_or(|(d, _)| distance < d) {
            best = Some((distance, first));
        }
        if first.saturating_add(height) >= hint {
            break;
        }
    }
    best.map(|(_, first)| first)
}

#[test]
fn a_slow_miss_cannot_fold_the_conversation_that_replaced_the_source() {
    use crate::first_prompt::tests::{hold_io, invocation, terminals};
    use ned_core::view::ops;
    use ned_text::{Selection, SelectionSet};

    let mut h = terminals();
    let cwd = h.fixture().dir().to_owned();
    let (inv, other) = h.update(|cx| {
        let thread = |cx: &mut Cx<'_>| {
            let b = buffer::create(
                cx,
                buffer::Thread {
                    kind: "codex".into(),
                    cwd: cwd.clone(),
                    project: None,
                },
            )
            .expect("conversation");
            let text = "Run\nmissing.log\n";
            assert!(buffer::write(cx, b, 0..0, text, buffer::Style::Tool));
            let buf = cx.editor().buffers.get_mut(b).expect("buffer");
            buf.items
                .push(0..text.len(), Row::new(ItemKind::Section { depth: 1 }));
            b
        };
        let first = thread(cx);
        let other = thread(cx);
        let view = target::selected_window(cx.editor()).expect("window");
        ops::show(cx.editor(), view, first).expect("first thread");
        cx.editor().views[view].sels = SelectionSet::new(6);
        (invocation(cx), other)
    });
    let view = inv.view;
    let result = h.run("visit", move |core| async move {
        // The harness has one I/O worker. Release it only after switching buffers.
        let (release, worker) = hold_io(&core);
        let mut visit = std::pin::pin!(command(core.clone(), inv));
        assert!(futures_util::poll!(visit.as_mut()).is_pending());
        core.update(|cx| {
            let ed = cx.editor();
            ops::show(ed, view, other).expect("second thread");
            let sels = &mut ed.views[view].sels;
            sels.set(
                0,
                Selection {
                    mark: Some(4),
                    ..Selection::at(11)
                },
            );
            sels.set_region(RegionState::Active);
        })
        .expect("switch");
        drop(release);
        worker.await.expect("released");
        visit.await
    });
    assert!(matches!(result, Some(Err(CmdError::Cancelled))));
    h.update(|cx| {
        let ed = cx.editor();
        ed.flush(other);
        assert_eq!(ed.views[view].sels.region(0), Some(4..11));
        let key = ed
            .buffers
            .get(other)
            .expect("thread")
            .items
            .at(6)
            .expect("section");
        assert!(!super::input::folded(ed, other, key));
    });
}
